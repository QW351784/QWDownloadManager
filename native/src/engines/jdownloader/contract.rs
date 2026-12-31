//! 逐行移植自 JDownloader 2 `src/jd/plugins/{HostPlugin.java,PluginForHost.java,LinkStatus.java}`：
//! hoster 插件契约核心（注解描述、FEATURE、LinkStatus 位标志、AvailableStatus、PluginException、
//! 默认并发/断点/限速/冷却/可用性缓存时长语义）。
//! 上游 Copyright (C) 2009 JD-Team support@jdownloader.org（GPL-3.0，按 AGPL-3.0-or-later 兼容移植）。
//! 未移植：Account 完整插件登录/配额抓取流程、Captcha/Challenge、DownloadInterface、GUI 配置面板；Account/AccountInfo 纯状态与 Cookie/对象存储在 `account.rs` 移植，AccountController 去重/查询/升降级事件在 `account_controller.rs` 移植，ProxySelector 已在 `proxy.rs` 移植。

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use super::account::{Account, AccountError, AccountInfo};
use super::domain_info::DomainInfo;
use super::extraction_status::ExtractionStatus;
use super::ffmpeg_runner::{Ffmpeg, FfmpegCommandRunner, FfmpegRunnerRef};
use super::final_link_state::FinalLinkState;
use super::hash::{HashInfo, HashResult, HashType};
use super::history_entry::{HistoryEntry, DEFAULT_MAX_DOWNLOAD_LINK_HISTORY_ENTRIES};
use super::link_info::{LinkInfo, LinkInfoExtension};
use super::link_variant::{GenericVariants, LinkVariantError};
use super::plugin_progress::{PluginProgress, PluginProgressRef};
use super::priority::Priority;
use super::skip_reason::SkipReason;
use super::unique_alltime_id::UniqueAlltimeID;
use super::url_protection::UrlProtection;
use super::waiting_skip_reason::{LinkConditionalSkipReason, WaitingSkipReason};

pub const HOST_PLUGIN_INTERFACE_VERSION: i32 = 2;

/// 对应 `PluginException.VALUE_ID_PREMIUM_*`。
pub const VALUE_ID_PREMIUM_TEMP_DISABLE: i64 = 0;
pub const VALUE_ID_PREMIUM_DISABLE: i64 = 1;
pub const VALUE_ID_PREMIUM_ONLY: i64 = 2;

/// 对应 `DownloadLink.PROPERTY_LINKDUPEID`。
pub const PROPERTY_LINKDUPEID: &str = "LINKDUPEID";
/// 对应 `PluginForHost.getLinkID/setLinkID` 迁移旧链接 ID 时读取的属性。
pub const PROPERTY_ORG_LINK_ID: &str = "ORG_LINKID";
/// 对应 `DownloadLink.PROPERTY_ARCHIVE_ID`。
pub const PROPERTY_ARCHIVE_ID: &str = "ARCHIVE_ID";
/// 对应 `DownloadLink.PROPERTY_MIME_HINT`。
pub const PROPERTY_MIME_HINT: &str = "MIME_HINT";
/// 对应 `DownloadLink.PROPERTY_HASHINFO`（`exportAsString()` 序列化结果）。
pub const PROPERTY_HASHINFO: &str = "HASHINFO";
/// 对应 `DownloadLink.PROPERTY_SHA1` / `PROPERTY_SHA256` / `PROPERTY_MD5` 旧版摘要属性。
pub const PROPERTY_SHA1: &str = "SHA1";
pub const PROPERTY_SHA256: &str = "SHA256";
pub const PROPERTY_MD5: &str = "MD5";
/// 对应 `DownloadLink.PROPERTY_PRIORITY`（上游键名为 `PRIORITY2`）。
const PROPERTY_PRIORITY: &str = "PRIORITY2";
/// 对应 `DownloadLink.setVariants/setVariant` 使用的属性键。
const PROPERTY_VARIANTS: &str = "VARIANTS";
const PROPERTY_VARIANT: &str = "VARIANT";
/// 对应 `DownloadLink.URL_CONTAINER/URL_CONTENT/URL_CUSTOM`。
pub const URL_CONTAINER: &str = "URL_CONTAINER";
pub const URL_CONTENT: &str = "URL_CONTENT";
pub const URL_CUSTOM: &str = "URL_CUSTOM";
pub const URL_ORIGIN: &str = "URL_ORIGIN";
pub const URL_REFERRER: &str = "URL_REFERRER";
pub const PROPERTY_COMMENT: &str = "COMMENT";
pub const PROPERTY_CUSTOM_LOCALFILENAME: &str = "CUSTOM_LOCALFILENAME";
pub const PROPERTY_CUSTOM_LOCALFILENAMEAPPEND: &str = "CUSTOM_LOCALFILENAMEAPPEND";
pub const PROPERTY_FINALFILENAME: &str = "FINAL_FILENAME";
pub const PROPERTY_FORCEDFILENAME: &str = "FORCED_FILENAME";
pub const PROPERTY_CUSTOMEXTENSION: &str = "EXTENSION";
pub const PROPERTY_PWLIST: &str = "PWLIST";
pub const PROPERTY_VERIFIEDFILESIZE: &str = "VERIFIEDFILESIZE";
pub const UNKNOWN_FILE_NAME: &str = "unknownFileName";
const PROPERTY_FINISHTIME: &str = "FINISHTIME";
const PROPERTY_DOWNLOADTIME: &str = "DOWNLOADTIME";
const PROPERTY_CHUNKS: &str = "CHUNKS";
const PROPERTY_SPEEDLIMIT: &str = "SPEEDLIMIT";
const PROPERTY_PASS: &str = "pass";
const PROPERTY_PASSWORD_PROTECTED: &str = "PASSWORD_PROTECTED";
const PROPERTY_MIRRORID: &str = "MID";
/// 对应 `DownloadLink.RELATIVE_DOWNLOAD_FOLDER_PATH`。
pub const RELATIVE_DOWNLOAD_FOLDER_PATH: &str = "subfolderbyplugin";
/// 对应 `DownloadLink.PROPERTY_EXTRACTION_STATUS`。
pub const PROPERTY_EXTRACTION_STATUS: &str = "EXTRACTION_STATUS";
/// 对应 `DownloadLink.PROPERTY_CUSTOM_MESSAGE`。
pub const PROPERTY_CUSTOM_MESSAGE: &str = "CUSTOM_MESSAGE";
/// 对应 `DownloadLink.PROPERTY_JOB_ID`。
pub const PROPERTY_JOB_ID: &str = "JOB_ID";
const PROPERTY_VARIANT_SUPPORT: &str = "VARIANT_SUPPORT";
const PROPERTY_GENERIC_VARIANTS: &str = "GENERIC_VARIANTS";

/// 对应 `@HostPlugin` 注解。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HostPluginDescriptor {
    pub names: Vec<String>,
    pub urls: Vec<String>,
    pub interface_version: i32,
    pub revision: String,
}

impl HostPluginDescriptor {
    pub fn validate(&self) -> Result<(), String> {
        if self.names.is_empty() {
            return Err("HostPlugin.names 不能为空".to_string());
        }
        if self.names.len() != self.urls.len() {
            return Err("HostPlugin names/urls 长度必须一致".to_string());
        }
        if self.interface_version != HOST_PLUGIN_INTERFACE_VERSION {
            return Err(format!(
                "HostPlugin interfaceVersion 必须为 {HOST_PLUGIN_INTERFACE_VERSION}"
            ));
        }
        Ok(())
    }
}

/// 对应 `LazyPlugin.FEATURE`。
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Feature {
    ImageGallery,
    ImageHost,
    AudioStreaming,
    VideoStreaming,
    Usenet,
    Multihost,
    Pastebin,
    Xxx,
    Generic,
    Favicon,
    Internal,
    AssignPlugin,
    CookieLoginOnly,
    CookieLoginOptional,
    ApiKeyLogin,
    UsernameIsEmail,
    BubbleNotification,
}

/// 对应 `DownloadLink.AvailableStatus`。
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum AvailableStatus {
    Unchecked,
    False,
    Uncheckable,
    True,
}

impl AvailableStatus {
    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "UNCHECKED" => Some(Self::Unchecked),
            "FALSE" => Some(Self::False),
            "UNCHECKABLE" => Some(Self::Uncheckable),
            "TRUE" => Some(Self::True),
            _ => None,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Unchecked => "UNCHECKED",
            Self::False => "FALSE",
            Self::Uncheckable => "UNCHECKABLE",
            Self::True => "TRUE",
        }
    }
}

/// 对应 `jd.plugins.LinkStatus` 的状态位与字段。
pub mod link_status {
    pub const FINISHED: i32 = 1 << 1;
    pub const ERROR_RETRY: i32 = 1 << 2;
    pub const ERROR_CAPTCHA: i32 = 1 << 3;
    pub const ERROR_IP_BLOCKED: i32 = 1 << 4;
    pub const ERROR_FILE_NOT_FOUND: i32 = 1 << 5;
    pub const ERROR_PREMIUM: i32 = 1 << 8;
    pub const ERROR_DOWNLOAD_INCOMPLETE: i32 = 1 << 9;
    pub const ERROR_TEMPORARILY_UNAVAILABLE: i32 = 1 << 11;
    pub const ERROR_HOSTER_TEMPORARILY_UNAVAILABLE: i32 = 1 << 12;
    pub const ERROR_ALREADYEXISTS: i32 = 1 << 13;
    pub const ERROR_DOWNLOAD_FAILED: i32 = 1 << 14;
    pub const ERROR_FATAL: i32 = 1 << 17;
    pub const ERROR_PLUGIN_DEFECT: i32 = 1 << 22;
    pub const VALUE_NETWORK_IO_ERROR: i32 = 1;
    pub const VALUE_LOCAL_IO_ERROR: i32 = 2;

    pub const ALL_STATUS_BITS: &[(i32, &str)] = &[
        (FINISHED, "FINISHED"),
        (ERROR_RETRY, "ERROR_RETRY"),
        (ERROR_CAPTCHA, "ERROR_CAPTCHA"),
        (ERROR_IP_BLOCKED, "ERROR_IP_BLOCKED"),
        (ERROR_FILE_NOT_FOUND, "ERROR_FILE_NOT_FOUND"),
        (ERROR_PREMIUM, "ERROR_PREMIUM"),
        (ERROR_DOWNLOAD_INCOMPLETE, "ERROR_DOWNLOAD_INCOMPLETE"),
        (
            ERROR_TEMPORARILY_UNAVAILABLE,
            "ERROR_TEMPORARILY_UNAVAILABLE",
        ),
        (
            ERROR_HOSTER_TEMPORARILY_UNAVAILABLE,
            "ERROR_HOSTER_TEMPORARILY_UNAVAILABLE",
        ),
        (ERROR_ALREADYEXISTS, "ERROR_ALREADYEXISTS"),
        (ERROR_DOWNLOAD_FAILED, "ERROR_DOWNLOAD_FAILED"),
        (ERROR_FATAL, "ERROR_FATAL"),
        (ERROR_PLUGIN_DEFECT, "ERROR_PLUGIN_DEFECT"),
    ];
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LinkStatus {
    pub status: i32,
    pub error_message: Option<String>,
    pub status_text: Option<String>,
    pub value: i64,
    pub retry_count: i32,
}

impl Default for LinkStatus {
    fn default() -> Self {
        Self {
            status: link_status::ERROR_RETRY,
            error_message: None,
            status_text: None,
            value: 0,
            retry_count: 0,
        }
    }
}

impl LinkStatus {
    pub fn new(status: i32) -> Self {
        Self {
            status,
            ..Self::default()
        }
    }

    pub fn has_status(&self, status: i32) -> bool {
        (self.status & status) != 0
    }

    pub fn get_value(&self) -> i64 {
        self.value
    }

    pub fn set_error_message(&mut self, message: Option<&str>) {
        self.error_message = message.map(str::to_string);
    }

    pub fn set_status(&mut self, status: i32) {
        self.status = status;
    }

    /// 对应 `LinkStatus.setStatusText(String)`：旧值非 null 且相等时直接返回，否则写入。
    pub fn set_status_text(&mut self, label: Option<&str>) {
        if let Some(old) = &self.status_text {
            if Some(old.as_str()) == label {
                return;
            }
        }
        self.status_text = label.map(str::to_string);
    }

    pub fn get_status_text(&self) -> Option<&str> {
        self.status_text.as_deref()
    }

    pub fn get_error_message(&self) -> Option<&str> {
        self.error_message.as_deref()
    }

    pub fn set_retry_count(&mut self, retry_count: i32) {
        self.retry_count = retry_count;
    }

    pub fn get_retry_count(&self) -> i32 {
        self.retry_count
    }

    pub fn get_status(&self) -> i32 {
        self.status
    }

    /// 对应 `LinkStatus.toString()`：32 位左补零二进制状态行 + statusText/errorMessage 行。
    pub fn to_upstream_string(&self) -> String {
        let mut out = format!("{:032b} < Statuscode\r\n", self.status);
        if let Some(status_text) = &self.status_text {
            out.push_str(&format!("StatusText: {status_text}\r\n"));
        }
        if let Some(error_message) = &self.error_message {
            out.push_str(&format!("ErrorMessage: {error_message}\r\n"));
        }
        out
    }

    pub fn is_finished(&self) -> bool {
        self.has_status(link_status::FINISHED)
    }

    pub fn is_failed(&self) -> bool {
        (self.status & !link_status::FINISHED) != 0
    }

    /// 对应 `LinkStatus.toString(int)`：按常量名拼接置位状态（不输出 VALUE_*）。
    pub fn status_label(&self) -> String {
        link_status::ALL_STATUS_BITS
            .iter()
            .filter(|(bit, _)| self.has_status(*bit))
            .map(|(_, name)| *name)
            .collect::<Vec<_>>()
            .join(", ")
    }
}

/// 对应 `jd.plugins.PluginException` 的核心字段（LinkStatus + value + 原因）。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PluginException {
    pub link_status: LinkStatus,
    pub reason: Option<String>,
    /// 对应 `PluginException.value`，默认 -1；`VALUE_ID_PREMIUM_TEMP_DISABLE == 0`。
    pub value: i64,
}

impl PluginException {
    pub fn new(status: i32) -> Self {
        Self {
            link_status: LinkStatus::new(status),
            reason: None,
            value: -1,
        }
    }

    pub fn with_message(status: i32, message: impl Into<String>) -> Self {
        let mut link_status = LinkStatus::new(status);
        link_status.error_message = Some(message.into());
        Self {
            link_status,
            reason: None,
            value: -1,
        }
    }

    /// 对应 `PluginException(int linkStatus, String errorMsg, long value)`。
    pub fn with_value(status: i32, message: Option<&str>, value: i64) -> Self {
        let mut link_status = LinkStatus::new(status);
        link_status.error_message = message.map(str::to_string);
        Self {
            link_status,
            reason: None,
            value,
        }
    }

    /// 对应 `PluginException.getLocalizedMessage()`：优先 link_status 消息，否则 reason。
    pub fn message(&self) -> Option<&str> {
        self.link_status
            .error_message
            .as_deref()
            .filter(|message| !message.is_empty())
            .or(self.reason.as_deref().filter(|reason| !reason.is_empty()))
    }
}

impl std::fmt::Display for PluginException {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let label = self.link_status.status_label();
        match (&self.link_status.error_message, &self.reason) {
            (Some(message), _) if !message.is_empty() => write!(f, "{label}: {message}"),
            (_, Some(reason)) if !reason.is_empty() => write!(f, "{label}: {reason}"),
            _ => write!(f, "{label}"),
        }
    }
}

impl std::error::Error for PluginException {}

/// 对应 `jd.plugins.AccountUnavailableException`：`PluginException(ERROR_PREMIUM,
/// VALUE_ID_PREMIUM_TEMP_DISABLE)` + 账号临时不可用超时毫秒。
#[derive(Clone, Debug, PartialEq)]
pub struct AccountUnavailableException {
    pub plugin_exception: PluginException,
    pub timeout: i64,
}

impl AccountUnavailableException {
    /// 对应 `AccountUnavailableException(long timeout)`。
    pub fn new(timeout: i64) -> Self {
        Self::with_message(None, timeout)
    }

    /// 对应 `AccountUnavailableException(String message, long timeout)`。
    pub fn with_message(message: Option<&str>, timeout: i64) -> Self {
        Self {
            plugin_exception: PluginException::with_value(
                link_status::ERROR_PREMIUM,
                message,
                VALUE_ID_PREMIUM_TEMP_DISABLE,
            ),
            timeout,
        }
    }

    /// 对应 `getTimeout()`。
    pub fn get_timeout(&self) -> i64 {
        self.timeout
    }
}

impl std::fmt::Display for AccountUnavailableException {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.plugin_exception)
    }
}

impl std::error::Error for AccountUnavailableException {}

/// 账号检查异常分类：承接 `PluginForHost.handleAccountException` 的纯状态分支。
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum AccountExceptionKind {
    /// `NoGateWayException`。
    NoGateway,
    /// `PluginException`（含 `AccountUnavailableException` 的 timeout 可选值）。
    Plugin {
        status: i32,
        message: Option<String>,
        value: i64,
        unavailable_timeout_ms: Option<i64>,
    },
    /// `NullPointerException`：上游会转换为 `ERROR_PLUGIN_DEFECT`。
    NullPointer,
    /// `OfflineException`：外部 IP 检测失败。
    Offline,
    /// `BrowserException` 携带 `UnknownHostException`。
    DnsIssues,
    /// 其它异常；`message` 对应 throwable/BrowserException superMessage。
    Other { message: Option<String> },
}

impl AccountExceptionKind {
    pub fn from_plugin_exception(
        exception: &PluginException,
        unavailable_timeout_ms: Option<i64>,
    ) -> Self {
        Self::Plugin {
            status: exception.link_status.status,
            message: exception.message().map(str::to_string),
            value: exception.value,
            unavailable_timeout_ms,
        }
    }
}

/// 对应 `DownloadLink` 插件常用属性与属性表。
#[derive(Clone, Debug, PartialEq)]
pub enum PropertyValue {
    Bool(bool),
    Int(i64),
    Str(String),
    StringSet(std::collections::HashSet<String>),
    Pairs(Vec<(String, String)>),
    StrList(Vec<String>),
}

/// 对应 AppWork `Property` 中临时属性支持的最小类型集合（`DownloadLink.tempProperties`）：
/// Java 侧可存任意对象，这里覆盖布尔/整数/字符串/字符串列表及两类 variant 缓存对象。
#[derive(Clone, Debug, PartialEq)]
pub enum TempPropertyValue {
    Bool(bool),
    Int(i64),
    Str(String),
    StrList(Vec<String>),
    Variants(Vec<GenericVariants>),
    Variant(GenericVariants),
}

/// 对应 AppWork `Property` 的临时属性表（不参与持久化）：`setProperty(key, null)` 删除键；
/// `getProperty` 未命中返回 `None`。
#[derive(Clone, Debug, Default, PartialEq)]
pub struct TempProperties {
    properties: HashMap<String, TempPropertyValue>,
}

impl TempProperties {
    pub fn new() -> Self {
        Self::default()
    }

    /// 对应 `Property.getProperty(String)`。
    pub fn get_property(&self, key: &str) -> Option<&TempPropertyValue> {
        self.properties.get(key)
    }

    /// 对应 `Property.setProperty(String, Object)`：`value == null` 等价删除该键。
    pub fn set_property(&mut self, key: &str, value: Option<TempPropertyValue>) {
        match value {
            Some(value) => {
                self.properties.insert(key.to_string(), value);
            }
            None => {
                self.properties.remove(key);
            }
        }
    }

    /// 对应 `Property.removeProperty(String)`。
    pub fn remove_property(&mut self, key: &str) -> Option<TempPropertyValue> {
        self.properties.remove(key)
    }

    /// 对应 `Property.hasProperty(String)`。
    pub fn has_property(&self, key: &str) -> bool {
        self.properties.contains_key(key)
    }

    /// 对应 `Property.size()`。
    pub fn size(&self) -> usize {
        self.properties.len()
    }

    pub fn is_empty(&self) -> bool {
        self.properties.is_empty()
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct DownloadLink {
    pub name: String,
    pub url: String,
    pub plugin_pattern_matcher: String,
    pub host: String,
    /// 对应 `DownloadLink.domainInfo` 缓存；首次 `getDomainInfo()` 写入，`setDomainInfo` 可覆盖/清空。
    domain_info: Option<std::sync::Arc<DomainInfo>>,
    /// 对应 `DownloadLink.defaultplugin`：插件注册表中规范插件 host（本项目以 host 标识原型实例）。
    pub default_plugin_host: Option<String>,
    /// 对应 `DownloadLink.liveplugin`：当前下载会话临时绑定的插件 host。
    pub live_plugin_host: Option<String>,
    pub available_status: AvailableStatus,
    /// 对应上游 `DownloadLink.downloadMax`（非负上限，-1 表示未知）。
    pub download_size: i64,
    pub download_current: i64,
    pub download_current_raw: i64,
    pub last_modified_timestamp: i64,
    pub chunks_progress: Option<Vec<i64>>,
    pub hash_result: Option<HashResult>,
    pub properties: HashMap<String, PropertyValue>,
    /// 对应 `DownloadLink.created` 瞬态字段（不进入属性表）。
    created: i64,
    /// 对应 `DownloadLink.isEnabled` 瞬态字段。
    enabled: bool,
    /// 对应 `DownloadLink.lastAvailableStatusChange`。
    last_available_status_change: i64,
    /// 对应 `DownloadLink.urlProtection`（默认 UNSET）。
    url_protection: UrlProtection,
    /// 对应 `DownloadLink.extractionStatus` 瞬态缓存。
    extraction_status: Option<ExtractionStatus>,
    /// 对应 `DownloadLink.finalLinkState`。
    final_link_state: Option<FinalLinkState>,
    /// 对应 `DownloadLink.skipReason`。
    skip_reason: Option<SkipReason>,
    /// 对应 `DownloadLink.conditionalSkipReason`（上游接口可指向 WaitingSkipReason 或
    /// WaitWhileWaitingSkipReasonIsSet）。
    conditional_skip_reason: Option<LinkConditionalSkipReason>,
    /// 对应 `DownloadLink.history`（默认懒创建，语义等价空列表）。
    history: Vec<HistoryEntry>,
    /// 对应 `DownloadLink.linkInfo` 缓存。
    link_info: Option<LinkInfo>,
    /// 对应 `DownloadLink.partOfAnArchive`（三态 Boolean）。
    part_of_an_archive: Option<bool>,
    /// 对应 `DownloadLink.tempProperties`：懒创建，`has_temp_properties` 在首次
    /// `get_temp_properties()` 后为 true，不持久化。
    temp_properties: Option<TempProperties>,
    /// 对应 `DownloadLink.pluginProgress`（懒创建；最多一个同身份条目且最新在前）。
    plugin_progress: Vec<PluginProgressRef>,
    /// 对应 `DownloadLink.uniqueID`：首次 `getUniqueID()` 时懒创建并保持不变。
    unique_id: std::sync::OnceLock<UniqueAlltimeID>,
}

/// `DownloadLink.setHashInfos(Object)` 的单个列表元素。
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum HashInfoInput {
    Hash(HashInfo),
    Text(String),
}

/// `DownloadLink.setHashInfos(Object)` 的受支持入参类型。
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum HashInfosInput {
    Hash(HashInfo),
    Text(String),
    List(Vec<HashInfoInput>),
}

/// `JSonStorage.serializeToJson(List<LinkVariant>)` 对枚举数组输出紧凑 JSON 字符串数组。
fn serialize_generic_variants(list: &[GenericVariants]) -> String {
    let mut out = String::from("[");
    for (index, variant) in list.iter().enumerate() {
        if index > 0 {
            out.push(',');
        }
        out.push('"');
        out.push_str(variant.as_str());
        out.push('"');
    }
    out.push(']');
    out
}

fn parse_generic_variants(value: &str) -> Option<Vec<GenericVariants>> {
    let trimmed = value.trim();
    let inner = trimmed.strip_prefix('[')?.strip_suffix(']')?;
    if inner.trim().is_empty() {
        return Some(Vec::new());
    }
    let mut result = Vec::new();
    for part in inner.split(',') {
        let item = part.trim().strip_prefix('"')?.strip_suffix('"')?;
        let variant = match item {
            "ORIGINAL" => GenericVariants::Original,
            "DEMUX_MP3" => GenericVariants::DemuxMp3,
            "DEMUX_AAC" => GenericVariants::DemuxAac,
            "DEMUX_M4A" => GenericVariants::DemuxM4a,
            "DEMUX_GENERIC_AUDIO" => GenericVariants::DemuxGenericAudio,
            _ => return None,
        };
        result.push(variant);
    }
    Some(result)
}

/// 对应 `DownloadLink.getDefaultDoNotChangeExistingKeys()`（顺序与上游一致）。
pub const DEFAULT_DO_NOT_CHANGE_EXISTING_KEYS: &[&str] = &[
    PROPERTY_COMMENT,
    PROPERTY_MIRRORID,
    PROPERTY_PASS,
    PROPERTY_PRIORITY,
    PROPERTY_LINKDUPEID,
    PROPERTY_SPEEDLIMIT,
    PROPERTY_ARCHIVE_ID,
    URL_ORIGIN,
    URL_REFERRER,
    URL_CONTAINER,
    URL_CONTENT,
    URL_CUSTOM,
    PROPERTY_JOB_ID,
];

fn str_property<'a>(link: &'a DownloadLink, key: &str) -> Option<&'a str> {
    match link.properties.get(key) {
        Some(PropertyValue::Str(value)) => Some(value.as_str()),
        _ => None,
    }
}

/// 对应 `PluginForHost.setPluginContentURL/CustomURL/ContainerURL` 的共同分支：
/// `StringUtils.equals(url, current)` 为真返回 false；空串/null 删除属性；否则写入属性。
fn set_link_url_property(link: &mut DownloadLink, key: &str, url: Option<&str>) -> bool {
    let current = link.get_string_property(key, None);
    if url == current.as_deref() {
        return false;
    }
    match url {
        Some(value) if !value.is_empty() => {
            link.set_property(key, PropertyValue::Str(value.to_string()));
            true
        }
        _ => link.remove_property_checked(key),
    }
}

impl DownloadLink {
    pub fn new(name: impl Into<String>, url: impl Into<String>, host: impl Into<String>) -> Self {
        let url = url.into();
        Self {
            name: name.into(),
            plugin_pattern_matcher: url.clone(),
            url,
            host: host.into(),
            domain_info: None,
            default_plugin_host: None,
            live_plugin_host: None,
            available_status: AvailableStatus::Unchecked,
            download_size: -1,
            download_current: 0,
            download_current_raw: 0,
            last_modified_timestamp: -1,
            chunks_progress: None,
            hash_result: None,
            properties: HashMap::new(),
            created: current_time_millis(),
            enabled: true,
            last_available_status_change: -1,
            url_protection: UrlProtection::Unset,
            extraction_status: None,
            final_link_state: None,
            skip_reason: None,
            conditional_skip_reason: None,
            history: Vec::new(),
            link_info: None,
            part_of_an_archive: None,
            temp_properties: None,
            plugin_progress: Vec::new(),
            unique_id: std::sync::OnceLock::new(),
        }
    }

    /// 对应 `DownloadLink.getTempProperties()`：首次调用懒创建临时属性表并返回可变引用，
    /// 之后返回同一张表。
    pub fn get_temp_properties(&mut self) -> &mut TempProperties {
        self.temp_properties
            .get_or_insert_with(TempProperties::default)
    }

    /// 对应 `DownloadLink.hasTempProperties()`。
    pub fn has_temp_properties(&self) -> bool {
        self.temp_properties.is_some()
    }

    /// 只读查看临时属性表（未创建时返回 `None`）。
    pub fn temp_properties_ref(&self) -> Option<&TempProperties> {
        self.temp_properties.as_ref()
    }

    /// 对应 `DownloadLink.getView()`：返回借用当前链接的默认显示视图。
    pub fn get_view(&self) -> super::link_view::DefaultDownloadLinkView<'_> {
        super::link_view::DefaultDownloadLinkView::new(self)
    }

    /// 对应 `DownloadLink.getUniqueID()`：首次调用时创建并缓存进程内唯一 ID。
    /// 对应 `DownloadLink.getUniqueID().setID(long)`（仅反序列化/迁移场景使用）：
    /// 重置缓存并写入指定 ID；若此前已懒创建则覆盖。
    pub fn set_unique_id_value(&mut self, id: i64) {
        self.unique_id.take();
        let _ = self.unique_id.set(UniqueAlltimeID::with_id(id));
    }

    pub fn get_unique_id(&self) -> UniqueAlltimeID {
        *self.unique_id.get_or_init(UniqueAlltimeID::new)
    }

    /// 对应 `DownloadLink.toString()`：未建模父节点 ID，按无 previousParentNode 分支返回
    /// `<name>@<host>`。
    pub fn to_upstream_string(&self) -> String {
        format!("{}@{}", self.get_name(), self.host)
    }

    /// 对应 `DownloadLink.reset(List<PluginForHost>)` 中已建模字段：清空临时名/最终名、
    /// 重算大小（保留当前显示大小写回 downloadMax）、清分片进度/分片数/限速/已下载/完成时间/
    /// 累计下载时间、可用状态回 UNCHECKED、重新启用，并依次调用插件 `resetLink`。
    /// 注：历史/变体缓存/优先级/归档标记未在 reset 中清空（与上游 reset 一致）。
    pub fn reset(&mut self, reset_plugins: &mut [&mut dyn HostPlugin]) {
        self.set_internal_tmp_filename_append(None);
        self.set_internal_tmp_filename(None);
        self.clear_final_file_name();
        self.set_final_link_state(None);
        self.set_skip_reason(None);
        self.set_conditional_skip_reason(None);
        let size = self.get_download_size();
        self.set_verified_file_size(-1);
        if size >= 0 {
            self.set_download_size(size);
        }
        self.set_chunks_progress(None);
        self.set_chunks(0);
        self.set_custom_speed_limit(0);
        self.set_download_current(0);
        self.set_finished_date(-1);
        self.add_download_time(-1);
        self.set_available_status(AvailableStatus::Unchecked);
        self.set_enabled(true);
        self.link_info = None;
        self.set_extraction_status(None);
        for plugin in reset_plugins.iter_mut() {
            plugin.reset_download_link(self);
        }
    }

    /// 对应 `DownloadLink.resume(List<PluginForHost>)`：可用状态回 UNCHECKED、重新启用，
    /// 依次调用插件 `resumeDownloadlink`。
    pub fn resume(&mut self, reset_plugins: &mut [&mut dyn HostPlugin]) {
        self.set_available_status(AvailableStatus::Unchecked);
        self.set_skip_reason(None);
        self.set_conditional_skip_reason(None);
        self.set_enabled(true);
        for plugin in reset_plugins.iter_mut() {
            plugin.resume_download_link(self);
        }
    }

    /// 对应 `DownloadLink.setAvailable(boolean)`。
    pub fn set_available(&mut self, available: bool) {
        self.set_available_status(if available {
            AvailableStatus::True
        } else {
            AvailableStatus::False
        });
    }

    /// 对应 `DownloadLink.setAvailableStatus(AvailableStatus)`：UNCHECKED 清空
    /// lastAvailableStatusChange，其余写入当前时间；FALSE 在 finalLinkState 为空时置 OFFLINE，
    /// TRUE 在 finalLinkState 为 OFFLINE 时清空。
    pub fn set_available_status(&mut self, available_status: AvailableStatus) {
        self.last_available_status_change = if available_status == AvailableStatus::Unchecked {
            -1
        } else {
            current_time_millis()
        };
        if self.available_status == available_status {
            return;
        }
        self.available_status = available_status;
        match available_status {
            AvailableStatus::False => {
                if self.final_link_state.is_none() {
                    self.set_final_link_state(Some(FinalLinkState::Offline));
                }
            }
            AvailableStatus::True => {
                if self.final_link_state == Some(FinalLinkState::Offline) {
                    self.set_final_link_state(None);
                }
            }
            AvailableStatus::Unchecked | AvailableStatus::Uncheckable => {}
        }
    }

    /// 对应 `DownloadLink.setAvailableStatusUnsafe(AvailableStatus)`：仅写字段，
    /// null 归一为 UNCHECKED，不更新时间戳、不联动 `finalLinkState`。
    pub fn set_available_status_unsafe(&mut self, available_status: Option<AvailableStatus>) {
        self.available_status = available_status.unwrap_or(AvailableStatus::Unchecked);
    }

    /// 对应 `DownloadLink.getAvailableStatus()`。
    pub fn get_available_status(&self) -> AvailableStatus {
        self.available_status
    }

    /// 对应 `DownloadLink.isAvailabilityStatusChecked()`。
    pub fn is_availability_status_checked(&self) -> bool {
        self.available_status != AvailableStatus::Unchecked
    }

    /// 对应 `DownloadLink.isAvailable()`：只有 FALSE 返回 false，UNCHECKED/UNCHECKABLE 均为 true。
    pub fn is_available(&self) -> bool {
        self.available_status != AvailableStatus::False
    }

    /// 对应 `DownloadLink.getLastAvailableStatusChange()`。
    pub fn get_last_available_status_change(&self) -> i64 {
        self.last_available_status_change
    }

    /// 对应 `DownloadLink.setUrlProtection(UrlProtection)`：null 归一为 UNSET，相同值返回 false。
    pub fn set_url_protection(&mut self, protection: Option<UrlProtection>) -> bool {
        let protection = protection.unwrap_or(UrlProtection::Unset);
        if protection == self.get_url_protection() {
            return false;
        }
        self.url_protection = protection;
        true
    }

    /// 对应 `DownloadLink.getUrlProtection()`。
    pub fn get_url_protection(&self) -> UrlProtection {
        self.url_protection
    }

    /// 对应 `DownloadLink.getExtractionStatus()`：瞬态缓存非空时直接返回（NA 视为 None）；
    /// 缓存为空时读 `EXTRACTION_STATUS` 属性，解析失败/RUNNING/NA 都缓存为 NA 并返回 None。
    pub fn get_extraction_status(&mut self) -> Option<ExtractionStatus> {
        if let Some(status) = self.extraction_status {
            return if status == ExtractionStatus::Na {
                None
            } else {
                Some(status)
            };
        }
        let Some(value) = self.get_string_property(PROPERTY_EXTRACTION_STATUS, None) else {
            self.extraction_status = Some(ExtractionStatus::Na);
            return None;
        };
        let parsed = ExtractionStatus::from_name(&value);
        match parsed {
            Some(status)
                if status != ExtractionStatus::Na && status != ExtractionStatus::Running =>
            {
                self.extraction_status = Some(status);
                Some(status)
            }
            _ => {
                self.extraction_status = Some(ExtractionStatus::Na);
                None
            }
        }
    }

    /// 对应 `DownloadLink.setExtractionStatus(ExtractionStatus)`：相同值直接返回 false；
    /// null/NA 清空属性并删除属性键，其余写入枚举名。返回状态是否变化。
    pub fn set_extraction_status(&mut self, new_status: Option<ExtractionStatus>) -> bool {
        let old = self.extraction_status;
        if old == new_status {
            return false;
        }
        self.extraction_status = new_status;
        match new_status.filter(|status| *status != ExtractionStatus::Na) {
            None => {
                self.remove_property(PROPERTY_EXTRACTION_STATUS);
            }
            Some(status) => {
                self.set_property(
                    PROPERTY_EXTRACTION_STATUS,
                    PropertyValue::Str(status.as_str().to_string()),
                );
            }
        }
        true
    }

    /// 对应 `DownloadLink.isResumeable()` 的属性分支（无 controller/default 插件时的基础语义）。
    pub fn is_resumeable(&self) -> bool {
        self.get_boolean_property("PROPERTY_RESUMEABLE", false)
    }

    /// 对应 `DownloadLink.isResumeable()` 完整分支：controller 非空时优先用 candidate 插件与账号，
    /// 否则用 default 插件（account 传 null）；插件均缺失返回 false。
    pub fn is_resumeable_with(
        &self,
        controller: Option<(&dyn HostPlugin, Option<&AccountView>)>,
        default_plugin: Option<&dyn HostPlugin>,
    ) -> bool {
        if let Some((plugin, account)) = controller {
            return plugin.is_resumeable(self, account);
        }
        if let Some(plugin) = default_plugin {
            return plugin.is_resumeable(self, None);
        }
        false
    }

    /// 对应 `DownloadLink.setResumeable(boolean)`：相同值直接返回，否则写入布尔属性。
    pub fn set_resumeable(&mut self, resumeable: bool) -> bool {
        if resumeable == self.is_resumeable() {
            return false;
        }
        self.set_property("PROPERTY_RESUMEABLE", PropertyValue::Bool(resumeable));
        true
    }

    /// 对应 `DownloadLink.getSkipReason()`。
    pub fn get_skip_reason(&self) -> Option<SkipReason> {
        self.skip_reason
    }

    /// 对应 `DownloadLink.setSkipReason(SkipReason)`：写入并返回旧值（通知监听器未建模）。
    pub fn set_skip_reason(&mut self, skip_reason: Option<SkipReason>) -> Option<SkipReason> {
        let old = self.skip_reason;
        self.skip_reason = skip_reason;
        old
    }

    /// 对应 `DownloadLink.getConditionalSkipReason()`。
    pub fn get_conditional_skip_reason(&self) -> Option<&LinkConditionalSkipReason> {
        self.conditional_skip_reason.as_ref()
    }

    /// 对应 `DownloadLink.setConditionalSkipReason(ConditionalSkipReason)`：写入并返回旧值
    /// （通知监听器未建模）。
    pub fn set_conditional_skip_reason(
        &mut self,
        conditional_skip_reason: Option<LinkConditionalSkipReason>,
    ) -> Option<LinkConditionalSkipReason> {
        std::mem::replace(&mut self.conditional_skip_reason, conditional_skip_reason)
    }

    /// 对应 `DownloadLink.isSkipped()`。
    pub fn is_skipped(&self) -> bool {
        self.skip_reason.is_some()
    }

    /// 对应 `DownloadLink.addHistoryEntry(HistoryEntry)`：null 或 maxEntries<=0 忽略；
    /// 保留上游“先 while (size > maxEntries) 移除最旧，再 add”的顺序（默认上限 10，
    /// 因此稳定态实际最多保留 11 项）。通知监听器未建模。
    pub fn add_history_entry(&mut self, entry: Option<HistoryEntry>) {
        self.add_history_entry_with_limit(entry, DEFAULT_MAX_DOWNLOAD_LINK_HISTORY_ENTRIES);
    }

    /// 测试/配置入口：按给定 `maxEntries` 执行与上游相同的裁剪顺序。
    pub fn add_history_entry_with_limit(&mut self, entry: Option<HistoryEntry>, max_entries: i32) {
        let Some(entry) = entry else {
            return;
        };
        if max_entries <= 0 {
            return;
        }
        let max = max_entries as usize;
        while self.history.len() > max {
            self.history.remove(0);
        }
        self.history.push(entry);
    }

    /// 对应 `DownloadLink.getHistory()`：返回副本；无历史时为空列表。
    pub fn get_history(&self) -> Vec<HistoryEntry> {
        self.history.clone()
    }

    /// 对应 `DownloadLink.getLatestHistoryEntry()`。
    pub fn get_latest_history_entry(&self) -> Option<HistoryEntry> {
        self.history.last().cloned()
    }

    /// 对应 `DownloadLink.clearHistory()`（不重置字段，仅清空）。
    pub fn clear_history(&mut self) {
        self.history.clear();
    }

    /// 对应 `DownloadLink.getFinalLinkState()`。
    pub fn get_final_link_state(&self) -> Option<FinalLinkState> {
        self.final_link_state
    }

    /// 对应 `DownloadLink.setFinalLinkState(FinalLinkState)`：状态变化时按已完成/未完成
    /// 清断点与完成时间、OFFLINE 联动可用性、非 FAILED_FATAL 清自定义消息，返回旧状态。
    /// 未建模：HashRetryEnabled 触发 DownloadWatchDog.reset 与通知监听器。
    pub fn set_final_link_state(
        &mut self,
        final_link_state: Option<FinalLinkState>,
    ) -> Option<FinalLinkState> {
        let old = self.final_link_state;
        self.final_link_state = final_link_state;
        if old == final_link_state {
            return old;
        }
        if FinalLinkState::check_finished(final_link_state) {
            self.set_resumeable(false);
            self.set_chunks_progress(None);
        }
        if final_link_state.is_none() || !FinalLinkState::check_finished(final_link_state) {
            self.set_finished_date(-1);
        }
        if final_link_state == Some(FinalLinkState::Offline) {
            self.set_available(false);
        }
        if final_link_state != Some(FinalLinkState::FailedFatal) {
            self.remove_property(PROPERTY_CUSTOM_MESSAGE);
        }
        old
    }

    /// 对应 `DownloadLink.setFinalLinkStateUnsafe(FinalLinkState)`：仅清分片进度并写字段。
    pub fn set_final_link_state_unsafe(&mut self, final_link_state: Option<FinalLinkState>) {
        if FinalLinkState::check_finished(final_link_state) {
            self.set_chunks_progress(None);
        }
        self.final_link_state = final_link_state;
    }

    /// 对应 `DownloadLink.getCustomMessage(SkipReason/FinalLinkState)`：读取 `CUSTOM_MESSAGE` 属性。
    pub fn get_custom_message(&self) -> Option<&str> {
        str_property(self, PROPERTY_CUSTOM_MESSAGE)
    }

    /// 对应 `DownloadLink.getJobID()`：读取 `JOB_ID` 属性，缺省 -1。
    pub fn get_job_id(&self) -> i64 {
        self.get_long_property(PROPERTY_JOB_ID, -1)
    }

    /// 对应 `DownloadLink.setVariantSupport(boolean)`：写入/删除 `VARIANT_SUPPORT` 布尔属性。
    pub fn set_variant_support(&mut self, enabled: bool) -> bool {
        if enabled == self.has_variant_support() {
            return false;
        }
        if enabled {
            self.set_property(PROPERTY_VARIANT_SUPPORT, PropertyValue::Bool(true));
        } else {
            self.remove_property(PROPERTY_VARIANT_SUPPORT);
        }
        true
    }

    /// 对应 `DownloadLink.hasVariantSupport()`。
    pub fn has_variant_support(&self) -> bool {
        self.get_boolean_property(PROPERTY_VARIANT_SUPPORT, false)
    }

    /// 对应 `DownloadLink.setGenericVariantSupport(boolean)`：上游实现为空 TODO，无状态变化。
    pub fn set_generic_variant_support(&mut self, _enabled: bool) {}

    /// 对应 `DownloadLink.hasGenericVariantSupport()`。
    pub fn has_generic_variant_support(&self) -> bool {
        self.get_boolean_property(PROPERTY_GENERIC_VARIANTS, false)
    }

    /// 对应废弃别名 `isGenericVariantSupport()`。
    pub fn is_generic_variant_support(&self) -> bool {
        self.has_generic_variant_support()
    }

    /// 对应 `DownloadLink.getSetLinkInfo()`：返回缓存，不触发创建。
    pub fn get_set_link_info(&self) -> Option<&LinkInfo> {
        self.link_info.as_ref()
    }

    /// 对应 `DownloadLink.getLinkInfo()`：缓存为空时按显示名（`getName()`）生成并写入缓存。
    pub fn get_link_info(&mut self) -> Option<&LinkInfo> {
        if self.link_info.is_none() {
            let name = self.get_name();
            let mime_hint = self.get_mime_hint().map(str::to_string);
            self.link_info = LinkInfo::get_link_info_with_hint(Some(&name), mime_hint.as_deref());
        }
        self.link_info.as_ref()
    }

    /// 对应 `DownloadLink.setMimeHint(ExtensionsFilterInterface)`：写入/删除 `MIME_HINT`
    /// 属性（存 `extensionFilter.name()`）。
    pub fn set_mime_hint(&mut self, extension_filter: Option<&LinkInfoExtension>) {
        match extension_filter {
            None => {
                self.remove_property(PROPERTY_MIME_HINT);
            }
            Some(extension) => {
                self.set_property(
                    PROPERTY_MIME_HINT,
                    PropertyValue::Str(extension.name().to_string()),
                );
            }
        }
    }

    /// 对应 `DownloadLink.getMimeHint()`。
    pub fn get_mime_hint(&self) -> Option<&str> {
        str_property(self, PROPERTY_MIME_HINT)
    }

    /// 对应 `DownloadLink.isPartOfAnArchive()`（三态 Boolean）。
    pub fn is_part_of_an_archive(&self) -> Option<bool> {
        self.part_of_an_archive
    }

    /// 对应 `DownloadLink.setPartOfAnArchive(Boolean)`：
    /// 仅当 `archivePart != FALSE` 或文件名有合法扩展名时才处理；若为 FALSE 且
    /// `getLinkInfo().getExtension()` 与归档扩展名同组，则归为 null（无法确定不是分卷）。
    pub fn set_part_of_an_archive(&mut self, archive_part: Option<bool>) {
        if archive_part != Some(false)
            || super::link_info::get_extension(Some(&self.get_name())).is_some()
        {
            let archive_group = self
                .get_link_info()
                .and_then(|info| info.get_extension())
                .is_some_and(|extension| extension.is_archive_group());
            if archive_part == Some(false) && archive_group {
                self.part_of_an_archive = None;
            } else {
                self.part_of_an_archive = archive_part;
            }
        }
    }

    /// 对应 `DownloadLink.getArchiveID()`。
    pub fn get_archive_id(&self) -> Option<&str> {
        str_property(self, PROPERTY_ARCHIVE_ID)
    }

    /// 对应 `DownloadLink.setArchiveID(String)`：非空写属性并把 partOfAnArchive 置 true；
    /// 空串/null 删属性并置 null；即使 id 相同，非空也会置 true、空置 null。
    pub fn set_archive_id(&mut self, id: Option<&str>) {
        let current = self.get_archive_id().map(str::to_string);
        let next = id.map(str::to_string);
        if next != current {
            match id.filter(|value| !value.is_empty()) {
                Some(value) => {
                    self.set_property(PROPERTY_ARCHIVE_ID, PropertyValue::Str(value.to_string()));
                    self.set_part_of_an_archive(Some(true));
                }
                None => {
                    self.remove_property(PROPERTY_ARCHIVE_ID);
                    self.set_part_of_an_archive(None);
                }
            }
        } else if id.is_some_and(|value| !value.is_empty()) {
            self.set_part_of_an_archive(Some(true));
        } else {
            self.set_part_of_an_archive(None);
        }
    }

    /// 对应 `DownloadLink.getPriorityEnum()`：读取 `PRIORITY2`，空/未知/异常回退 DEFAULT。
    pub fn get_priority_enum(&self) -> Priority {
        self.get_string_property(PROPERTY_PRIORITY, None)
            .and_then(|name| Priority::from_name(&name))
            .unwrap_or(Priority::Default)
    }

    /// 对应 `DownloadLink.setPriorityEnum(Priority priority)`：null 视为 DEFAULT；
    /// 与当前值不同时 DEFAULT 删除属性，其余写枚举名。返回是否发生变化。
    pub fn set_priority_enum(&mut self, priority: Option<Priority>) -> bool {
        let priority = priority.unwrap_or(Priority::Default);
        if self.get_priority_enum() == priority {
            return false;
        }
        if priority == Priority::Default {
            self.remove_property(PROPERTY_PRIORITY);
        } else {
            self.set_property(
                PROPERTY_PRIORITY,
                PropertyValue::Str(priority.as_str().to_string()),
            );
        }
        true
    }

    /// 对应 `DownloadLink.setVariants(List<? extends LinkVariant>)`：
    /// 按上游 JSON 串（枚举名数组）比较，变化才写 `VARIANTS` 属性并清临时列表缓存。
    pub fn set_variants(&mut self, list: &[GenericVariants]) {
        let variants_string = serialize_generic_variants(list);
        if self.get_string_property(PROPERTY_VARIANTS, None).as_deref()
            != Some(variants_string.as_str())
        {
            self.set_property(PROPERTY_VARIANTS, PropertyValue::Str(variants_string));
            self.get_temp_properties()
                .remove_property(PROPERTY_VARIANTS);
        }
    }

    /// 对应 `DownloadLink.setVariant(LinkVariant)`（上游假设 variant 非 null）：
    /// 写入 `VARIANT` 唯一 ID、置 variantSupport=true、必要时失效临时缓存，再按默认插件
    /// 或 fallback 分支更新 linkID。`plugin` 为 None 时走上游无默认插件的 fallback 分支。
    pub fn set_variant(&mut self, variant: GenericVariants, plugin: Option<&dyn HostPlugin>) {
        let unique_id = variant.as_str();
        if self.get_string_property(PROPERTY_VARIANT, None).as_deref() == Some(unique_id) {
            return;
        }
        self.set_property(PROPERTY_VARIANT, PropertyValue::Str(unique_id.to_string()));
        self.set_variant_support(true);
        // 上游在此条件分支内无条件调用 getTempProperties()（即使缓存不存在也会创建临时属性表），
        // 仅当已有缓存对象且 ID 不同才 setProperty("VARIANT", null) 删除。
        let existing_variant = match self.get_temp_properties().get_property(PROPERTY_VARIANT) {
            Some(TempPropertyValue::Variant(existing)) => Some(*existing),
            _ => None,
        };
        if let Some(existing) = existing_variant {
            if existing != variant {
                self.get_temp_properties().remove_property(PROPERTY_VARIANT);
            }
        }
        if let Some(plugin) = plugin {
            plugin.set_link_id_variant(self, variant);
        } else {
            let is_original = variant == GenericVariants::Original;
            let org_link_id = self.get_string_property(PROPERTY_ORG_LINK_ID, None);
            if is_original {
                if let Some(org_link_id) = org_link_id {
                    self.set_link_id_with(None, Some(&org_link_id));
                }
            } else if let Some(org_link_id) = org_link_id {
                self.set_link_id_with(None, Some(&format!("{}_{}", org_link_id, variant.as_str())));
            } else {
                let link_id = self.get_link_id_with(None);
                self.set_property(PROPERTY_ORG_LINK_ID, PropertyValue::Str(link_id.clone()));
                self.set_link_id_with(None, Some(&format!("{}_{}", link_id, variant.as_str())));
            }
        }
    }

    /// 对应 `DownloadLink.getVariants(Class<T>)` 的 `T = LinkVariant`（当前仅 GenericVariants）：
    /// 优先返回非空临时缓存；否则解析 `VARIANTS` JSON 并缓存；非法 JSON 返回 None。
    pub fn get_variants(&mut self) -> Option<Vec<GenericVariants>> {
        let cached = match self.get_temp_properties().get_property(PROPERTY_VARIANTS) {
            Some(TempPropertyValue::Variants(variants)) if !variants.is_empty() => {
                Some(variants.clone())
            }
            _ => None,
        };
        if let Some(variants) = cached {
            return Some(variants);
        }
        let variants_id = self.get_string_property(PROPERTY_VARIANTS, None)?;
        let parsed = parse_generic_variants(&variants_id)?;
        self.get_temp_properties().set_property(
            PROPERTY_VARIANTS,
            Some(TempPropertyValue::Variants(parsed.clone())),
        );
        Some(parsed)
    }

    /// 对应 `DownloadLink.getVariant(Class<T>)` 的 `T = LinkVariant`：
    /// 先查临时缓存，再按 `VARIANT` 属性 ID 在 `getVariants` 结果中匹配并缓存。
    pub fn get_variant(&mut self) -> Option<GenericVariants> {
        if let Some(TempPropertyValue::Variant(variant)) =
            self.get_temp_properties().get_property(PROPERTY_VARIANT)
        {
            return Some(*variant);
        }
        let variant_id = self.get_string_property(PROPERTY_VARIANT, None)?;
        let variants = self.get_variants()?;
        for variant in variants {
            if variant.as_str() == variant_id {
                self.get_temp_properties()
                    .set_property(PROPERTY_VARIANT, Some(TempPropertyValue::Variant(variant)));
                return Some(variant);
            }
        }
        None
    }

    /// 对应 `DownloadLink.setRelativeDownloadFolderPath` / `getRelativeDownloadFolderPath`。
    pub fn get_relative_download_folder_path(&self) -> Option<&str> {
        str_property(self, RELATIVE_DOWNLOAD_FOLDER_PATH)
    }

    pub fn set_relative_download_folder_path(&mut self, path: Option<&str>) -> bool {
        match path {
            Some(value) if !value.is_empty() => {
                let changed = self.get_relative_download_folder_path() != Some(value);
                self.set_property(
                    RELATIVE_DOWNLOAD_FOLDER_PATH,
                    PropertyValue::Str(value.to_string()),
                );
                changed
            }
            _ => self.remove_property_checked(RELATIVE_DOWNLOAD_FOLDER_PATH),
        }
    }

    /// 对应 `DownloadLink.getFinishedDate()`。
    pub fn get_finished_date(&self) -> i64 {
        self.get_long_property(PROPERTY_FINISHTIME, -1)
    }

    /// 对应 `DownloadLink.setFinishedDate(long)`：<=0 删除属性，否则写入。
    pub fn set_finished_date(&mut self, finished_date: i64) -> bool {
        if finished_date <= 0 {
            self.remove_property_checked(PROPERTY_FINISHTIME)
        } else {
            self.set_property(PROPERTY_FINISHTIME, PropertyValue::Int(finished_date));
            true
        }
    }

    /// 对应 `DownloadLink.addDownloadTime(long)`：负数删除累计时间，否则累加。
    pub fn add_download_time(&mut self, time: i64) -> bool {
        if time < 0 {
            self.remove_property_checked(PROPERTY_DOWNLOADTIME)
        } else {
            let total = time + self.get_download_time();
            self.set_property(PROPERTY_DOWNLOADTIME, PropertyValue::Int(total));
            true
        }
    }

    /// 对应 `DownloadLink.getDownloadTime()`，默认 0。
    pub fn get_download_time(&self) -> i64 {
        self.get_long_property(PROPERTY_DOWNLOADTIME, 0)
    }

    /// 对应 `DownloadLink.getCreated()` / `setCreated(long)`。
    pub fn get_created(&self) -> i64 {
        self.created
    }

    pub fn set_created(&mut self, created: i64) {
        self.created = created;
    }

    /// 对应 `DownloadLink.getChunks()` / `setChunks(int)`：0 删除属性，未变化不写。
    pub fn get_chunks(&self) -> i32 {
        self.get_integer_property(PROPERTY_CHUNKS, 0)
    }

    pub fn set_chunks(&mut self, chunks: i32) {
        if chunks == self.get_chunks() {
            return;
        }
        if chunks == 0 {
            self.remove_property(PROPERTY_CHUNKS);
        } else {
            self.set_property(PROPERTY_CHUNKS, PropertyValue::Int(chunks as i64));
        }
    }

    /// 对应 `DownloadLink.getCustomSpeedLimit()` / `setCustomSpeedLimit(int)`：
    /// 0 删除属性，负数钳制为 1，未变化不写。
    pub fn get_custom_speed_limit(&self) -> i32 {
        self.get_integer_property(PROPERTY_SPEEDLIMIT, 0)
    }

    pub fn set_custom_speed_limit(&mut self, mut limit: i32) {
        if limit == self.get_custom_speed_limit() {
            return;
        }
        if limit == 0 {
            self.remove_property(PROPERTY_SPEEDLIMIT);
        } else {
            if limit < 0 {
                limit = 1;
            }
            self.set_property(PROPERTY_SPEEDLIMIT, PropertyValue::Int(limit as i64));
        }
    }

    /// 对应 `DownloadLink.getOriginUrl()` / `setOriginUrl(String)`。
    pub fn get_origin_url(&self) -> Option<&str> {
        str_property(self, URL_ORIGIN)
    }

    pub fn set_origin_url(&mut self, url: Option<&str>) -> bool {
        set_link_url_property(self, URL_ORIGIN, url)
    }

    /// 对应 `DownloadLink.getInternalTmpFilename()`。
    pub fn get_internal_tmp_filename(&self) -> Option<&str> {
        str_property(self, PROPERTY_CUSTOM_LOCALFILENAME).filter(|value| !value.is_empty())
    }

    /// 对应 `DownloadLink.getInternalTmpFilenameAppend()`。
    pub fn get_internal_tmp_filename_append(&self) -> Option<&str> {
        str_property(self, PROPERTY_CUSTOM_LOCALFILENAMEAPPEND).filter(|value| !value.is_empty())
    }

    /// 对应 `DownloadLink.fixFilename(String)`：委托 `LinknameCleaner.cleanFilename`。
    pub fn fix_filename(&self, filename: &str) -> String {
        super::linkname_cleaner::clean_filename(filename)
    }

    /// 对应 `DownloadLink.setInternalTmpFilename(String)`；空串/null 删除属性，非空先
    /// 经 `fixFilename` 清理后再写入。
    pub fn set_internal_tmp_filename(&mut self, file_name: Option<&str>) -> bool {
        let cleaned = file_name
            .filter(|value| !value.is_empty())
            .map(|value| self.fix_filename(value));
        set_link_url_property(self, PROPERTY_CUSTOM_LOCALFILENAME, cleaned.as_deref())
    }

    /// 对应 `DownloadLink.setInternalTmpFilenameAppend(String)`；空串/null 删除属性，
    /// 非空先经 `fixFilename` 清理后再写入。
    pub fn set_internal_tmp_filename_append(&mut self, file_name: Option<&str>) -> bool {
        let cleaned = file_name
            .filter(|value| !value.is_empty())
            .map(|value| self.fix_filename(value));
        set_link_url_property(
            self,
            PROPERTY_CUSTOM_LOCALFILENAMEAPPEND,
            cleaned.as_deref(),
        )
    }

    /// 对应 `DownloadLink.getComment()` / `setComment(String)`。
    pub fn get_comment(&self) -> Option<&str> {
        str_property(self, PROPERTY_COMMENT)
    }

    pub fn set_comment(&mut self, comment: Option<&str>) -> bool {
        match comment {
            None | Some("") => self.remove_property_checked(PROPERTY_COMMENT),
            Some(value) => {
                self.set_property(PROPERTY_COMMENT, PropertyValue::Str(value.to_string()));
                true
            }
        }
    }

    /// 对应 `DownloadLink.getDownloadPassword()`。
    pub fn get_download_password(&self) -> Option<&str> {
        str_property(self, PROPERTY_PASS)
    }

    /// 对应 `DownloadLink.setDownloadPassword(String, Boolean)`：相同或双方为空时直接返回；
    /// `isPasswordProtected` 非空时同步写入保护标记。
    pub fn set_download_password(
        &mut self,
        pass: Option<&str>,
        is_password_protected: Option<bool>,
    ) {
        let old_password = self.get_download_password().map(str::to_string);
        let is_empty = |value: Option<&str>| value.is_none_or(|value| value.is_empty());
        if pass == old_password.as_deref() || (is_empty(pass) && is_empty(old_password.as_deref()))
        {
            return;
        }
        match pass {
            Some(value) if !value.is_empty() => {
                self.set_property(PROPERTY_PASS, PropertyValue::Str(value.to_string()));
            }
            _ => {
                self.remove_property(PROPERTY_PASS);
            }
        }
        if let Some(protected) = is_password_protected {
            self.set_password_protected(protected);
        }
    }

    /// 对应 `DownloadLink.isPasswordProtected()` / `setPasswordProtected(boolean)`。
    pub fn is_password_protected(&self) -> bool {
        self.get_boolean_property(PROPERTY_PASSWORD_PROTECTED, false)
    }

    pub fn set_password_protected(&mut self, password_protected: bool) {
        if password_protected {
            self.set_property(PROPERTY_PASSWORD_PROTECTED, PropertyValue::Bool(true));
        } else {
            self.remove_property(PROPERTY_PASSWORD_PROTECTED);
        }
    }

    /// 对应 `DownloadLink.getMirrorID()` / `setMirrorID(long)`：<=0 删除属性，默认 -1。
    pub fn get_mirror_id(&self) -> i64 {
        self.get_long_property(PROPERTY_MIRRORID, -1)
    }

    pub fn set_mirror_id(&mut self, mirror_id: i64) -> bool {
        if mirror_id <= 0 {
            self.remove_property_checked(PROPERTY_MIRRORID)
        } else {
            self.set_property(PROPERTY_MIRRORID, PropertyValue::Int(mirror_id));
            true
        }
    }

    /// 对应 `DownloadLink.isEnabled()` / `setEnabled(boolean)`。
    pub fn is_enabled(&self) -> bool {
        self.enabled
    }

    pub fn set_enabled(&mut self, enabled: bool) {
        self.enabled = enabled;
    }

    /// 对应 `DownloadLink.getKnownDownloadSize()`：已验证大小优先，否则返回 downloadMax。
    pub fn get_known_download_size(&self) -> i64 {
        let verified = self.get_verified_file_size();
        if verified >= 0 {
            verified
        } else {
            self.download_size
        }
    }

    /// 对应 `DownloadLink.getDownloadSize()`：已验证大小优先，否则
    /// `Math.max(getDownloadCurrent(), downloadMax)`。
    pub fn get_download_size(&self) -> i64 {
        let verified = self.get_verified_file_size();
        if verified >= 0 {
            verified
        } else {
            self.get_download_current().max(self.download_size)
        }
    }

    /// 对应 `DownloadLink.setDownloadSize(long)`：相同值直接返回，钳制到 `Math.max(-1, x)`。
    pub fn set_download_size(&mut self, value: i64) {
        if self.download_size == value {
            return;
        }
        self.download_size = value.max(-1);
    }

    /// 对应 `DownloadLink.getVerifiedFileSize()`：读取 `VERIFIEDFILESIZE` 属性，默认 -1。
    pub fn get_verified_file_size(&self) -> i64 {
        self.get_long_property(PROPERTY_VERIFIEDFILESIZE, -1)
    }

    /// 对应 `DownloadLink.setVerifiedFileSize(long)`：相同值返回；先同步 `setDownloadSize(size)`，
    /// 再写入或删除 `VERIFIEDFILESIZE` 属性。
    pub fn set_verified_file_size(&mut self, size: i64) {
        if size == self.get_verified_file_size() {
            return;
        }
        self.set_download_size(size);
        if size < 0 {
            self.remove_property(PROPERTY_VERIFIEDFILESIZE);
        } else {
            self.set_property(PROPERTY_VERIFIEDFILESIZE, PropertyValue::Int(size));
        }
    }

    /// 对应 `DownloadLink.isSizeSet()`：downloadMax != -1 或 verifiedFileSize != -1。
    pub fn is_size_set(&self) -> bool {
        self.download_size != -1 || self.get_verified_file_size() != -1
    }

    pub fn get_download_current(&self) -> i64 {
        self.download_current
    }

    pub fn set_download_current(&mut self, value: i64) {
        if self.download_current == value {
            return;
        }
        self.download_current = value;
    }

    pub fn get_download_current_raw(&self) -> i64 {
        self.download_current_raw
    }

    pub fn set_download_current_raw(&mut self, value: i64) {
        self.download_current_raw = value;
    }

    /// 对应 `DownloadLink.getLastModifiedTimestamp()`：服务器/插件已知的源文件修改时间（毫秒），-1 表示未知。
    pub fn get_last_modified_timestamp(&self) -> i64 {
        self.last_modified_timestamp
    }

    pub fn set_last_modified_timestamp(&mut self, value: i64) {
        self.last_modified_timestamp = value;
    }

    pub fn get_chunks_progress(&self) -> Option<&[i64]> {
        self.chunks_progress.as_deref()
    }

    pub fn set_chunks_progress(&mut self, value: Option<Vec<i64>>) {
        self.chunks_progress = value;
    }
    /// 对应 `DownloadLink.addPluginProgress(PluginProgress)`：null 忽略；新对象插到最前；
    /// 已存在且已在最前时不重复移动；存在但不在最前时先插到最前再移除旧位置（等价移到最前）。
    pub fn add_plugin_progress(&mut self, progress: Option<PluginProgressRef>) {
        let Some(progress) = progress else {
            return;
        };
        let position = self
            .plugin_progress
            .iter()
            .position(|item| item.ptr_eq(&progress));
        match position {
            None => self.plugin_progress.insert(0, progress),
            Some(0) => {}
            Some(_) => {
                self.plugin_progress.insert(0, progress.clone());
                let last = self
                    .plugin_progress
                    .iter()
                    .rposition(|item| item.ptr_eq(&progress))
                    .unwrap_or(0);
                self.plugin_progress.remove(last);
            }
        }
    }

    /// 对应 `DownloadLink.removePluginProgress(PluginProgress)`：按身份移除首个匹配项；
    /// 移除后为空时清空列表（上游置 null）；返回是否找到并移除。
    pub fn remove_plugin_progress(&mut self, remove: Option<&PluginProgressRef>) -> bool {
        let Some(remove) = remove else {
            return false;
        };
        let Some(position) = self
            .plugin_progress
            .iter()
            .position(|item| item.ptr_eq(remove))
        else {
            return false;
        };
        self.plugin_progress.remove(position);
        true
    }

    /// 对应 `DownloadLink.getPluginProgress()`：返回列表首项（最新）。
    pub fn get_plugin_progress(&self) -> Option<PluginProgressRef> {
        self.plugin_progress.first().cloned()
    }

    /// 对应 `DownloadLink.hasPluginProgress(PluginProgress)`：按身份判断是否在列表中。
    pub fn has_plugin_progress(&self, contains: &PluginProgressRef) -> bool {
        self.plugin_progress
            .iter()
            .any(|item| item.ptr_eq(contains))
    }

    /// 测试/诊断用：返回当前插件进度列表（最新在前）。
    pub fn plugin_progress_entries(&self) -> &[PluginProgressRef] {
        &self.plugin_progress
    }

    /// 对应 `DownloadLink.getHashInfo()`：优先读 `HASHINFO` 的 `HashInfo.importFromString`，
    /// 否则依次回退旧属性 `SHA1`、`SHA256`、`MD5`（首个非空属性即返回，非法摘要返回 None，
    /// 不再继续回退）。
    pub fn get_hash_info(&self) -> Option<HashInfo> {
        if let Some(hash_info) = self.get_string_property(PROPERTY_HASHINFO, None) {
            return HashInfo::import_from_string(Some(&hash_info));
        }
        if let Some(sha1) = self.get_string_property(PROPERTY_SHA1, None) {
            return HashInfo::new_instance_safe(&sha1, HashType::Sha1, true, false);
        }
        if let Some(sha256) = self.get_string_property(PROPERTY_SHA256, None) {
            return HashInfo::new_instance_safe(&sha256, HashType::Sha256, true, false);
        }
        if let Some(md5) = self.get_string_property(PROPERTY_MD5, None) {
            return HashInfo::new_instance_safe(&md5, HashType::Md5, true, false);
        }
        None
    }

    /// 对应 `DownloadLink.setHashInfo(HashInfo)`：非 forced 新值遇到已有 forced 摘要时忽略；
    /// null 或 `HashType::NONE` 删除 `HASHINFO`，否则写入 `exportAsString()`。
    pub fn set_hash_info(&mut self, hash_info: Option<HashInfo>) {
        let is_forced = hash_info.as_ref().is_some_and(HashInfo::is_forced);
        if !is_forced {
            if self
                .get_hash_info()
                .is_some_and(|existing| existing.is_forced())
            {
                return;
            }
        }
        match hash_info {
            None => {
                self.remove_property(PROPERTY_HASHINFO);
            }
            Some(info) if info.is_none() => {
                self.remove_property(PROPERTY_HASHINFO);
            }
            Some(info) => {
                self.set_property(
                    PROPERTY_HASHINFO,
                    PropertyValue::Str(info.export_as_string()),
                );
            }
        }
    }

    /// 对应 `DownloadLink.setMD5Hash(String)`：非法摘要按 `newInstanceSafe` 返回 null，
    /// 交给 `setHashInfo(null)` 删除 `HASHINFO`（仍遵循 forced 保护）。
    pub fn set_md5_hash(&mut self, md5: &str) {
        self.set_hash_info(HashInfo::new_instance_safe(md5, HashType::Md5, true, false));
    }

    /// 对应 `DownloadLink.setSha1Hash(String)`。
    pub fn set_sha1_hash(&mut self, sha1: &str) {
        self.set_hash_info(HashInfo::new_instance_safe(
            sha1,
            HashType::Sha1,
            true,
            false,
        ));
    }

    /// 对应 `DownloadLink.setSha256Hash(String)`。
    pub fn set_sha256_hash(&mut self, sha256: &str) {
        self.set_hash_info(HashInfo::new_instance_safe(
            sha256,
            HashType::Sha256,
            true,
            false,
        ));
    }

    /// 对应 `DownloadLink.setHashInfos(Object)`：支持单个 HashInfo、字符串或列表；
    /// 列表只处理第一项并以 break 结束；列表字符串项保留上游误用整个列表
    /// `toString()`（形如 `[a, b]`）解析的原样 bug。Rust 枚举无法表达“其它任意对象”，
    /// 因此上游的 `IllegalArgumentException` 分支在类型层被排除。
    pub fn set_hash_infos(&mut self, hash_infos: HashInfosInput) {
        match hash_infos {
            HashInfosInput::Hash(hash_info) => self.set_hash_info(Some(hash_info)),
            HashInfosInput::Text(text) => {
                let parsed = HashInfo::parse(&text, None, true, true);
                self.set_hash_info(parsed);
            }
            HashInfosInput::List(items) => {
                let Some(first) = items.first() else {
                    return;
                };
                match first {
                    HashInfoInput::Hash(hash_info) => {
                        self.set_hash_info(Some(hash_info.clone()));
                    }
                    HashInfoInput::Text(_) => {
                        let list_string = format!(
                            "[{}]",
                            items
                                .iter()
                                .map(|item| match item {
                                    HashInfoInput::Hash(info) => info.to_string(),
                                    HashInfoInput::Text(text) => text.clone(),
                                })
                                .collect::<Vec<_>>()
                                .join(", ")
                        );
                        let parsed = HashInfo::parse(&list_string, None, true, true);
                        self.set_hash_info(parsed);
                    }
                }
            }
        }
    }

    pub fn get_hash_result(&self) -> Option<&HashResult> {
        self.hash_result.as_ref()
    }

    pub fn set_hash_result(&mut self, value: Option<HashResult>) {
        self.hash_result = value;
    }

    pub fn get_download_url(&self) -> &str {
        &self.url
    }

    pub fn set_url_download(&mut self, url: impl Into<String>) {
        self.url = url.into();
    }

    pub fn get_plugin_pattern_matcher(&self) -> &str {
        &self.plugin_pattern_matcher
    }

    /// 对应 `PluginForHost.getPluginContentURL`：直接从 `URL_CONTENT` 属性读取。
    pub fn get_content_url(&self) -> Option<&str> {
        str_property(self, URL_CONTENT)
    }

    /// 对应 `DownloadLink.getContentUrl()`：绑定默认插件时委托插件，否则读属性。
    pub fn get_content_url_with(&self, plugin: Option<&dyn HostPlugin>) -> Option<String> {
        match plugin {
            Some(plugin) => plugin.get_plugin_content_url(self),
            None => self.get_content_url().map(str::to_string),
        }
    }

    /// 对应 `DownloadLink.setContentUrl(String)` 的无插件分支：值未变返回 false，
    /// 空串/null 删除属性，非空写入 `URL_CONTENT`。
    pub fn set_content_url(&mut self, url: Option<&str>) -> bool {
        if url == self.get_content_url() {
            return false;
        }
        match url {
            Some(value) if !value.is_empty() => {
                self.set_property(URL_CONTENT, PropertyValue::Str(value.to_string()));
                true
            }
            _ => self.remove_property_checked(URL_CONTENT),
        }
    }

    pub fn set_content_url_with(
        &mut self,
        plugin: Option<&dyn HostPlugin>,
        url: Option<&str>,
    ) -> bool {
        match plugin {
            Some(plugin) => plugin.set_plugin_content_url(self, url),
            None => self.set_content_url(url),
        }
    }

    /// 对应 `DownloadLink.getContentUrlOrPatternMatcher()`。
    pub fn get_content_url_or_pattern_matcher(&self) -> String {
        match self.get_content_url() {
            Some(value) if !value.is_empty() => value.to_string(),
            _ => self.plugin_pattern_matcher.clone(),
        }
    }

    /// 对应 `PluginForHost.getPluginCustomURL` 的属性读取部分。
    pub fn get_custom_url(&self) -> Option<&str> {
        str_property(self, URL_CUSTOM)
    }

    /// 对应 `DownloadLink.getCustomUrl()`：live 插件优先，否则 default 插件，最后读属性。
    pub fn get_custom_url_with(
        &self,
        live_plugin: Option<&dyn HostPlugin>,
        default_plugin: Option<&dyn HostPlugin>,
    ) -> Option<String> {
        if let Some(plugin) = live_plugin {
            return plugin.get_plugin_custom_url(self);
        }
        if let Some(plugin) = default_plugin {
            return plugin.get_plugin_custom_url(self);
        }
        self.get_custom_url().map(str::to_string)
    }

    /// 对应 `DownloadLink.setCustomURL(String)`：使用默认插件分派。
    pub fn set_custom_url_with(
        &mut self,
        default_plugin: Option<&dyn HostPlugin>,
        url: Option<&str>,
    ) -> bool {
        match default_plugin {
            Some(plugin) => plugin.set_plugin_custom_url(self, url),
            None => set_link_url_property(self, URL_CUSTOM, url),
        }
    }

    /// 对应 `DownloadLink.getContainerUrl()` 的属性读取部分。
    pub fn get_container_url(&self) -> Option<&str> {
        str_property(self, URL_CONTAINER)
    }

    /// 对应 `DownloadLink.getContainerUrl()`：绑定默认插件时委托插件。
    pub fn get_container_url_with(&self, plugin: Option<&dyn HostPlugin>) -> Option<String> {
        match plugin {
            Some(plugin) => plugin.get_plugin_container_url(self),
            None => self.get_container_url().map(str::to_string),
        }
    }

    /// 对应 `DownloadLink.setContainerUrl(String)`。
    pub fn set_container_url_with(
        &mut self,
        plugin: Option<&dyn HostPlugin>,
        url: Option<&str>,
    ) -> bool {
        match plugin {
            Some(plugin) => plugin.set_plugin_container_url(self, url),
            None => set_link_url_property(self, URL_CONTAINER, url),
        }
    }

    /// 对应 `DownloadLink.getReferrerUrl()`：属性 `URL_REFERRER`。
    pub fn get_referrer_url(&self) -> Option<&str> {
        str_property(self, URL_REFERRER)
    }

    /// 对应 `DownloadLink.setReferrerUrl(String)`：空串删除属性，否则写入。
    pub fn set_referrer_url(&mut self, referer: impl Into<String>) {
        let referer = referer.into();
        if referer.is_empty() {
            self.remove_property(URL_REFERRER);
        } else {
            self.set_property(URL_REFERRER, PropertyValue::Str(referer));
        }
    }

    pub fn get_host(&self) -> &str {
        &self.host
    }

    pub fn set_host(&mut self, host: impl Into<String>) {
        // 对应 `DownloadLink.setHost(String)`：英文小写后去重存储。
        self.host = host.into().to_lowercase();
    }

    /// 对应 `DownloadLink.getServiceHost(boolean)`：绑定默认插件时优先
    /// `PluginForHost.getHost(this, null, includeSubdomain)`，插件返回 null（Rust 侧空串）时回退链接 host。
    pub fn get_service_host(
        &self,
        plugin: Option<&dyn HostPlugin>,
        include_subdomain: bool,
    ) -> String {
        if let Some(plugin) = plugin {
            let ret = plugin.get_host(self, None, include_subdomain);
            if !ret.is_empty() {
                return ret;
            }
        }
        self.get_host().to_string()
    }

    /// 对应 `DownloadLink.getDomainInfo()`：已缓存则直接返回；否则取
    /// `DomainInfo.getInstance(getServiceHost(true))` 并写入缓存。`default_plugin` 对应上游
    /// `getDefaultPlugin()`（本模型 link 只存插件 host，调用方可传入当前绑定插件）。
    pub fn get_domain_info_with(
        &mut self,
        default_plugin: Option<&dyn HostPlugin>,
    ) -> Option<std::sync::Arc<DomainInfo>> {
        if let Some(domain_info) = &self.domain_info {
            return Some(domain_info.clone());
        }
        let service_host = self.get_service_host(default_plugin, true);
        let domain_info = DomainInfo::get_instance(Some(&service_host));
        self.domain_info = domain_info.clone();
        domain_info
    }

    /// 对应 `DownloadLink.getDomainInfo()` 的无默认插件调用入口（等价 `getDomainInfoWith(None)`）。
    pub fn get_domain_info(&mut self) -> Option<std::sync::Arc<DomainInfo>> {
        self.get_domain_info_with(None)
    }

    /// 对应 `DownloadLink.setDomainInfo(DomainInfo)`：直接覆盖缓存（null 清空，下次读取重新计算）。
    pub fn set_domain_info(&mut self, domain_info: Option<std::sync::Arc<DomainInfo>>) {
        self.domain_info = domain_info;
    }

    pub fn get_default_plugin_host(&self) -> Option<&str> {
        self.default_plugin_host.as_deref()
    }

    pub fn set_default_plugin_host(&mut self, plugin_host: Option<String>) {
        self.default_plugin_host = plugin_host;
    }

    pub fn get_live_plugin_host(&self) -> Option<&str> {
        self.live_plugin_host.as_deref()
    }

    pub fn set_live_plugin_host(&mut self, plugin_host: Option<String>) {
        self.live_plugin_host = plugin_host;
    }

    /// 对应 `DownloadLink.getSetLinkID()`：读取显式写入的 `LINKDUPEID` 属性（可能为空串）。
    pub fn get_set_link_id(&self) -> Option<String> {
        self.get_string_property(PROPERTY_LINKDUPEID, None)
    }

    /// 对应 `DownloadLink.getPluginPatternMatcher()` / 已弃用别名 `getUrlDownload()`。
    pub fn get_url_download(&self) -> &str {
        self.get_plugin_pattern_matcher()
    }

    /// 对应 `DownloadLink.setPluginPatternMatcher(String)`：相同值直接返回；修改后若
    /// 原链接 ID 为空（插件返回 null 语义）且原 pattern 非空，则把原 pattern 写为 linkID。
    /// 上游 null 入参在 Rust 侧以 `None` 表示（清空为 `""`）。
    pub fn set_plugin_pattern_matcher(
        &mut self,
        plugin: Option<&dyn HostPlugin>,
        plugin_pattern: Option<&str>,
    ) {
        let previous_url = self.plugin_pattern_matcher.clone();
        let previous_link_id = self.get_link_id_with(plugin);
        let next_pattern = plugin_pattern.unwrap_or("").to_string();
        if plugin_pattern.is_some() && previous_url == next_pattern {
            return;
        }
        self.plugin_pattern_matcher = next_pattern;
        if previous_link_id.is_empty()
            && !previous_url.is_empty()
            && previous_url != self.plugin_pattern_matcher
        {
            self.set_link_id_with(plugin, Some(&previous_url));
        }
    }

    /// 对应 `DownloadLink.setPluginPatternMatcherUnsafe(String)`：仅写字段，
    /// 不清缓存、不迁移原 pattern 到 `LINKDUPEID`（上游 null 在 Rust 侧清空为 `""`）。
    pub fn set_plugin_pattern_matcher_unsafe(&mut self, plugin_pattern: Option<&str>) {
        self.plugin_pattern_matcher = plugin_pattern.unwrap_or("").to_string();
    }

    /// 对应 `DownloadLink.getLinkID()`：绑定默认插件时委托 `PluginForHost.getLinkID`；
    /// 未绑定时优先 `LINKDUPEID`，空则退回 `pluginPatternMatcher`。
    pub fn get_link_id_with(&self, plugin: Option<&dyn HostPlugin>) -> String {
        if let Some(plugin) = plugin {
            return plugin.get_link_id(self);
        }
        match self.get_set_link_id() {
            Some(link_id) if !link_id.is_empty() => link_id,
            _ => self.plugin_pattern_matcher.clone(),
        }
    }

    /// 对应 `DownloadLink.setLinkID(String)`：绑定默认插件时委托插件，
    /// 否则空串/null 删除属性，非空写入 `LINKDUPEID`。
    pub fn set_link_id_with(&mut self, plugin: Option<&dyn HostPlugin>, link_id: Option<&str>) {
        if let Some(plugin) = plugin {
            plugin.set_link_id(self, link_id);
            return;
        }
        match link_id {
            Some(value) if !value.is_empty() => {
                self.set_property(PROPERTY_LINKDUPEID, PropertyValue::Str(value.to_string()));
            }
            _ => self.remove_property(PROPERTY_LINKDUPEID),
        }
    }

    /// 对应 `DownloadLink.getRawName()`：原始文件名等于 `unknownFileName` 时返回 None。
    pub fn get_raw_name(&self) -> Option<&str> {
        if self.name == UNKNOWN_FILE_NAME {
            None
        } else {
            Some(self.name.as_str())
        }
    }

    /// 对应 `DownloadLink.isNameSet()`：raw/forced/final 任一存在即 true。
    pub fn is_name_set(&self) -> bool {
        self.get_raw_name().is_some()
            || self.get_forced_file_name().is_some()
            || self.get_final_file_name().is_some()
    }

    /// 对应 `DownloadLink.getName(boolean ignoreUnsafe, boolean ignoreForcedFilename)`：
    /// 优先级 tmpAsynchRename(未建模) > forcedFileName > finalFileName > rawName > URL 文件名
    /// > `unknownFileName`。forced 分支上游不做 `replaceCustomExtension`，其余分支会替换。
    /// 对应 `DownloadLink.getName(ignoreUnsafe, ignoreForcedFilename)` 的精确可空语义：
    /// 忽略 forced/final 后若 `ignoreUnsafe` 为 true，上游返回 null（不是 `unknownFileName`）。
    pub fn get_name_opt_with(
        &self,
        ignore_unsafe: bool,
        ignore_forced_filename: bool,
    ) -> Option<String> {
        if !ignore_forced_filename {
            if let Some(forced) = self.get_forced_file_name() {
                if !forced.is_empty() {
                    return Some(forced.to_string());
                }
            }
        }
        if let Some(final_name) = self.get_final_file_name() {
            if !final_name.is_empty() {
                return Some(
                    self.replace_custom_extension(Some(final_name))
                        .unwrap_or_default(),
                );
            }
        }
        if ignore_unsafe {
            return None;
        }
        if let Some(raw) = self.get_raw_name() {
            if !raw.is_empty() {
                return Some(self.replace_custom_extension(Some(raw)).unwrap_or_default());
            }
        }
        let url = self.get_content_url_or_pattern_matcher();
        if !url.is_empty() {
            if let Some(url_name) = super::plugin::extract_file_name_from_url(Some(&url)) {
                if !url_name.is_empty() {
                    return Some(
                        self.replace_custom_extension(Some(&url_name))
                            .unwrap_or_default(),
                    );
                }
            }
        }
        Some(UNKNOWN_FILE_NAME.to_string())
    }

    /// 兼容既有字符串返回：`getName` 的 null 分支回退 `unknownFileName`。
    pub fn get_name_with(&self, ignore_unsafe: bool, ignore_forced_filename: bool) -> String {
        self.get_name_opt_with(ignore_unsafe, ignore_forced_filename)
            .unwrap_or_else(|| UNKNOWN_FILE_NAME.to_string())
    }

    /// 对应 `DownloadLink.getName()`：`getName(false, false)`。
    pub fn get_name(&self) -> String {
        self.get_name_with(false, false)
    }

    /// 对应 `DownloadLinkDownloadable.getFileOutputPart()`：
    /// 非 final 文件输出后追加 `.part`。
    pub fn get_file_output_part(&self, download_directory: &str) -> Option<String> {
        self.get_file_output(download_directory, false, false)
            .map(|path| format!("{path}.part"))
    }

    /// 对应 `DownloadLinkDownloadable.getFinalFileOutput()`：`getFileOutput(link, true)`
    /// 即 `DownloadLink.getFileOutput(false, true)`（显示名，忽略内部临时名与追加名）。
    pub fn get_final_file_output(&self, download_directory: &str) -> Option<String> {
        self.get_file_output(download_directory, false, true)
    }

    /// 对应 `DownloadLink.getFileOutput(downloadDirectory, ignoreUnsafe, ignoreCustom)`：
    /// 自定义临时名优先；否则命名后按需追加 `getInternalTmpFilenameAppend()`。
    pub fn get_file_output(
        &self,
        download_directory: &str,
        ignore_unsafe: bool,
        ignore_custom: bool,
    ) -> Option<String> {
        if !ignore_custom {
            if let Some(file_name) = self.get_internal_tmp_filename() {
                return Some(
                    std::path::Path::new(download_directory)
                        .join(file_name)
                        .to_string_lossy()
                        .into_owned(),
                );
            }
        }
        let mut file_name = self.get_name_opt_with(ignore_unsafe, false)?;
        if !ignore_custom {
            if let Some(append) = self.get_internal_tmp_filename_append() {
                file_name.push_str(append);
            }
        }
        Some(
            std::path::Path::new(download_directory)
                .join(file_name)
                .to_string_lossy()
                .into_owned(),
        )
    }

    /// 对应 `DownloadLink.getFileOutputForPlugin`：controller 存在时委托
    /// `SingleDownloadSession::get_file_output`，否则回退到普通 `getFileOutput(directory,...)`。
    pub fn get_file_output_for_plugin(
        &self,
        session: Option<&super::single_download_controller::SingleDownloadSession>,
        fallback_directory: &str,
        ignore_unsafe: bool,
        ignore_custom: bool,
    ) -> Option<String> {
        match session {
            Some(session) => session.get_file_output(self, ignore_unsafe, ignore_custom),
            None => self.get_file_output(fallback_directory, ignore_unsafe, ignore_custom),
        }
    }

    /// 对应 `DownloadLink.getNameSetbyPlugin()`：优先 finalFileName，否则原名。
    pub fn get_name_set_by_plugin(&self) -> &str {
        self.get_final_file_name().unwrap_or(&self.name)
    }

    /// 对应 `DownloadLink.getMD5Hash()`：仅当 hashInfo 类型正好是 MD5 时返回。
    pub fn get_md5_hash(&self) -> Option<String> {
        self.get_hash_for_type(HashType::Md5)
    }

    /// 对应 `DownloadLink.getSha1Hash()`。
    pub fn get_sha1_hash(&self) -> Option<String> {
        self.get_hash_for_type(HashType::Sha1)
    }

    /// 对应 `DownloadLink.getSha256Hash()`。
    pub fn get_sha256_hash(&self) -> Option<String> {
        self.get_hash_for_type(HashType::Sha256)
    }

    fn get_hash_for_type(&self, hash_type: HashType) -> Option<String> {
        let info = self.get_hash_info()?;
        (info.hash_type() == hash_type).then(|| info.hash().to_string())
    }

    /// 对应 `DownloadLink.getFinalFileName()`：读取 `FINAL_FILENAME` 属性。
    pub fn get_final_file_name(&self) -> Option<&str> {
        str_property(self, PROPERTY_FINALFILENAME)
    }

    /// 对应 `DownloadLink.setFinalFileName(String)`：非空时先 `fixFilename` 写入
    /// `FINAL_FILENAME`，再调用 `setName` 更新 rawName；空串走清除分支。
    /// 返回文件名是否发生变化（linkInfo 清理与通知尚未建模）。
    pub fn set_final_file_name(&mut self, name: impl Into<String>) -> bool {
        let name = name.into();
        let old_name = self.get_name();
        if !name.is_empty() {
            let cleaned = self.fix_filename(&name);
            self.set_property(PROPERTY_FINALFILENAME, PropertyValue::Str(cleaned.clone()));
            self.set_name(&cleaned);
        } else {
            self.remove_property(PROPERTY_FINALFILENAME);
        }
        let changed = self.get_name() != old_name;
        if changed {
            self.link_info = None;
        }
        changed
    }

    /// 对应 `DownloadLink.setFinalFileName(null)`：删除 `FINAL_FILENAME` 属性。
    pub fn clear_final_file_name(&mut self) -> bool {
        self.remove_property_checked(PROPERTY_FINALFILENAME)
    }

    /// 对应 `DownloadLink.getForcedFileName()` 的属性分支。
    pub fn get_forced_file_name(&self) -> Option<&str> {
        str_property(self, PROPERTY_FORCEDFILENAME)
    }

    /// 对应 `DownloadLink.getForcedFileName()` 的线程分支：当前线程为 `SingleDownloadController`
    /// 时直接返回会话下载文件名（可空），否则读 `PROPERTY_FORCEDFILENAME`。
    pub fn get_forced_file_name_with_session<'a>(
        &'a self,
        is_single_download_controller: bool,
        session_download_filename: Option<&'a str>,
    ) -> Option<&'a str> {
        if is_single_download_controller {
            session_download_filename
        } else {
            self.get_forced_file_name()
        }
    }

    /// 对应 `DownloadLink.setName(String)`：空串时回退 URL 文件名；非空经 `fixFilename`
    /// 清理；清理后仍为空则写 `unknownFileName`。返回显示名是否变化。
    pub fn set_name(&mut self, name: &str) -> bool {
        let old_name = self.get_name();
        let mut name = name.to_string();
        if name.is_empty() {
            let url = self.get_content_url_or_pattern_matcher();
            name = super::plugin::extract_file_name_from_url(Some(&url)).unwrap_or_default();
        }
        if !name.is_empty() {
            name = self.fix_filename(&name);
        }
        if name.is_empty() {
            name = UNKNOWN_FILE_NAME.to_string();
        }
        self.name = name;
        let changed = self.get_name() != old_name;
        if changed {
            self.link_info = None;
        }
        changed
    }

    /// 对应 `DownloadLink.setNameUnsafe(String)`：绕过 `fixFilename` 与 URL 文件名回退直接写
    /// rawName，不清 linkInfo/不发通知；上游 `dedupeValueString` 仅复用相等的字符串实例，
    /// 不改变值，Rust 的 `String` 无可观察差异。
    pub fn set_name_unsafe(&mut self, name: Option<&str>) {
        self.name = name.unwrap_or_default().to_string();
    }

    /// 对应 `DownloadLink.forceForcedFileName(String)`：与 `setForcedFileName` 不同，
    /// 写入前先按忽略 forced 的显示名判断是否变化，清除分支返回旧显示名与最终显示名差异。
    pub fn force_forced_file_name(&mut self, new_forced: Option<&str>) -> bool {
        fn non_empty(value: Option<&str>) -> Option<&str> {
            value.filter(|value| !value.is_empty())
        }
        let old_forced = self.get_string_property(PROPERTY_FORCEDFILENAME, None);
        if non_empty(new_forced) == non_empty(old_forced.as_deref()) {
            return false;
        }
        let old_name = if non_empty(new_forced).is_none() {
            self.get_name()
        } else {
            self.get_name_with(false, true)
        };
        match non_empty(new_forced) {
            None => {
                self.remove_property(PROPERTY_FORCEDFILENAME);
            }
            Some(value) => {
                let cleaned = self.fix_filename(value);
                self.set_property(PROPERTY_FORCEDFILENAME, PropertyValue::Str(cleaned));
            }
        }
        let changed = self.get_name() != old_name;
        if changed {
            self.link_info = None;
        }
        changed
    }

    /// 对应 `DownloadLink.setForcedFileName(String)`：空串删除 forced 属性；与忽略
    /// forced 的显示名相同且原来没有 forced 时不写属性；否则清理后写入。
    pub fn set_forced_file_name(&mut self, name: Option<&str>) -> bool {
        let current_forced = self.get_string_property(PROPERTY_FORCEDFILENAME, None);
        if name == current_forced.as_deref() {
            return false;
        }
        let mut old_name = self.get_name_with(false, true);
        match name.filter(|value| !value.is_empty()) {
            None => {
                self.remove_property(PROPERTY_FORCEDFILENAME);
                old_name = self.get_name();
            }
            Some(value) => {
                if old_name == value {
                    if current_forced.is_none() {
                        return false;
                    }
                    self.remove_property(PROPERTY_FORCEDFILENAME);
                    old_name = self.get_name();
                } else {
                    let cleaned = self.fix_filename(value);
                    self.set_property(PROPERTY_FORCEDFILENAME, PropertyValue::Str(cleaned));
                }
            }
        }
        let changed = self.get_name() != old_name;
        if changed {
            self.link_info = None;
        }
        changed
    }

    /// 对应 `DownloadLink.getCustomExtension()` / `setCustomExtension(String)`。
    pub fn get_custom_extension(&self) -> Option<&str> {
        str_property(self, PROPERTY_CUSTOMEXTENSION)
    }

    pub fn set_custom_extension(&mut self, extension: Option<&str>) {
        match extension {
            Some(value) => {
                self.set_property(
                    PROPERTY_CUSTOMEXTENSION,
                    PropertyValue::Str(value.to_string()),
                );
            }
            None => {
                self.remove_property(PROPERTY_CUSTOMEXTENSION);
            }
        }
    }

    /// 对应 `DownloadLink.replaceCustomExtension(String)`：有自定义扩展名时替换最后一个
    /// `.` 之后的后缀，无 `.` 时追加 `.<ext>`。
    pub fn replace_custom_extension(&self, name: Option<&str>) -> Option<String> {
        let name = name?;
        let Some(custom) = self.get_custom_extension() else {
            return Some(name.to_string());
        };
        match name.rfind('.') {
            None => Some(format!("{name}.{custom}")),
            Some(index) => Some(format!("{}{}", &name[..=index], custom)),
        }
    }

    /// 对应 `DownloadLink.getSourcePluginPasswordList()`：接受字符串列表或单个非空字符串。
    pub fn get_source_plugin_password_list(&self) -> Option<Vec<String>> {
        match self.properties.get(PROPERTY_PWLIST) {
            Some(PropertyValue::StrList(values)) if !values.is_empty() => Some(values.clone()),
            Some(PropertyValue::Str(value)) if !value.is_empty() => Some(vec![value.clone()]),
            _ => None,
        }
    }

    /// 对应 `DownloadLink.setSourcePluginPasswordList(List<String>)`：空列表删除属性。
    pub fn set_source_plugin_password_list(&mut self, passwords: Option<&[String]>) {
        match passwords {
            Some(values) if !values.is_empty() => {
                self.set_property(PROPERTY_PWLIST, PropertyValue::StrList(values.to_vec()));
            }
            _ => {
                self.remove_property(PROPERTY_PWLIST);
            }
        }
    }

    pub fn set_property(&mut self, key: impl Into<String>, value: PropertyValue) {
        self.properties.insert(key.into(), value);
    }

    pub fn remove_property(&mut self, key: &str) {
        self.properties.remove(key);
    }

    /// 对应 `Link.removeProperty` 的返回值版本：供 `setPluginContentURL` 等判断是否变化。
    pub fn remove_property_checked(&mut self, key: &str) -> bool {
        self.properties.remove(key).is_some()
    }

    pub fn get_property(&self, key: &str) -> Option<&PropertyValue> {
        self.properties.get(key)
    }

    pub fn get_string_property(&self, key: &str, default: Option<&str>) -> Option<String> {
        match self.properties.get(key) {
            Some(PropertyValue::Str(value)) => Some(value.clone()),
            _ => default.map(str::to_string),
        }
    }

    pub fn get_string_set_property(&self, key: &str) -> Option<std::collections::HashSet<String>> {
        match self.properties.get(key) {
            Some(PropertyValue::StringSet(values)) => Some(values.clone()),
            _ => None,
        }
    }

    pub fn set_string_set_property(
        &mut self,
        key: impl Into<String>,
        values: std::collections::HashSet<String>,
    ) {
        self.properties
            .insert(key.into(), PropertyValue::StringSet(values));
    }

    pub fn get_pairs_property(&self, key: &str) -> Option<Vec<(String, String)>> {
        match self.properties.get(key) {
            Some(PropertyValue::Pairs(values)) => Some(values.clone()),
            _ => None,
        }
    }

    pub fn set_pairs_property(&mut self, key: impl Into<String>, values: Vec<(String, String)>) {
        self.properties
            .insert(key.into(), PropertyValue::Pairs(values));
    }

    pub fn get_long_property(&self, key: &str, default: i64) -> i64 {
        match self.properties.get(key) {
            Some(PropertyValue::Int(value)) => *value,
            _ => default,
        }
    }

    /// 对应 `DownloadLink.setProperties(Map)`：默认使用
    /// `DEFAULT_DO_NOT_CHANGE_EXISTING_KEYS` 保留已有保护键，其余做整表替换。
    pub fn set_properties(&mut self, properties: HashMap<String, PropertyValue>) {
        self.set_properties_with_do_not_change(properties, None);
    }

    /// 对应 `DownloadLink.setProperties(Map, String... doNotChangeExistingKeys)`：
    /// `None` 等同 Java null（使用默认保护键）；`Some(&[])` 等同空数组（不保护，整表替换）。
    /// 保护键在旧表中存在且非空时保留其旧值，输入中同键不覆盖；保护键一个都没有时
    /// 直接整表替换；最终可保留集合为空也直接整表替换（等价清空）。
    pub fn set_properties_with_do_not_change(
        &mut self,
        properties: HashMap<String, PropertyValue>,
        do_not_change: Option<&[&str]>,
    ) {
        let keys = do_not_change.unwrap_or(DEFAULT_DO_NOT_CHANGE_EXISTING_KEYS);
        if keys.is_empty() || self.properties.is_empty() {
            self.properties = properties;
            return;
        }
        let mut new_properties: HashMap<String, PropertyValue> = HashMap::new();
        for key in keys {
            if let Some(value) = self.properties.get(*key) {
                new_properties.insert((*key).to_string(), value.clone());
            }
        }
        if new_properties.is_empty() {
            self.properties = properties;
            return;
        }
        for (key, value) in properties {
            if !new_properties.contains_key(&key) {
                new_properties.insert(key, value);
            }
        }
        self.properties = new_properties;
    }

    pub fn get_boolean_property(&self, key: &str, default: bool) -> bool {
        match self.properties.get(key) {
            Some(PropertyValue::Bool(value)) => *value,
            _ => default,
        }
    }

    pub fn get_integer_property(&self, key: &str, default: i32) -> i32 {
        match self.properties.get(key) {
            Some(PropertyValue::Int(value)) => i32::try_from(*value).unwrap_or(default),
            _ => default,
        }
    }
}

/// 对应 `jd.plugins.AccountTrafficView`：由 `AccountInfo`（或自定义插件）提供的流量视图。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct AccountTrafficView {
    traffic_left: i64,
    traffic_max: i64,
    unlimited_traffic: bool,
    traffic_refill: bool,
    special_traffic: bool,
}

impl AccountTrafficView {
    pub fn new(
        traffic_left: i64,
        traffic_max: i64,
        unlimited_traffic: bool,
        traffic_refill: bool,
        special_traffic: bool,
    ) -> Self {
        Self {
            traffic_left,
            traffic_max,
            unlimited_traffic,
            traffic_refill,
            special_traffic,
        }
    }

    /// `PluginForHost.getAccountTrafficView(Account)` 默认返回 `account.getAccountInfo()`；
    /// `AccountInfo` 实现 `AccountTrafficView` 的五个方法。
    pub fn from_account_info(info: &AccountInfo) -> Self {
        Self {
            traffic_left: info.get_traffic_left(),
            traffic_max: info.get_traffic_max(),
            unlimited_traffic: info.is_unlimited_traffic(),
            traffic_refill: info.is_traffic_refill(),
            special_traffic: info.is_special_traffic(),
        }
    }

    pub fn get_traffic_left(&self) -> i64 {
        self.traffic_left
    }

    pub fn get_traffic_max(&self) -> i64 {
        self.traffic_max
    }

    pub fn is_unlimited_traffic(&self) -> bool {
        self.unlimited_traffic
    }

    pub fn is_traffic_refill(&self) -> bool {
        self.traffic_refill
    }

    pub fn is_special_traffic(&self) -> bool {
        self.special_traffic
    }
}

/// `PluginForHost.enoughTrafficFor` 的结果：上游流量不足且允许补满时抛
/// `ConditionalSkipReasonException(WaitForAccountTrafficSkipReason(account, required))`，
/// Rust 以 `WaitForTraffic` 携带所需流量（字节），调用方据此设置等待跳过原因。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum EnoughTrafficOutcome {
    Enough,
    NotEnough,
    WaitForTraffic { required: i64 },
}

pub const ENOUGH_TRAFFIC_MINIMUM_BYTES: i64 = 1024;

/// 最小账号视图：对应 `Account.getMaxSimultanDownloads()` 与 premium 标记。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AccountView {
    pub hoster: String,
    pub username: String,
    pub premium: bool,
    /// 0 = 使用旧版 `getMaxSimultanPremiumDownloadNum()`，-1 = 不限，>=1 直接上限。
    pub max_simultan_downloads: i32,
    /// 对应 `Account.getType().name()`；空串表示未指定（`expectCaptcha` 缓存键的一部分）。
    pub account_type: String,
    /// 对应 `PluginForHost.getAccountTrafficView(Account)` 默认返回的 `account.getAccountInfo()`；
    /// `None` 等价上游 null（不限制流量）。
    pub traffic_view: Option<AccountTrafficView>,
}

impl AccountView {
    pub fn new(hoster: impl Into<String>, username: impl Into<String>) -> Self {
        Self {
            hoster: hoster.into(),
            username: username.into(),
            premium: false,
            max_simultan_downloads: 0,
            account_type: String::new(),
            traffic_view: None,
        }
    }

    pub fn premium(hoster: impl Into<String>, username: impl Into<String>) -> Self {
        Self {
            hoster: hoster.into(),
            username: username.into(),
            premium: true,
            max_simultan_downloads: 0,
            account_type: String::new(),
            traffic_view: None,
        }
    }

    /// 设置账号类型（`Account.getType().name()`），用于 `expectCaptcha` 缓存键。
    pub fn with_account_type(mut self, account_type: impl Into<String>) -> Self {
        self.account_type = account_type.into();
        self
    }

    pub fn with_traffic_view(mut self, traffic_view: Option<AccountTrafficView>) -> Self {
        self.traffic_view = traffic_view;
        self
    }
}

/// 对应 `PluginForHost.enoughTrafficFor(DownloadLink, Account)` 的默认实现
/// （`AccountTrafficView` 版本）：
/// - trafficView 为空/无账号 -> true；
/// - unlimitedTraffic 或 specialTraffic -> true；
/// - trafficLeft == 0：trafficRefill -> `WaitForTraffic`，否则 false；
/// - 未知大小（downloadSize <= 0）-> true；
/// - 剩余流量不足（trafficLeft - max(0, downloadSize - bytesLoaded) <= 0）：
///   trafficRefill -> 计算 `max(1024, downloadLeft - trafficLeft)` 等待量，否则 false。
pub fn enough_traffic_for_account(
    link: &DownloadLink,
    account: Option<&AccountView>,
) -> EnoughTrafficOutcome {
    enough_traffic_for_view(
        link,
        account.and_then(|account| account.traffic_view.as_ref()),
    )
}

/// 对应 `PluginForHost.enoughTrafficFor` 使用 `getAccountTrafficView(account)` 后的核心判断。
pub fn enough_traffic_for_view(
    link: &DownloadLink,
    view: Option<&AccountTrafficView>,
) -> EnoughTrafficOutcome {
    let Some(view) = view else {
        return EnoughTrafficOutcome::Enough;
    };
    if view.is_unlimited_traffic() || view.is_special_traffic() {
        return EnoughTrafficOutcome::Enough;
    }
    let traffic_left = view.get_traffic_left();
    let minimum = ENOUGH_TRAFFIC_MINIMUM_BYTES;
    let download_size = link.get_download_size();
    if traffic_left == 0 {
        if view.is_traffic_refill() {
            let download_left = if download_size >= 0 {
                minimum.max(download_size - link.get_download_current())
            } else {
                minimum
            };
            return EnoughTrafficOutcome::WaitForTraffic {
                required: download_left,
            };
        }
        return EnoughTrafficOutcome::NotEnough;
    }
    if download_size <= 0 {
        return EnoughTrafficOutcome::Enough;
    }
    let download_left = 0.max(download_size - link.get_download_current());
    if traffic_left - download_left <= 0 {
        if view.is_traffic_refill() {
            let required = minimum.max(download_left - traffic_left);
            return EnoughTrafficOutcome::WaitForTraffic { required };
        }
        return EnoughTrafficOutcome::NotEnough;
    }
    EnoughTrafficOutcome::Enough
}

/// 对应 `PluginForHost` 的插件契约与默认实现；仅保留下载调度相关语义。
fn valid_email_address_regex() -> &'static regex::Regex {
    static PATTERN: std::sync::OnceLock<regex::Regex> = std::sync::OnceLock::new();
    PATTERN.get_or_init(|| {
        regex::Regex::new(r"\A[a-zA-Z0-9._%+-]+@[a-zA-Z0-9.-]+\.[a-zA-Z]{2,}\z")
            .expect("valid email validation regex")
    })
}

/// 对应 `PluginForHost.looksLikeValidEmailAddress(String)` 的全串正则匹配。
pub fn looks_like_valid_email_address(value: Option<&str>) -> bool {
    value.is_some_and(|value| valid_email_address_regex().is_match(value))
}

/// 对应 `PluginForHost.AUTOCAPTCHAMAP`：按账号（以 hoster+username 标识）分组的
/// `(插件 host, 账号类型, 链接 host) -> hasCaptcha` 缓存。上游 WeakHashMap 以 Account
/// 对象身份为键；Rust 侧无对象身份引用，以账号唯一名称近似，语义在单账号生命周期内一致。
fn captcha_cache() -> &'static std::sync::Mutex<
    std::collections::HashMap<Option<String>, std::collections::HashMap<String, bool>>,
> {
    static CACHE: std::sync::OnceLock<
        std::sync::Mutex<
            std::collections::HashMap<Option<String>, std::collections::HashMap<String, bool>>,
        >,
    > = std::sync::OnceLock::new();
    CACHE.get_or_init(|| std::sync::Mutex::new(std::collections::HashMap::new()))
}

fn captcha_cache_account_key(account: Option<&AccountView>) -> Option<String> {
    account.map(|account| format!("{}\u{0}{}", account.hoster, account.username))
}

#[cfg(test)]
pub(crate) fn clear_captcha_cache_for_tests() {
    captcha_cache()
        .lock()
        .unwrap_or_else(|error| error.into_inner())
        .clear();
}

/// 测试并行时多个用例共享全局 captcha 缓存；所有 `clear_captcha_cache_for_tests`
/// 与 `set_has_captcha` 用例必须先拿这把测试锁，避免互相清掉刚写入的状态。
#[cfg(test)]
pub(crate) fn captcha_cache_test_lock() -> std::sync::MutexGuard<'static, ()> {
    static LOCK: std::sync::OnceLock<std::sync::Mutex<()>> = std::sync::OnceLock::new();
    LOCK.get_or_init(|| std::sync::Mutex::new(()))
        .lock()
        .unwrap_or_else(|error| error.into_inner())
}

pub trait HostPlugin {
    fn descriptor(&self) -> &HostPluginDescriptor;

    fn host(&self) -> String {
        self.descriptor().names.first().cloned().unwrap_or_default()
    }

    fn features(&self) -> Vec<Feature> {
        Vec::new()
    }

    fn has_feature(&self, feature: Feature) -> bool {
        self.features().contains(&feature)
    }

    fn request_file_information(
        &self,
        link: &mut DownloadLink,
    ) -> Result<AvailableStatus, PluginException>;

    fn handle_free(&self, link: &mut DownloadLink) -> Result<(), PluginException>;

    fn reset(&mut self) {}

    fn reset_download_link(&mut self, link: &mut DownloadLink);

    /// 对应 `PluginForHost.resumeDownloadlink(DownloadLink)`：默认无操作。
    fn resume_download_link(&mut self, _link: &mut DownloadLink) {}

    fn handle_premium(
        &self,
        _link: &mut DownloadLink,
        _account: &AccountView,
    ) -> Result<(), PluginException> {
        Err(PluginException::new(link_status::ERROR_PLUGIN_DEFECT))
    }

    fn get_host(
        &self,
        _link: &DownloadLink,
        _account: Option<&AccountView>,
        _include_subdomain: bool,
    ) -> String {
        self.host()
    }

    fn max_simultan_free_download_num(&self) -> i32 {
        1
    }

    fn max_simultan_premium_download_num(&self) -> i32 {
        -1
    }

    fn is_resumeable(&self, link: &DownloadLink, _account: Option<&AccountView>) -> bool {
        link.get_boolean_property("PROPERTY_RESUMEABLE", false)
    }

    /// 插件可按 link 覆盖并发上限（如 DirectHTTP 的 PROPERTY_MAX_CONCURRENT）。
    fn max_simultan_download_override(
        &self,
        _link: &DownloadLink,
        _account: Option<&AccountView>,
    ) -> Option<i32> {
        None
    }

    fn max_simultan_download(&self, link: &DownloadLink, account: Option<&AccountView>) -> i32 {
        if let Some(value) = self.max_simultan_download_override(link, account) {
            return value;
        }
        match account {
            None => {
                let max = self.max_simultan_free_download_num();
                if max >= 0 {
                    max
                } else if max == -1 {
                    i32::MAX
                } else {
                    0
                }
            }
            Some(account) => {
                let max = account.max_simultan_downloads;
                if max >= 1 {
                    max
                } else if max == -1 {
                    i32::MAX
                } else if max == 0 {
                    let premium = self.max_simultan_premium_download_num();
                    if premium >= 0 {
                        premium
                    } else if premium == -1 {
                        i32::MAX
                    } else {
                        0
                    }
                } else {
                    0
                }
            }
        }
    }

    fn can_handle(&self, _link: &DownloadLink, _account: Option<&AccountView>) -> bool {
        true
    }

    /// 对应 `PluginForHost.getAccountTrafficView(Account)`：默认返回 `AccountView.traffic_view`
    /// （由 `AccountInfo` 构造）；插件可覆盖以提供自定义流量视图。
    fn get_account_traffic_view(
        &self,
        account: Option<&AccountView>,
    ) -> Option<AccountTrafficView> {
        account.and_then(|account| account.traffic_view)
    }

    /// 对应 `PluginForHost.enoughTrafficFor(DownloadLink, Account)` 默认实现：
    /// 通过 `get_account_traffic_view` 按上游规则检查流量；等待补满流量时按不足处理
    /// （`WaitForTraffic` 语义可由 `enough_traffic_for_view` 取得）。
    fn enough_traffic_for(&self, link: &DownloadLink, account: Option<&AccountView>) -> bool {
        let view = self.get_account_traffic_view(account);
        matches!(
            enough_traffic_for_view(link, view.as_ref()),
            EnoughTrafficOutcome::Enough
        )
    }

    fn allow_handle(&self, _link: &DownloadLink, _other: &dyn HostPlugin) -> bool {
        true
    }

    fn is_premium_enabled(&self) -> bool {
        false
    }

    /// 对应 `LazyHostPlugin.getSitesSupported()`：默认仅插件自身 host。
    fn sites_supported(&self) -> Vec<String> {
        vec![self.host().to_ascii_lowercase()]
    }

    /// 本插件是否为 DirectHTTP 本体（上游通过 `DirectHTTP.class.equals(getClass())` 判定，
    /// 用于在非 `assignPlugin=false` 时优先把链接交给 ASSIGN_PLUGIN 列表中的插件）。
    fn is_direct_http_plugin(&self) -> bool {
        false
    }

    /// 对应 `LazyHostPlugin.isPremium()`：决定 `assignPlugin(Account, boolean)` 是否会绑定该账号。
    fn is_premium_plugin(&self) -> bool {
        self.is_premium_enabled()
    }

    /// 对应 `LazyHostPlugin.isOfflinePlugin()`。
    fn is_offline_plugin(&self) -> bool {
        false
    }

    /// 对应 `LazyHostPlugin.isFallbackPlugin()`。
    fn is_fallback_plugin(&self) -> bool {
        false
    }

    /// 对应 `LazyHostPlugin.isHasAllowHandle()`。
    fn has_allow_handle(&self) -> bool {
        false
    }

    /// 对应 `LazyHostPlugin.isHasRewrite()`。
    fn has_rewrite(&self) -> bool {
        false
    }

    /// 对应 `PluginForHost.getLinkID(DownloadLink)`：优先显式 `LINKDUPEID`，
    /// 空则退回 `pluginPatternMatcher`；存在 `ORG_LINKID` 时去掉结尾 `_ORIGINAL`。
    fn get_link_id(&self, link: &DownloadLink) -> String {
        let Some(link_id) = link.get_set_link_id() else {
            return link.get_plugin_pattern_matcher().to_string();
        };
        if link_id.is_empty() {
            return link.get_plugin_pattern_matcher().to_string();
        }
        if link
            .get_string_property(PROPERTY_ORG_LINK_ID, None)
            .is_some()
        {
            return link_id
                .strip_suffix("_ORIGINAL")
                .unwrap_or(link_id.as_str())
                .to_string();
        }
        link_id
    }

    /// 对应 `PluginForHost.setLinkID(DownloadLink, String)`。
    fn set_link_id(&self, link: &mut DownloadLink, link_id: Option<&str>) {
        match link_id {
            Some(value) if !value.is_empty() => {
                link.set_property(PROPERTY_LINKDUPEID, PropertyValue::Str(value.to_string()));
            }
            _ => link.remove_property(PROPERTY_LINKDUPEID),
        }
    }

    /// 对应 `PluginForHost.setLinkID(DownloadLink, LinkVariant)`：
    /// ORIGINAL（或 null）恢复 `ORG_LINKID`；其余变体首次迁移原 linkID 到 `ORG_LINKID`，
    /// 再把 linkID 写成 `<base>_<variantId>`。
    fn set_link_id_variant(&self, download_link: &mut DownloadLink, variant: GenericVariants) {
        let is_original = variant == GenericVariants::Original;
        let org_link_id = download_link.get_string_property(PROPERTY_ORG_LINK_ID, None);
        if is_original {
            if let Some(org_link_id) = org_link_id {
                self.set_link_id(download_link, Some(&org_link_id));
            }
        } else if let Some(org_link_id) = org_link_id {
            self.set_link_id(
                download_link,
                Some(&format!("{}_{}", org_link_id, variant.as_str())),
            );
        } else {
            let link_id = self.get_link_id(download_link);
            download_link.set_property(PROPERTY_ORG_LINK_ID, PropertyValue::Str(link_id.clone()));
            self.set_link_id(
                download_link,
                Some(&format!("{}_{}", link_id, variant.as_str())),
            );
        }
    }

    /// 对应 `PluginForHost.getConvertToList(DownloadLink)`：默认 null。
    fn get_convert_to_list(&self, _link: &DownloadLink) -> Option<Vec<String>> {
        None
    }

    /// 对应 `PluginForHost.getGenericVariants(DownloadLink)`：
    /// 插件提供 converts 时返回 `[ORIGINAL, 合法变体...]`（合法项数 >1 才返回，否则 null，
    /// 且不会落到视频扩展名兜底）；无 converts 时视频扩展名返回单个 DEMUX_GENERIC_AUDIO。
    fn get_generic_variants(&self, download_link: &DownloadLink) -> Option<Vec<GenericVariants>> {
        let converts = self.get_convert_to_list(download_link);
        if let Some(converts) = converts.filter(|list| !list.is_empty()) {
            let mut variants = vec![GenericVariants::Original];
            for convert in converts {
                if let Some(variant) = GenericVariants::from_name(&convert) {
                    variants.push(variant);
                }
            }
            if variants.len() > 1 {
                return Some(variants);
            }
        } else {
            let name = download_link.get_name();
            let exten = super::link_info::get_extension(Some(&name));
            if let Some(exten) = exten {
                let is_video =
                    super::filetype::group_extensions(super::filetype::FiletypeGroup::Video)
                        .iter()
                        .any(|extension| extension.pattern_regex().is_match(&exten));
                if is_video {
                    return Some(vec![GenericVariants::DemuxGenericAudio]);
                }
            }
        }
        None
    }

    /// 对应 `PluginForHost.getVariantsByLink(DownloadLink)`（`GenericVariants` 类型）。
    fn get_variants_by_link(
        &self,
        download_link: &mut DownloadLink,
    ) -> Option<Vec<GenericVariants>> {
        download_link.get_variants()
    }

    /// 对应 `PluginForHost.getActiveVariantByLink(DownloadLink)`。
    fn get_active_variant_by_link(
        &self,
        download_link: &mut DownloadLink,
    ) -> Option<GenericVariants> {
        download_link.get_variant()
    }

    /// 对应 `PluginForHost.hasVariantToChooseFrom(DownloadLink)`：
    /// variants 非 null 且 size > 0。
    fn has_variant_to_choose_from(&self, download_link: &mut DownloadLink) -> bool {
        self.get_variants_by_link(download_link)
            .is_some_and(|variants| !variants.is_empty())
    }

    /// 对应 `PluginForHost.setActiveVariantByLink(DownloadLink, LinkVariant)`：
    /// 写选中变体与 `VARIANT_SUPPORT`，GenericVariants 同步自定义扩展名（ORIGINAL 清空）。
    /// 上游经 `downloadLink.setVariant` 委托默认插件写 linkID，这里以当前插件作为默认插件委托。
    fn set_active_variant_by_link(&self, download_link: &mut DownloadLink, variant: GenericVariants)
    where
        Self: Sized,
    {
        download_link.set_variant(variant, Some(self));
        match variant {
            GenericVariants::Original => download_link.set_custom_extension(None),
            _ => download_link.set_custom_extension(variant.get_extension()),
        }
    }

    /// 对应 `PluginForHost.isSameAccount(Account, AbstractProxySelectorImpl, Account,
    /// AbstractProxySelectorImpl)`：上游按 Java 对象身份比较（`==`），
    /// 代理选择器与账号都同一引用才为 true；None 仅与 None 相等。
    fn is_same_account(
        &self,
        download_account: Option<&AccountView>,
        download_proxy_selector: Option<&dyn super::proxy::ProxySelector>,
        candidate_account: Option<&AccountView>,
        candidate_proxy_selector: Option<&dyn super::proxy::ProxySelector>,
    ) -> bool {
        fn same_ref<T: ?Sized>(left: Option<&T>, right: Option<&T>) -> bool {
            match (left, right) {
                (Some(left), Some(right)) => std::ptr::eq(left, right),
                (None, None) => true,
                _ => false,
            }
        }
        same_ref(download_proxy_selector, candidate_proxy_selector)
            && same_ref(download_account, candidate_account)
    }

    /// 对应 `PluginForHost.getPluginContentURL(DownloadLink)`。
    fn get_plugin_content_url(&self, link: &DownloadLink) -> Option<String> {
        link.get_string_property(URL_CONTENT, None)
    }

    /// 对应 `PluginForHost.setPluginContentURL(String, DownloadLink)`。
    fn set_plugin_content_url(&self, link: &mut DownloadLink, url: Option<&str>) -> bool {
        set_link_url_property(link, URL_CONTENT, url)
    }

    /// 对应 `PluginForHost.getPluginCustomURL(DownloadLink)`。
    fn get_plugin_custom_url(&self, link: &DownloadLink) -> Option<String> {
        link.get_string_property(URL_CUSTOM, None)
    }

    /// 对应 `PluginForHost.setPluginCustomURL(String, DownloadLink)`。
    fn set_plugin_custom_url(&self, link: &mut DownloadLink, url: Option<&str>) -> bool {
        set_link_url_property(link, URL_CUSTOM, url)
    }

    /// 对应 `PluginForHost.getPluginContainerURL(DownloadLink)`。
    fn get_plugin_container_url(&self, link: &DownloadLink) -> Option<String> {
        link.get_string_property(URL_CONTAINER, None)
    }

    /// 对应 `PluginForHost.setPluginContainerURL(String, DownloadLink)`。
    fn set_plugin_container_url(&self, link: &mut DownloadLink, url: Option<&str>) -> bool {
        set_link_url_property(link, URL_CONTAINER, url)
    }

    /// 对应 `PluginForHost.correctDownloadLink(DownloadLink)`：需要修正链接的插件覆盖，默认无操作。
    fn correct_download_link(&self, _link: &mut DownloadLink) {}

    /// 对应 `PluginForHost.getFilenameReplaceMap()`：主机替换非法文件名字符时返回其替换字符表。
    fn filename_replace_map(&self) -> &[char] {
        &[]
    }

    /// 对应 `PluginForHost.buildExternalDownloadURL(DownloadLink, PluginForHost)`。
    fn build_external_download_url(
        &self,
        link: &DownloadLink,
        _build_for_this_plugin: &dyn HostPlugin,
    ) -> String {
        link.get_plugin_pattern_matcher().to_string()
    }

    /// 对应 `PluginForHost.buildAccountCheckDownloadLink(Account)`：
    /// 名称 `Account (<user>)@<account.hoster>`、pattern/URL `https://<account.hoster>`、host 为插件 host。
    fn build_account_check_download_link(&self, account: &AccountView) -> DownloadLink {
        let user = account.username.as_str();
        let hoster = account.hoster.as_str();
        DownloadLink::new(
            format!("Account ({user})@{hoster}"),
            format!("https://{hoster}"),
            self.host(),
        )
    }

    /// 对应 `PluginForHost.calculateAdditionalRequiredDiskSpace(DownloadLink)`：默认 0。
    fn calculate_additional_required_disk_space(&self, _link: &DownloadLink) -> i64 {
        0
    }

    /// 对应 `PluginForHost.buildContainerDownloadURL(DownloadLink, PluginForHost)`：
    /// contentUrl 优先，缺失时退回 pluginPatternMatcher。
    fn build_container_download_url(
        &self,
        link: &DownloadLink,
        _build_for_this_plugin: &dyn HostPlugin,
    ) -> String {
        link.get_content_url()
            .unwrap_or_else(|| link.get_plugin_pattern_matcher())
            .to_string()
    }

    /// 对应 `PluginForHost.autoFilenameCorrection(...)`：依据同包其它链接的文件名/摘要修正镜像文件名。
    fn auto_filename_correction(
        &self,
        original_filename: &str,
        download_link: &DownloadLink,
        links: &[DownloadLink],
        registry: &HostPluginRegistry,
    ) -> Option<String>
    where
        Self: Sized,
    {
        super::plugin::auto_filename_correction(
            self,
            original_filename,
            download_link,
            links,
            registry,
        )
    }

    /// 对应 `PluginForHost.onPluginAssigned(DownloadLink)`：插件绑定后修正链接，默认无操作。
    fn on_plugin_assigned(&self, _link: &mut DownloadLink) {}

    /// 对应 `PluginForHost.assignPlugin(PluginFinder, DownloadLink)` 的默认实现：
    /// 把链接 host 设为插件规范 host（小写）并绑定为 defaultPlugin。
    /// 返回 `false` 等价于上游覆盖实现返回 `null`，调用方将尝试 fallback 插件。
    fn assign_plugin(&self, link: &mut DownloadLink) -> bool {
        link.set_host(self.host());
        link.set_default_plugin_host(Some(self.host()));
        true
    }

    fn get_buy_premium_url(&self) -> String {
        String::new()
    }

    fn get_timegap_between_connections(&self) -> i64 {
        50
    }

    fn get_start_interval(&self, _link: &DownloadLink, _account: Option<&AccountView>) -> i64 {
        0
    }

    /// 对应 `PluginForHost.waitForNextStartAllowed(DownloadLink, Account)`：
    /// 使用插件 `get_start_interval` 与 `WaitingQueueItem` 的开始间隔排队，返回
    /// `Err(ERROR_RETRY)` 表示等待期间控制器 abort；等待期间临时挂 WAIT 进度条目。
    fn wait_for_next_start_allowed(
        &self,
        link: &mut DownloadLink,
        account: Option<&AccountView>,
        queue: &super::connection_throttle::WaitingQueueItem,
        is_aborting: &dyn Fn() -> bool,
        now: &dyn Fn() -> i64,
    ) -> Result<(), PluginException> {
        let interval = self.get_start_interval(link, account);
        let progress = Arc::new(super::connection_throttle::WaitForNextStartProgress::new());
        progress
            .base()
            .set_progress_source(Some(Arc::new(self.host())));
        queue.wait_for_next_start_allowed(link, interval, progress, is_aborting, now)
    }

    /// 对应 `PluginForHost.waitForNextConnectionAllowed(DownloadLink)`：
    /// 使用 `get_timegap_between_connections` 在 `WaitingQueueItem` 上等待连接间隔；
    /// abort 时返回 `ConnectionWaitError::Interrupted("Controller aborted")`。
    fn wait_for_next_connection_allowed(
        &self,
        queue: &super::connection_throttle::WaitingQueueItem,
        is_aborting: &dyn Fn() -> bool,
        now: &dyn Fn() -> i64,
    ) -> Result<(), super::connection_throttle::ConnectionWaitError> {
        queue.wait_for_next_connection_allowed(
            self.get_timegap_between_connections(),
            is_aborting,
            now,
        )
    }

    /// 对应 `PluginForHost.handleMultiHost(DownloadLink, Account)` 默认实现：
    /// 直接抛 `ERROR_PLUGIN_DEFECT`（只有覆盖该方法的 multihost 插件才处理）。
    fn handle_multihost(
        &self,
        _link: &mut DownloadLink,
        _account: &AccountView,
    ) -> Result<(), PluginException> {
        Err(PluginException::new(link_status::ERROR_PLUGIN_DEFECT))
    }

    /// 对应 `PluginForHost.listProcessFiles(DownloadLink)`：返回
    /// `<output(false,false)>.part`、`<output(false,false)>`、`<output(false,true)>` 去重集合。
    fn list_process_files(
        &self,
        link: &DownloadLink,
        session: Option<&super::single_download_controller::SingleDownloadSession>,
        fallback_directory: &str,
    ) -> Vec<PathBuf> {
        let mut ret: Vec<PathBuf> = Vec::new();
        let mut push = |path: PathBuf| {
            if !ret.contains(&path) {
                ret.push(path);
            }
        };
        if let Some(output) =
            link.get_file_output_for_plugin(session, fallback_directory, false, false)
        {
            push(PathBuf::from(format!("{output}.part")));
            push(PathBuf::from(output));
        }
        if let Some(output) =
            link.get_file_output_for_plugin(session, fallback_directory, false, true)
        {
            push(PathBuf::from(output));
        }
        ret
    }

    /// 对应 `PluginForHost.sortAccounts(DownloadLink, List<Account>)`：默认保持输入顺序。
    fn sort_accounts(&self, _link: &DownloadLink, accounts: Vec<AccountView>) -> Vec<AccountView> {
        accounts
    }

    /// 对应 `PluginForHost.sortDownloadLinks(Account, List<DownloadLink>)`：默认保持输入顺序。
    fn sort_download_links(
        &self,
        _account: Option<&AccountView>,
        download_links: Vec<DownloadLink>,
    ) -> Vec<DownloadLink> {
        download_links
    }

    fn get_available_status_timeout(
        &self,
        _link: &DownloadLink,
        available_status: Option<AvailableStatus>,
    ) -> i64 {
        match available_status {
            Some(AvailableStatus::True) | Some(AvailableStatus::False) => 5 * 60 * 1000,
            Some(AvailableStatus::Unchecked) | Some(AvailableStatus::Uncheckable) => 2 * 60 * 1000,
            None => 60 * 1000,
        }
    }

    fn rewrite_host(&self, host: Option<&str>) -> Option<String> {
        match host {
            Some(host) if host.eq_ignore_ascii_case(&self.host()) => Some(self.host()),
            _ => None,
        }
    }

    /// 对应 `PluginForHost.update(DownloadLink, Account, long bytesTransfered)`：
    /// 账号为空/传输 0/无 AccountInfo/无限流量直接返回；否则从 `trafficLeft` 扣除并钳制 0，
    /// 扣至 0 且非特殊流量时抛 `AccountUnavailableException("No traffic left", 5 分钟)`。
    fn update(
        &self,
        _download_link: &DownloadLink,
        account: Option<&mut Account>,
        bytes_transferred: i64,
    ) -> Result<(), AccountUnavailableException> {
        let Some(account) = account else {
            return Ok(());
        };
        if bytes_transferred == 0 {
            return Ok(());
        }
        let Some(info) = account.account_info_mut() else {
            return Ok(());
        };
        if info.is_unlimited_traffic() {
            return Ok(());
        }
        let left = 0.max(info.get_traffic_left() - bytes_transferred);
        info.set_traffic_left(left);
        if left == 0 && !info.is_special_traffic() {
            return Err(AccountUnavailableException::with_message(
                Some("No traffic left"),
                5 * 60 * 1000,
            ));
        }
        Ok(())
    }

    /// 对应 `PluginForHost.preHandle(DownloadLink, DownloadLinkDownloadable)` 的纯逻辑部分：
    /// 链接主机与插件 host 不区分大小写相等，且同时具备 generic variant 支持与 variant 支持时，
    /// 取当前 variant 执行 `runPreDownload`（FFmpeg 可用性由调用方以 `ffmpeg_available` 传入）。
    fn pre_handle(
        &self,
        download_link: &mut DownloadLink,
        ffmpeg_available: bool,
    ) -> Result<(), SkipReason> {
        if !download_link.get_host().eq_ignore_ascii_case(&self.host()) {
            return Ok(());
        }
        if !(download_link.has_generic_variant_support() && download_link.has_variant_support()) {
            return Ok(());
        }
        if let Some(mut variant) = download_link.get_variant() {
            variant.run_pre_download(download_link, ffmpeg_available)?;
        }
        Ok(())
    }

    /// 对应 `PluginForHost.postHandle(DownloadLink, Account, PluginForHost)` 的纯编排部分：
    /// host 相等且同时具备 generic variant/variant 支持时，取当前 variant 执行
    /// `runPostDownload`（FFmpeg 实例由调用方提供，对应上游 `getFFmpeg(null, downloadLink)`）。
    fn post_handle(
        &self,
        download_link: &mut DownloadLink,
        download_directory: &str,
        ffmpeg: &Ffmpeg,
        runner: &mut dyn FfmpegCommandRunner,
    ) -> Result<(), LinkVariantError> {
        if !download_link.get_host().eq_ignore_ascii_case(&self.host()) {
            return Ok(());
        }
        if !(download_link.has_generic_variant_support() && download_link.has_variant_support()) {
            return Ok(());
        }
        if let Some(mut variant) = download_link.get_variant() {
            let mut adapter = FfmpegRunnerRef::new(runner);
            variant.run_post_download(download_link, download_directory, ffmpeg, &mut adapter)?;
        }
        Ok(())
    }

    fn update_account_password(&self, password: &str) -> String {
        let needle = format!("<{}:EMPTY>", self.host());
        let mut out = String::with_capacity(password.len());
        let lower = password.to_ascii_lowercase();
        let needle_lower = needle.to_ascii_lowercase();
        let mut index = 0;
        while index < password.len() {
            if lower[index..].starts_with(&needle_lower) {
                index += needle_lower.len();
            } else {
                let ch = password[index..].chars().next().unwrap();
                out.push(ch);
                index += ch.len_utf8();
            }
        }
        out
    }

    fn is_speed_limited(&self, link: &DownloadLink, account: Option<&AccountView>) -> bool {
        if link.get_host() == self.host() {
            if self.has_feature(Feature::Multihost) {
                false
            } else {
                self.is_premium_enabled() && account.is_none()
            }
        } else {
            false
        }
    }

    fn get_mirror_id(&self, _link: &DownloadLink) -> Option<String> {
        None
    }

    /// 对应 `PluginForHost.looksLikeValidAPIKey(String)`：API key 登录插件覆盖，默认 false。
    fn looks_like_valid_api_key(&self, _value: Option<&str>) -> bool {
        false
    }

    /// 对应 `PluginForHost.validateLogins(Account)`：仅离线预校验凭据格式/Cookie，不发请求。
    fn validate_logins(&self, account: &Account) -> Result<(), String> {
        if self.has_feature(Feature::UsernameIsEmail)
            && !looks_like_valid_email_address(account.get_user())
        {
            return Err("输入不是有效的邮箱地址".to_string());
        }
        if self.has_feature(Feature::CookieLoginOnly) {
            if !account.has_user_cookies() {
                return Err("必须提供登录 Cookie".to_string());
            }
        } else if !self.has_feature(Feature::CookieLoginOptional) {
            if account.has_user_cookies() {
                return Err("该插件不支持 Cookie 登录".to_string());
            }
        } else if self.has_feature(Feature::ApiKeyLogin)
            && !self.looks_like_valid_api_key(account.get_pass().as_deref())
        {
            return Err("API Key 无效".to_string());
        }
        Ok(())
    }

    /// 对应 `PluginForHost.fetchAccountInfo(Account)` 默认实现：空 AccountInfo 并把账号标为有效。
    fn fetch_account_info(&mut self, account: &mut Account) -> Result<Option<AccountInfo>, String> {
        let info = AccountInfo::new();
        account.set_valid(true, current_time_millis());
        Ok(Some(info))
    }

    /// 对应验证码挑战状态钩子（PluginForHost/Plugin 的默认空实现）。
    fn validate_last_challenge_response(&mut self) {}

    fn invalidate_last_challenge_response(&mut self) {}

    /// 对应 `PluginForHost.handleAccountException(Account, LogInterface, Throwable)` 的纯状态分支：
    /// 保证账号存在 AccountInfo，按异常类型写入错误类型/超时/错误文本并返回 AccountInfo。
    /// 日志与真实 IP/DNS 网络探测由调用方映射为 `AccountExceptionKind`。
    fn handle_account_exception(
        &mut self,
        account: &mut Account,
        exception: &AccountExceptionKind,
        now_ms: i64,
    ) -> AccountInfo {
        if account.get_account_info().is_none() {
            account.set_account_info(Some(AccountInfo::new()));
        }
        let info = account
            .get_account_info()
            .cloned()
            .unwrap_or_else(AccountInfo::new);
        let set_temp_disabled = |account: &mut Account, timeout_ms: i64, message: &str| {
            account.set_error(
                Some(AccountError::TempDisabled),
                timeout_ms,
                Some(message),
                true,
                now_ms,
            );
        };
        let message_or = |message: &Option<String>, default: &str| -> String {
            match message {
                Some(message) if !message.is_empty() => message.clone(),
                _ => default.to_string(),
            }
        };
        match exception {
            AccountExceptionKind::NoGateway => {
                set_temp_disabled(account, 5 * 60 * 1000, "No gateway available");
            }
            AccountExceptionKind::NullPointer => {
                set_temp_disabled(account, 60 * 60 * 1000, "Plugin defect");
            }
            AccountExceptionKind::Plugin {
                status,
                message,
                value,
                unavailable_timeout_ms,
            } => {
                if *status == link_status::ERROR_CAPTCHA {
                    self.invalidate_last_challenge_response();
                    let error_message = message_or(message, "Captcha required");
                    set_temp_disabled(account, 60 * 60 * 1000, &error_message);
                } else if *status == link_status::ERROR_PREMIUM {
                    self.validate_last_challenge_response();
                    if *value == VALUE_ID_PREMIUM_TEMP_DISABLE {
                        let error_message = match message {
                            Some(message) if !message.is_empty() => message.clone(),
                            _ => {
                                if !info.is_unlimited_traffic() && info.get_traffic_left() <= 0 {
                                    "Traffic reached".to_string()
                                } else {
                                    "Account uncheckable".to_string()
                                }
                            }
                        };
                        let timeout = unavailable_timeout_ms.unwrap_or(60 * 60 * 1000);
                        set_temp_disabled(account, timeout, &error_message);
                    } else {
                        let error_message = message_or(message, "Logins wrong");
                        account.set_error(
                            Some(AccountError::Invalid),
                            -1,
                            Some(&error_message),
                            true,
                            now_ms,
                        );
                    }
                } else if *status == link_status::ERROR_PLUGIN_DEFECT {
                    let error_message = message_or(message, "Plugin defect");
                    set_temp_disabled(account, 60 * 60 * 1000, &error_message);
                } else {
                    let error_message = message_or(message, "Account uncheckable");
                    set_temp_disabled(account, 60 * 60 * 1000, &error_message);
                }
            }
            AccountExceptionKind::Offline => {
                set_temp_disabled(account, 5 * 60 * 1000, "No Internet Connection");
            }
            AccountExceptionKind::DnsIssues => {
                set_temp_disabled(account, 5 * 60 * 1000, "DNS issues");
            }
            AccountExceptionKind::Other { message } => {
                let error_message = message_or(message, "Account uncheckable");
                set_temp_disabled(account, 60 * 60 * 1000, &error_message);
            }
        }
        account
            .get_account_info()
            .cloned()
            .unwrap_or(AccountInfo::new())
    }

    fn has_captcha(&self, _link: &DownloadLink, _account: Option<&AccountView>) -> bool {
        false
    }

    /// 对应 `PluginForHost.expectCaptcha(DownloadLink, Account)`：优先读取
    /// `AUTOCAPTCHAMAP` 缓存，未命中时回退 `hasCaptcha`。
    fn expect_captcha(&self, link: &DownloadLink, account: Option<&AccountView>) -> Option<bool> {
        let account_key = captcha_cache_account_key(account);
        let id = format!(
            "{}_{}_{}",
            self.host(),
            account
                .map(|account| account.account_type.as_str())
                .unwrap_or(""),
            link.get_host()
        );
        {
            let cache = captcha_cache()
                .lock()
                .unwrap_or_else(|error| error.into_inner());
            if let Some(map) = cache.get(&account_key) {
                if let Some(value) = map.get(&id) {
                    return Some(*value);
                }
            }
        }
        Some(self.has_captcha(link, account))
    }

    /// 对应 `PluginForHost.setHasCaptcha(DownloadLink, Account, Boolean)`：
    /// `has_captcha == None` 删除缓存键，空 map 时删除账号条目；仅在已有账号 map 或
    /// 写入 `true` 时创建账号 map（上游在 `map == null && FALSE` 时不落缓存的原样语义）。
    fn set_has_captcha(
        &self,
        link: &DownloadLink,
        account: Option<&AccountView>,
        has_captcha: Option<bool>,
    ) {
        let account_key = captcha_cache_account_key(account);
        let id = format!(
            "{}_{}_{}",
            self.host(),
            account
                .map(|account| account.account_type.as_str())
                .unwrap_or(""),
            link.get_host()
        );
        let mut cache = captcha_cache()
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        if !cache.contains_key(&account_key) && has_captcha == Some(true) {
            cache.insert(account_key.clone(), std::collections::HashMap::new());
        }
        if let Some(map) = cache.get_mut(&account_key) {
            match has_captcha {
                None => {
                    if map.remove(&id).is_some() && map.is_empty() {
                        cache.remove(&account_key);
                    }
                }
                Some(value) => {
                    map.insert(id, value);
                }
            }
        }
    }

    fn has_auto_captcha(&self) -> bool {
        false
    }

    fn filter_package_id(&self, package_identifier: &str) -> String {
        package_identifier.to_string()
    }

    fn is_hoster_manipulates_filenames(&self) -> bool {
        false
    }

    fn check_links(&self, _links: &[&DownloadLink]) -> bool {
        false
    }

    fn check_link(&self, link: &mut DownloadLink) -> Result<AvailableStatus, PluginException> {
        self.request_file_information(link)
    }

    fn is_handling_multiple_hosts(&self) -> bool {
        self.has_feature(Feature::Generic)
    }

    fn is_proxy_rotation_enabled(&self, premium_download: bool) -> bool {
        !premium_download
    }

    /// 对应 `PluginForHost.isProxyRotationEnabledForLinkChecker()`：默认开启。
    fn is_proxy_rotation_enabled_for_link_checker(&self) -> bool {
        true
    }

    fn supports_update_download_link(&self, link: Option<&DownloadLink>) -> bool {
        link.is_some()
    }

    fn site_tester_disabled(&self) -> Option<bool> {
        None
    }

    /// 默认按 `@HostPlugin.urls` 编译正则匹配；DirectHTTP 覆盖为兼容 Rust regex 的版本。
    fn matches_url(&self, url: &str) -> bool {
        self.descriptor().urls.iter().any(|pattern| {
            regex::Regex::new(pattern)
                .map(|regex| regex.is_match(url))
                .unwrap_or(false)
        })
    }
}

/// 插件注册表：对应 `PluginFinder` 的最小 host/URL 分派部分。
#[derive(Default)]
pub struct HostPluginRegistry {
    plugins: Vec<Box<dyn HostPlugin>>,
}

impl HostPluginRegistry {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn register(&mut self, plugin: Box<dyn HostPlugin>) {
        self.plugins.push(plugin);
    }

    pub fn plugins(&self) -> &[Box<dyn HostPlugin>] {
        &self.plugins
    }

    pub fn find_by_host(&self, host: &str) -> Option<&dyn HostPlugin> {
        let host = host.trim().trim_start_matches("www.").to_ascii_lowercase();
        self.plugins.iter().find_map(|plugin| {
            plugin
                .descriptor()
                .names
                .iter()
                .any(|name| {
                    name.eq_ignore_ascii_case(&host) || plugin.host().eq_ignore_ascii_case(&host)
                })
                .then_some(plugin.as_ref())
        })
    }

    /// 对应 `HostPluginController.get(host)` 的 host 精确匹配（忽略大小写，不做 `www.` 归一化）。
    pub fn find_exact_host(&self, host: &str) -> Option<&dyn HostPlugin> {
        self.plugins.iter().find_map(|plugin| {
            plugin
                .host()
                .eq_ignore_ascii_case(host)
                .then_some(plugin.as_ref())
        })
    }

    pub fn find_by_url(&self, url: &str) -> Option<&dyn HostPlugin> {
        self.plugins
            .iter()
            .find(|plugin| plugin.matches_url(url))
            .map(|plugin| plugin.as_ref())
    }
}

/// 对应 `System.currentTimeMillis()`，供连接冷却/起始间隔状态机测试注入时钟。
pub fn current_time_millis() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_millis() as i64)
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    struct DummyPlugin {
        descriptor: HostPluginDescriptor,
    }

    impl HostPlugin for DummyPlugin {
        fn descriptor(&self) -> &HostPluginDescriptor {
            &self.descriptor
        }

        fn request_file_information(
            &self,
            _link: &mut DownloadLink,
        ) -> Result<AvailableStatus, PluginException> {
            Ok(AvailableStatus::True)
        }

        fn handle_free(&self, _link: &mut DownloadLink) -> Result<(), PluginException> {
            Ok(())
        }

        fn reset_download_link(&mut self, _link: &mut DownloadLink) {}

        /// 对应 `PluginForHost.resumeDownloadlink(DownloadLink)`：默认无操作。
        fn resume_download_link(&mut self, _link: &mut DownloadLink) {}
    }

    fn dummy() -> DummyPlugin {
        DummyPlugin {
            descriptor: HostPluginDescriptor {
                names: vec!["Dummy".to_string()],
                urls: vec![r"https://dummy\.example/.*".to_string()],
                interface_version: 2,
                revision: "$Revision$".to_string(),
            },
        }
    }

    #[test]
    fn descriptor_requires_matching_lengths_and_interface_version() {
        let ok = dummy();
        assert!(ok.descriptor.validate().is_ok());
        let mut bad = ok.descriptor.clone();
        bad.urls.push("x".to_string());
        assert!(bad.validate().is_err());
        let mut old = dummy().descriptor;
        old.interface_version = 1;
        assert!(old.validate().is_err());
    }

    #[test]
    fn link_status_bits_and_labels_match_upstream() {
        let mut status = LinkStatus::default();
        assert_eq!(status.status, link_status::ERROR_RETRY);
        assert!(status.is_failed());
        assert!(!status.has_status(link_status::FINISHED));
        status.set_status(link_status::ERROR_RETRY | link_status::ERROR_FILE_NOT_FOUND);
        assert_eq!(status.status_label(), "ERROR_RETRY, ERROR_FILE_NOT_FOUND");
        status.set_status(link_status::FINISHED);
        assert!(status.is_finished());
        assert!(!status.is_failed());
        assert_eq!(status.status_label(), "FINISHED");
        assert!(link_status::ERROR_PLUGIN_DEFECT == (1 << 22));
    }

    #[test]
    fn available_status_and_exception_display() {
        assert_eq!(AvailableStatus::parse("TRUE"), Some(AvailableStatus::True));
        assert_eq!(AvailableStatus::parse("true"), None);
        assert_eq!(AvailableStatus::Uncheckable.as_str(), "UNCHECKABLE");
        let exception = PluginException::with_message(link_status::ERROR_FATAL, "boom");
        assert_eq!(exception.to_string(), "ERROR_FATAL: boom");
        assert_eq!(
            PluginException::new(link_status::ERROR_PLUGIN_DEFECT).to_string(),
            "ERROR_PLUGIN_DEFECT"
        );
    }

    #[test]
    fn default_concurrency_resume_timeout_and_speed_limit_semantics() {
        let plugin = dummy();
        let link = DownloadLink::new("a.bin", "https://dummy.example/a.bin", "dummy.example");
        assert_eq!(plugin.max_simultan_free_download_num(), 1);
        assert_eq!(plugin.max_simultan_premium_download_num(), -1);
        assert_eq!(plugin.max_simultan_download(&link, None), 1);
        assert!(!plugin.is_resumeable(&link, None));
        assert_eq!(plugin.get_timegap_between_connections(), 50);
        assert_eq!(
            plugin.get_available_status_timeout(&link, Some(AvailableStatus::True)),
            300_000
        );
        assert_eq!(
            plugin.get_available_status_timeout(&link, Some(AvailableStatus::Unchecked)),
            120_000
        );
        assert_eq!(plugin.get_available_status_timeout(&link, None), 60_000);
        assert!(!plugin.is_speed_limited(&link, None));

        let mut free_account = AccountView::new("Dummy", "u");
        // Account.MAX_SIMULTAN_DOWNLOADS=0 时回退废旧接口：premium 默认 -1 → 不限。
        assert_eq!(
            plugin.max_simultan_download(&link, Some(&free_account)),
            i32::MAX
        );
        free_account.max_simultan_downloads = 7;
        assert_eq!(plugin.max_simultan_download(&link, Some(&free_account)), 7);
        free_account.max_simultan_downloads = -1;
        assert_eq!(
            plugin.max_simultan_download(&link, Some(&free_account)),
            i32::MAX
        );
        free_account.max_simultan_downloads = -2;
        assert_eq!(plugin.max_simultan_download(&link, Some(&free_account)), 0);
        let mut custom = DownloadLink::new("b", "https://dummy.example/b", "dummy.example");
        custom.set_property("PROPERTY_RESUMEABLE", PropertyValue::Bool(true));
        assert!(plugin.is_resumeable(&custom, None));

        assert_eq!(
            plugin.rewrite_host(Some("Dummy")),
            Some("Dummy".to_string())
        );
        assert_eq!(plugin.rewrite_host(Some("Other")), None);
        assert_eq!(plugin.rewrite_host(None), None);
        assert_eq!(
            plugin.update_account_password("a<dummy:EMPTY>b<DUMMY:EMPTY>"),
            "ab"
        );
        assert!(!plugin.is_handling_multiple_hosts());
    }

    #[test]
    fn premium_speed_limit_and_registry_dispatch() {
        struct PremiumPlugin(DummyPlugin);
        impl HostPlugin for PremiumPlugin {
            fn descriptor(&self) -> &HostPluginDescriptor {
                &self.0.descriptor
            }
            fn request_file_information(
                &self,
                _link: &mut DownloadLink,
            ) -> Result<AvailableStatus, PluginException> {
                Ok(AvailableStatus::True)
            }
            fn handle_free(&self, _link: &mut DownloadLink) -> Result<(), PluginException> {
                Ok(())
            }
            fn reset_download_link(&mut self, _link: &mut DownloadLink) {}
            fn is_premium_enabled(&self) -> bool {
                true
            }
        }
        let plugin = PremiumPlugin(dummy());
        let link = DownloadLink::new("a", "https://dummy.example/a", "Dummy");
        assert!(plugin.is_speed_limited(&link, None));
        assert!(!plugin.is_speed_limited(&link, Some(&AccountView::premium("Dummy", "u"))));
        assert!(matches!(
            plugin.handle_premium(&mut link.clone(), &AccountView::premium("Dummy", "u")),
            Err(PluginException { .. })
        ));
        assert_eq!(
            plugin
                .handle_premium(&mut link.clone(), &AccountView::premium("Dummy", "u"))
                .unwrap_err()
                .link_status
                .status,
            link_status::ERROR_PLUGIN_DEFECT
        );

        let mut registry = HostPluginRegistry::new();
        registry.register(Box::new(dummy()));
        assert!(registry.find_by_host("www.dummy").is_some());
        assert!(registry
            .find_by_url("https://dummy.example/file.zip")
            .is_some());
        assert!(registry
            .find_by_url("https://other.example/file.zip")
            .is_none());
    }

    #[test]
    fn link_id_defaults_to_pattern_and_migrates_original_suffix() {
        let mut link = DownloadLink::new("file.bin", "https://dummy.example/file.bin", "dummy");
        assert_eq!(
            link.get_link_id_with(None),
            "https://dummy.example/file.bin"
        );
        assert_eq!(link.get_set_link_id(), None);

        link.set_link_id_with(None, Some("abc"));
        assert_eq!(link.get_set_link_id().as_deref(), Some("abc"));
        assert_eq!(link.get_link_id_with(None), "abc");

        // 无插件绑定走 DownloadLink.getLinkID 直通分支：不做 ORG_LINKID 迁移。
        link.set_link_id_with(None, Some("abc_ORIGINAL"));
        assert_eq!(link.get_link_id_with(None), "abc_ORIGINAL");

        // 只有默认插件 PluginForHost.getLinkID 在 ORG_LINKID 存在时剥离一次结尾 _ORIGINAL。
        let default_plugin = dummy();
        link.set_property(PROPERTY_ORG_LINK_ID, PropertyValue::Str("old".into()));
        link.set_link_id_with(None, Some("abc_ORIGINAL_ORIGINAL"));
        assert_eq!(default_plugin.get_link_id(&link), "abc_ORIGINAL");
        link.set_link_id_with(None, Some("abc_ORIGINAL_b"));
        assert_eq!(default_plugin.get_link_id(&link), "abc_ORIGINAL_b");
        link.remove_property(PROPERTY_ORG_LINK_ID);
        link.set_link_id_with(None, Some("abc_ORIGINAL"));
        assert_eq!(default_plugin.get_link_id(&link), "abc_ORIGINAL");

        // 空串/null 删除属性，空白串不是空串。
        link.set_link_id_with(None, Some(" "));
        assert_eq!(link.get_set_link_id().as_deref(), Some(" "));
        link.set_link_id_with(None, Some(""));
        assert_eq!(link.get_set_link_id(), None);
        link.set_link_id_with(None, Some("x"));
        link.set_link_id_with(None, None);
        assert_eq!(
            link.get_link_id_with(None),
            "https://dummy.example/file.bin"
        );

        // 显式存放空串时按 StringUtils.isEmpty 回退到 pluginPatternMatcher。
        link.set_property(PROPERTY_LINKDUPEID, PropertyValue::Str(String::new()));
        assert_eq!(link.get_set_link_id().as_deref(), Some(""));
        assert_eq!(
            link.get_link_id_with(None),
            "https://dummy.example/file.bin"
        );
    }

    #[test]
    fn link_id_delegates_to_bound_plugin() {
        struct LinkIdPlugin(DummyPlugin);
        impl HostPlugin for LinkIdPlugin {
            fn descriptor(&self) -> &HostPluginDescriptor {
                &self.0.descriptor
            }
            fn request_file_information(
                &self,
                _link: &mut DownloadLink,
            ) -> Result<AvailableStatus, PluginException> {
                Ok(AvailableStatus::True)
            }
            fn handle_free(&self, _link: &mut DownloadLink) -> Result<(), PluginException> {
                Ok(())
            }
            fn reset_download_link(&mut self, _link: &mut DownloadLink) {}
            fn get_link_id(&self, link: &DownloadLink) -> String {
                format!("custom-{}", link.get_set_link_id().unwrap_or_default())
            }
            fn set_link_id(&self, link: &mut DownloadLink, link_id: Option<&str>) {
                let value = link_id.unwrap_or("none");
                link.set_property("PLUGIN_ID", PropertyValue::Str(value.to_string()));
            }
        }
        let plugin = LinkIdPlugin(dummy());
        let mut link = DownloadLink::new("a", "https://dummy.example/a", "dummy");
        assert_eq!(link.get_link_id_with(Some(&plugin)), "custom-");
        link.set_link_id_with(Some(&plugin), Some("id-7"));
        assert_eq!(
            link.get_string_property("PLUGIN_ID", None).as_deref(),
            Some("id-7")
        );
        assert_eq!(link.get_set_link_id(), None);
        assert_eq!(link.get_link_id_with(Some(&plugin)), "custom-");

        // 默认 trait 实现同样可直接调用。
        let default_plugin = dummy();
        assert_eq!(default_plugin.get_link_id(&link), "https://dummy.example/a");
        default_plugin.set_link_id(&mut link, Some("dupe"));
        assert_eq!(default_plugin.get_link_id(&link), "dupe");
        default_plugin.set_link_id(&mut link, None);
        assert_eq!(default_plugin.get_link_id(&link), "https://dummy.example/a");
    }

    #[test]
    fn plugin_and_link_url_properties_follow_upstream_change_semantics() {
        let plugin = dummy();
        let mut link = DownloadLink::new("a", "https://dummy.example/a", "dummy");
        assert_eq!(link.get_content_url(), None);
        assert_eq!(
            link.get_content_url_or_pattern_matcher(),
            "https://dummy.example/a"
        );

        assert!(link.set_content_url(Some("https://cdn.example/content")));
        assert_eq!(link.get_content_url(), Some("https://cdn.example/content"));
        assert_eq!(
            link.get_string_property(URL_CONTENT, None).as_deref(),
            Some("https://cdn.example/content")
        );
        assert!(!link.set_content_url(Some("https://cdn.example/content")));
        assert_eq!(
            link.get_content_url_or_pattern_matcher(),
            "https://cdn.example/content"
        );
        // 空串与 null 等价：删除属性。
        assert!(link.set_content_url(Some("")));
        assert_eq!(link.get_content_url(), None);
        assert!(!link.set_content_url(None));

        // 直接写空串属性后，ContentUrlOrPatternMatcher 按 isNotEmpty 回退。
        link.set_property(URL_CONTENT, PropertyValue::Str(String::new()));
        assert_eq!(link.get_content_url(), Some(""));
        assert_eq!(
            link.get_content_url_or_pattern_matcher(),
            "https://dummy.example/a"
        );
        // buildContainerDownloadURL 只判 null，空串原样返回。
        assert_eq!(plugin.build_container_download_url(&link, &plugin), "");

        // URL_CUSTOM / URL_CONTAINER 默认无插件分支。
        assert!(link.set_custom_url_with(None, Some("https://custom.example/")));
        assert_eq!(link.get_custom_url(), Some("https://custom.example/"));
        assert_eq!(
            link.get_custom_url_with(None, None).as_deref(),
            Some("https://custom.example/")
        );
        assert!(!link.set_custom_url_with(None, Some("https://custom.example/")));
        assert!(link.set_custom_url_with(None, None));
        assert_eq!(link.get_custom_url(), None);

        assert!(link.set_container_url_with(None, Some("https://crawler.example/page")));
        assert_eq!(
            link.get_container_url(),
            Some("https://crawler.example/page")
        );
        assert_eq!(
            link.get_container_url_with(None).as_deref(),
            Some("https://crawler.example/page")
        );
        assert!(link.set_container_url_with(None, Some("")));
        assert_eq!(link.get_container_url(), None);
        assert!(!link.set_container_url_with(None, None));
    }

    #[test]
    fn plugin_url_accessors_dispatch_to_bound_plugins() {
        struct UrlPlugin(DummyPlugin);
        impl HostPlugin for UrlPlugin {
            fn descriptor(&self) -> &HostPluginDescriptor {
                &self.0.descriptor
            }
            fn request_file_information(
                &self,
                _link: &mut DownloadLink,
            ) -> Result<AvailableStatus, PluginException> {
                Ok(AvailableStatus::True)
            }
            fn handle_free(&self, _link: &mut DownloadLink) -> Result<(), PluginException> {
                Ok(())
            }
            fn reset_download_link(&mut self, _link: &mut DownloadLink) {}
            fn get_plugin_content_url(&self, link: &DownloadLink) -> Option<String> {
                Some(format!("content:{}", link.get_plugin_pattern_matcher()))
            }
            fn set_plugin_content_url(&self, link: &mut DownloadLink, url: Option<&str>) -> bool {
                let value = url.unwrap_or("NONE");
                link.set_property("PLUGIN_CONTENT", PropertyValue::Str(value.to_string()));
                true
            }
            fn get_plugin_custom_url(&self, link: &DownloadLink) -> Option<String> {
                Some(format!(
                    "custom:{}",
                    link.get_string_property("TAG", None).unwrap_or_default()
                ))
            }
            fn set_plugin_custom_url(&self, link: &mut DownloadLink, url: Option<&str>) -> bool {
                link.set_property(
                    "PLUGIN_CUSTOM",
                    PropertyValue::Str(url.unwrap_or("NONE").to_string()),
                );
                true
            }
            fn get_plugin_container_url(&self, link: &DownloadLink) -> Option<String> {
                Some(format!(
                    "container:{}",
                    link.get_string_property("TAG", None).unwrap_or_default()
                ))
            }
            fn set_plugin_container_url(&self, link: &mut DownloadLink, url: Option<&str>) -> bool {
                link.set_property(
                    "PLUGIN_CONTAINER",
                    PropertyValue::Str(url.unwrap_or("NONE").to_string()),
                );
                true
            }
        }
        let plugin = UrlPlugin(dummy());
        let mut link = DownloadLink::new("a", "https://dummy.example/a", "dummy");
        link.set_property("TAG", PropertyValue::Str("t1".to_string()));

        assert_eq!(
            link.get_content_url_with(Some(&plugin)).as_deref(),
            Some("content:https://dummy.example/a")
        );
        assert!(link.set_content_url_with(Some(&plugin), None));
        assert_eq!(
            link.get_string_property("PLUGIN_CONTENT", None).as_deref(),
            Some("NONE")
        );
        assert_eq!(link.get_content_url(), None);

        assert_eq!(
            link.get_custom_url_with(Some(&plugin), Some(&plugin))
                .as_deref(),
            Some("custom:t1")
        );
        assert_eq!(
            link.get_custom_url_with(None, Some(&plugin)).as_deref(),
            Some("custom:t1")
        );
        assert_eq!(link.get_custom_url_with(None, None), None);
        assert!(link.set_custom_url_with(Some(&plugin), Some("https://x")));
        assert_eq!(
            link.get_string_property("PLUGIN_CUSTOM", None).as_deref(),
            Some("https://x")
        );

        assert_eq!(
            link.get_container_url_with(Some(&plugin)).as_deref(),
            Some("container:t1")
        );
        assert!(link.set_container_url_with(Some(&plugin), None));
        assert_eq!(
            link.get_string_property("PLUGIN_CONTAINER", None)
                .as_deref(),
            Some("NONE")
        );

        // 默认 trait 实现直接读写 URL_* 属性。
        let base = dummy();
        let mut raw = DownloadLink::new("b", "https://dummy.example/b", "dummy");
        assert_eq!(base.get_plugin_content_url(&raw), None);
        assert!(base.set_plugin_content_url(&mut raw, Some("https://c")));
        assert_eq!(
            base.get_plugin_content_url(&raw).as_deref(),
            Some("https://c")
        );
        assert!(!base.set_plugin_content_url(&mut raw, Some("https://c")));
        assert!(base.set_plugin_content_url(&mut raw, Some("")));
        assert_eq!(base.get_plugin_content_url(&raw), None);
        assert!(base.set_plugin_custom_url(&mut raw, Some("https://u")));
        assert_eq!(
            base.get_plugin_custom_url(&raw).as_deref(),
            Some("https://u")
        );
        assert!(base.set_plugin_container_url(&mut raw, Some("https://k")));
        assert_eq!(
            base.get_plugin_container_url(&raw).as_deref(),
            Some("https://k")
        );
    }

    #[test]
    fn email_validator_matches_upstream_whole_string_pattern() {
        for valid in [
            "a@b.co",
            "first.last+tag_1%x-y@sub-domain.example.com",
            "A@B.CC",
            // 上游正则允许域名段出现连续点。
            "a@b..com",
        ] {
            assert!(looks_like_valid_email_address(Some(valid)), "{valid}");
        }
        for invalid in [
            "",
            "a@b.c",
            "a@b",
            "a b@example.com",
            "a@b.com\n",
            "@b.com",
            "a@@b.com",
        ] {
            assert!(!looks_like_valid_email_address(Some(invalid)), "{invalid}");
        }
        assert!(!looks_like_valid_email_address(None));
    }

    #[test]
    fn validate_logins_checks_email_cookie_and_api_key_features() {
        struct FeaturePlugin {
            base: DummyPlugin,
            features: Vec<Feature>,
            api_key_ok: bool,
        }
        impl HostPlugin for FeaturePlugin {
            fn descriptor(&self) -> &HostPluginDescriptor {
                &self.base.descriptor
            }
            fn request_file_information(
                &self,
                _link: &mut DownloadLink,
            ) -> Result<AvailableStatus, PluginException> {
                Ok(AvailableStatus::True)
            }
            fn handle_free(&self, _link: &mut DownloadLink) -> Result<(), PluginException> {
                Ok(())
            }
            fn reset_download_link(&mut self, _link: &mut DownloadLink) {}
            fn has_feature(&self, feature: Feature) -> bool {
                self.features.contains(&feature)
            }
            fn looks_like_valid_api_key(&self, value: Option<&str>) -> bool {
                self.api_key_ok && value == Some("KEY-123")
            }
        }
        let make = |features: Vec<Feature>, api_key_ok: bool| FeaturePlugin {
            base: dummy(),
            features,
            api_key_ok,
        };

        let account = Account::new("user", "pass");
        assert!(make(vec![], true).validate_logins(&account).is_ok());

        let email_only = make(vec![Feature::UsernameIsEmail], true);
        assert!(email_only.validate_logins(&account).is_err());
        let email_account = Account::new("user@example.com", "pass");
        assert!(email_only.validate_logins(&email_account).is_ok());

        let cookie_only = make(vec![Feature::CookieLoginOnly], true);
        assert!(cookie_only.validate_logins(&account).is_err());
        let cookie_account = Account::new(
            "user",
            r#"[{"name":"sid","value":"1","domain":".example.com","path":"/","hostOnly":false}]"#,
        );
        assert!(cookie_account.has_user_cookies());
        assert!(cookie_only.validate_logins(&cookie_account).is_ok());

        // 未声明 COOKIE_LOGIN_ONLY/OPTIONAL 时，带 Cookie 的密码被拒绝。
        let plain = make(vec![], true);
        assert!(plain.validate_logins(&cookie_account).is_err());

        // COOKIE_LOGIN_OPTIONAL 之后才会进入 API_KEY_LOGIN 的 else-if 分支。
        let api_plugin = make(
            vec![Feature::CookieLoginOptional, Feature::ApiKeyLogin],
            true,
        );
        let bad_key = Account::new("user", "bad");
        assert!(api_plugin.validate_logins(&bad_key).is_err());
        let good_key = Account::new("user", "KEY-123");
        assert!(api_plugin.validate_logins(&good_key).is_ok());

        // 顺序细节：COOKIE_LOGIN_OPTIONAL=false 且同时声明 API_KEY_LOGIN 时，
        // 上游走 CookieUnsupported 分支，不会校验 API key。
        let no_optional = make(vec![Feature::ApiKeyLogin], false);
        assert!(no_optional.validate_logins(&good_key).is_ok());
    }

    #[test]
    fn download_link_property_fields_follow_upstream_semantics() {
        let mut link = DownloadLink::new("a", "https://dummy.example/a", "dummy");
        assert_eq!(link.get_finished_date(), -1);
        assert!(!link.set_finished_date(0));
        assert!(link.set_finished_date(1234));
        assert_eq!(link.get_finished_date(), 1234);
        assert!(link.set_finished_date(-5));
        assert_eq!(link.get_finished_date(), -1);

        assert_eq!(link.get_download_time(), 0);
        assert!(link.add_download_time(100));
        assert!(link.add_download_time(50));
        assert_eq!(link.get_download_time(), 150);
        assert!(link.add_download_time(-1));
        assert_eq!(link.get_download_time(), 0);
        assert!(!link.add_download_time(-1));

        assert_eq!(link.get_chunks(), 0);
        link.set_chunks(0);
        assert!(link.get_property(PROPERTY_CHUNKS).is_none());
        link.set_chunks(4);
        assert_eq!(link.get_chunks(), 4);
        link.set_chunks(4);
        assert_eq!(link.get_integer_property(PROPERTY_CHUNKS, 0), 4);
        link.set_chunks(0);
        assert!(link.get_property(PROPERTY_CHUNKS).is_none());

        assert_eq!(link.get_custom_speed_limit(), 0);
        link.set_custom_speed_limit(0);
        assert!(link.get_property(PROPERTY_SPEEDLIMIT).is_none());
        link.set_custom_speed_limit(-10);
        assert_eq!(link.get_custom_speed_limit(), 1);
        link.set_custom_speed_limit(2048);
        assert_eq!(link.get_custom_speed_limit(), 2048);
        link.set_custom_speed_limit(0);
        assert!(link.get_property(PROPERTY_SPEEDLIMIT).is_none());

        assert_eq!(link.get_origin_url(), None);
        assert!(link.set_origin_url(Some("https://origin.example/")));
        assert_eq!(link.get_origin_url(), Some("https://origin.example/"));
        assert!(!link.set_origin_url(Some("https://origin.example/")));
        assert!(link.set_origin_url(Some("")));
        assert_eq!(link.get_origin_url(), None);

        link.set_referrer_url("https://ref.example/");
        assert_eq!(link.get_referrer_url(), Some("https://ref.example/"));
        assert_eq!(
            link.get_string_property(URL_REFERRER, None).as_deref(),
            Some("https://ref.example/")
        );
        link.set_referrer_url("");
        assert_eq!(link.get_referrer_url(), None);

        assert_eq!(link.get_internal_tmp_filename(), None);
        assert_eq!(link.get_internal_tmp_filename_append(), None);
        assert!(link.set_internal_tmp_filename_append(Some(".mp3.tmp")));
        assert_eq!(link.get_internal_tmp_filename_append(), Some(".mp3.tmp"));
        assert!(!link.set_internal_tmp_filename_append(Some(".mp3.tmp")));
        assert!(link.set_internal_tmp_filename_append(Some("")));
        assert_eq!(link.get_internal_tmp_filename_append(), None);
        assert!(link.set_internal_tmp_filename(Some("full.tmp")));
        assert_eq!(link.get_internal_tmp_filename(), Some("full.tmp"));
        assert!(link.set_internal_tmp_filename(None));
        assert_eq!(link.get_internal_tmp_filename(), None);

        assert_eq!(link.get_comment(), None);
        assert!(link.set_comment(Some("hello")));
        assert_eq!(link.get_comment(), Some("hello"));
        assert!(link.set_comment(Some("")));
        assert_eq!(link.get_comment(), None);
        assert!(!link.set_comment(None));

        assert_eq!(link.get_download_password(), None);
        assert!(!link.is_password_protected());
        link.set_download_password(None, Some(false));
        assert_eq!(link.get_download_password(), None);
        link.set_download_password(Some("pw"), Some(true));
        assert_eq!(link.get_download_password(), Some("pw"));
        assert!(link.is_password_protected());
        // 相同密码提前返回，不会改动保护标记。
        link.set_download_password(Some("pw"), Some(false));
        assert!(link.is_password_protected());
        // 传入空串但旧密码非空：删除密码，不传 isPasswordProtected 时保留保护标记。
        link.set_download_password(Some(""), None);
        assert_eq!(link.get_download_password(), None);
        assert!(link.is_password_protected());
        // 双方都为空（null/空串）时提前返回，不改保护标记。
        link.set_download_password(None, Some(false));
        assert!(link.is_password_protected());
        link.set_download_password(Some("pw2"), Some(false));
        link.set_download_password(None, Some(false));
        assert_eq!(link.get_download_password(), None);
        assert!(!link.is_password_protected());

        assert_eq!(link.get_mirror_id(), -1);
        assert!(!link.set_mirror_id(0));
        assert!(link.set_mirror_id(7));
        assert_eq!(link.get_mirror_id(), 7);
        assert!(link.set_mirror_id(-1));
        assert_eq!(link.get_mirror_id(), -1);

        assert!(link.is_enabled());
        link.set_enabled(false);
        assert!(!link.is_enabled());
        link.set_created(42);
        assert_eq!(link.get_created(), 42);
    }

    #[test]
    fn handle_account_exception_maps_plugin_and_network_failures() {
        struct ExceptionPlugin {
            base: DummyPlugin,
            validated: usize,
            invalidated: usize,
        }
        impl HostPlugin for ExceptionPlugin {
            fn descriptor(&self) -> &HostPluginDescriptor {
                &self.base.descriptor
            }
            fn request_file_information(
                &self,
                _link: &mut DownloadLink,
            ) -> Result<AvailableStatus, PluginException> {
                Ok(AvailableStatus::True)
            }
            fn handle_free(&self, _link: &mut DownloadLink) -> Result<(), PluginException> {
                Ok(())
            }
            fn reset_download_link(&mut self, _link: &mut DownloadLink) {}
            fn validate_last_challenge_response(&mut self) {
                self.validated += 1;
            }
            fn invalidate_last_challenge_response(&mut self) {
                self.invalidated += 1;
            }
        }
        let make = || ExceptionPlugin {
            base: dummy(),
            validated: 0,
            invalidated: 0,
        };
        let now = 1_000_000i64;

        // NoGateWay：补建 AccountInfo，5 分钟临时禁用，不触碰挑战状态。
        let mut plugin = make();
        let mut account = Account::new("user", "pass");
        let info =
            plugin.handle_account_exception(&mut account, &AccountExceptionKind::NoGateway, now);
        assert!(account.get_account_info().is_some());
        // 新建 AccountInfo 的原始 trafficLeft=-1，getTrafficLeft 按 Math.max(0, x) 返回 0。
        assert_eq!(info.get_traffic_left(), 0);
        assert_eq!(account.get_error(), Some(AccountError::TempDisabled));
        assert_eq!(account.get_error_string(), Some("No gateway available"));
        assert_eq!(account.get_tmp_disabled_timeout(), now + 5 * 60 * 1000);
        assert_eq!((plugin.validated, plugin.invalidated), (0, 0));

        // CAPTCHA：invalidate 钩子 + 1 小时临时禁用，消息为空使用默认文案。
        let mut account = Account::new("user", "pass");
        let captcha = AccountExceptionKind::Plugin {
            status: link_status::ERROR_CAPTCHA,
            message: None,
            value: -1,
            unavailable_timeout_ms: None,
        };
        plugin.handle_account_exception(&mut account, &captcha, now);
        assert_eq!(account.get_error(), Some(AccountError::TempDisabled));
        assert_eq!(account.get_error_string(), Some("Captcha required"));
        assert_eq!(account.get_tmp_disabled_timeout(), now + 60 * 60 * 1000);
        assert_eq!((plugin.validated, plugin.invalidated), (0, 1));

        // PREMIUM + VALUE_ID_PREMIUM_TEMP_DISABLE：按流量/无限流量选择默认文案。
        let mut account = Account::new("user", "pass");
        let mut ai = AccountInfo::new();
        ai.set_traffic_left(0);
        account.set_account_info(Some(ai));
        let premium_temp = AccountExceptionKind::Plugin {
            status: link_status::ERROR_PREMIUM,
            message: None,
            value: VALUE_ID_PREMIUM_TEMP_DISABLE,
            unavailable_timeout_ms: Some(7_000),
        };
        plugin.handle_account_exception(&mut account, &premium_temp, now);
        assert_eq!(account.get_error(), Some(AccountError::TempDisabled));
        assert_eq!(account.get_error_string(), Some("Traffic reached"));
        assert_eq!(account.get_tmp_disabled_timeout(), now + 7_000);
        assert_eq!((plugin.validated, plugin.invalidated), (1, 1));

        let mut account = Account::new("user", "pass");
        let mut ai = AccountInfo::new();
        ai.set_unlimited_traffic();
        account.set_account_info(Some(ai));
        plugin.handle_account_exception(&mut account, &premium_temp, now);
        assert_eq!(account.get_error_string(), Some("Account uncheckable"));
        // 无论是否无限流量，TEMP_DISABLE 的超时都取 unavailable_timeout_ms。
        assert_eq!(account.get_tmp_disabled_timeout(), now + 7_000);
        assert_eq!((plugin.validated, plugin.invalidated), (2, 1));

        // PREMIUM 其它值：账号 Invalid，清掉临时禁用超时。
        let mut account = Account::new("user", "pass");
        let premium_invalid = AccountExceptionKind::Plugin {
            status: link_status::ERROR_PREMIUM,
            message: Some("wrong password".to_string()),
            value: VALUE_ID_PREMIUM_DISABLE,
            unavailable_timeout_ms: None,
        };
        plugin.handle_account_exception(&mut account, &premium_invalid, now);
        assert_eq!(account.get_error(), Some(AccountError::Invalid));
        assert_eq!(account.get_error_string(), Some("wrong password"));
        assert_eq!(account.get_tmp_disabled_timeout(), -1);
        assert_eq!((plugin.validated, plugin.invalidated), (3, 1));

        // PLUGIN_DEFECT / 默认状态 / NullPointer。
        for (status, expected_msg) in [
            (link_status::ERROR_PLUGIN_DEFECT, "Plugin defect"),
            (link_status::ERROR_RETRY, "Account uncheckable"),
        ] {
            let mut account = Account::new("user", "pass");
            let kind = AccountExceptionKind::Plugin {
                status,
                message: None,
                value: -1,
                unavailable_timeout_ms: None,
            };
            plugin.handle_account_exception(&mut account, &kind, now);
            assert_eq!(account.get_error(), Some(AccountError::TempDisabled));
            assert_eq!(account.get_error_string(), Some(expected_msg));
            assert_eq!(account.get_tmp_disabled_timeout(), now + 60 * 60 * 1000);
        }
        let mut account = Account::new("user", "pass");
        plugin.handle_account_exception(&mut account, &AccountExceptionKind::NullPointer, now);
        assert_eq!(account.get_error_string(), Some("Plugin defect"));

        // 其它网络异常。
        let mut account = Account::new("user", "pass");
        plugin.handle_account_exception(&mut account, &AccountExceptionKind::Offline, now);
        assert_eq!(account.get_error_string(), Some("No Internet Connection"));
        assert_eq!(account.get_tmp_disabled_timeout(), now + 5 * 60 * 1000);
        let mut account = Account::new("user", "pass");
        plugin.handle_account_exception(&mut account, &AccountExceptionKind::DnsIssues, now);
        assert_eq!(account.get_error_string(), Some("DNS issues"));
        let mut account = Account::new("user", "pass");
        plugin.handle_account_exception(
            &mut account,
            &AccountExceptionKind::Other {
                message: Some("custom failure".to_string()),
            },
            now,
        );
        assert_eq!(account.get_error_string(), Some("custom failure"));
        assert_eq!(account.get_tmp_disabled_timeout(), now + 60 * 60 * 1000);

        // from_plugin_exception 映射 value/消息/timeout。
        let mut exc = PluginException::with_value(
            link_status::ERROR_PREMIUM,
            Some("busy"),
            VALUE_ID_PREMIUM_TEMP_DISABLE,
        );
        exc.reason = Some("ignored".to_string());
        let kind = AccountExceptionKind::from_plugin_exception(&exc, Some(1234));
        assert_eq!(
            kind,
            AccountExceptionKind::Plugin {
                status: link_status::ERROR_PREMIUM,
                message: Some("busy".to_string()),
                value: VALUE_ID_PREMIUM_TEMP_DISABLE,
                unavailable_timeout_ms: Some(1234),
            }
        );
    }

    #[test]
    fn custom_extension_and_custom_filename_properties_follow_upstream() {
        let mut link = DownloadLink::new("unknownFileName", "https://example.com/a", "example.com");
        assert_eq!(
            link.replace_custom_extension(Some("video.bin")),
            Some("video.bin".to_string())
        );
        assert_eq!(link.replace_custom_extension(None), None);

        link.set_custom_extension(Some("mkv"));
        assert_eq!(link.get_custom_extension(), Some("mkv"));
        assert_eq!(
            link.replace_custom_extension(Some("video.bin")),
            Some("video.mkv".to_string())
        );
        assert_eq!(
            link.replace_custom_extension(Some("video")),
            Some("video.mkv".to_string())
        );
        assert_eq!(
            link.replace_custom_extension(Some("a.b.c")),
            Some("a.b.mkv".to_string())
        );
        assert_eq!(
            link.replace_custom_extension(Some(".hidden")),
            Some(".mkv".to_string())
        );
        link.set_custom_extension(None);
        assert_eq!(link.get_custom_extension(), None);

        assert_eq!(link.get_final_file_name(), None);
        link.set_final_file_name("official.mp4");
        assert_eq!(link.get_final_file_name(), Some("official.mp4"));
        assert_eq!(
            link.get_property(PROPERTY_FINALFILENAME),
            Some(&PropertyValue::Str("official.mp4".to_string()))
        );
        assert!(link.clear_final_file_name());
        assert_eq!(link.get_final_file_name(), None);
        assert!(!link.clear_final_file_name());

        assert_eq!(link.get_forced_file_name(), None);
        link.set_property(
            PROPERTY_FORCEDFILENAME,
            PropertyValue::Str("forced.mp4".to_string()),
        );
        assert_eq!(link.get_forced_file_name(), Some("forced.mp4"));

        link.set_property(
            PROPERTY_PWLIST,
            PropertyValue::Str("single-pass".to_string()),
        );
        assert_eq!(
            link.get_source_plugin_password_list(),
            Some(vec!["single-pass".to_string()])
        );
        link.set_property(PROPERTY_PWLIST, PropertyValue::Str(String::new()));
        assert_eq!(link.get_source_plugin_password_list(), None);
        link.set_property(PROPERTY_PWLIST, PropertyValue::StrList(vec![]));
        assert_eq!(link.get_source_plugin_password_list(), None);
        let passwords = vec!["one".to_string(), "two".to_string()];
        link.set_source_plugin_password_list(Some(&passwords));
        assert_eq!(link.get_source_plugin_password_list(), Some(passwords));
        link.set_source_plugin_password_list(Some(&[]));
        assert_eq!(link.get_source_plugin_password_list(), None);
    }

    #[test]
    fn set_plugin_pattern_matcher_keeps_link_id_and_migrates_when_empty() {
        struct EmptyLinkIdPlugin {
            base: DummyPlugin,
        }
        impl HostPlugin for EmptyLinkIdPlugin {
            fn descriptor(&self) -> &HostPluginDescriptor {
                &self.base.descriptor
            }
            fn request_file_information(
                &self,
                _link: &mut DownloadLink,
            ) -> Result<AvailableStatus, PluginException> {
                Ok(AvailableStatus::True)
            }
            fn handle_free(&self, _link: &mut DownloadLink) -> Result<(), PluginException> {
                Ok(())
            }
            fn reset_download_link(&mut self, _link: &mut DownloadLink) {}
            fn get_link_id(&self, _link: &DownloadLink) -> String {
                String::new()
            }
            fn set_link_id(&self, link: &mut DownloadLink, link_id: Option<&str>) {
                match link_id {
                    Some(value) if !value.is_empty() => {
                        link.set_property(
                            PROPERTY_LINKDUPEID,
                            PropertyValue::Str(value.to_string()),
                        );
                    }
                    _ => {
                        link.remove_property(PROPERTY_LINKDUPEID);
                    }
                }
            }
        }
        let mut link = DownloadLink::new("file.bin", "https://example.com/old.bin", "example.com");
        // 相同值直接返回。
        link.set_plugin_pattern_matcher(None, Some("https://example.com/old.bin"));
        assert_eq!(
            link.get_plugin_pattern_matcher(),
            "https://example.com/old.bin"
        );

        // 默认无插件：previousLinkID 非空（退回 pattern），不写 LINKDUPEID。
        link.set_plugin_pattern_matcher(None, Some("https://example.com/new.bin"));
        assert_eq!(link.get_url_download(), "https://example.com/new.bin");
        assert_eq!(link.get_set_link_id(), None);

        // 插件返回空 linkID（语义等同 null）：迁移旧 pattern 到 LINKDUPEID。
        let plugin = EmptyLinkIdPlugin { base: dummy() };
        let mut link = DownloadLink::new("file.bin", "old://pattern", "example.com");
        link.set_plugin_pattern_matcher(Some(&plugin), Some("new://pattern"));
        assert_eq!(link.get_plugin_pattern_matcher(), "new://pattern");
        assert_eq!(link.get_set_link_id(), Some("old://pattern".to_string()));

        // None 清空 pattern（上游 null 分支），不改已有 linkID。
        let mut link = DownloadLink::new("file.bin", "keep://pattern", "example.com");
        link.set_link_id_with(None, Some("fixed-id"));
        link.set_plugin_pattern_matcher(None, None);
        assert_eq!(link.get_plugin_pattern_matcher(), "");
        assert_eq!(link.get_set_link_id(), Some("fixed-id".to_string()));
    }

    #[test]
    fn conditional_skip_reason_participates_in_reset_and_resume() {
        use super::super::waiting_skip_reason::WaitingCause;
        let mut link = DownloadLink::new("clip.mp4", "https://example.com/clip.mp4", "example.com");
        assert_eq!(link.get_conditional_skip_reason(), None);
        let reason = WaitingSkipReason::with_timeout_timestamp(WaitingCause::RetryIn, 5_000, None);
        let reason_value: LinkConditionalSkipReason = reason.clone().into();
        assert_eq!(
            link.set_conditional_skip_reason(Some(reason.clone().into())),
            None
        );
        assert_eq!(link.get_conditional_skip_reason(), Some(&reason_value));
        let mut plugins: Vec<&mut dyn HostPlugin> = Vec::new();
        link.resume(&mut plugins);
        assert_eq!(link.get_conditional_skip_reason(), None);

        link.set_conditional_skip_reason(Some(reason.clone().into()));
        assert_eq!(
            link.set_conditional_skip_reason(None),
            Some(reason_value.clone())
        );
        link.set_conditional_skip_reason(Some(reason.into()));
        link.reset(&mut plugins);
        assert_eq!(link.get_conditional_skip_reason(), None);
    }

    #[test]
    fn history_entries_keep_upstream_trim_order_and_latest_entry() {
        let mut link = DownloadLink::new("clip.mp4", "https://example.com/clip.mp4", "example.com");
        assert!(link.get_history().is_empty());
        assert_eq!(link.get_latest_history_entry(), None);
        link.add_history_entry(None);
        assert!(link.get_history().is_empty());

        link.add_history_entry_with_limit(Some(HistoryEntry::new_running_at(1)), 0);
        assert!(link.get_history().is_empty());

        for ts in 0..12 {
            link.add_history_entry_with_limit(Some(HistoryEntry::new_running_at(ts)), 10);
        }
        let history = link.get_history();
        assert_eq!(history.len(), 11);
        assert_eq!(history.first().unwrap().get_create_time(), 1);
        assert_eq!(
            link.get_latest_history_entry().unwrap().get_create_time(),
            11
        );
        link.clear_history();
        assert!(link.get_history().is_empty());

        for ts in 0..12 {
            link.add_history_entry(Some(HistoryEntry::new_running_at(ts)));
        }
        let history = link.get_history();
        assert_eq!(history.len(), 11);
        assert_eq!(history.first().unwrap().get_create_time(), 1);
        assert_eq!(history.last().unwrap().get_create_time(), 11);
    }

    #[test]
    fn mime_hint_is_stored_and_used_by_link_info_cache() {
        let mut link = DownloadLink::new(
            "blob.unknownpart",
            "https://example.com/blob",
            "example.com",
        );
        // 先用无 hint 缓存空扩展名分组。
        assert_eq!(
            link.get_link_info()
                .unwrap()
                .get_extension()
                .unwrap()
                .name(),
            ""
        );
        assert!(link.get_set_link_info().is_some());

        link.set_property(PROPERTY_MIME_HINT, PropertyValue::Str("MP4".into()));
        assert_eq!(link.get_mime_hint(), Some("MP4"));
        // 直接改属性不会清 linkInfo 缓存（上游缓存同样只随缓存失效时机清）。
        link.set_name("blob.unknownpart2");
        assert!(link.get_set_link_info().is_none());
        let info = link.get_link_info().unwrap().clone();
        assert_eq!(
            info.get_extension().unwrap().get_source().unwrap().group,
            super::super::filetype::FiletypeGroup::Video
        );
        // setMimeHint(null) 删除属性。
        link.set_mime_hint(None);
        assert_eq!(link.get_mime_hint(), None);
        let ext = super::super::link_info::LinkInfo::get_link_info(Some("fake.mp4"))
            .unwrap()
            .get_extension()
            .unwrap()
            .clone();
        link.set_mime_hint(Some(&ext));
        assert_eq!(link.get_mime_hint(), Some("mp4"));
    }

    #[test]
    fn link_info_cache_tracks_display_name_and_archive_flag() {
        let mut link = DownloadLink::new(
            "archive.part01.rar",
            "https://example.com/a.rar",
            "example.com",
        );
        assert_eq!(link.get_set_link_info(), None);
        let info = link.get_link_info().unwrap().clone();
        assert_eq!(info.get_part_num(), 1);
        assert!(info.get_extension().unwrap().is_archive_group());
        assert_eq!(link.get_set_link_info(), Some(&info));

        // 未知扩展名 + FALSE 保留 FALSE；归档扩展名 + FALSE 归为 null。
        link.set_part_of_an_archive(Some(false));
        assert_eq!(link.is_part_of_an_archive(), None);
        link.set_name("note.xyz");
        assert_eq!(link.get_set_link_info(), None);
        link.set_part_of_an_archive(Some(false));
        assert_eq!(link.is_part_of_an_archive(), Some(false));
        // 无扩展名时 setPartOfAnArchive(false) 直接忽略。
        link.set_part_of_an_archive(Some(true));
        link.set_part_of_an_archive(Some(false));
        assert_eq!(link.is_part_of_an_archive(), Some(false));
        link.set_name("README");
        assert_eq!(link.get_set_link_info(), None);
        link.set_part_of_an_archive(Some(false));
        assert_eq!(link.is_part_of_an_archive(), Some(false));
    }

    #[test]
    fn archive_id_toggles_part_of_an_archive_flag() {
        let mut link = DownloadLink::new("archive.rar", "https://example.com/a.rar", "example.com");
        assert_eq!(link.get_archive_id(), None);
        link.set_archive_id(Some("abc"));
        assert_eq!(link.get_archive_id(), Some("abc"));
        assert_eq!(link.is_part_of_an_archive(), Some(true));
        link.set_part_of_an_archive(None);
        link.set_archive_id(Some("abc"));
        assert_eq!(link.is_part_of_an_archive(), Some(true));
        link.set_archive_id(Some("def"));
        assert_eq!(link.get_archive_id(), Some("def"));
        link.set_archive_id(Some(""));
        assert_eq!(link.get_archive_id(), None);
        assert_eq!(link.is_part_of_an_archive(), None);
        link.set_archive_id(None);
        assert_eq!(link.get_archive_id(), None);
    }

    #[test]
    fn priority_enum_uses_priority2_property_and_defaults_cleanly() {
        let mut link = DownloadLink::new("clip.mp4", "https://example.com/clip.mp4", "example.com");
        assert_eq!(link.get_priority_enum(), Priority::Default);
        assert!(link.set_priority_enum(Some(Priority::High)));
        assert_eq!(link.get_priority_enum(), Priority::High);
        assert_eq!(
            link.get_string_property("PRIORITY2", None).as_deref(),
            Some("HIGH")
        );
        assert!(!link.set_priority_enum(Some(Priority::High)));
        link.set_property("PRIORITY2", PropertyValue::Str("BOGUS".into()));
        assert_eq!(link.get_priority_enum(), Priority::Default);
        assert!(link.set_priority_enum(Some(Priority::Low)));
        assert_eq!(link.get_priority_enum(), Priority::Low);
        assert!(link.set_priority_enum(None));
        assert_eq!(link.get_priority_enum(), Priority::Default);
        assert_eq!(link.get_string_property("PRIORITY2", None), None);
    }

    #[test]
    fn generic_variants_round_trip_and_update_link_id() {
        use super::super::link_variant::GenericVariants;
        let mut link = DownloadLink::new("clip.mp4", "https://example.com/clip.mp4", "example.com");
        assert_eq!(link.get_variants(), None);
        assert_eq!(link.get_variant(), None);

        let variants = [GenericVariants::Original, GenericVariants::DemuxMp3];
        link.set_variants(&variants);
        assert_eq!(
            link.get_string_property("VARIANTS", None).as_deref(),
            Some("[\"ORIGINAL\",\"DEMUX_MP3\"]")
        );
        assert_eq!(link.get_variants(), Some(variants.to_vec()));

        // 无效 JSON（新链接尚无临时缓存）：返回 None，不写缓存。
        let mut invalid =
            DownloadLink::new("clip.mp4", "https://example.com/clip.mp4", "example.com");
        invalid.set_property("VARIANTS", PropertyValue::Str("not-json".into()));
        assert_eq!(invalid.get_variants(), None);

        link.set_variants(&variants);
        link.set_variant(GenericVariants::DemuxMp3, None);
        assert_eq!(link.get_variant(), Some(GenericVariants::DemuxMp3));
        assert!(link.has_variant_support());
        assert_eq!(
            link.get_string_property(super::PROPERTY_ORG_LINK_ID, None)
                .as_deref(),
            Some("https://example.com/clip.mp4")
        );
        assert_eq!(
            link.get_link_id_with(None),
            "https://example.com/clip.mp4_DEMUX_MP3"
        );
        // 再切到其它变体使用保留的 ORG_LINKID 作为基址。
        link.set_variant(GenericVariants::DemuxM4a, None);
        assert_eq!(
            link.get_link_id_with(None),
            "https://example.com/clip.mp4_DEMUX_M4A"
        );
        // ORIGINAL 恢复 ORG_LINKID。
        link.set_variant(GenericVariants::Original, None);
        assert_eq!(link.get_link_id_with(None), "https://example.com/clip.mp4");
        // 已是同一 ID 时不重复处理。
        link.set_property("VARIANT", PropertyValue::Str("DEMUX_M4A".into()));
        link.set_variant(GenericVariants::DemuxM4a, None);
        assert_eq!(link.get_link_id_with(None), "https://example.com/clip.mp4");

        // 有默认插件时委托插件 setLinkID(DownloadLink, LinkVariant)。
        struct VariantPlugin {
            descriptor: HostPluginDescriptor,
        }
        impl HostPlugin for VariantPlugin {
            fn descriptor(&self) -> &HostPluginDescriptor {
                &self.descriptor
            }
            fn request_file_information(
                &self,
                _link: &mut DownloadLink,
            ) -> Result<AvailableStatus, PluginException> {
                Ok(AvailableStatus::True)
            }
            fn handle_free(&self, _link: &mut DownloadLink) -> Result<(), PluginException> {
                Ok(())
            }
            fn reset_download_link(&mut self, _link: &mut DownloadLink) {}
            fn set_link_id_variant(&self, link: &mut DownloadLink, variant: GenericVariants) {
                link.set_property(
                    PROPERTY_LINKDUPEID,
                    PropertyValue::Str(format!("custom-{}", variant.as_str())),
                );
            }
        }
        let plugin = VariantPlugin {
            descriptor: HostPluginDescriptor {
                names: vec!["example.com".into()],
                urls: vec![r"https?://example\.com/.*".into()],
                interface_version: HOST_PLUGIN_INTERFACE_VERSION,
                revision: "1".into(),
            },
        };
        link.set_property("VARIANT", PropertyValue::Str("ORIGINAL".into()));
        link.set_variant(GenericVariants::DemuxMp3, Some(&plugin));
        assert_eq!(
            link.get_string_property(PROPERTY_LINKDUPEID, None)
                .as_deref(),
            Some("custom-DEMUX_MP3")
        );
        assert_eq!(link.get_variant(), Some(GenericVariants::DemuxMp3));
    }

    #[test]
    fn reset_clears_link_info_and_extraction_status() {
        let mut link = DownloadLink::new("archive.rar", "https://example.com/a.rar", "example.com");
        let _ = link.get_link_info();
        assert!(link.get_set_link_info().is_some());
        link.set_extraction_status(Some(ExtractionStatus::Successful));
        assert_eq!(
            link.get_extraction_status(),
            Some(ExtractionStatus::Successful)
        );
        let mut plugins: Vec<&mut dyn HostPlugin> = Vec::new();
        link.reset(&mut plugins);
        assert!(link.get_set_link_info().is_none());
        assert_eq!(link.get_extraction_status(), None);
    }

    #[test]
    fn plugin_generic_variants_and_active_variant_selection() {
        use super::super::link_variant::GenericVariants;
        struct VariantPlugin {
            descriptor: HostPluginDescriptor,
            converts: Option<Vec<String>>,
        }
        impl HostPlugin for VariantPlugin {
            fn descriptor(&self) -> &HostPluginDescriptor {
                &self.descriptor
            }
            fn request_file_information(
                &self,
                _link: &mut DownloadLink,
            ) -> Result<AvailableStatus, PluginException> {
                Ok(AvailableStatus::True)
            }
            fn handle_free(&self, _link: &mut DownloadLink) -> Result<(), PluginException> {
                Ok(())
            }
            fn reset_download_link(&mut self, _link: &mut DownloadLink) {}
            fn get_convert_to_list(&self, _link: &DownloadLink) -> Option<Vec<String>> {
                self.converts.clone()
            }
        }
        let descriptor = HostPluginDescriptor {
            names: vec!["example.com".into()],
            urls: vec![r"https?://example\.com/.*".into()],
            interface_version: HOST_PLUGIN_INTERFACE_VERSION,
            revision: "1".into(),
        };

        // 无 converts：视频扩展名（大写也可）返回 DEMUX_GENERIC_AUDIO。
        let plain = VariantPlugin {
            descriptor: descriptor.clone(),
            converts: None,
        };
        let mut link = DownloadLink::new("clip.MP4", "https://example.com/clip.mp4", "example.com");
        assert_eq!(
            plain.get_generic_variants(&link),
            Some(vec![GenericVariants::DemuxGenericAudio])
        );
        let text = DownloadLink::new("note.txt", "https://example.com/note.txt", "example.com");
        assert_eq!(plain.get_generic_variants(&text), None);

        // converts 含非法值：只剩 ORIGINAL，不返回也不走视频兜底。
        let invalid = VariantPlugin {
            descriptor: descriptor.clone(),
            converts: Some(vec!["BOGUS".into()]),
        };
        assert_eq!(invalid.get_generic_variants(&link), None);

        let with_converts = VariantPlugin {
            descriptor,
            converts: Some(vec!["DEMUX_MP3".into(), "BAD".into(), "DEMUX_M4A".into()]),
        };
        assert_eq!(
            with_converts.get_generic_variants(&link),
            Some(vec![
                GenericVariants::Original,
                GenericVariants::DemuxMp3,
                GenericVariants::DemuxM4a
            ])
        );

        let variants = [
            GenericVariants::Original,
            GenericVariants::DemuxMp3,
            GenericVariants::DemuxM4a,
        ];
        link.set_variants(&variants);
        assert!(with_converts.has_variant_to_choose_from(&mut link));
        with_converts.set_active_variant_by_link(&mut link, GenericVariants::DemuxMp3);
        assert_eq!(
            with_converts.get_active_variant_by_link(&mut link),
            Some(GenericVariants::DemuxMp3)
        );
        assert_eq!(link.get_custom_extension(), Some("mp3"));
        assert_eq!(
            link.get_link_id_with(None),
            "https://example.com/clip.mp4_DEMUX_MP3"
        );
        with_converts.set_active_variant_by_link(&mut link, GenericVariants::Original);
        assert_eq!(link.get_custom_extension(), None);
        assert_eq!(link.get_link_id_with(None), "https://example.com/clip.mp4");
        link.set_variants(&[]);
        assert!(!with_converts.has_variant_to_choose_from(&mut link));
    }

    #[test]
    fn set_properties_preserves_default_protected_keys_unless_overridden() {
        let mut link = DownloadLink::new("clip.mp4", "https://example.com/clip.mp4", "example.com");
        link.set_property(PROPERTY_COMMENT, PropertyValue::Str("keep me".into()));
        link.set_property(PROPERTY_PASS, PropertyValue::Str("secret".into()));
        link.set_property(PROPERTY_JOB_ID, PropertyValue::Int(7));
        link.set_property("OLD", PropertyValue::Str("drop".into()));

        let mut incoming = HashMap::new();
        incoming.insert(
            PROPERTY_COMMENT.to_string(),
            PropertyValue::Str("replace".into()),
        );
        incoming.insert("NEW".to_string(), PropertyValue::Str("fresh".into()));
        link.set_properties(incoming);
        // 保护键 COMMENT/PASS/JOB_ID 保留旧值；未保护 OLD 被整表替换移除；NEW 写入。
        assert_eq!(
            link.get_string_property(PROPERTY_COMMENT, None).as_deref(),
            Some("keep me")
        );
        assert_eq!(
            link.get_string_property(PROPERTY_PASS, None).as_deref(),
            Some("secret")
        );
        assert_eq!(link.get_job_id(), 7);
        assert_eq!(link.get_property("OLD"), None);
        assert_eq!(
            link.get_string_property("NEW", None).as_deref(),
            Some("fresh")
        );

        // 显式空保护列表：不保护任何键，整表替换。
        let mut incoming = HashMap::new();
        incoming.insert("NEW2".to_string(), PropertyValue::Str("only".into()));
        link.set_properties_with_do_not_change(incoming, Some(&[]));
        assert_eq!(link.get_string_property(PROPERTY_COMMENT, None), None);
        assert_eq!(
            link.get_string_property("NEW2", None).as_deref(),
            Some("only")
        );
        assert_eq!(link.get_property("NEW"), None);

        // 旧表为空直接替换。
        let mut empty = DownloadLink::new("x.mp4", "https://example.com/x.mp4", "example.com");
        let mut incoming = HashMap::new();
        incoming.insert("A".to_string(), PropertyValue::Bool(true));
        empty.set_properties(incoming);
        assert_eq!(empty.get_boolean_property("A", false), true);

        // 显式只保护 JOB_ID，PASS 不再保留。
        let mut link = DownloadLink::new("clip.mp4", "https://example.com/clip.mp4", "example.com");
        link.set_property(PROPERTY_JOB_ID, PropertyValue::Int(9));
        link.set_property(PROPERTY_PASS, PropertyValue::Str("old".into()));
        let mut incoming = HashMap::new();
        incoming.insert(PROPERTY_PASS.to_string(), PropertyValue::Str("new".into()));
        link.set_properties_with_do_not_change(incoming, Some(&[PROPERTY_JOB_ID]));
        assert_eq!(link.get_job_id(), 9);
        assert_eq!(
            link.get_string_property(PROPERTY_PASS, None).as_deref(),
            Some("new")
        );
        assert_eq!(DEFAULT_DO_NOT_CHANGE_EXISTING_KEYS.len(), 13);
    }

    #[test]
    fn skip_reason_is_cleared_by_reset_and_resume() {
        let mut link = DownloadLink::new("clip.mp4", "https://example.com/clip.mp4", "example.com");
        assert!(!link.is_skipped());
        assert_eq!(link.set_skip_reason(Some(SkipReason::Captcha)), None);
        assert_eq!(link.get_skip_reason(), Some(SkipReason::Captcha));
        assert!(link.is_skipped());
        assert_eq!(
            link.set_skip_reason(Some(SkipReason::DiskFull)),
            Some(SkipReason::Captcha)
        );
        link.set_available_status(AvailableStatus::Unchecked);
        link.set_enabled(false);

        let mut plugins: Vec<&mut dyn HostPlugin> = Vec::new();
        link.resume(&mut plugins);
        assert_eq!(link.get_skip_reason(), None);
        assert!(!link.is_skipped());
        assert!(link.is_enabled());

        link.set_skip_reason(Some(SkipReason::FileExists));
        link.reset(&mut plugins);
        assert_eq!(link.get_skip_reason(), None);
        assert!(!link.is_skipped());
    }

    #[test]
    fn final_link_state_controls_finished_flags_and_availability() {
        let mut link = DownloadLink::new("clip.mp4", "https://example.com/clip.mp4", "example.com");
        assert_eq!(link.get_final_link_state(), None);
        link.set_property(
            PROPERTY_CUSTOM_MESSAGE,
            PropertyValue::Str("custom failure".to_string()),
        );
        link.set_download_size(1000);
        link.set_download_current(400);
        link.set_chunks_progress(Some(vec![1, 2]));
        link.set_resumeable(true);
        link.set_finished_date(1234);
        let old = link.set_final_link_state(Some(FinalLinkState::Finished));
        assert_eq!(old, None);
        assert!(!link.is_resumeable());
        assert_eq!(link.get_chunks_progress(), None);
        // 已完成不改 finishedDate。
        assert_eq!(link.get_finished_date(), 1234);
        assert_eq!(link.get_custom_message(), None);

        // 相同状态直接返回旧值，不重复清状态。
        link.set_finished_date(888);
        assert_eq!(
            link.set_final_link_state(Some(FinalLinkState::Finished)),
            Some(FinalLinkState::Finished)
        );
        assert_eq!(link.get_finished_date(), 888);

        // 未完成状态会清 finishedDate；FAILED_FATAL 保留自定义消息。
        link.set_property(
            PROPERTY_CUSTOM_MESSAGE,
            PropertyValue::Str("fatal detail".to_string()),
        );
        link.set_final_link_state(Some(FinalLinkState::FailedFatal));
        assert_eq!(link.get_finished_date(), -1);
        assert_eq!(link.get_custom_message(), Some("fatal detail"));
        link.set_final_link_state(Some(FinalLinkState::Failed));
        assert_eq!(link.get_custom_message(), None);

        // True 只清除 OFFLINE，不覆盖其它 final 状态。
        link.set_available_status(AvailableStatus::True);
        assert_eq!(link.get_final_link_state(), Some(FinalLinkState::Failed));
        link.set_final_link_state(None);
        // OFFLINE 联动 availableStatus=False；True 时再把 OFFLINE 清回 null。
        link.set_final_link_state(Some(FinalLinkState::Offline));
        assert_eq!(link.get_available_status(), AvailableStatus::False);
        link.set_available(true);
        assert_eq!(link.get_available_status(), AvailableStatus::True);
        assert_eq!(link.get_final_link_state(), None);

        // setAvailableStatus(FALSE) 在 final 为空时自动写 OFFLINE。
        link.set_available(false);
        assert_eq!(link.get_final_link_state(), Some(FinalLinkState::Offline));
        // 已存在非空 final 时 FALSE 不覆盖。
        link.set_final_link_state(Some(FinalLinkState::Offline));
        link.set_available_status(AvailableStatus::Unchecked);
        link.set_final_link_state(Some(FinalLinkState::Failed));
        link.set_available(false);
        assert_eq!(link.get_final_link_state(), Some(FinalLinkState::Failed));

        link.set_chunks_progress(Some(vec![3]));
        link.set_final_link_state_unsafe(Some(FinalLinkState::FailedWhirlpool));
        assert_eq!(link.get_chunks_progress(), None);
        assert_eq!(
            link.get_final_link_state(),
            Some(FinalLinkState::FailedWhirlpool)
        );
    }

    #[test]
    fn variant_support_flags_and_job_id_match_upstream() {
        let mut link = DownloadLink::new("clip.mp4", "https://example.com/clip.mp4", "example.com");
        assert_eq!(link.get_job_id(), -1);
        link.set_property(PROPERTY_JOB_ID, PropertyValue::Int(4242));
        assert_eq!(link.get_job_id(), 4242);

        assert!(!link.has_variant_support());
        assert!(!link.set_variant_support(false));
        assert!(link.set_variant_support(true));
        assert!(link.has_variant_support());
        assert!(!link.set_variant_support(true));
        assert!(link.set_variant_support(false));
        assert!(!link.has_variant_support());

        assert!(!link.has_generic_variant_support());
        link.set_property(PROPERTY_GENERIC_VARIANTS, PropertyValue::Bool(true));
        assert!(link.has_generic_variant_support());
        assert!(link.is_generic_variant_support());
        link.set_generic_variant_support(false);
        assert!(link.has_generic_variant_support());
    }

    #[test]
    fn url_protection_and_extraction_status_state_machine_matches_upstream() {
        let mut link = DownloadLink::new("clip.mp4", "https://example.com/clip.mp4", "example.com");
        assert_eq!(link.get_url_protection(), UrlProtection::Unset);
        assert!(!link.set_url_protection(None));
        assert!(link.set_url_protection(Some(UrlProtection::ProtectedContainer)));
        assert_eq!(link.get_url_protection(), UrlProtection::ProtectedContainer);
        assert!(!link.set_url_protection(Some(UrlProtection::ProtectedContainer)));
        UrlProtection::ProtectedDecrypter.set_to_one(&mut link);
        assert_eq!(link.get_url_protection(), UrlProtection::ProtectedDecrypter);
        assert!(link.set_url_protection(None));
        assert_eq!(link.get_url_protection(), UrlProtection::Unset);
        assert!(!link.set_url_protection(None));

        assert_eq!(link.get_extraction_status(), None);
        // 缓存为 NA 后直接返回 None，不覆盖字段行为与上游一致。
        link.set_property(
            PROPERTY_EXTRACTION_STATUS,
            PropertyValue::Str("IDLE".to_string()),
        );
        assert_eq!(link.get_extraction_status(), None);
        let mut fresh =
            DownloadLink::new("clip.mp4", "https://example.com/clip.mp4", "example.com");
        fresh.set_property(
            PROPERTY_EXTRACTION_STATUS,
            PropertyValue::Str("ERROR_CRC".to_string()),
        );
        assert_eq!(
            fresh.get_extraction_status(),
            Some(ExtractionStatus::ErrorCrc)
        );
        let mut running =
            DownloadLink::new("clip.mp4", "https://example.com/clip.mp4", "example.com");
        running.set_property(
            PROPERTY_EXTRACTION_STATUS,
            PropertyValue::Str("RUNNING".to_string()),
        );
        assert_eq!(running.get_extraction_status(), None);
        // getExtractionStatus 已把 RUNNING 缓存成 NA，因此再 set NA 视为相同值直接返回。
        assert!(!running.set_extraction_status(Some(ExtractionStatus::Na)));
        assert_eq!(
            running.get_property(PROPERTY_EXTRACTION_STATUS),
            Some(&PropertyValue::Str("RUNNING".to_string()))
        );
        assert!(running.set_extraction_status(Some(ExtractionStatus::Successful)));
        assert_eq!(
            running.get_property(PROPERTY_EXTRACTION_STATUS),
            Some(&PropertyValue::Str("SUCCESSFUL".to_string()))
        );
        assert!(running.set_extraction_status(None));
        assert_eq!(running.get_property(PROPERTY_EXTRACTION_STATUS), None);
        assert!(!running.set_extraction_status(None));
        // 未读取缓存时直接 set NA：删除已有属性。
        let mut na = DownloadLink::new("clip.mp4", "https://example.com/clip.mp4", "example.com");
        na.set_property(
            PROPERTY_EXTRACTION_STATUS,
            PropertyValue::Str("IDLE".to_string()),
        );
        assert!(na.set_extraction_status(Some(ExtractionStatus::Na)));
        assert_eq!(na.get_property(PROPERTY_EXTRACTION_STATUS), None);
        assert_eq!(
            ExtractionStatus::from_name("ERRROR_FILE_NOT_FOUND"),
            Some(ExtractionStatus::ErrRorFileNotFound)
        );
    }

    #[test]
    fn availability_helpers_and_relative_folder_property_follow_upstream() {
        let mut link = DownloadLink::new("file.bin", "https://example.com/file.bin", "example.com");
        assert!(!link.is_availability_status_checked());
        assert!(link.is_available());
        assert_eq!(link.get_last_available_status_change(), -1);
        link.set_available(false);
        assert!(link.is_availability_status_checked());
        assert!(!link.is_available());
        assert_eq!(link.get_available_status(), AvailableStatus::False);
        let changed_at = link.get_last_available_status_change();
        assert!(changed_at > 0);
        link.set_available_status(AvailableStatus::Unchecked);
        assert!(!link.is_availability_status_checked());
        assert!(link.is_available());
        assert_eq!(link.get_last_available_status_change(), -1);
        link.set_available_status(AvailableStatus::Uncheckable);
        assert!(link.is_available());
        assert!(link.get_last_available_status_change() > 0);

        assert_eq!(link.get_relative_download_folder_path(), None);
        assert!(link.set_relative_download_folder_path(Some("cloud/path")));
        assert_eq!(link.get_relative_download_folder_path(), Some("cloud/path"));
        assert!(!link.set_relative_download_folder_path(Some("cloud/path")));
        assert!(link.set_relative_download_folder_path(None));
        assert_eq!(link.get_relative_download_folder_path(), None);

        // 本项目将 live 进度（download_current）与已提交 raw 进度分开存储；
        // setDownloadCurrent 相同值提前返回，不覆盖 raw 字段。
        link.set_download_current_raw(77);
        link.set_download_current(88);
        assert_eq!(link.get_download_current(), 88);
        assert_eq!(link.get_download_current_raw(), 77);
        link.set_download_current(88);
        assert_eq!(link.get_download_current(), 88);
    }

    #[test]
    fn name_setters_clean_and_forced_semantics_match_upstream() {
        let mut link = DownloadLink::new(
            "raw.bin",
            "https://example.com/dir/original.zip?token=1",
            "example.com",
        );
        assert!(link.set_name("bad:name?.mp4"));
        assert_eq!(link.get_raw_name(), Some("bad;name\u{00BF}.mp4"));
        assert!(!link.set_name("bad:name?.mp4"));
        assert!(link.set_name(""));
        assert_eq!(link.get_raw_name(), Some("original.zip"));
        assert!(link.set_name("  .hidden:/file.mp4.  "));
        assert_eq!(link.get_raw_name(), Some(".hidden;\u{2044}file.mp4"));

        let mut tmp = DownloadLink::new("clip.mp4", "https://example.com/clip.mp4", "example.com");
        assert!(tmp.set_internal_tmp_filename(Some("tmp:1?.bin")));
        assert_eq!(tmp.get_internal_tmp_filename(), Some("tmp;1\u{00BF}.bin"));
        assert!(tmp.set_internal_tmp_filename_append(Some(".part:1")));
        assert_eq!(tmp.get_internal_tmp_filename_append(), Some(".part;1"));

        let mut forced =
            DownloadLink::new("clip.mp4", "https://example.com/clip.mp4", "example.com");
        assert!(!forced.set_forced_file_name(Some("")));
        assert!(!forced.set_forced_file_name(Some("clip.mp4")));
        assert_eq!(forced.get_forced_file_name(), None);
        assert!(forced.set_forced_file_name(Some("forced:1.mp4")));
        assert_eq!(forced.get_forced_file_name(), Some("forced;1.mp4"));
        assert_eq!(forced.get_name(), "forced;1.mp4");
        assert!(!forced.set_forced_file_name(Some("forced;1.mp4")));
        // 与忽略 forced 后的显示名一致：删除 forced 属性，但显示名未变。
        assert!(!forced.set_forced_file_name(Some("clip.mp4")));
        assert_eq!(forced.get_forced_file_name(), None);
        assert_eq!(forced.get_name(), "clip.mp4");

        assert!(!forced.force_forced_file_name(Some("")));
        assert!(forced.force_forced_file_name(Some("forced:2.mp4")));
        assert_eq!(forced.get_name(), "forced;2.mp4");
        assert!(!forced.force_forced_file_name(Some("forced;2.mp4")));
        assert!(forced.force_forced_file_name(Some("")));
        assert_eq!(forced.get_forced_file_name(), None);
        assert_eq!(forced.get_name(), "clip.mp4");
        assert!(forced.force_forced_file_name(Some("forced.a")));
        assert_eq!(forced.get_name(), "forced.a");

        let mut fin = DownloadLink::new("clip.mp4", "https://example.com/clip.mp4", "example.com");
        assert!(fin.set_final_file_name("final:1.mp4"));
        assert_eq!(fin.get_final_file_name(), Some("final;1.mp4"));
        // 上游 setFinalFileName 同步 setName，rawName 一并变为清理后的 final 名。
        assert_eq!(fin.get_raw_name(), Some("final;1.mp4"));
        assert!(!fin.set_final_file_name("final:1.mp4"));
        // 删除 final 后 rawName 仍保留 final 名，显示名未变化。
        assert!(!fin.set_final_file_name(""));
        assert_eq!(fin.get_final_file_name(), None);
        assert_eq!(fin.get_raw_name(), Some("final;1.mp4"));
    }

    #[test]
    fn name_priority_custom_extension_and_file_output_follow_upstream() {
        let mut link = DownloadLink::new(
            UNKNOWN_FILE_NAME,
            "https://example.com/dir/original.zip?token=1",
            "example.com",
        );
        assert_eq!(link.get_raw_name(), None);
        assert!(!link.is_name_set());
        // 无 raw/final 时从 content URL 提取文件名。
        assert_eq!(link.get_name(), "original.zip");

        link.name = "raw.bin".to_string();
        assert_eq!(link.get_raw_name(), Some("raw.bin"));
        assert!(link.is_name_set());
        assert_eq!(link.get_name(), "raw.bin");
        assert_eq!(link.get_name_with(true, false), UNKNOWN_FILE_NAME);

        link.set_custom_extension(Some("mkv"));
        assert_eq!(link.get_name(), "raw.mkv");
        link.set_final_file_name("final.mp4");
        assert_eq!(link.get_name(), "final.mkv");
        // 上游 setFinalFileName 会调用 setName，把 final 清理后的名字同步写入 rawName；
        // 因此清掉 final 后显示名仍保留 final.mp4（再经 custom extension 替换）。
        assert_eq!(link.get_name_with(false, true), "final.mkv");
        link.clear_final_file_name();
        assert_eq!(link.get_name_with(false, true), "final.mkv");
        link.set_name("raw.bin");
        assert_eq!(link.get_name_with(false, true), "raw.mkv");
        link.set_final_file_name("final.mp4");

        link.set_property(
            PROPERTY_FORCEDFILENAME,
            PropertyValue::Str("forced.avi".to_string()),
        );
        assert_eq!(link.get_name(), "forced.avi");
        assert_eq!(link.get_name_with(false, true), "final.mkv");
        // ignoreUnsafe 只跳过 raw/URL 不安全名，final/forced 仍优先。
        assert_eq!(link.get_name_with(true, true), "final.mkv");

        // 无任何名称且 content URL 无文件名时退回 unknownFileName。
        let mut bare = DownloadLink::new(UNKNOWN_FILE_NAME, "https://example.com/", "example.com");
        bare.set_property(
            URL_CONTENT,
            PropertyValue::Str("https://example.com/".to_string()),
        );
        assert_eq!(bare.get_name(), UNKNOWN_FILE_NAME);
        assert_eq!(bare.get_name_with(true, false), UNKNOWN_FILE_NAME);

        // getFileOutput：自定义临时名优先，append 仅影响常规名，ignoreCustom 同时跳过二者。
        let expected = |name: &str| {
            std::path::Path::new("/downloads")
                .join(name)
                .to_string_lossy()
                .to_string()
        };
        let mut out = DownloadLink::new("clip.mp4", "https://example.com/clip.mp4", "example.com");
        assert_eq!(
            out.get_file_output("/downloads", false, false),
            Some(expected("clip.mp4"))
        );
        out.set_internal_tmp_filename_append(Some(".part"));
        assert_eq!(
            out.get_file_output("/downloads", false, false),
            Some(expected("clip.mp4.part"))
        );
        assert_eq!(
            out.get_file_output("/downloads", false, true),
            Some(expected("clip.mp4"))
        );
        out.set_internal_tmp_filename(Some("custom.tmp"));
        assert_eq!(
            out.get_file_output("/downloads", false, false),
            Some(expected("custom.tmp"))
        );
        assert_eq!(
            out.get_file_output("/downloads", false, true),
            Some(expected("clip.mp4"))
        );
        assert_eq!(
            out.get_file_output("/downloads", true, false),
            Some(expected("custom.tmp"))
        );
    }

    #[test]
    fn download_and_verified_size_semantics_match_upstream() {
        let mut link = DownloadLink::new("f.bin", "https://example.com/f.bin", "example.com");
        // 初始 current=0、downloadMax=-1：getDownloadSize 为 Math.max(0, -1)=0，known 仍 -1。
        assert_eq!(link.get_download_size(), 0);
        assert_eq!(link.get_known_download_size(), -1);
        assert_eq!(link.get_verified_file_size(), -1);
        assert!(!link.is_size_set());

        link.set_download_size(500);
        assert_eq!(link.download_size, 500);
        assert_eq!(link.get_download_size(), 500);
        assert_eq!(link.get_known_download_size(), 500);
        assert!(link.is_size_set());

        // downloadSize 是 max(current, downloadMax)，current 更大时返回 current。
        link.set_download_current(700);
        assert_eq!(link.get_download_size(), 700);
        assert_eq!(link.get_known_download_size(), 500);

        // 负值钳制到 -1。
        link.set_download_size(-99);
        assert_eq!(link.download_size, -1);
        assert_eq!(link.get_download_size(), 700);

        // setVerifiedFileSize 同步 downloadMax 并写属性；负值删属性。
        link.set_verified_file_size(900);
        assert_eq!(link.get_verified_file_size(), 900);
        assert_eq!(link.download_size, 900);
        assert_eq!(link.get_download_size(), 900);
        assert_eq!(link.get_known_download_size(), 900);
        assert_eq!(
            link.get_property(PROPERTY_VERIFIEDFILESIZE),
            Some(&PropertyValue::Int(900))
        );

        // 相同值不重复改动；负数删除属性，同时 setDownloadSize(-1)。
        link.set_verified_file_size(-5);
        assert_eq!(link.get_verified_file_size(), -1);
        assert_eq!(link.download_size, -1);
        assert_eq!(link.get_property(PROPERTY_VERIFIEDFILESIZE), None);
        // current 仍保留，getDownloadSize 返回 max(700, -1)。
        assert_eq!(link.get_download_size(), 700);
        assert_eq!(link.get_known_download_size(), -1);
        assert!(!link.is_size_set());
    }

    #[test]
    fn hash_info_reads_hashinfo_property_and_legacy_fallbacks() {
        let mut link = DownloadLink::new("f.bin", "https://example.com/f.bin", "example.com");
        assert_eq!(link.get_hash_info(), None);
        // 旧属性顺序：SHA1 > SHA256 > MD5，首个存在即返回。
        let md5_hex = "5d41402abc4b2a76b9719d911017c592";
        let sha1_hex = "aaf4c61ddcc5e8a2dabede0f3b482cd9aea9434d";
        let sha256_hex = "2cf24dba5fb0a30e26e83b2ac5b9e29e1b161e5c1fa7425e73043362938b9824";
        link.set_property(PROPERTY_MD5, PropertyValue::Str(md5_hex.to_string()));
        assert_eq!(link.get_hash_info().unwrap().hash_type(), HashType::Md5);
        link.set_property(PROPERTY_SHA256, PropertyValue::Str(sha256_hex.to_string()));
        assert_eq!(link.get_hash_info().unwrap().hash_type(), HashType::Sha256);
        link.set_property(PROPERTY_SHA1, PropertyValue::Str(sha1_hex.to_string()));
        assert_eq!(link.get_hash_info().unwrap().hash_type(), HashType::Sha1);
        // HASHINFO 优先于全部旧属性；内容非法时直接返回 None，不回退旧属性。
        link.set_property(PROPERTY_HASHINFO, PropertyValue::Str("broken".to_string()));
        assert_eq!(link.get_hash_info(), None);
        let export = format!("MD5|1|0|{md5_hex}");
        link.set_property(PROPERTY_HASHINFO, PropertyValue::Str(export.clone()));
        let info = link.get_hash_info().unwrap();
        assert_eq!(info.hash_type(), HashType::Md5);
        assert_eq!(info.hash(), md5_hex);
        assert!(info.is_trustworthy());
        assert!(!info.is_forced());
        assert_eq!(link.get_md5_hash().as_deref(), Some(md5_hex));
        assert_eq!(link.get_sha1_hash(), None);
        assert_eq!(link.get_sha256_hash(), None);
    }

    #[test]
    fn set_hash_info_writes_hashinfo_and_respects_forced_digest() {
        let mut link = DownloadLink::new("f.bin", "https://example.com/f.bin", "example.com");
        let md5_hex = "5d41402abc4b2a76b9719d911017c592";
        let sha1_hex = "aaf4c61ddcc5e8a2dabede0f3b482cd9aea9434d";
        let sha256_hex = "2cf24dba5fb0a30e26e83b2ac5b9e29e1b161e5c1fa7425e73043362938b9824";

        link.set_md5_hash(md5_hex);
        assert_eq!(
            link.get_property(PROPERTY_HASHINFO),
            Some(&PropertyValue::Str(format!("MD5|1|0|{md5_hex}")))
        );
        // 非法摘要按 newInstanceSafe 返回 null，删除 HASHINFO。
        link.set_md5_hash("not-a-digest");
        assert_eq!(link.get_property(PROPERTY_HASHINFO), None);
        assert_eq!(link.get_hash_info(), None);

        link.set_sha1_hash(sha1_hex);
        assert_eq!(link.get_sha1_hash().as_deref(), Some(sha1_hex));
        link.set_sha256_hash(sha256_hex);
        assert_eq!(link.get_sha256_hash().as_deref(), Some(sha256_hex));

        // forced 摘要保护：非 forced 新值（含 null）全部忽略。
        let forced = HashInfo::new(md5_hex, HashType::Md5, true, true).unwrap();
        link.set_hash_info(Some(forced.clone()));
        link.set_hash_info(Some(
            HashInfo::new(sha256_hex, HashType::Sha256, true, false).unwrap(),
        ));
        link.set_hash_info(None);
        link.set_md5_hash("bad");
        assert_eq!(link.get_hash_info(), Some(forced));
        // forced 新值可覆盖 forced 旧值；forced 的 NONE 摘要走删除分支。
        link.set_hash_info(Some(
            HashInfo::new(sha256_hex, HashType::Sha256, true, true).unwrap(),
        ));
        assert_eq!(link.get_sha256_hash().as_deref(), Some(sha256_hex));
        link.set_hash_info(Some(HashInfo::new("", HashType::None, true, true).unwrap()));
        assert_eq!(link.get_property(PROPERTY_HASHINFO), None);
    }

    #[test]
    fn set_hash_infos_handles_single_text_and_first_list_item() {
        let mut link = DownloadLink::new("f.bin", "https://example.com/f.bin", "example.com");
        let md5_hex = "5d41402abc4b2a76b9719d911017c592";
        let sha256_hex = "2cf24dba5fb0a30e26e83b2ac5b9e29e1b161e5c1fa7425e73043362938b9824";

        let md5 = HashInfo::new(md5_hex, HashType::Md5, true, false).unwrap();
        link.set_hash_infos(HashInfosInput::Hash(md5.clone()));
        assert_eq!(link.get_hash_info(), Some(md5.clone()));

        // 文本入参 parse(hash, true, true)：无类型前缀按长度推断，forced=true。
        link.set_hash_infos(HashInfosInput::Text(sha256_hex.to_string()));
        let parsed = link.get_hash_info().unwrap();
        assert_eq!(parsed.hash_type(), HashType::Sha256);
        assert_eq!(parsed.hash(), sha256_hex);
        assert!(parsed.is_trustworthy());
        assert!(parsed.is_forced());
        assert_eq!(
            link.get_string_property(PROPERTY_HASHINFO, None),
            Some(format!("SHA256|1|1|{sha256_hex}"))
        );

        // 带类型前缀的文本。
        link.set_hash_infos(HashInfosInput::Text(format!("MD5:{md5_hex}")));
        assert_eq!(link.get_md5_hash().as_deref(), Some(md5_hex));

        // 列表只看第一项，后续项不生效。
        let sha256 = HashInfo::new(sha256_hex, HashType::Sha256, true, true).unwrap();
        link.set_hash_infos(HashInfosInput::List(vec![
            HashInfoInput::Hash(sha256),
            HashInfoInput::Hash(md5.clone()),
        ]));
        assert_eq!(link.get_sha256_hash().as_deref(), Some(sha256_hex));

        // 列表文本项保留上游误用整个 List.toString() 的 bug：`[hex]` 解析为 None。
        // 文本入参写入的是 forced 摘要，setHashInfo(null) 被 forced 保护忽略。
        link.set_hash_infos(HashInfosInput::Text(md5_hex.to_string()));
        link.set_hash_infos(HashInfosInput::List(vec![HashInfoInput::Text(
            md5_hex.to_string(),
        )]));
        assert_eq!(link.get_md5_hash().as_deref(), Some(md5_hex));
        // 换成非 forced 摘要后，同一列表文本项解析失败会走删除 HASHINFO 分支。
        link.remove_property(PROPERTY_HASHINFO);
        link.set_hash_info(Some(
            HashInfo::new(md5_hex, HashType::Md5, true, false).unwrap(),
        ));
        link.set_hash_infos(HashInfosInput::List(vec![HashInfoInput::Text(
            md5_hex.to_string(),
        )]));
        assert_eq!(link.get_property(PROPERTY_HASHINFO), None);

        // 空列表不进入循环，保留原值。
        link.set_hash_infos(HashInfosInput::Text(md5_hex.to_string()));
        link.set_hash_infos(HashInfosInput::List(Vec::new()));
        assert_eq!(link.get_md5_hash().as_deref(), Some(md5_hex));
    }

    #[test]
    fn plugin_progress_list_moves_latest_to_front_and_removes_by_identity() {
        let mut link = DownloadLink::new("f.bin", "https://example.com/f.bin", "example.com");
        assert!(link.get_plugin_progress().is_none());
        assert!(link.plugin_progress_entries().is_empty());
        link.add_plugin_progress(None);
        assert!(link.plugin_progress_entries().is_empty());

        let first = PluginProgressRef::from_progress(
            super::super::plugin_progress::SleepPluginProgress::new(1000, Some("first")),
        );
        let second = PluginProgressRef::from_progress(
            super::super::plugin_progress::SleepPluginProgress::new(1000, Some("second")),
        );
        link.add_plugin_progress(Some(first.clone()));
        assert_eq!(
            link.get_plugin_progress()
                .unwrap()
                .as_arc()
                .get_message(super::super::plugin_progress::PluginProgressRequestor::Other),
            Some("first".to_string())
        );
        link.add_plugin_progress(Some(second.clone()));
        link.add_plugin_progress(Some(first.clone()));
        assert_eq!(link.plugin_progress_entries().len(), 2);
        assert!(link.plugin_progress_entries()[0].ptr_eq(&first));
        assert!(link.plugin_progress_entries()[1].ptr_eq(&second));
        // 已在最前时不重复添加，也不改变顺序。
        link.add_plugin_progress(Some(first.clone()));
        assert_eq!(link.plugin_progress_entries().len(), 2);
        assert!(link.plugin_progress_entries()[0].ptr_eq(&first));

        assert!(link.has_plugin_progress(&first));
        assert!(link.has_plugin_progress(&second));
        assert!(link.remove_plugin_progress(Some(&second)));
        assert!(!link.has_plugin_progress(&second));
        assert!(!link.remove_plugin_progress(Some(&second)));
        assert!(link.remove_plugin_progress(Some(&first)));
        assert!(link.get_plugin_progress().is_none());
        assert!(link.plugin_progress_entries().is_empty());
        assert!(!link.remove_plugin_progress(None));
    }

    #[test]
    fn reset_and_resume_clear_link_state_and_call_plugin_hooks() {
        struct HookPlugin {
            base: DummyPlugin,
            reset_calls: usize,
            resume_calls: usize,
        }
        impl HostPlugin for HookPlugin {
            fn descriptor(&self) -> &HostPluginDescriptor {
                &self.base.descriptor
            }
            fn request_file_information(
                &self,
                _link: &mut DownloadLink,
            ) -> Result<AvailableStatus, PluginException> {
                Ok(AvailableStatus::True)
            }
            fn handle_free(&self, _link: &mut DownloadLink) -> Result<(), PluginException> {
                Ok(())
            }
            fn reset_download_link(&mut self, link: &mut DownloadLink) {
                self.reset_calls += 1;
                link.set_comment(Some("reset by plugin"));
            }
            fn resume_download_link(&mut self, link: &mut DownloadLink) {
                self.resume_calls += 1;
                link.set_comment(Some("resumed by plugin"));
            }
        }
        let mut link = DownloadLink::new("clip.mp4", "https://example.com/clip.mp4", "example.com");
        link.set_final_file_name("final.mp4");
        link.set_internal_tmp_filename(Some("tmp.bin"));
        link.set_internal_tmp_filename_append(Some(".append"));
        link.set_verified_file_size(1234);
        link.set_chunks_progress(Some(vec![1, 2]));
        link.set_chunks(4);
        link.set_custom_speed_limit(500);
        link.set_download_current(600);
        link.set_finished_date(9999);
        link.add_download_time(88);
        link.set_available_status(AvailableStatus::False);
        link.set_enabled(false);
        link.set_comment(Some("old"));
        assert_eq!(link.get_download_size(), 1234);

        let mut plugin = HookPlugin {
            base: dummy(),
            reset_calls: 0,
            resume_calls: 0,
        };
        // reset 会先保存 getDownloadSize()（1234），清 verified 后再写回 downloadMax。
        {
            let mut plugins: Vec<&mut dyn HostPlugin> = vec![&mut plugin];
            link.reset(&mut plugins);
        }
        assert_eq!(link.get_final_file_name(), None);
        assert_eq!(link.get_internal_tmp_filename(), None);
        assert_eq!(link.get_internal_tmp_filename_append(), None);
        assert_eq!(link.get_verified_file_size(), -1);
        assert_eq!(link.download_size, 1234);
        assert_eq!(link.get_download_size(), 1234);
        assert_eq!(link.get_chunks_progress(), None);
        assert_eq!(link.get_chunks(), 0);
        assert_eq!(link.get_custom_speed_limit(), 0);
        assert_eq!(link.get_download_current_raw(), 0);
        assert_eq!(link.get_finished_date(), -1);
        assert_eq!(link.get_download_time(), 0);
        assert_eq!(link.get_available_status(), AvailableStatus::Unchecked);
        assert!(link.is_enabled());
        assert_eq!(link.get_comment(), Some("reset by plugin"));
        assert_eq!(plugin.reset_calls, 1);

        link.set_available(false);
        assert_eq!(link.get_available_status(), AvailableStatus::False);
        link.set_enabled(false);
        {
            let mut plugins: Vec<&mut dyn HostPlugin> = vec![&mut plugin];
            link.resume(&mut plugins);
        }
        assert_eq!(link.get_available_status(), AvailableStatus::Unchecked);
        assert!(link.is_enabled());
        assert_eq!(link.get_comment(), Some("resumed by plugin"));
        assert_eq!(plugin.resume_calls, 1);
    }
    struct CaptchaPlugin {
        descriptor: HostPluginDescriptor,
    }

    impl HostPlugin for CaptchaPlugin {
        fn descriptor(&self) -> &HostPluginDescriptor {
            &self.descriptor
        }

        fn request_file_information(
            &self,
            _link: &mut DownloadLink,
        ) -> Result<AvailableStatus, PluginException> {
            Ok(AvailableStatus::True)
        }

        fn handle_free(&self, _link: &mut DownloadLink) -> Result<(), PluginException> {
            Ok(())
        }

        fn reset_download_link(&mut self, _link: &mut DownloadLink) {}

        fn has_captcha(&self, _link: &DownloadLink, _account: Option<&AccountView>) -> bool {
            true
        }
    }

    #[test]
    fn expect_captcha_uses_account_plugin_and_link_host_cache() {
        let _guard = captcha_cache_test_lock();
        clear_captcha_cache_for_tests();
        let plugin = CaptchaPlugin {
            descriptor: HostPluginDescriptor {
                names: vec!["CaptchaTestHost".to_string()],
                urls: vec![r"https://captchatest\.example/.*".to_string()],
                interface_version: 2,
                revision: "$Revision$".to_string(),
            },
        };
        let link = DownloadLink::new(
            "file.bin",
            "https://captchatest.example/file.bin",
            "captchatest.example",
        );
        let other_host = DownloadLink::new(
            "file.bin",
            "https://other.example/file.bin",
            "other.example",
        );
        let account = AccountView::new("captchatest.example", "alice").with_account_type("PREMIUM");
        assert_eq!(plugin.expect_captcha(&link, Some(&account)), Some(true));
        // 无已有 map 时写入 false 不落缓存（上游 `map == null && TRUE` 才创建）。
        plugin.set_has_captcha(&link, Some(&account), Some(false));
        assert_eq!(plugin.expect_captcha(&link, Some(&account)), Some(true));
        plugin.set_has_captcha(&link, Some(&account), Some(true));
        assert_eq!(plugin.expect_captcha(&link, Some(&account)), Some(true));
        plugin.set_has_captcha(&link, Some(&account), Some(false));
        assert_eq!(plugin.expect_captcha(&link, Some(&account)), Some(false));
        assert_eq!(
            plugin.expect_captcha(&other_host, Some(&account)),
            Some(true)
        );
        plugin.set_has_captcha(&link, Some(&account), None);
        assert_eq!(plugin.expect_captcha(&link, Some(&account)), Some(true));

        let fresh = AccountView::new("captchatest.example", "bob").with_account_type("FREE");
        plugin.set_has_captcha(&link, Some(&fresh), Some(true));
        plugin.set_has_captcha(&link, Some(&fresh), Some(false));
        assert_eq!(plugin.expect_captcha(&link, Some(&fresh)), Some(false));
        plugin.set_has_captcha(&link, Some(&fresh), None);
        assert_eq!(plugin.expect_captcha(&link, Some(&fresh)), Some(true));

        // 账号类型属于缓存键，null 账号单独成键。
        let free_same_user =
            AccountView::new("captchatest.example", "alice").with_account_type("FREE");
        plugin.set_has_captcha(&link, Some(&account), Some(true));
        plugin.set_has_captcha(&link, Some(&account), Some(false));
        assert_eq!(plugin.expect_captcha(&link, Some(&account)), Some(false));
        assert_eq!(
            plugin.expect_captcha(&link, Some(&free_same_user)),
            Some(true)
        );
        assert_eq!(plugin.expect_captcha(&link, None), Some(true));
        clear_captcha_cache_for_tests();
    }
    #[test]
    fn download_link_unsafe_setters_skip_side_effects() {
        let mut link = DownloadLink::new("file.bin", "https://example.com/file.bin", "example.com");
        link.set_final_link_state(Some(FinalLinkState::Finished));
        let before = link.get_last_available_status_change();
        link.set_available_status_unsafe(Some(AvailableStatus::False));
        assert_eq!(link.get_available_status(), AvailableStatus::False);
        assert_eq!(link.get_last_available_status_change(), before);
        assert_eq!(link.get_final_link_state(), Some(FinalLinkState::Finished));
        link.set_available_status_unsafe(None);
        assert_eq!(link.get_available_status(), AvailableStatus::Unchecked);

        // unsafe 版本不清 linkID、不迁移旧 pattern。
        link.set_link_id_with(None, Some("stable-id"));
        link.set_plugin_pattern_matcher_unsafe(Some("https://example.com/new.bin"));
        assert_eq!(link.get_url_download(), "https://example.com/new.bin");
        assert_eq!(link.get_set_link_id().as_deref(), Some("stable-id"));
        link.set_plugin_pattern_matcher_unsafe(None);
        assert_eq!(link.get_url_download(), "");
        assert_eq!(link.get_set_link_id().as_deref(), Some("stable-id"));
    }
    #[test]
    fn download_link_unique_id_is_lazy_and_sticky() {
        let link = DownloadLink::new("file.bin", "https://example.com/file.bin", "example.com");
        let first = link.get_unique_id();
        let second = link.get_unique_id();
        assert_eq!(first, second);
        assert!(first.get_id() > 0);
        assert_eq!(link.to_upstream_string(), "file.bin@example.com");
    }
    #[test]
    fn set_name_unsafe_and_downloadable_file_output_helpers() {
        let mut link = DownloadLink::new("raw.bin", "https://example.com/raw.bin", "example.com");
        let mut dir = std::env::temp_dir();
        dir.push("qw_jd_output_dir");
        let dir = dir.to_string_lossy().into_owned();
        let part = link.get_file_output_part(&dir).unwrap();
        assert!(part.ends_with(".part"));
        assert_eq!(
            link.get_final_file_output(&dir).unwrap(),
            link.get_file_output(&dir, false, true).unwrap()
        );
        link.set_name_unsafe(Some("unsafe:name?.bin"));
        assert_eq!(link.get_raw_name(), Some("unsafe:name?.bin"));
        assert_eq!(link.get_name(), "unsafe:name?.bin");
        assert!(link.set_name("unsafe:name?.bin"));
        assert_ne!(link.get_raw_name(), Some("unsafe:name?.bin"));
        link.set_name_unsafe(None);
        assert_eq!(link.get_raw_name(), Some(""));
        link.set_internal_tmp_filename_append(Some(".tmp"));
        assert!(link
            .get_file_output_part(&dir)
            .unwrap()
            .ends_with(".tmp.part"));
        assert!(!link.get_final_file_output(&dir).unwrap().ends_with(".tmp"));
    }
    #[test]
    fn enough_traffic_for_account_matches_upstream_traffic_view_rules() {
        let plugin = dummy();
        let mut link = DownloadLink::new("a.bin", "https://dummy.example/a.bin", "dummy.example");
        link.set_download_size(5_000);
        link.set_download_current(1_000);
        let no_view = AccountView::new("dummy.example", "alice");
        assert_eq!(
            enough_traffic_for_account(&link, None),
            EnoughTrafficOutcome::Enough
        );
        assert_eq!(
            enough_traffic_for_account(&link, Some(&no_view)),
            EnoughTrafficOutcome::Enough
        );
        assert!(plugin.enough_traffic_for(&link, Some(&no_view)));

        let view = |left, max, unlimited, refill, special| {
            AccountView::new("dummy.example", "alice").with_traffic_view(Some(
                AccountTrafficView::new(left, max, unlimited, refill, special),
            ))
        };
        // 不限流量与特殊流量优先于 trafficLeft=0。
        assert_eq!(
            enough_traffic_for_account(&link, Some(&view(0, 0, true, false, false))),
            EnoughTrafficOutcome::Enough
        );
        assert_eq!(
            enough_traffic_for_account(&link, Some(&view(0, 0, false, false, true))),
            EnoughTrafficOutcome::Enough
        );
        // trafficLeft == 0：不可补满 -> NotEnough；可补满 -> 至少 1024 或剩余待下量。
        assert_eq!(
            enough_traffic_for_account(&link, Some(&view(0, 0, false, false, false))),
            EnoughTrafficOutcome::NotEnough
        );
        assert_eq!(
            enough_traffic_for_account(&link, Some(&view(0, 0, false, true, false))),
            EnoughTrafficOutcome::WaitForTraffic { required: 4_000 }
        );
        assert!(!plugin.enough_traffic_for(&link, Some(&view(0, 0, false, true, false))));
        let mut unknown =
            DownloadLink::new("u.bin", "https://dummy.example/u.bin", "dummy.example");
        unknown.set_download_current(0);
        assert_eq!(
            enough_traffic_for_account(&unknown, Some(&view(0, 0, false, true, false))),
            EnoughTrafficOutcome::WaitForTraffic {
                required: ENOUGH_TRAFFIC_MINIMUM_BYTES
            }
        );
        unknown.set_download_current(200);
        assert_eq!(
            enough_traffic_for_account(&unknown, Some(&view(0, 0, false, true, false))),
            EnoughTrafficOutcome::WaitForTraffic {
                required: ENOUGH_TRAFFIC_MINIMUM_BYTES
            }
        );

        // trafficLeft > 0 且未知大小（estimated <= 0）直接放行。
        let mut zero = DownloadLink::new("z.bin", "https://dummy.example/z.bin", "dummy.example");
        zero.set_download_size(0);
        assert_eq!(
            enough_traffic_for_account(&zero, Some(&view(100, 100, false, false, false))),
            EnoughTrafficOutcome::Enough
        );
        // 已知大小：剩余流量足够 / 刚好不足 / 可补满计算 required=max(1024, left - trafficLeft)。
        assert_eq!(
            enough_traffic_for_account(&link, Some(&view(5_000, 5_000, false, false, false))),
            EnoughTrafficOutcome::Enough
        );
        assert_eq!(
            enough_traffic_for_account(&link, Some(&view(4_000, 4_000, false, false, false))),
            EnoughTrafficOutcome::NotEnough
        );
        assert_eq!(
            enough_traffic_for_account(&link, Some(&view(4_000, 4_000, false, true, false))),
            EnoughTrafficOutcome::WaitForTraffic { required: 1_024 }
        );
        assert_eq!(
            enough_traffic_for_account(&link, Some(&view(4_000, 4_000, false, false, false))),
            EnoughTrafficOutcome::NotEnough
        );
        let mut big =
            DownloadLink::new("big.bin", "https://dummy.example/big.bin", "dummy.example");
        big.set_download_size(10_000);
        big.set_download_current(1_000);
        assert_eq!(
            enough_traffic_for_account(&big, Some(&view(500, 500, false, true, false))),
            EnoughTrafficOutcome::WaitForTraffic { required: 8_500 }
        );
    }
    #[test]
    fn enough_traffic_for_uses_plugin_account_traffic_view_override() {
        struct TrafficPlugin {
            descriptor: HostPluginDescriptor,
            view: Option<AccountTrafficView>,
        }
        impl HostPlugin for TrafficPlugin {
            fn descriptor(&self) -> &HostPluginDescriptor {
                &self.descriptor
            }
            fn request_file_information(
                &self,
                _link: &mut DownloadLink,
            ) -> Result<AvailableStatus, PluginException> {
                Ok(AvailableStatus::True)
            }
            fn handle_free(&self, _link: &mut DownloadLink) -> Result<(), PluginException> {
                Ok(())
            }
            fn reset_download_link(&mut self, _link: &mut DownloadLink) {}
            fn get_account_traffic_view(
                &self,
                _account: Option<&AccountView>,
            ) -> Option<AccountTrafficView> {
                self.view
            }
        }
        let descriptor = dummy().descriptor;
        let mut link = DownloadLink::new("f.bin", "https://dummy.example/f.bin", "dummy.example");
        link.set_download_size(10_000);
        let account = AccountView::new("dummy.example", "alice");
        let special = TrafficPlugin {
            descriptor: descriptor.clone(),
            view: Some(AccountTrafficView::new(0, 0, false, false, true)),
        };
        assert!(special.enough_traffic_for(&link, Some(&account)));
        let empty = TrafficPlugin {
            descriptor,
            view: Some(AccountTrafficView::new(0, 0, false, false, false)),
        };
        assert!(!empty.enough_traffic_for(&link, Some(&account)));
        assert_eq!(
            enough_traffic_for_view(
                &link,
                Some(&AccountTrafficView::new(0, 0, false, true, false))
            ),
            EnoughTrafficOutcome::WaitForTraffic { required: 10_000 }
        );
    }
    #[test]
    fn account_check_link_and_service_host_helpers_match_upstream() {
        let plugin = dummy();
        let account = AccountView::new("Dummy.example", "alice").with_account_type("PREMIUM");
        let link = plugin.build_account_check_download_link(&account);
        assert_eq!(link.get_name(), "Account (alice)@Dummy.example");
        assert_eq!(link.get_plugin_pattern_matcher(), "https://Dummy.example");
        assert_eq!(link.get_host(), "Dummy");
        assert!(link.is_enabled());

        let empty_user = AccountView::new("dummy.example", "");
        assert_eq!(
            plugin
                .build_account_check_download_link(&empty_user)
                .get_name(),
            "Account ()@dummy.example"
        );

        let mut link = DownloadLink::new("file.bin", "https://cdn.example/file.bin", "cdn.example");
        assert_eq!(link.get_service_host(None, true), "cdn.example");
        link.set_host("LinkHost.example");
        assert_eq!(link.get_service_host(Some(&plugin), true), "Dummy");

        struct ServiceHostPlugin(DummyPlugin);
        impl HostPlugin for ServiceHostPlugin {
            fn descriptor(&self) -> &HostPluginDescriptor {
                &self.0.descriptor
            }
            fn request_file_information(
                &self,
                _link: &mut DownloadLink,
            ) -> Result<AvailableStatus, PluginException> {
                Ok(AvailableStatus::True)
            }
            fn handle_free(&self, _link: &mut DownloadLink) -> Result<(), PluginException> {
                Ok(())
            }
            fn reset_download_link(&mut self, _link: &mut DownloadLink) {}
            fn get_host(
                &self,
                _link: &DownloadLink,
                _account: Option<&AccountView>,
                include_subdomain: bool,
            ) -> String {
                if include_subdomain {
                    "media.example".to_string()
                } else {
                    String::new()
                }
            }
            fn calculate_additional_required_disk_space(&self, link: &DownloadLink) -> i64 {
                link.get_known_download_size().max(0)
            }
        }
        let service = ServiceHostPlugin(dummy());
        let link = DownloadLink::new("file.bin", "https://cdn.example/file.bin", "Example");
        assert_eq!(link.get_service_host(Some(&service), true), "media.example");
        assert_eq!(link.get_service_host(Some(&service), false), "Example");
        assert_eq!(service.calculate_additional_required_disk_space(&link), 0);
        assert_eq!(plugin.calculate_additional_required_disk_space(&link), 0);
        assert!(plugin.is_proxy_rotation_enabled_for_link_checker());
    }
    #[test]
    fn link_status_accessors_and_string_match_upstream() {
        let mut status = LinkStatus::new(0);
        assert_eq!(status.get_status(), 0);
        assert_eq!(status.get_value(), 0);
        assert_eq!(status.get_retry_count(), 0);
        assert_eq!(status.get_status_text(), None);
        assert_eq!(status.get_error_message(), None);
        assert_eq!(
            status.to_upstream_string(),
            "00000000000000000000000000000000 < Statuscode\r\n"
        );
        status.set_status(link_status::FINISHED | link_status::ERROR_RETRY);
        status.set_status_text(Some("label"));
        status.set_status_text(Some("label"));
        status.set_error_message(Some("boom"));
        status.set_retry_count(3);
        assert_eq!(status.get_status(), 6);
        assert_eq!(status.get_retry_count(), 3);
        assert_eq!(status.get_status_text(), Some("label"));
        assert_eq!(status.get_error_message(), Some("boom"));
        assert_eq!(
            status.to_upstream_string(),
            "00000000000000000000000000000110 < Statuscode\r\nStatusText: label\r\nErrorMessage: boom\r\n"
        );
        status.set_status_text(None);
        assert_eq!(status.get_status_text(), None);
        status.set_error_message(None);
        assert_eq!(status.get_error_message(), None);
    }
    #[test]
    fn is_resumeable_with_and_session_forced_filename_match_upstream() {
        let link = DownloadLink::new("file.bin", "https://example.test/file.bin", "example.test");
        let plugin = dummy();
        assert!(!link.is_resumeable_with(None, None));
        assert!(!link.is_resumeable_with(None, Some(&plugin)));
        assert!(!link.is_resumeable_with(Some((&plugin, None)), None));
        let mut resumeable = link.clone();
        resumeable.set_resumeable(true);
        assert!(resumeable.is_resumeable_with(None, Some(&plugin)));
        assert!(resumeable.is_resumeable_with(Some((&plugin, None)), None));

        let mut forced = link.clone();
        assert!(forced.set_forced_file_name(Some("forced:1.mp4")));
        assert_eq!(forced.get_forced_file_name(), Some("forced;1.mp4"));
        assert_eq!(
            forced.get_forced_file_name_with_session(true, Some("session.mp4")),
            Some("session.mp4")
        );
        assert_eq!(forced.get_forced_file_name_with_session(true, None), None);
        assert_eq!(
            forced.get_forced_file_name_with_session(false, Some("session.mp4")),
            Some("forced;1.mp4")
        );
    }

    #[test]
    fn plugin_update_deducts_account_traffic_and_raises_unavailable() {
        let plugin = dummy();
        let link = DownloadLink::new("file.bin", "https://example.test/file.bin", "example.test");

        // 无账号 / 0 字节 / 无 AccountInfo 都不改变状态。
        assert!(plugin.update(&link, None, 100).is_ok());
        let mut account = Account::new("user", "pass");
        assert!(plugin.update(&link, Some(&mut account), 100).is_ok());
        assert!(account.get_account_info().is_none());
        account.set_account_info(Some(AccountInfo::new()));
        assert!(plugin.update(&link, Some(&mut account), 0).is_ok());
        assert_eq!(account.get_account_info().unwrap().get_traffic_left(), 0);

        // 正常扣除并保留余量。
        let mut info = AccountInfo::new();
        info.set_traffic_left(1000);
        account.set_account_info(Some(info));
        assert!(plugin.update(&link, Some(&mut account), 400).is_ok());
        assert_eq!(account.get_account_info().unwrap().get_traffic_left(), 600);

        // 扣到 0：非特殊流量抛 AccountUnavailableException(ERROR_PREMIUM, 5min)。
        let err = plugin.update(&link, Some(&mut account), 999).unwrap_err();
        assert_eq!(account.get_account_info().unwrap().get_traffic_left(), 0);
        assert_eq!(err.timeout, 5 * 60 * 1000);
        assert_eq!(
            err.plugin_exception.link_status.status,
            link_status::ERROR_PREMIUM
        );
        assert_eq!(err.plugin_exception.value, VALUE_ID_PREMIUM_TEMP_DISABLE);
        assert_eq!(err.plugin_exception.message(), Some("No traffic left"));

        // 特殊流量 / 无限流量不抛异常。
        let mut special = AccountInfo::new();
        special.set_traffic_left(100);
        special.set_special_traffic(true);
        account.set_account_info(Some(special));
        assert!(plugin.update(&link, Some(&mut account), 500).is_ok());
        assert_eq!(account.get_account_info().unwrap().get_traffic_left(), 0);

        let mut unlimited = AccountInfo::new();
        unlimited.set_unlimited_traffic();
        account.set_account_info(Some(unlimited));
        assert!(plugin.update(&link, Some(&mut account), 500).is_ok());
        assert!(account.get_account_info().unwrap().is_unlimited_traffic());
    }

    #[test]
    fn plugin_pre_handle_requires_matching_host_generic_variant_support_and_variant() {
        let plugin = dummy();
        let make_link = |host: &str, variant: GenericVariants| {
            let mut link = DownloadLink::new("clip.mp4", "https://example.test/clip.mp4", host);
            link.set_variants(&[variant]);
            link.set_variant(variant, None);
            link.set_property(PROPERTY_GENERIC_VARIANTS, PropertyValue::Bool(true));
            link
        };

        // host 不区分大小写相等 + generic/variant 支持 + FFmpeg 缺失：返回 FFMPEG_MISSING。
        let mut link = make_link("dummy", GenericVariants::DemuxMp3);
        assert_eq!(
            plugin.pre_handle(&mut link, false).unwrap_err(),
            SkipReason::FfmpegMissing
        );
        assert!(plugin.pre_handle(&mut link, true).is_ok());

        // host 不匹配时完全不检查 variant / FFmpeg。
        let mut other = make_link("other", GenericVariants::DemuxMp3);
        assert!(plugin.pre_handle(&mut other, false).is_ok());

        // 缺少 generic variant 支持或 variant 支持时跳过。
        let mut no_generic = make_link("dummy", GenericVariants::DemuxMp3);
        no_generic.set_property(PROPERTY_GENERIC_VARIANTS, PropertyValue::Bool(false));
        assert!(plugin.pre_handle(&mut no_generic, false).is_ok());
        let mut no_variant = make_link("dummy", GenericVariants::DemuxMp3);
        assert!(no_variant.set_variant_support(false));
        assert!(plugin.pre_handle(&mut no_variant, false).is_ok());

        // ORIGINAL 变体无临时文件改写，也不依赖 FFmpeg。
        let mut original = make_link("dummy", GenericVariants::Original);
        assert!(plugin.pre_handle(&mut original, false).is_ok());
    }

    #[test]
    fn temp_properties_lazy_bag_and_variant_cache_integration_match_upstream() {
        let mut link = DownloadLink::new("clip.mp4", "https://example.com/clip.mp4", "example.com");
        assert!(!link.has_temp_properties());
        assert!(link.temp_properties_ref().is_none());
        {
            let temp = link.get_temp_properties();
            assert!(temp.is_empty());
            assert_eq!(temp.size(), 0);
            temp.set_property("flag", Some(TempPropertyValue::Bool(true)));
            temp.set_property("count", Some(TempPropertyValue::Int(7)));
            temp.set_property("text", Some(TempPropertyValue::Str("v".into())));
            temp.set_property(
                "list",
                Some(TempPropertyValue::StrList(vec!["a".into(), "b".into()])),
            );
            assert!(temp.has_property("flag"));
            assert_eq!(temp.get_property("count"), Some(&TempPropertyValue::Int(7)));
            assert_eq!(temp.size(), 4);
            // setProperty(key, null) 删除键。
            temp.set_property("flag", None);
            assert!(!temp.has_property("flag"));
            assert_eq!(
                temp.remove_property("text"),
                Some(TempPropertyValue::Str("v".into()))
            );
            assert!(temp.remove_property("text").is_none());
        }
        assert!(link.has_temp_properties());
        assert_eq!(link.temp_properties_ref().unwrap().size(), 2);

        // getVariants 解析 VARIANTS 属性后写入临时表；无缓存时懒创建临时属性表。
        let mut variants_link =
            DownloadLink::new("clip.mp4", "https://example.com/clip.mp4", "example.com");
        variants_link.set_property(
            "VARIANTS",
            PropertyValue::Str("[\"ORIGINAL\",\"DEMUX_MP3\"]".into()),
        );
        assert!(!variants_link.has_temp_properties());
        assert_eq!(
            variants_link.get_variants().unwrap(),
            vec![GenericVariants::Original, GenericVariants::DemuxMp3]
        );
        assert!(variants_link.has_temp_properties());
        assert_eq!(
            variants_link
                .temp_properties_ref()
                .unwrap()
                .get_property("VARIANTS"),
            Some(&TempPropertyValue::Variants(vec![
                GenericVariants::Original,
                GenericVariants::DemuxMp3
            ]))
        );
        // 清掉临时 VARIANTS 缓存后可重新解析属性。
        variants_link
            .get_temp_properties()
            .remove_property("VARIANTS");
        assert_eq!(
            variants_link.get_variants().unwrap(),
            vec![GenericVariants::Original, GenericVariants::DemuxMp3]
        );

        // getVariant 命中 VARIANTS 列表后缓存 VARIANT；set_variant 切换 ID 时清掉旧缓存。
        variants_link.set_property("VARIANT", PropertyValue::Str("ORIGINAL".into()));
        assert_eq!(variants_link.get_variant(), Some(GenericVariants::Original));
        assert_eq!(
            variants_link
                .temp_properties_ref()
                .unwrap()
                .get_property("VARIANT"),
            Some(&TempPropertyValue::Variant(GenericVariants::Original))
        );
        variants_link.set_variant(GenericVariants::DemuxMp3, None);
        assert!(!variants_link
            .temp_properties_ref()
            .unwrap()
            .has_property("VARIANT"));
        // set_variants 内容变化时清掉临时 VARIANTS 缓存。
        assert!(variants_link
            .temp_properties_ref()
            .unwrap()
            .has_property("VARIANTS"));
        variants_link.set_variants(&[GenericVariants::DemuxMp3]);
        assert!(!variants_link
            .temp_properties_ref()
            .unwrap()
            .has_property("VARIANTS"));
        // 属性未变化时提前返回，不触碰临时表。
        variants_link.get_temp_properties().set_property(
            "VARIANTS",
            Some(TempPropertyValue::Variants(vec![GenericVariants::DemuxMp3])),
        );
        variants_link.set_variants(&[GenericVariants::DemuxMp3]);
        assert!(variants_link
            .temp_properties_ref()
            .unwrap()
            .has_property("VARIANTS"));

        // 上游在 setVariant 变化分支无条件 getTempProperties()，即便旧缓存为空也会创建临时表。
        let mut fresh =
            DownloadLink::new("clip.mp4", "https://example.com/clip.mp4", "example.com");
        assert!(!fresh.has_temp_properties());
        fresh.set_variant(GenericVariants::DemuxMp3, None);
        assert!(fresh.has_temp_properties());
        // 同值再次 setVariant 提前返回，不改变临时表。
        fresh.set_variant(GenericVariants::DemuxMp3, None);
        assert!(fresh.has_temp_properties());
    }

    #[test]
    fn domain_info_cache_set_override_and_plugin_service_host_match_upstream() {
        let mut link = DownloadLink::new(
            "clip.mp4",
            "https://Sub.Example.COM/clip.mp4",
            "sub.example.com",
        );
        let info = link.get_domain_info().unwrap();
        assert_eq!(info.get_tld(), "sub.example.com");
        assert_eq!(info.get_domain(), "sub.example.com");
        // 缓存后修改 host 不失效，仍返回首次缓存的 DomainInfo。
        link.set_host("other.example");
        assert!(std::sync::Arc::ptr_eq(
            &link.get_domain_info().unwrap(),
            &info
        ));
        // setDomainInfo(null) 清空缓存，下次按新 host 重新计算。
        link.set_domain_info(None);
        assert_eq!(link.get_domain_info().unwrap().get_tld(), "other.example");
        let replacement = DomainInfo::get_instance(Some("replacement.example")).unwrap();
        link.set_domain_info(Some(replacement.clone()));
        assert!(std::sync::Arc::ptr_eq(
            &link.get_domain_info().unwrap(),
            &replacement
        ));

        // 默认插件可覆盖 getServiceHost(true)。
        struct DomainPlugin(DummyPlugin);
        impl HostPlugin for DomainPlugin {
            fn descriptor(&self) -> &HostPluginDescriptor {
                &self.0.descriptor
            }
            fn request_file_information(
                &self,
                _link: &mut DownloadLink,
            ) -> Result<AvailableStatus, PluginException> {
                Ok(AvailableStatus::True)
            }
            fn handle_free(&self, _link: &mut DownloadLink) -> Result<(), PluginException> {
                Ok(())
            }
            fn reset_download_link(&mut self, _link: &mut DownloadLink) {}
            fn get_host(
                &self,
                _link: &DownloadLink,
                _account: Option<&AccountView>,
                include_subdomain: bool,
            ) -> String {
                if include_subdomain {
                    "plugin-domain.example".to_string()
                } else {
                    String::new()
                }
            }
        }
        let plugin = DomainPlugin(dummy());
        let mut plugin_link =
            DownloadLink::new("clip.mp4", "https://cdn.example/clip.mp4", "cdn.example");
        assert_eq!(
            plugin_link
                .get_domain_info_with(Some(&plugin))
                .unwrap()
                .get_tld(),
            "plugin-domain.example"
        );
    }

    #[test]
    fn plugin_post_handle_runs_current_variant_with_directory_and_runner() {
        use crate::engines::jdownloader::ffmpeg::{FfmpegCommands, FfmpegException};
        use crate::engines::jdownloader::plugin_progress::FfmpegProgress;
        use std::cell::RefCell;
        use std::rc::Rc;

        struct Runner {
            calls: Rc<RefCell<Vec<Vec<String>>>>,
            output: String,
        }
        impl FfmpegCommandRunner for Runner {
            fn run_command(
                &mut self,
                _progress: Option<&FfmpegProgress>,
                command_line: &[String],
            ) -> Result<String, FfmpegException> {
                self.calls.borrow_mut().push(command_line.to_vec());
                let output_index = command_line
                    .iter()
                    .position(|arg| arg == "-y")
                    .and_then(|index| index.checked_sub(1))
                    .unwrap();
                std::fs::write(&command_line[output_index], &self.output).unwrap();
                Ok("ok".to_string())
            }
        }

        let dir = std::env::temp_dir().join(format!(
            "qw_jd_post_handle_{}_{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let plugin = dummy();
        let make_link = |host: &str| {
            let mut link = DownloadLink::new("clip.mp3", "https://dummy.example/clip.mp3", host);
            link.set_variants(&[GenericVariants::DemuxMp3]);
            link.set_variant(GenericVariants::DemuxMp3, None);
            link.set_property(PROPERTY_GENERIC_VARIANTS, PropertyValue::Bool(true));
            link
        };

        // host 不匹配或无 generic/variant 支持时不触碰文件/runner。
        let mut other = make_link("other");
        let mut runner = Runner {
            calls: Rc::new(RefCell::new(Vec::new())),
            output: "decoded".into(),
        };
        let ffmpeg = Ffmpeg::new("/opt/ffmpeg");
        assert!(plugin
            .post_handle(&mut other, dir.to_str().unwrap(), &ffmpeg, &mut runner)
            .is_ok());
        assert!(runner.calls.borrow().is_empty());

        // preHandle 写入 tmp append 后创建临时文件；postHandle 调用 FFmpeg 命令并把输出改为终态名。
        let mut link = make_link("dummy");
        assert!(plugin.pre_handle(&mut link, true).is_ok());
        let tmp_file = link
            .get_file_output(dir.to_str().unwrap(), false, false)
            .unwrap();
        let final_file = link
            .get_file_output(dir.to_str().unwrap(), false, true)
            .unwrap();
        std::fs::write(&tmp_file, b"source").unwrap();
        let calls = Rc::new(RefCell::new(Vec::new()));
        let mut runner = Runner {
            calls: calls.clone(),
            output: "decoded".into(),
        };
        assert!(plugin
            .post_handle(&mut link, dir.to_str().unwrap(), &ffmpeg, &mut runner)
            .is_ok());
        assert_eq!(calls.borrow().len(), 1);
        assert_eq!(calls.borrow()[0][0], "/opt/ffmpeg");
        assert_eq!(calls.borrow()[0][1], "-i");
        assert_eq!(calls.borrow()[0][2], tmp_file);
        assert_eq!(calls.borrow()[0].last().map(String::as_str), Some("-y"));
        assert!(!std::path::Path::new(&tmp_file).exists());
        assert_eq!(std::fs::read(&final_file).unwrap(), b"decoded");
        assert_eq!(link.get_download_size(), 7);
        assert_eq!(link.get_download_current(), 7);
        assert_eq!(link.get_internal_tmp_filename_append(), None);
        assert!(link.plugin_progress_entries().is_empty());
        crate::engines::jdownloader::cleanup_test_dir(&dir);
    }
    #[test]
    fn host_plugin_default_throttle_process_files_and_multihost_match_upstream() {
        let plugin = dummy();
        let mut link = DownloadLink::new(
            "name.mp4",
            "https://dummy.example/name.mp4",
            "dummy.example",
        );
        link.set_internal_tmp_filename(Some("name.mp4"));
        let custom = link
            .get_file_output_for_plugin(None, "/d", false, false)
            .unwrap();
        let display = link
            .get_file_output_for_plugin(None, "/d", false, true)
            .unwrap();
        assert_eq!(custom, display);
        let files = plugin.list_process_files(&link, None, "/d");
        assert_eq!(files.len(), 2);
        assert_eq!(files[0], PathBuf::from("/d/name.mp4.part"));
        assert_eq!(files[1], PathBuf::from("/d/name.mp4"));

        let mut session =
            crate::engines::jdownloader::single_download_controller::SingleDownloadSession::new();
        session.set_session_download_directory(Some("/session"));
        session.set_session_download_filename(Some("session.mp4"));
        let files = plugin.list_process_files(&link, Some(&session), "/d");
        assert_eq!(files[0], PathBuf::from("/session/name.mp4.part"));
        assert_eq!(files[1], PathBuf::from("/session/name.mp4"));
        assert_eq!(files[2], PathBuf::from("/session/session.mp4"));

        let account = AccountView::new("dummy.example", "user");
        let err = plugin.handle_multihost(&mut link, &account).unwrap_err();
        assert!(err.link_status.has_status(link_status::ERROR_PLUGIN_DEFECT));

        let accounts = vec![
            AccountView::new("dummy.example", "b"),
            AccountView::new("dummy.example", "a"),
        ];
        assert_eq!(plugin.sort_accounts(&link, accounts.clone()), accounts);
        let links = vec![DownloadLink::new(
            "a",
            "https://dummy.example/a",
            "dummy.example",
        )];
        assert_eq!(
            plugin.sort_download_links(Some(&account), links.clone()),
            links
        );

        let queue = crate::engines::jdownloader::connection_throttle::WaitingQueueItem::new();
        plugin
            .wait_for_next_start_allowed(&mut link, None, &queue, &|| false, &|| 1000)
            .unwrap();
        assert_eq!(queue.last_start_timestamp(), 1000);
        assert_eq!(plugin.get_timegap_between_connections(), 50);
        queue.set_last_connection_timestamp(900);
        plugin
            .wait_for_next_connection_allowed(&queue, &|| false, &|| 1000)
            .unwrap();
        assert_eq!(queue.last_connection_timestamp(), 1000);
        queue.set_last_connection_timestamp(0);
        let err = plugin
            .wait_for_next_connection_allowed(&queue, &|| true, &|| 0)
            .unwrap_err();
        assert_eq!(
            err,
            crate::engines::jdownloader::connection_throttle::ConnectionWaitError::Interrupted(
                "Controller aborted".to_string()
            )
        );
    }
    #[test]
    fn host_plugin_is_same_account_uses_identity_semantics() {
        let plugin = dummy();
        let a = AccountView::new("dummy.example", "same");
        let b = AccountView::new("dummy.example", "same");
        assert_eq!(a, b); // 值相等但对象身份不同
        assert!(plugin.is_same_account(Some(&a), None, Some(&a), None));
        assert!(!plugin.is_same_account(Some(&a), None, Some(&b), None));
        assert!(plugin.is_same_account(None, None, None, None));
        assert!(!plugin.is_same_account(Some(&a), None, None, None));
        let proxy_a = crate::engines::jdownloader::proxy::NoProxySelector::new();
        let proxy_b = crate::engines::jdownloader::proxy::NoProxySelector::new();
        assert!(plugin.is_same_account(Some(&a), Some(&proxy_a), Some(&a), Some(&proxy_a)));
        assert!(!plugin.is_same_account(Some(&a), Some(&proxy_a), Some(&a), Some(&proxy_b)));
        assert!(!plugin.is_same_account(Some(&a), Some(&proxy_a), Some(&a), None));
    }
}
