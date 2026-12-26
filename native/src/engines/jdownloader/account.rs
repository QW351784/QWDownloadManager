//! 逐行移植自 JDownloader 2 `src/jd/plugins/{Account.java,AccountInfo.java}`：
//! 账号凭据/启停/错误与临时禁用超时/刷新超时/账号类型与 premium 到期时间、
//! 账号信息（流量、余额、积分、有效期、状态）与账号级 Cookie 存储、对象存储校验。
//! 上游 Copyright (C) 2008 JD-Team support@jdownloader.org（GPL-3.0，按 AGPL-3.0-or-later 兼容移植）。
//! 未移植（依赖 Browser/GUI/真实账号插件）：
//! 插件密码更新钩子、Cookie 完整字段解析；多主机支持列表白名单归一化已按
//! `AccountInfo.setMultiHostSupport/V2` 移植到本文件（依赖 `PluginFinder` 与 `HostPluginRegistry`）；
//! AccountController 同步状态机与事件已在 `account_controller.rs` 移植。

use std::collections::HashMap;
use std::time::{SystemTime, UNIX_EPOCH};

use regex::Regex;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use super::contract::{DownloadLink, HostPlugin, PropertyValue};
use super::multi_host_host::{MultiHostHost, MultihosterHostStatus};
use super::plugin_finder::PluginFinder;

const VALID_UNTIL: &str = "VALID_UNTIL";
const ACCOUNT_TYPE: &str = "ACCOUNT_TYPE";
const LATEST_VALID_TIMESTAMP: &str = "LATEST_VALID_TIMESTAMP";
pub const IS_MULTI_HOSTER_ACCOUNT: &str = "IS_MULTI_HOSTER_ACCOUNT";
pub const PROPERTY_REFRESH_TIMEOUT: &str = "PROPERTY_REFRESH_TIMEOUT";
const COOKIE_STORAGE: &str = "COOKIE_STORAGE";
const OBJECT_STORAGE: &str = "OBJECT_STORAGE";
const REGTS: &str = "regts";

/// `GeneralSettings.getAccountTemporarilyDisabledDefaultTimeout()` 默认值 1 小时。
pub const DEFAULT_ACCOUNT_TEMP_DISABLED_TIMEOUT_MS: i64 = 60 * 60 * 1000;
/// `Account.getRefreshTimeout()` 默认 30 分钟，最小 5 分钟。
pub const DEFAULT_REFRESH_TIMEOUT_MS: i64 = 30 * 60 * 1000;
pub const MIN_REFRESH_TIMEOUT_MS: i64 = 5 * 60 * 1000;

/// `org.jdownloader.plugins.components.antiDDoSForHost.antiDDoSCookiePattern`：
/// CF/Incapsula/Sucuri/BlazingFast 防 DDoS Cookie 不进入账号级 Cookie 存储。
pub const ANTI_DDOS_COOKIE_PATTERN: &str = "__cfduid|cf_clearance|visid_incap_\\d+|incap_ses_\\d+_\\d+|sucuri_cloudproxy_uuid_[a-f0-9]+|rcksid|BLAZINGFAST-WEB-PROTECT";

/// `setNextDayAsTempTimeout` 默认日期格式（HTTP `Date` 头）。
pub const DEFAULT_NEXT_DAY_DATE_FORMATTER: &str = "EEE, dd MMM yyyy HH:mm:ss z";
/// `setNextDayAsTempTimeout` 中 `failOverTime <= 0` 时的默认 1 小时。
pub const DEFAULT_NEXT_DAY_FAILOVER_MS: i64 = 60 * 60 * 1000;

/// `setNextDayAsTempTimeout` 的 GMT 次日 00:01:00 计算：`stTomorrow - serverTime`。
pub fn next_day_reset_offset_ms(server_ms: i64) -> i64 {
    let day = server_ms.div_euclid(86_400_000);
    let tomorrow = (day + 1) * 86_400_000 + 60_000;
    tomorrow - server_ms
}

pub fn current_time_millis() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_millis() as i64)
        .unwrap_or(0)
}

/// 对应 `Account.AccountError`。
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum AccountError {
    TempDisabled,
    Expired,
    Invalid,
    PluginError,
}

/// 对应 `Account.AccountType`。
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum AccountType {
    Free,
    Premium,
    Lifetime,
    Unknown,
}

impl AccountType {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Free => "FREE",
            Self::Premium => "PREMIUM",
            Self::Lifetime => "LIFETIME",
            Self::Unknown => "UNKNOWN",
        }
    }

    pub fn default_status(self) -> String {
        let text = self.as_str();
        let mut chars = text.chars();
        match chars.next() {
            Some(first) => format!(
                "{}{} Account",
                first.to_ascii_uppercase(),
                chars.as_str().to_ascii_lowercase()
            ),
            None => "Unknown Account".to_string(),
        }
    }
}

/// 对应 `AccountProperty.Property`（用于账号属性变化通知）。
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum AccountProperty {
    Error,
    Enabled,
    Password,
    Username,
}

/// 对应 `AccountProperty` 事件快照。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AccountPropertyEvent {
    pub property: AccountProperty,
    pub value: Option<String>,
}

/// 对应 `AccountInfo` 中不依赖插件查找器的账号配额/有效期状态。
#[derive(Clone, Debug, PartialEq)]
pub struct AccountInfo {
    account_valid_until: i64,
    account_last_valid_until: i64,
    account_traffic_left: i64,
    account_traffic_max: i64,
    account_files_num: i64,
    account_premium_points: i64,
    account_account_balance: i64,
    account_used_space: i64,
    account_status: Option<String>,
    account_create_time: i64,
    special_traffic: bool,
    account_traffic_refill: bool,
    properties: HashMap<String, PropertyValue>,
}

impl Default for AccountInfo {
    fn default() -> Self {
        Self {
            account_valid_until: -1,
            account_last_valid_until: -1,
            account_traffic_left: -1,
            account_traffic_max: -1,
            account_files_num: -1,
            account_premium_points: -1,
            account_account_balance: -1,
            account_used_space: -1,
            account_status: None,
            account_create_time: 0,
            special_traffic: false,
            account_traffic_refill: true,
            properties: HashMap::new(),
        }
    }
}

impl AccountInfo {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn is_traffic_refill(&self) -> bool {
        self.account_traffic_refill
    }

    pub fn set_traffic_refill(&mut self, value: bool) {
        self.account_traffic_refill = value;
    }

    pub fn get_create_time(&self) -> i64 {
        self.account_create_time
    }

    pub fn set_create_time(&mut self, value: i64) {
        self.account_create_time = value;
    }

    pub fn set_special_traffic(&mut self, value: bool) {
        self.special_traffic = value;
    }

    pub fn is_special_traffic(&self) -> bool {
        self.special_traffic
    }

    pub fn get_account_balance(&self) -> i64 {
        self.account_account_balance
    }

    pub fn get_files_num(&self) -> i64 {
        self.account_files_num
    }

    pub fn get_premium_points(&self) -> i64 {
        self.account_premium_points
    }

    pub fn get_status(&self) -> Option<&str> {
        self.account_status.as_deref()
    }

    /// 对应 `getTrafficLeft()`：`Math.max(0, account_trafficLeft)`，
    /// 未限制流量（-1）时返回 0。
    pub fn get_traffic_left(&self) -> i64 {
        self.account_traffic_left.max(0)
    }

    /// 对应 `getTrafficMax()`：`Math.max(getTrafficLeft(), account_trafficMax)`。
    pub fn get_traffic_max(&self) -> i64 {
        self.get_traffic_left().max(self.account_traffic_max)
    }

    pub fn get_used_space(&self) -> i64 {
        self.account_used_space
    }

    pub fn get_valid_until(&self) -> i64 {
        self.account_valid_until
    }

    pub fn get_last_valid_until(&self) -> i64 {
        self.account_last_valid_until
    }

    pub fn is_expired_at(&self, now_ms: i64) -> bool {
        let valid_until = self.get_valid_until();
        if valid_until < 0 {
            return false;
        }
        if valid_until == 0 {
            return true;
        }
        valid_until < now_ms
    }

    pub fn is_expired(&self) -> bool {
        self.is_expired_at(current_time_millis())
    }

    pub fn set_account_balance(&mut self, value: i64) {
        self.account_account_balance = value.max(0);
    }

    /// 对应 `setAccountBalance(String)`：金额字符串按元解析，乘 100 转分后截断为 long。
    pub fn set_account_balance_str(&mut self, value: &str) -> Result<(), String> {
        let parsed = value
            .trim()
            .parse::<f64>()
            .map_err(|error| format!("无效的账号余额: {value} ({error})"))?;
        self.set_account_balance((parsed * 100.0) as i64);
        Ok(())
    }

    pub fn set_expired(&mut self, expired: bool) {
        if expired {
            self.set_valid_until(0);
        } else {
            self.set_valid_until(-1);
        }
    }

    pub fn set_files_num(&mut self, value: i64) {
        self.account_files_num = value.max(0);
    }

    pub fn set_premium_points(&mut self, value: i64) {
        self.account_premium_points = value.max(0);
    }

    pub fn set_premium_points_str(&mut self, value: &str) -> Result<(), String> {
        let parsed = value
            .trim()
            .parse::<i64>()
            .map_err(|error| format!("无效的积分: {value} ({error})"))?;
        self.set_premium_points(parsed);
        Ok(())
    }

    pub fn set_status(&mut self, value: Option<&str>) {
        self.account_status = value.map(str::to_string);
    }

    pub fn set_traffic_left(&mut self, value: i64) {
        self.account_traffic_left = value.max(0);
    }

    /// 对应 `setTrafficLeft(String freeTraffic)`：`SizeFormatter.getSize(freeTraffic, true, true)`。
    pub fn set_traffic_left_str(&mut self, value: &str) {
        let size = super::size_formatter::get_size_with_options(value, true, true);
        self.set_traffic_left(size);
    }

    pub fn set_unlimited_traffic(&mut self) {
        self.account_traffic_left = -1;
    }

    pub fn is_unlimited_traffic(&self) -> bool {
        self.account_traffic_left == -1
    }

    pub fn set_traffic_max(&mut self, value: i64) {
        self.account_traffic_max = value.max(0);
    }

    /// 对应 `setTrafficMax(String trafficMax)`。
    pub fn set_traffic_max_str(&mut self, value: &str) {
        let size = super::size_formatter::get_size_with_options(value, true, true);
        self.set_traffic_max(size);
    }

    pub fn set_used_space(&mut self, value: i64) {
        self.account_used_space = value.max(0);
    }

    /// 对应 `setUsedSpace(String string)`。
    pub fn set_used_space_str(&mut self, value: &str) {
        let size = super::size_formatter::get_size_with_options(value, true, true);
        self.set_used_space(size);
    }

    /// 对应 `setValidUntil(long, Browser)`：`validuntil == -1` 表示永不过期；
    /// 有服务器时间时按 `validuntil + (本地当前时间 - 服务器时间)` 校正时钟偏差，
    /// 否则回退直接写入并返回 `false`。
    pub fn set_valid_until_with_server_time(
        &mut self,
        valid_until: i64,
        server_time: i64,
        now_ms: i64,
    ) -> bool {
        if valid_until == -1 {
            self.set_valid_until(-1);
            return true;
        }
        if server_time > 0 {
            self.set_valid_until(valid_until + (now_ms - server_time));
            true
        } else {
            self.set_valid_until(valid_until);
            false
        }
    }

    /// -1 = Expires never
    pub fn set_valid_until(&mut self, valid_until: i64) {
        self.account_valid_until = valid_until;
    }

    pub fn set_last_valid_until(&mut self, valid_until: i64) {
        self.account_last_valid_until = valid_until;
    }

    /// 对应 `AccountInfo.getTimestampInServerContext(Browser, long)`。
    /// 对应 `AccountInfo` 继承自 `Property` 的通用属性表（`getProperty`/`setProperty`）。
    pub fn get_property(&self, key: &str) -> Option<&PropertyValue> {
        self.properties.get(key)
    }

    pub fn get_properties(&self) -> &HashMap<String, PropertyValue> {
        &self.properties
    }

    /// 对应继承自 `Property` 的 `setProperties(Map)`：整表替换。
    pub fn set_properties(&mut self, properties: HashMap<String, PropertyValue>) {
        self.properties = properties;
    }

    pub fn set_property(&mut self, key: &str, value: Option<PropertyValue>) {
        match value {
            Some(value) => {
                self.properties.insert(key.to_string(), value);
            }
            None => {
                self.properties.remove(key);
            }
        }
    }

    pub fn remove_property(&mut self, key: &str) {
        self.properties.remove(key);
    }

    /// 对应 `AccountInfo.getMultiHostSupport()`：非 `List` 或空列表都返回 null。
    pub fn get_multi_host_support(&self) -> Option<&[String]> {
        match self.get_property("multiHostSupport") {
            Some(PropertyValue::StrList(list)) if !list.is_empty() => Some(list.as_slice()),
            _ => None,
        }
    }

    /// 对应 `setMultiHostSupportV2` 收尾写入 `multiHostSupport` 列表。
    pub fn set_multi_host_support(&mut self, values: Option<Vec<String>>) {
        match values {
            Some(values) => {
                self.set_property("multiHostSupport", Some(PropertyValue::StrList(values)))
            }
            None => self.remove_property("multiHostSupport"),
        }
    }

    /// 对应 `AccountInfo.setMultiHostSupport(PluginForHost, List<String>, PluginFinder)`：
    /// 把字符串域名包装成 `MultiHostHost` 后转交 V2 白名单评估。
    pub fn set_multi_host_support_from_strings(
        &mut self,
        multi_host_plugin: Option<&dyn HostPlugin>,
        multi_host_support_list: Option<&[String]>,
        plugin_finder: &PluginFinder<'_>,
    ) -> Option<Vec<String>> {
        let mut mhosts: Vec<MultiHostHost> = multi_host_support_list
            .unwrap_or(&[])
            .iter()
            .map(|domain| MultiHostHost::with_domain(domain))
            .collect();
        self.set_multi_host_support_v2(multi_host_plugin, &mut mhosts, plugin_finder)
    }

    /// 对应 `AccountInfo.setMultiHostSupportV2(PluginForHost, List<MultiHostHost>, PluginFinder)`：
    /// 清洗/过滤域名 -> 按插件 host 精确命中或 sitesSupportedNames 精确/前缀匹配 ->
    /// 过滤离线、fallback、allowHandle 拒绝、非 WORKING/WORKING_UNSTABLE 的候选 ->
    /// 仅保留唯一候选并把域名改写为插件规范 host，去重排序后写回 `multiHostSupport` 属性。
    /// 说明：上游 logger 日志与 `finalresults2` 返回值本层不输出；中间状态仍写回传入条目。
    pub fn set_multi_host_support_v2(
        &mut self,
        multi_host_plugin: Option<&dyn HostPlugin>,
        multi_host_support_list: &mut [MultiHostHost],
        plugin_finder: &PluginFinder<'_>,
    ) -> Option<Vec<String>> {
        const PROPERTY_MULTI_HOST_SUPPORT: &str = "multiHostSupport";
        const INVALID_TOKENS: [&str; 9] = [
            "http",
            "directhttp",
            "https",
            "file",
            "up",
            "upload",
            "video",
            "torrent",
            "ftp",
        ];
        if multi_host_support_list.is_empty() {
            self.remove_property(PROPERTY_MULTI_HOST_SUPPORT);
            return None;
        }
        let registry = plugin_finder.registry();
        let mut clean_list: HashMap<String, usize> = HashMap::new();
        let mut clean_order: Vec<String> = Vec::new();
        let mut mapping: HashMap<String, Vec<&dyn HostPlugin>> = HashMap::new();

        for (index, mhost) in multi_host_support_list.iter().enumerate() {
            let mut cleaned_domains: Vec<String> = Vec::new();
            let mut maindomain_cleaned: Option<String> = None;
            for domain in mhost.get_domains() {
                let cleaned: String = domain
                    .to_lowercase()
                    .chars()
                    .filter(|character| !character.is_whitespace())
                    .collect();
                if cleaned.is_empty() {
                    continue;
                }
                if INVALID_TOKENS.iter().any(|token| cleaned.contains(token)) {
                    continue;
                }
                if maindomain_cleaned.is_none() {
                    maindomain_cleaned = Some(cleaned.clone());
                }
                cleaned_domains.push(cleaned);
            }
            let Some(maindomain) = maindomain_cleaned else {
                continue;
            };
            if !clean_list.contains_key(&maindomain) {
                clean_order.push(maindomain.clone());
            }
            clean_list.insert(maindomain.clone(), index);

            let mut safe_hit: Option<&dyn HostPlugin> = None;
            let mut hits: Vec<&dyn HostPlugin> = Vec::new();
            for plugin in registry.plugins() {
                let plugin_ref = plugin.as_ref();
                let mut exact_match = false;
                for domain in &cleaned_domains {
                    if *domain == plugin_ref.host() {
                        safe_hit = Some(plugin_ref);
                        exact_match = true;
                        break;
                    }
                }
                if exact_match {
                    break;
                }
                let site_supported_names = plugin_ref.sites_supported();
                for site_supported_name in &site_supported_names {
                    if cleaned_domains
                        .iter()
                        .any(|domain| domain == site_supported_name)
                    {
                        safe_hit = Some(plugin_ref);
                        exact_match = true;
                        break;
                    }
                }
                if exact_match {
                    break;
                }
                let mut unsafe_hit = false;
                'domains: for domain in &cleaned_domains {
                    for site_supported_name in &site_supported_names {
                        if site_supported_name.starts_with(domain.as_str()) {
                            hits.push(plugin_ref);
                            unsafe_hit = true;
                            break 'domains;
                        }
                    }
                }
                if unsafe_hit {
                    continue;
                }
            }
            if let Some(safe) = safe_hit {
                hits.clear();
                hits.push(safe);
            }
            if hits.is_empty() {
                continue;
            }
            let entry = mapping.entry(maindomain).or_default();
            for hit in hits {
                if !entry.iter().any(|existing| existing.host() == hit.host()) {
                    entry.push(hit);
                }
            }
        }

        let mut final_results: Vec<String> = Vec::new();
        for maindomain_cleaned in &clean_order {
            let Some(index) = clean_list.get(maindomain_cleaned).copied() else {
                continue;
            };
            let mhost = &mut multi_host_support_list[index];
            let Some(plugins) = mapping.get(maindomain_cleaned) else {
                mhost.set_status(Some(
                    MultihosterHostStatus::DeactivatedJdownloaderUnsupported,
                ));
                continue;
            };
            let mut best: Vec<&dyn HostPlugin> = Vec::new();
            for plugin in plugins {
                if plugin.is_offline_plugin() {
                    continue;
                }
                if plugin.is_fallback_plugin() {
                    continue;
                }
                if let Some(multi_host_plugin) = multi_host_plugin {
                    if plugin.has_allow_handle() {
                        let link = DownloadLink::new("", "", plugin.host());
                        if !plugin.allow_handle(&link, multi_host_plugin) {
                            continue;
                        }
                    }
                }
                best.push(*plugin);
            }
            if best.len() != 1 {
                continue;
            }
            let host_is_working_according_to_multihost = matches!(
                mhost.get_status(),
                MultihosterHostStatus::Working | MultihosterHostStatus::WorkingUnstable
            );
            if !host_is_working_according_to_multihost {
                continue;
            }
            let plugin_host = best[0].host();
            if !final_results.contains(&plugin_host) {
                final_results.push(plugin_host.clone());
            }
            mhost.domains.clear();
            mhost.add_domain(&plugin_host);
        }

        if final_results.is_empty() {
            self.remove_property(PROPERTY_MULTI_HOST_SUPPORT);
            return None;
        }
        super::natural_order::natural_order_sort(&mut final_results);
        self.set_property(
            PROPERTY_MULTI_HOST_SUPPORT,
            Some(PropertyValue::StrList(final_results.clone())),
        );
        Some(final_results)
    }

    /// 对应 `AccountInfo.getMultiHostSupport2()`：把 `multiHostSupport` 字符串列表包装为
    /// `MultiHostHost`（name 与 domains 均为该域名）；列表缺失/空返回 `None`。
    pub fn get_multi_host_support2(&self) -> Option<Vec<MultiHostHost>> {
        let domains = self.get_multi_host_support()?;
        if domains.is_empty() {
            return None;
        }
        Some(
            domains
                .iter()
                .map(|domain| MultiHostHost::with_domain(domain))
                .collect(),
        )
    }

    /// 对应 `AccountInfo.getMultihostSupportedHost(String domain)`：按顺序找到第一个
    /// `supportsDomain(domain)` 为真的条目；无列表或无匹配返回 `None`。
    pub fn get_multihost_supported_host(&self, domain: &str) -> Option<MultiHostHost> {
        let mhosts = self.get_multi_host_support2()?;
        if mhosts.is_empty() {
            return None;
        }
        mhosts
            .into_iter()
            .find(|mhost| mhost.supports_domain(Some(domain)))
    }

    pub fn get_timestamp_in_server_context(timestamp: i64, server_time: i64, now_ms: i64) -> i64 {
        if server_time > 0 {
            timestamp + (now_ms - server_time)
        } else {
            timestamp
        }
    }
}

/// 对应 `org.appwork.storage.CookieStorable` 的账号级存储子集。
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct CookieStorable {
    pub key: String,
    pub value: String,
    pub domain: Option<String>,
    pub path: Option<String>,
    pub expires: Option<i64>,
    pub host_only: bool,
}

impl CookieStorable {
    pub fn new(key: impl Into<String>, value: impl Into<String>) -> Self {
        Self {
            key: key.into(),
            value: value.into(),
            domain: None,
            path: None,
            expires: None,
            host_only: false,
        }
    }

    pub fn is_expired(&self, now_ms: i64) -> bool {
        self.expires.is_some_and(|expires| expires <= now_ms)
    }
}

fn anti_ddos_cookie_regex() -> &'static Regex {
    static PATTERN: std::sync::OnceLock<Regex> = std::sync::OnceLock::new();
    PATTERN.get_or_init(|| Regex::new(ANTI_DDOS_COOKIE_PATTERN).expect("valid anti-ddos pattern"))
}

/// 对应 `Account.getListOfCookieStorables`。
pub fn get_list_of_cookie_storables(
    cookies: Option<&[CookieStorable]>,
    now_ms: i64,
) -> Option<Vec<CookieStorable>> {
    let cookies = cookies?;
    Some(
        cookies
            .iter()
            .filter(|cookie| !cookie.key.is_empty() && !cookie.is_expired(now_ms))
            .cloned()
            .collect(),
    )
}

/// 对应 `Account.getListOfCookieStorablesWithoutAntiDdosCookies`。
pub fn get_list_of_cookie_storables_without_anti_ddos(
    cookies: Option<&[CookieStorable]>,
    now_ms: i64,
) -> Option<Vec<CookieStorable>> {
    let cookies = cookies?;
    let pattern = anti_ddos_cookie_regex();
    Some(
        cookies
            .iter()
            .filter(|cookie| {
                !cookie.key.is_empty()
                    && !pattern.is_match(&cookie.key)
                    && !cookie.is_expired(now_ms)
            })
            .cloned()
            .collect(),
    )
}

/// 对应 `jd.plugins.Account` 的纯状态部分（不含插件实例与控制器引用）。
#[derive(Debug)]
pub struct Account {
    user: Option<String>,
    pass: Option<String>,
    enabled: bool,
    concurrent_use_possible: bool,
    tmp_disabled_timeout: i64,
    id: u64,
    hoster: Option<String>,
    hoster_history: Option<Vec<String>>,
    accinfo: Option<AccountInfo>,
    updatetime: i64,
    max_downloads: i32,
    is_multi: bool,
    is_multi_plugin: bool,
    error: Option<AccountError>,
    error_string: Option<String>,
    checking: bool,
    properties: HashMap<String, PropertyValue>,
    events: Vec<AccountPropertyEvent>,
    created_at_ms: i64,
}

static NEXT_ACCOUNT_ID: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);

impl Account {
    pub fn new(user: &str, pass: &str) -> Self {
        Self::with_optional(Some(user), Some(pass))
    }

    pub fn with_optional(user: Option<&str>, pass: Option<&str>) -> Self {
        Self {
            user: user.map(trim_bom),
            pass: pass.map(trim_bom),
            enabled: true,
            concurrent_use_possible: true,
            tmp_disabled_timeout: -1,
            id: NEXT_ACCOUNT_ID.fetch_add(1, std::sync::atomic::Ordering::Relaxed),
            hoster: None,
            hoster_history: None,
            accinfo: None,
            updatetime: 0,
            max_downloads: 0,
            is_multi: false,
            is_multi_plugin: false,
            error: None,
            error_string: None,
            checking: false,
            properties: HashMap::new(),
            events: Vec::new(),
            created_at_ms: current_time_millis(),
        }
    }

    pub fn is_concurrent_use_possible(&self) -> bool {
        self.concurrent_use_possible
    }

    pub fn set_concurrent_use_possible(&mut self, value: bool) {
        self.concurrent_use_possible = value;
    }

    /// 对应 `storeObject(storageID, object)`：写入凭据校验摘要、JSON 与时间戳。
    pub fn store_object(&mut self, storage_id: &str, object: &serde_json::Value, now_ms: i64) {
        let validation = self.credential_hash();
        self.set_property(
            format!("{OBJECT_STORAGE}.validation.{storage_id}"),
            Some(PropertyValue::Str(validation)),
        );
        self.set_property(
            format!("{OBJECT_STORAGE}.object.{storage_id}"),
            Some(PropertyValue::Str(object.to_string())),
        );
        self.set_property(
            format!("{OBJECT_STORAGE}.ts.{storage_id}"),
            Some(PropertyValue::Int(now_ms)),
        );
    }

    pub fn clear_object(&mut self, storage_id: &str) {
        for suffix in ["validation", "object", "ts"] {
            self.remove_property(&format!("{OBJECT_STORAGE}.{suffix}.{storage_id}"));
        }
    }

    /// 对应 `restoreObject(storageID, type)`：凭据变更后摘要不匹配则清理并返回 `None`。
    pub fn restore_object(&mut self, storage_id: &str) -> Option<serde_json::Value> {
        let key = format!("{OBJECT_STORAGE}.object.{storage_id}");
        if self.get_property(&key).is_none() {
            return None;
        }
        let stored_validation =
            self.get_string_property(&format!("{OBJECT_STORAGE}.validation.{storage_id}"), None);
        if stored_validation.as_deref() == Some(self.credential_hash().as_str()) {
            let raw = self.get_string_property(&key, None)?;
            return serde_json::from_str(&raw).ok();
        }
        self.clear_object(storage_id);
        None
    }

    pub fn get_object_time_stamp(&self, storage_id: &str) -> i64 {
        self.get_long_property(&format!("{OBJECT_STORAGE}.ts.{storage_id}"), -1)
    }

    /// 对应 `saveCookies(Cookies, ID)`：过滤过期与防 DDoS Cookie 后以凭据摘要校验存储。
    pub fn save_cookies(
        &mut self,
        cookies: Option<&[CookieStorable]>,
        id: &str,
        now_ms: i64,
    ) -> i64 {
        let validation = self.credential_hash();
        let list =
            get_list_of_cookie_storables_without_anti_ddos(cookies, now_ms).unwrap_or_default();
        self.set_property(
            COOKIE_STORAGE.to_string(),
            Some(PropertyValue::Str(validation)),
        );
        let storage_id = format!("{COOKIE_STORAGE}:{id}");
        if let Ok(serialized) = serde_json::to_string(&list) {
            self.set_property(storage_id, Some(PropertyValue::Str(serialized)));
        }
        let timestamp_id = format!("{COOKIE_STORAGE}:TS:{id}");
        self.set_property(timestamp_id, Some(PropertyValue::Int(now_ms)));
        now_ms
    }

    pub fn clear_cookies(&mut self, id: &str) {
        self.remove_property(&format!("{COOKIE_STORAGE}:{id}"));
        self.remove_property(&format!("{COOKIE_STORAGE}:TS:{id}"));
    }

    pub fn get_cookies_time_stamp(&self, id: &str) -> i64 {
        self.get_long_property(&format!("{COOKIE_STORAGE}:TS:{id}"), -1)
    }

    /// 对应 `loadCookies(ID)`：凭据摘要不匹配、JSON 损坏或无内容时清理并返回 `None`。
    pub fn load_cookies(&mut self, id: &str, now_ms: i64) -> Option<Vec<CookieStorable>> {
        let validation = self.credential_hash();
        if self.get_string_property(COOKIE_STORAGE, None).as_deref() == Some(validation.as_str()) {
            let storage_id = format!("{COOKIE_STORAGE}:{id}");
            if let Some(serialized) = self.get_string_property(&storage_id, None) {
                if !serialized.is_empty() {
                    if let Ok(cookies) = serde_json::from_str::<Vec<CookieStorable>>(&serialized) {
                        let ret = cookies
                            .into_iter()
                            .filter(|cookie| !cookie.is_expired(now_ms))
                            .collect::<Vec<_>>();
                        return Some(ret);
                    }
                }
            }
        }
        self.clear_cookies(id);
        None
    }

    /// 对应 `Account.loadUserCookies()`：用户把 Cookie JSON 填在密码栏时解析为 Cookie 列表。
    /// 支持浏览器扩展导出的数组对象（`key`/`name`、`value`、`domain`、`path`、`expires`/
    /// `expirationDate`、`hostOnly`）；无法解析或空数组返回 `None`。
    pub fn load_user_cookies(&self) -> Option<Vec<CookieStorable>> {
        let raw = self.pass.as_deref()?.trim();
        if raw.is_empty() {
            return None;
        }
        let value: serde_json::Value = serde_json::from_str(raw).ok()?;
        let items = value.as_array()?;
        let mut cookies = Vec::new();
        for item in items {
            let object = item.as_object()?;
            let key = object
                .get("key")
                .or_else(|| object.get("name"))
                .and_then(serde_json::Value::as_str)?;
            let value = object.get("value").and_then(serde_json::Value::as_str)?;
            if key.is_empty() {
                continue;
            }
            let expires = object
                .get("expires")
                .or_else(|| object.get("expirationDate"))
                .and_then(serde_json::Value::as_f64)
                .filter(|seconds| *seconds > 0.0)
                .map(|seconds| (seconds * 1000.0) as i64);
            let host_only = object
                .get("hostOnly")
                .and_then(serde_json::Value::as_bool)
                .unwrap_or(false);
            cookies.push(CookieStorable {
                key: key.to_string(),
                value: value.to_string(),
                domain: object
                    .get("domain")
                    .and_then(serde_json::Value::as_str)
                    .map(str::to_string),
                path: object
                    .get("path")
                    .and_then(serde_json::Value::as_str)
                    .map(str::to_string),
                expires,
                host_only,
            });
        }
        if cookies.is_empty() {
            None
        } else {
            Some(cookies)
        }
    }

    /// 对应 `Account.loadUserCookies() != null`：密码栏是否提供了可用 Cookie。
    pub fn has_user_cookies(&self) -> bool {
        self.load_user_cookies().is_some()
    }

    pub fn get_tmp_disabled_timeout(&self) -> i64 {
        self.tmp_disabled_timeout.max(-1)
    }

    pub fn set_tmp_disabled_timeout(&mut self, value: i64) {
        self.tmp_disabled_timeout = value;
    }

    pub fn get_hoster_history(&self) -> Option<&[String]> {
        self.hoster_history.as_deref()
    }

    pub fn set_hoster_history(&mut self, hoster_history: Option<&[String]>) {
        self.hoster_history = hoster_history
            .filter(|items| !items.is_empty())
            .map(|items| items.to_vec());
    }

    pub fn is_multi_plugin(&self) -> bool {
        self.is_multi_plugin
    }

    pub fn set_is_multi_plugin(&mut self, value: bool) {
        self.is_multi_plugin = value;
    }

    pub fn get_max_simultan_downloads(&self) -> i32 {
        self.max_downloads
    }

    /// -1 = unlimited, 0 = deprecated fallback, >0 = direct limit；负数统一存为 -1。
    pub fn set_max_simultan_downloads(&mut self, max: i32) {
        self.max_downloads = if max < 0 { -1 } else { max };
    }

    pub fn get_pass(&self) -> Option<String> {
        self.pass.clone()
    }

    pub fn is_valid(&self) -> bool {
        matches!(self.error, None | Some(AccountError::TempDisabled))
    }

    pub fn get_last_valid_timestamp(&self) -> i64 {
        self.get_long_property(LATEST_VALID_TIMESTAMP, -1)
    }

    pub fn set_valid(&mut self, valid: bool, now_ms: i64) {
        if valid {
            if self.error == Some(AccountError::Invalid) {
                self.set_error(None, -1, None, true, now_ms);
            }
        } else {
            self.set_error(Some(AccountError::Invalid), -1, None, true, now_ms);
        }
    }

    pub fn last_update_time(&self) -> i64 {
        self.updatetime
    }

    pub fn set_update_time(&mut self, value: i64) {
        self.updatetime = value;
    }

    pub fn get_hoster(&self) -> Option<&str> {
        self.hoster.as_deref()
    }

    pub fn set_hoster(&mut self, hoster: Option<&str>) {
        self.hoster = hoster.map(str::to_string);
    }

    pub fn set_checking(&mut self, value: bool) {
        self.checking = value;
    }

    pub fn is_checking(&self) -> bool {
        self.checking
    }

    pub fn get_account_info(&self) -> Option<&AccountInfo> {
        self.accinfo.as_ref()
    }

    /// 对应 Java 可变 `AccountInfo` 引用（`getAccountInfo()` 返回对象后原地写入字段）。
    pub fn account_info_mut(&mut self) -> Option<&mut AccountInfo> {
        self.accinfo.as_mut()
    }

    /// 对应 `setAccountInfo(AccountInfo)`：premium 且未过期时记录
    /// `VALID_UNTIL`，状态为空时按账号类型填充默认文案。
    pub fn set_account_info(&mut self, info: Option<AccountInfo>) {
        self.accinfo = info;
        let account_type = self.get_type();
        let premium_valid_until = self
            .accinfo
            .as_ref()
            .filter(|info| {
                account_type == AccountType::Premium
                    && !info.is_expired()
                    && info.get_valid_until() > 0
            })
            .map(AccountInfo::get_valid_until);
        if let Some(valid_until) = premium_valid_until {
            self.set_valid_premium_until(valid_until);
        }
        if let Some(info) = self.accinfo.as_mut() {
            if info.get_status().is_none() {
                let status = account_type.default_status();
                info.set_status(Some(&status));
            }
        }
    }

    fn set_valid_premium_until(&mut self, valid_until: i64) {
        self.set_property(
            VALID_UNTIL.to_string(),
            Some(PropertyValue::Int(valid_until)),
        );
    }

    pub fn get_valid_premium_until(&self) -> i64 {
        let mut ret = -1;
        if let Some(info) = self.accinfo.as_ref() {
            if self.get_type() == AccountType::Premium && !info.is_expired() {
                ret = info.get_valid_until();
            }
        }
        if ret <= 0 {
            ret = self.get_long_property(VALID_UNTIL, 0);
        }
        ret
    }

    pub fn get_user(&self) -> Option<&str> {
        self.user.as_deref()
    }

    pub fn is_enabled(&self) -> bool {
        self.enabled
    }

    pub fn get_id(&self) -> u64 {
        self.id
    }

    pub fn set_id(&mut self, id: u64) {
        if id > 0 {
            self.id = id;
            // 恢复持久化账号后提高全局分配水位，避免新账号与已载入 ID 冲突。
            let mut current = NEXT_ACCOUNT_ID.load(std::sync::atomic::Ordering::Relaxed);
            while current <= id {
                match NEXT_ACCOUNT_ID.compare_exchange(
                    current,
                    id + 1,
                    std::sync::atomic::Ordering::Relaxed,
                    std::sync::atomic::Ordering::Relaxed,
                ) {
                    Ok(_) => break,
                    Err(actual) => current = actual,
                }
            }
        }
    }

    /// `setNextDayAsTempTimeout` 的日期解析/失败回退实现。
    /// `date_header` 对应 `br.getHttpConnection().getHeaderField("Date")`；`formatter` 为
    /// `None` 或默认格式时按 HTTP 日期解析，其余自定义格式无法解析时退回 `fail_over_time`。
    /// 日期合法时按 GMT 次日 00:01:00 计算 `result = now_ms + (stTomorrow - serverTime)`，
    /// 再走 `set_error(TEMP_DISABLED, timeout, error_string)`（与上游相同）。
    pub fn set_next_day_as_temp_timeout(
        &mut self,
        date_header: Option<&str>,
        formatter: Option<&str>,
        fail_over_time: i64,
        error_string: Option<&str>,
        now_ms: i64,
    ) {
        let mut result = -1i64;
        let fail_over_time = if fail_over_time <= 0 {
            DEFAULT_NEXT_DAY_FAILOVER_MS
        } else {
            fail_over_time
        };
        if let Some(date_string) = date_header {
            let default_formatter = formatter
                .map(|value| value == DEFAULT_NEXT_DAY_DATE_FORMATTER)
                .unwrap_or(true);
            if default_formatter {
                if let Ok(parsed) = httpdate::parse_http_date(date_string) {
                    if let Ok(duration) = parsed.duration_since(UNIX_EPOCH) {
                        let server_time = duration.as_millis() as i64;
                        let st_tomorrow_difference = next_day_reset_offset_ms(server_time);
                        result = now_ms.saturating_add(st_tomorrow_difference);
                    }
                }
            }
        }
        let timeout = if result > 0 { result } else { fail_over_time };
        self.set_error(
            Some(AccountError::TempDisabled),
            timeout,
            error_string,
            true,
            now_ms,
        );
    }

    pub fn is_temp_disabled_at(&mut self, now_ms: i64) -> bool {
        if self.error == Some(AccountError::TempDisabled) {
            if self.get_tmp_disabled_timeout() < 0 || now_ms >= self.get_tmp_disabled_timeout() {
                self.set_tmp_disabled_timeout(-1);
                self.set_temp_disabled(false, now_ms);
                return false;
            }
            return true;
        }
        false
    }

    pub fn set_error(
        &mut self,
        error: Option<AccountError>,
        set_timeout: i64,
        error_string: Option<&str>,
        force_account_check_on_change: bool,
        now_ms: i64,
    ) {
        let error_string = if error.is_none() { None } else { error_string };
        if self.error != error || self.error_string.as_deref() != error_string {
            if error == Some(AccountError::TempDisabled) {
                let timeout = if set_timeout <= 0 {
                    now_ms + DEFAULT_ACCOUNT_TEMP_DISABLED_TIMEOUT_MS
                } else {
                    now_ms + set_timeout
                };
                self.set_tmp_disabled_timeout(timeout);
            } else {
                self.set_tmp_disabled_timeout(-1);
            }
            self.error = error;
            self.error_string = error_string.map(str::to_string);
            if force_account_check_on_change {
                self.notify_update(
                    AccountProperty::Error,
                    self.error.map(|value| format!("{value:?}")),
                );
            }
        }
    }

    pub fn get_error(&self) -> Option<AccountError> {
        self.error
    }

    pub fn get_error_string(&self) -> Option<&str> {
        self.error_string.as_deref()
    }

    pub fn set_enabled(&mut self, enabled: bool, force_account_check_on_change: bool) {
        if self.enabled != enabled {
            self.enabled = enabled;
            if force_account_check_on_change {
                let should_reset = self.accinfo.as_ref().is_some_and(AccountInfo::is_expired);
                if enabled && (!self.is_valid() || should_reset) {
                    self.set_update_time(0);
                }
                self.notify_update(AccountProperty::Enabled, Some(enabled.to_string()));
            }
        }
    }

    pub fn get_refresh_timeout(&self) -> i64 {
        let timeout = self.get_long_property(PROPERTY_REFRESH_TIMEOUT, DEFAULT_REFRESH_TIMEOUT_MS);
        if timeout <= 0 {
            DEFAULT_REFRESH_TIMEOUT_MS
        } else if timeout < MIN_REFRESH_TIMEOUT_MS {
            MIN_REFRESH_TIMEOUT_MS
        } else {
            timeout
        }
    }

    pub fn set_refresh_timeout(&mut self, refresh_timeout: i64) {
        self.set_property(
            PROPERTY_REFRESH_TIMEOUT.to_string(),
            Some(PropertyValue::Int(refresh_timeout)),
        );
    }

    pub fn refresh_timeout_reached_at(&self, now_ms: i64) -> bool {
        if self.updatetime <= 0 {
            return true;
        }
        now_ms - self.updatetime >= self.get_refresh_timeout()
    }

    pub fn set_pass(&mut self, new_pass: Option<&str>, force_account_check_on_change: bool) {
        let new_pass = new_pass.map(trim_bom);
        if self.pass != new_pass {
            self.pass = new_pass;
            if force_account_check_on_change {
                self.accinfo = None;
                self.set_update_time(0);
                self.notify_update(AccountProperty::Password, self.pass.clone());
            }
        }
    }

    pub fn set_temp_disabled(&mut self, temp_disabled: bool, now_ms: i64) {
        if temp_disabled {
            self.set_error(Some(AccountError::TempDisabled), -1, None, true, now_ms);
        } else if self.error == Some(AccountError::TempDisabled) {
            self.set_error(None, -1, None, true, now_ms);
        }
    }

    pub fn set_user(&mut self, new_user: Option<&str>) {
        let new_user = new_user.map(trim_bom);
        if self.user != new_user {
            self.user = new_user;
            self.accinfo = None;
            self.set_update_time(0);
            self.notify_update(AccountProperty::Username, self.user.clone());
        }
    }

    /// 对应 `Account.equals(Account)`：同主机、同用户名即相等；用户名为空时比较密码。
    pub fn equals_account(&self, other: &Self) -> bool {
        if self.hoster != other.hoster {
            return false;
        }
        if self.user != other.user {
            return false;
        }
        if self.user.as_deref().is_some_and(|user| !user.is_empty()) {
            return true;
        }
        self.pass == other.pass
    }

    pub fn is_multi_host(&self) -> bool {
        self.is_multi
    }

    pub fn has_ever_been_valid(&self) -> bool {
        self.get_last_valid_timestamp() != -1
    }

    pub fn set_last_valid_timestamp(&mut self, timestamp: i64) {
        self.set_property(
            LATEST_VALID_TIMESTAMP.to_string(),
            Some(PropertyValue::Int(timestamp)),
        );
    }

    pub fn set_type(&mut self, account_type: Option<AccountType>) {
        match account_type {
            None => {
                self.remove_property(ACCOUNT_TYPE);
            }
            Some(value) => {
                self.set_property(
                    ACCOUNT_TYPE.to_string(),
                    Some(PropertyValue::Str(value.as_str().to_string())),
                );
            }
        }
    }

    /// 账号是否已绑定插件（移植层以 hoster 是否已设置作为插件绑定标记）。
    pub fn has_plugin(&self) -> bool {
        self.hoster.is_some()
    }

    pub fn clone_properties(&self) -> HashMap<String, PropertyValue> {
        self.properties.clone()
    }

    /// 对应 `Account.setProperties(Map)`：整表替换并同步 `IS_MULTI_HOSTER_ACCOUNT`。
    pub fn set_properties(&mut self, properties: HashMap<String, PropertyValue>) {
        self.properties = properties;
        self.is_multi = self
            .properties
            .iter()
            .find(|(key, _)| key.eq_ignore_ascii_case(IS_MULTI_HOSTER_ACCOUNT))
            .is_some_and(|(_, value)| matches!(value, PropertyValue::Bool(true)));
    }

    pub fn set_property(&mut self, key: String, value: Option<PropertyValue>) {
        if key.eq_ignore_ascii_case(IS_MULTI_HOSTER_ACCOUNT) {
            self.is_multi = matches!(&value, Some(PropertyValue::Bool(true)));
        }
        match value {
            Some(value) => {
                self.properties.insert(key, value);
            }
            None => {
                self.properties.remove(&key);
            }
        }
    }

    pub fn remove_property(&mut self, key: &str) {
        if key.eq_ignore_ascii_case(IS_MULTI_HOSTER_ACCOUNT) {
            self.is_multi = false;
        }
        self.properties.remove(key);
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

    pub fn get_long_property(&self, key: &str, default: i64) -> i64 {
        match self.properties.get(key) {
            Some(PropertyValue::Int(value)) => *value,
            _ => default,
        }
    }

    pub fn get_register_time_stamp(&self) -> i64 {
        self.get_long_property(REGTS, -1)
    }

    pub fn set_register_time_stamp(&mut self, timestamp: i64) {
        if timestamp < 0 {
            self.remove_property(REGTS);
        } else {
            self.set_property(REGTS.to_string(), Some(PropertyValue::Int(timestamp)));
        }
    }

    pub fn get_type(&self) -> AccountType {
        match self.get_string_property(ACCOUNT_TYPE, None).as_deref() {
            Some("FREE") => AccountType::Free,
            Some("PREMIUM") => AccountType::Premium,
            Some("LIFETIME") => AccountType::Lifetime,
            Some("UNKNOWN") => AccountType::Unknown,
            _ => AccountType::Premium,
        }
    }

    /// 内部属性变化事件日志；对应上游 `notifyUpdate` 的可测试记录部分。
    pub fn get_events(&self) -> &[AccountPropertyEvent] {
        &self.events
    }

    pub fn take_events(&mut self) -> Vec<AccountPropertyEvent> {
        std::mem::take(&mut self.events)
    }

    fn notify_update(&mut self, property: AccountProperty, value: Option<String>) {
        self.events.push(AccountPropertyEvent { property, value });
    }

    fn credential_hash(&self) -> String {
        let raw = format!(
            "{}:{}",
            self.user.as_deref().unwrap_or(""),
            self.pass.as_deref().unwrap_or("")
        );
        let digest = Sha256::digest(raw.as_bytes());
        digest.iter().map(|byte| format!("{byte:02x}")).collect()
    }

    /// 对应 `Account.toString()` 的可读摘要（不包含原始密码）。
    pub fn display_string(&self) -> String {
        format!(
            "{}:***@{}={}",
            self.user.as_deref().unwrap_or(""),
            self.hoster.as_deref().unwrap_or(""),
            self.enabled
        )
    }
}

/// 对应上游 `trim(String)`：仅移除 UTF-8 BOM，不裁剪用户密码空格。
fn trim_bom(value: &str) -> String {
    value.strip_prefix('\u{feff}').unwrap_or(value).to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn account_info_traffic_balance_and_expiry() {
        let mut info = AccountInfo::new();
        assert_eq!(info.get_traffic_left(), 0);
        assert!(info.is_unlimited_traffic());
        assert_eq!(info.get_valid_until(), -1);
        assert!(!info.is_expired_at(1_000));
        assert!(info.is_traffic_refill());
        assert!(!info.is_special_traffic());

        info.set_traffic_left(-5);
        assert_eq!(info.get_traffic_left(), 0);
        info.set_traffic_left(50);
        info.set_traffic_max(30);
        assert_eq!(info.get_traffic_max(), 50);
        info.set_traffic_max(100);
        assert_eq!(info.get_traffic_max(), 100);
        info.set_unlimited_traffic();
        assert!(info.is_unlimited_traffic());
        assert_eq!(info.get_traffic_left(), 0);

        info.set_account_balance(-100);
        assert_eq!(info.get_account_balance(), 0);
        info.set_account_balance_str("12.34").unwrap();
        assert_eq!(info.get_account_balance(), 1234);
        info.set_premium_points(-1);
        assert_eq!(info.get_premium_points(), 0);
        info.set_premium_points_str(" 42 ").unwrap();
        assert_eq!(info.get_premium_points(), 42);
        info.set_files_num(-3);
        assert_eq!(info.get_files_num(), 0);
        info.set_used_space(-1);
        assert_eq!(info.get_used_space(), 0);

        info.set_valid_until(0);
        assert!(info.is_expired_at(1));
        info.set_valid_until(2_000);
        assert!(!info.is_expired_at(2_000));
        assert!(info.is_expired_at(2_001));
        info.set_expired(false);
        assert_eq!(info.get_valid_until(), -1);

        // 服务器时间比本地慢 1000ms：到期时间应延后 1000ms。
        let mut synced = AccountInfo::new();
        assert!(synced.set_valid_until_with_server_time(50_000, 9_000, 10_000));
        assert_eq!(synced.get_valid_until(), 51_000);
        assert!(!synced.set_valid_until_with_server_time(0, -1, 10_000));
        assert_eq!(synced.get_valid_until(), 0);
        assert!(synced.set_valid_until_with_server_time(-1, 1, 10_000));
        assert_eq!(synced.get_valid_until(), -1);
        assert_eq!(
            AccountInfo::get_timestamp_in_server_context(50_000, 9_000, 10_000),
            51_000
        );
        assert_eq!(
            AccountInfo::get_timestamp_in_server_context(50_000, -1, 10_000),
            50_000
        );

        info.set_traffic_refill(false);
        info.set_special_traffic(true);
        info.set_create_time(123);
        info.set_status(Some("ok"));
        info.set_last_valid_until(456);
        assert_eq!(info.get_create_time(), 123);
        assert_eq!(info.get_status(), Some("ok"));
        assert_eq!(info.get_last_valid_until(), 456);
    }

    #[test]
    fn account_credentials_errors_and_timeouts() {
        let mut account = Account::new("\u{feff}user ", " pass ");
        assert_eq!(account.get_user(), Some("user "));
        assert_eq!(account.get_pass().as_deref(), Some(" pass "));
        assert!(account.is_enabled());
        assert!(account.is_concurrent_use_possible());
        assert!(account.is_valid());
        assert_eq!(account.get_max_simultan_downloads(), 0);
        account.set_max_simultan_downloads(-5);
        assert_eq!(account.get_max_simultan_downloads(), -1);
        account.set_max_simultan_downloads(4);
        assert_eq!(account.get_max_simultan_downloads(), 4);

        // TEMP_DISABLED：默认 1 小时后到期。
        account.set_error(
            Some(AccountError::TempDisabled),
            -1,
            Some("quota"),
            true,
            1_000,
        );
        assert!(account.is_valid());
        assert_eq!(account.get_tmp_disabled_timeout(), 3_601_000);
        assert!(account.is_temp_disabled_at(1_001));
        assert!(!account.is_temp_disabled_at(3_601_000));
        assert_eq!(account.get_error(), None);
        assert_eq!(account.get_tmp_disabled_timeout(), -1);
        assert_eq!(account.get_events().len(), 2);

        account.set_error(Some(AccountError::TempDisabled), 500, None, true, 10_000);
        assert!(account.is_temp_disabled_at(10_400));
        assert!(!account.is_temp_disabled_at(10_500));

        account.set_error(Some(AccountError::Invalid), -1, None, true, 20_000);
        assert!(!account.is_valid());
        assert_eq!(account.get_tmp_disabled_timeout(), -1);
        account.set_valid(true, 20_001);
        assert!(account.is_valid());
        account.set_valid(false, 20_002);
        assert_eq!(account.get_error(), Some(AccountError::Invalid));

        // 相同 error/errorString 不重复通知。
        let events_before = account.get_events().len();
        account.set_error(Some(AccountError::Invalid), -1, None, true, 20_003);
        assert_eq!(account.get_events().len(), events_before);

        account.set_temp_disabled(false, 20_004);
        assert_eq!(account.get_error(), Some(AccountError::Invalid));
        account.set_temp_disabled(true, 20_005);
        assert!(matches!(
            account.get_error(),
            Some(AccountError::TempDisabled)
        ));
        account.set_temp_disabled(false, 20_006);

        // refresh timeout：默认 30 分钟，小于 5 分钟钳制到 5 分钟，<=0 回到默认。
        assert_eq!(account.get_refresh_timeout(), DEFAULT_REFRESH_TIMEOUT_MS);
        account.set_update_time(0);
        assert!(account.refresh_timeout_reached_at(100));
        account.set_update_time(1_000);
        assert!(!account.refresh_timeout_reached_at(1_000 + DEFAULT_REFRESH_TIMEOUT_MS - 1));
        assert!(account.refresh_timeout_reached_at(1_000 + DEFAULT_REFRESH_TIMEOUT_MS));
        account.set_refresh_timeout(1_000);
        assert_eq!(account.get_refresh_timeout(), MIN_REFRESH_TIMEOUT_MS);
        account.set_refresh_timeout(0);
        assert_eq!(account.get_refresh_timeout(), DEFAULT_REFRESH_TIMEOUT_MS);
        account.set_refresh_timeout(10 * 60 * 1000);
        assert_eq!(account.get_refresh_timeout(), 10 * 60 * 1000);
    }

    #[test]
    fn account_type_premium_and_enabled_notifications() {
        let mut account = Account::new("u", "p");
        account.set_hoster(Some("example.com"));
        assert_eq!(account.get_type(), AccountType::Premium);
        assert_eq!(AccountType::Free.default_status(), "Free Account");
        assert_eq!(AccountType::Lifetime.default_status(), "Lifetime Account");

        let future = current_time_millis() + 50_000;
        let mut info = AccountInfo::new();
        info.set_valid_until(future);
        account.set_account_info(Some(info));
        assert_eq!(
            account.get_account_info().unwrap().get_status(),
            Some("Premium Account")
        );
        assert_eq!(account.get_valid_premium_until(), future);
        assert_eq!(account.get_long_property(VALID_UNTIL, 0), future);

        account.set_account_info(None);
        assert_eq!(account.get_valid_premium_until(), future);
        let mut expired = AccountInfo::new();
        expired.set_expired(true);
        account.set_account_info(Some(expired));
        assert_eq!(
            account.get_account_info().unwrap().get_status(),
            Some("Premium Account")
        );
        assert_eq!(account.get_valid_premium_until(), future);

        account.set_type(Some(AccountType::Free));
        assert_eq!(account.get_type(), AccountType::Free);
        let mut info = AccountInfo::new();
        info.set_valid_until(80_000);
        account.set_account_info(Some(info));
        assert_eq!(
            account.get_account_info().unwrap().get_status(),
            Some("Free Account")
        );
        assert_eq!(account.get_valid_premium_until(), future);
        account.set_type(None);
        assert_eq!(account.get_type(), AccountType::Premium);

        // 启用检查：账号无效时切到启用应清空 updateTime 并发事件。
        account.set_error(Some(AccountError::Invalid), -1, None, false, 1);
        account.set_update_time(999);
        account.set_enabled(false, true);
        assert!(!account.is_enabled());
        assert_eq!(account.last_update_time(), 999);
        account.set_enabled(true, true);
        assert_eq!(account.last_update_time(), 0);
        assert!(account
            .get_events()
            .iter()
            .any(|event| event.property == AccountProperty::Enabled
                && event.value.as_deref() == Some("true")));
        // 未变化不重复通知。
        let len = account.get_events().len();
        account.set_enabled(true, true);
        assert_eq!(account.get_events().len(), len);
    }

    #[test]
    fn account_password_username_properties_and_equality() {
        let mut account = Account::new("u ", "p1");
        account.set_hoster(Some("host"));
        account.set_type(Some(AccountType::Premium));
        let mut info = AccountInfo::new();
        info.set_status(Some("custom"));
        account.set_account_info(Some(info));
        account.set_update_time(123);

        account.set_pass(Some("p1"), true);
        assert_eq!(account.last_update_time(), 123);
        account.set_pass(Some("p2"), true);
        assert_eq!(account.get_pass().as_deref(), Some("p2"));
        assert_eq!(account.last_update_time(), 0);
        assert!(account.get_account_info().is_none());
        assert!(account
            .get_events()
            .iter()
            .any(|event| event.property == AccountProperty::Password));

        account.set_update_time(456);
        account.set_user(Some("\u{feff}u "));
        assert_eq!(account.get_user(), Some("u "));
        assert_eq!(account.last_update_time(), 456);
        account.set_user(Some("other"));
        assert_eq!(account.last_update_time(), 0);
        assert!(account
            .get_events()
            .iter()
            .any(|event| event.property == AccountProperty::Username));

        assert!(account.is_concurrent_use_possible());
        account.set_concurrent_use_possible(false);
        assert!(!account.is_concurrent_use_possible());

        account.set_property(
            IS_MULTI_HOSTER_ACCOUNT.to_string(),
            Some(PropertyValue::Bool(true)),
        );
        assert!(account.is_multi_host());
        account.set_property(
            "is_multi_hoster_account".to_string(),
            Some(PropertyValue::Bool(false)),
        );
        assert!(!account.is_multi_host());
        account.remove_property(IS_MULTI_HOSTER_ACCOUNT);
        assert!(!account.is_multi_host());

        assert_eq!(account.get_register_time_stamp(), -1);
        account.set_register_time_stamp(777);
        assert_eq!(account.get_register_time_stamp(), 777);
        account.set_register_time_stamp(-1);
        assert_eq!(account.get_register_time_stamp(), -1);
        assert!(!account.has_ever_been_valid());
        account.set_last_valid_timestamp(888);
        assert!(account.has_ever_been_valid());
        assert_eq!(account.get_last_valid_timestamp(), 888);

        account.set_hoster_history(Some(&[]));
        assert!(account.get_hoster_history().is_none());
        account.set_hoster_history(Some(&["a".to_string(), "b".to_string()]));
        assert_eq!(
            account.get_hoster_history(),
            Some(["a".to_string(), "b".to_string()].as_slice())
        );

        account.set_is_multi_plugin(true);
        assert!(account.is_multi_plugin());
        account.set_checking(true);
        assert!(account.is_checking());
        account.set_id(42);
        assert_eq!(account.get_id(), 42);
        account.set_id(0);
        assert_eq!(account.get_id(), 42);

        let a = Account::new("", "p1");
        let mut b = Account::new("", "p1");
        assert!(a.equals_account(&b));
        b.set_pass(Some("p2"), false);
        assert!(!a.equals_account(&b));
        let c = Account::new("u", "x");
        let d = Account::new("u", "y");
        assert!(c.equals_account(&d));
        let mut e = Account::new("u", "x");
        e.set_hoster(Some("h"));
        assert!(!c.equals_account(&e));
        assert!(account.display_string().contains(":***@"));
    }

    #[test]
    fn account_cookie_storage_and_object_validation() {
        let mut account = Account::new("u", "p");
        let cookies = vec![
            CookieStorable::new("session", "abc"),
            CookieStorable::new("__cfduid", "blocked"),
            CookieStorable::new("incap_ses_123_456", "blocked2"),
            CookieStorable {
                expires: Some(500),
                ..CookieStorable::new("old", "gone")
            },
        ];
        assert_eq!(
            get_list_of_cookie_storables(Some(&cookies), 1_000)
                .unwrap()
                .len(),
            3
        );
        let filtered =
            get_list_of_cookie_storables_without_anti_ddos(Some(&cookies), 1_000).unwrap();
        assert_eq!(filtered.len(), 1);
        assert_eq!(filtered[0].key, "session");
        assert!(get_list_of_cookie_storables(None, 1_000).is_none());

        assert_eq!(account.save_cookies(Some(&cookies), "acc", 1_000), 1_000);
        assert_eq!(account.get_cookies_time_stamp("acc"), 1_000);
        let loaded = account.load_cookies("acc", 1_001).unwrap();
        assert_eq!(loaded.len(), 1);
        assert_eq!(loaded[0].value, "abc");
        // 凭据变化后 Cookie 摘要失效并清理。
        account.set_pass(Some("newpass"), false);
        assert!(account.load_cookies("acc", 1_002).is_none());
        assert_eq!(account.get_cookies_time_stamp("acc"), -1);

        // JSON 损坏时清理。
        account.save_cookies(Some(&[CookieStorable::new("k", "v")]), "bad", 2_000);
        account.set_property(
            "COOKIE_STORAGE:bad".to_string(),
            Some(PropertyValue::Str("{broken".to_string())),
        );
        assert!(account.load_cookies("bad", 2_000).is_none());
        assert!(account.get_property("COOKIE_STORAGE:bad").is_none());

        // 对象存储：凭据摘要校验 + 密码变化失效。
        let value = serde_json::json!({"a": 1, "b": ["x"]});
        account.store_object("state", &value, 5_000);
        assert_eq!(account.get_object_time_stamp("state"), 5_000);
        assert_eq!(account.restore_object("state"), Some(value.clone()));
        account.set_pass(Some("changed"), false);
        assert_eq!(account.restore_object("state"), None);
        assert_eq!(account.get_object_time_stamp("state"), -1);
        assert_eq!(account.restore_object("state"), None);
    }

    #[test]
    fn set_next_day_as_temp_timeout_uses_gmt_next_day_or_fallback() {
        let now = 1_700_000_000_000i64;
        let server_ms = 1_445_412_480_000i64; // Wed, 21 Oct 2015 07:28:00 GMT
        let offset = next_day_reset_offset_ms(server_ms);
        // 2015-10-22 00:01:00 GMT - 2015-10-21 07:28:00 GMT = 16h33m
        assert_eq!(offset, 59_580_000);

        let mut account = Account::new("u", "p");
        account.set_next_day_as_temp_timeout(
            Some("Wed, 21 Oct 2015 07:28:00 GMT"),
            None,
            -1,
            Some("daily limit"),
            now,
        );
        assert_eq!(account.get_error(), Some(AccountError::TempDisabled));
        assert_eq!(account.get_error_string(), Some("daily limit"));
        // 上游 result = ut + stDifference；setError(TEMP_DISABLED, timeout) 再按
        // currentTimeMillis + timeout 写绝对超时，故此处按同样顺序累加。
        let timeout = now + offset;
        assert_eq!(account.get_tmp_disabled_timeout(), now + timeout);
        assert!(account.is_temp_disabled_at(now));
        assert!(!account.is_temp_disabled_at(now + timeout));

        // Date 缺失/非法且 failOverTime<=0：退回默认 1 小时（按相对时长处理）。
        let mut missing = Account::new("u", "p");
        missing.set_next_day_as_temp_timeout(None, None, -1, None, now);
        assert_eq!(
            missing.get_tmp_disabled_timeout(),
            now + DEFAULT_NEXT_DAY_FAILOVER_MS
        );
        assert_eq!(missing.get_error_string(), None);

        // 显式 failOverTime 生效；无法识别的自定义 formatter 也退回 failOverTime。
        let mut failed = Account::new("u", "p");
        failed.set_next_day_as_temp_timeout(
            Some("not a date"),
            None,
            5_000,
            Some("retry later"),
            now,
        );
        assert_eq!(failed.get_tmp_disabled_timeout(), now + 5_000);
        assert_eq!(failed.get_error_string(), Some("retry later"));
        let mut custom = Account::new("u", "p");
        custom.set_next_day_as_temp_timeout(
            Some("Wed, 21 Oct 2015 07:28:00 GMT"),
            Some("yyyy-MM-dd"),
            7_000,
            None,
            now,
        );
        assert_eq!(custom.get_tmp_disabled_timeout(), now + 7_000);

        // 默认 formatter 字面值与 HTTP Date 头格式一致。
        let mut explicit = Account::new("u", "p");
        explicit.set_next_day_as_temp_timeout(
            Some("Wed, 21 Oct 2015 07:28:00 GMT"),
            Some(DEFAULT_NEXT_DAY_DATE_FORMATTER),
            -1,
            None,
            now,
        );
        assert_eq!(explicit.get_tmp_disabled_timeout(), now + now + offset);
    }

    #[test]
    fn account_info_string_size_setters_use_size_formatter() {
        let mut info = AccountInfo::new();
        info.set_traffic_left_str("1.5 GB");
        assert_eq!(info.get_traffic_left(), 1_610_612_736);
        info.set_traffic_left_str("0.5 GB");
        assert_eq!(info.get_traffic_left(), 536_870_912);
        info.set_traffic_max_str("2 GB");
        assert_eq!(info.get_traffic_max(), 2 * 1_073_741_824);
        assert_eq!(info.get_traffic_max(), 2 * 1_073_741_824);
        info.set_used_space_str("512 MB");
        assert_eq!(info.get_used_space(), 536_870_912);

        // SizeFormatter 解析失败返回 -1，setter 的 Math.max(0, size) 落到 0。
        info.set_traffic_left_str("unknown");
        assert_eq!(info.get_traffic_left(), 0);
        info.set_traffic_max_str("n/a");
        assert_eq!(info.get_traffic_max(), 0);
        info.set_used_space_str("");
        assert_eq!(info.get_used_space(), 0);

        // 负数被 SizeFormatter 解析后同样被 setter 夹到 0。
        info.set_traffic_left_str("-2 GB");
        assert_eq!(info.get_traffic_left(), 0);
    }

    struct MultiHostTestPlugin {
        descriptor: crate::engines::jdownloader::contract::HostPluginDescriptor,
        sites: Vec<String>,
        offline: bool,
        fallback: bool,
        has_allow: bool,
        allow_ok: bool,
    }

    impl MultiHostTestPlugin {
        fn new(host: &str, sites: &[&str]) -> Self {
            Self {
                descriptor: crate::engines::jdownloader::contract::HostPluginDescriptor {
                    names: vec![host.to_string()],
                    urls: vec![format!("https://{host}/.*")],
                    interface_version: 2,
                    revision: "1".to_string(),
                },
                sites: sites.iter().map(|site| site.to_string()).collect(),
                offline: false,
                fallback: false,
                has_allow: false,
                allow_ok: true,
            }
        }
    }

    impl HostPlugin for MultiHostTestPlugin {
        fn descriptor(&self) -> &crate::engines::jdownloader::contract::HostPluginDescriptor {
            &self.descriptor
        }

        fn sites_supported(&self) -> Vec<String> {
            self.sites.clone()
        }

        fn is_offline_plugin(&self) -> bool {
            self.offline
        }

        fn is_fallback_plugin(&self) -> bool {
            self.fallback
        }

        fn has_allow_handle(&self) -> bool {
            self.has_allow
        }

        fn allow_handle(&self, _link: &DownloadLink, _other: &dyn HostPlugin) -> bool {
            self.allow_ok
        }

        fn request_file_information(
            &self,
            _link: &mut DownloadLink,
        ) -> Result<
            crate::engines::jdownloader::contract::AvailableStatus,
            crate::engines::jdownloader::contract::PluginException,
        > {
            Ok(crate::engines::jdownloader::contract::AvailableStatus::True)
        }

        fn handle_free(
            &self,
            _link: &mut DownloadLink,
        ) -> Result<(), crate::engines::jdownloader::contract::PluginException> {
            Ok(())
        }

        fn reset_download_link(&mut self, _link: &mut DownloadLink) {}
    }

    fn multi_host_registry() -> crate::engines::jdownloader::contract::HostPluginRegistry {
        use crate::engines::jdownloader::contract::HostPluginRegistry;
        let mut registry = HostPluginRegistry::new();
        registry.register(Box::new(MultiHostTestPlugin::new(
            "rapidgator",
            &["rapidgator.net", "rg.to"],
        )));
        registry.register(Box::new(MultiHostTestPlugin::new("mega", &["mega.nz"])));
        registry.register(Box::new(MultiHostTestPlugin::new(
            "mediafire",
            &["mediafire.com"],
        )));
        registry.register(Box::new(MultiHostTestPlugin::new("dead", &["dead.com"])));
        let mut blocked = MultiHostTestPlugin::new("blocked", &["blocked.com"]);
        blocked.has_allow = true;
        blocked.allow_ok = false;
        registry.register(Box::new(blocked));
        let mut offline = MultiHostTestPlugin::new("offline", &["offline.com"]);
        offline.offline = true;
        registry.register(Box::new(offline));
        let mut fallback = MultiHostTestPlugin::new("fallback", &["fallback.com"]);
        fallback.fallback = true;
        registry.register(Box::new(fallback));
        registry.register(Box::new(MultiHostTestPlugin::new("ambig1", &["ambig.com"])));
        registry.register(Box::new(MultiHostTestPlugin::new("ambig2", &["ambig.net"])));
        registry
    }

    #[test]
    fn multi_host_support_v2_filters_and_rewrites_domains() {
        use crate::engines::jdownloader::multi_host_host::MultiHostHost;
        use crate::engines::jdownloader::plugin_finder::PluginFinder;
        let registry = multi_host_registry();
        let finder = PluginFinder::new(&registry);
        let multi_plugin = MultiHostTestPlugin::new("multi", &["multi.example"]);
        let mut info = AccountInfo::new();
        info.set_multi_host_support(Some(vec!["old.example".to_string()]));
        let mut mhosts = vec![
            MultiHostHost::with_domain("rapidgator.net"),
            MultiHostHost::with_domain(" Rapid Gator "),
            MultiHostHost::with_domain("mega"),
            MultiHostHost::with_domain("http://ignored"),
            MultiHostHost::with_domain("filefactory"),
            MultiHostHost::with_domain("blocked.com"),
            MultiHostHost::with_domain("offline.com"),
            MultiHostHost::with_domain("fallback.com"),
            MultiHostHost::with_domain("ambig"),
            MultiHostHost::with_domain("dead.com"),
            MultiHostHost::with_domain("unknown.net"),
            MultiHostHost::with_domain(" mediafire.com "),
        ];
        mhosts[9].set_status(Some(MultihosterHostStatus::DeactivatedMultihost));

        let result = info.set_multi_host_support_v2(Some(&multi_plugin), &mut mhosts, &finder);
        assert_eq!(
            result,
            Some(vec![
                "mediafire".to_string(),
                "mega".to_string(),
                "rapidgator".to_string()
            ])
        );
        assert_eq!(
            info.get_multi_host_support(),
            Some(
                &[
                    "mediafire".to_string(),
                    "mega".to_string(),
                    "rapidgator".to_string()
                ][..]
            )
        );
        // 同一条目里多个域名先清洗再匹配，命中后 domains 改写为规范插件 host。
        assert_eq!(mhosts[0].get_domains(), &["rapidgator".to_string()]);
        assert_eq!(mhosts[1].get_domains(), &["rapidgator".to_string()]);
        assert_eq!(mhosts[2].get_domains(), &["mega".to_string()]);
        assert_eq!(mhosts[3].get_domains(), &["http://ignored".to_string()]);
        // 含黑名单短语（file）的域名被整体清洗丢弃，保持原条目不变。
        assert_eq!(mhosts[4].get_domains(), &["filefactory".to_string()]);
        // allowHandle/offline/fallback/多候选/非工作状态都不进入结果。
        assert_eq!(mhosts[5].get_domains(), &["blocked.com".to_string()]);
        assert_eq!(mhosts[8].get_domains(), &["ambig".to_string()]);
        assert_eq!(mhosts[9].get_domains(), &["dead.com".to_string()]);
        // 完全无插件命中的条目状态标记为 JDOWNLOADER_UNSUPPORTED。
        assert_eq!(
            mhosts[10].get_status(),
            MultihosterHostStatus::DeactivatedJdownloaderUnsupported
        );
        assert_eq!(mhosts[11].get_domains(), &["mediafire".to_string()]);
    }

    #[test]
    fn multi_host_support_v2_empty_or_all_filtered_removes_property_and_duplicate_last_wins() {
        use crate::engines::jdownloader::multi_host_host::MultiHostHost;
        use crate::engines::jdownloader::plugin_finder::PluginFinder;
        let registry = multi_host_registry();
        let finder = PluginFinder::new(&registry);
        let mut info = AccountInfo::new();
        info.set_multi_host_support(Some(vec!["old.example".to_string()]));
        assert_eq!(
            info.set_multi_host_support_from_strings(None, Some(&[]), &finder),
            None
        );
        assert_eq!(info.get_multi_host_support(), None);

        info.set_multi_host_support(Some(vec!["old.example".to_string()]));
        let only_invalid = vec!["https://bad.example".to_string(), "  ".to_string()];
        assert_eq!(
            info.set_multi_host_support_from_strings(None, Some(&only_invalid), &finder),
            None
        );
        assert_eq!(info.get_multi_host_support(), None);

        // 同一 maindomain 重复出现时 HashMap.put 覆盖前一条索引，只处理最后一条。
        let mut mhosts = vec![
            MultiHostHost::with_domain("rapidgator.net"),
            MultiHostHost::with_domain("rapidgator.net"),
        ];
        mhosts[1].set_status(Some(MultihosterHostStatus::DeactivatedMultihost));
        assert_eq!(
            info.set_multi_host_support_v2(None, &mut mhosts, &finder),
            None
        );
        assert_eq!(
            mhosts[0].get_domains(),
            &["rapidgator.net".to_string()],
            "被覆盖的较早条目不再参与结果写回"
        );
        assert_eq!(info.get_multi_host_support(), None);
    }

    #[test]
    fn multi_host_support_2_wrapper_and_lookup_match_upstream() {
        let mut info = AccountInfo::new();
        assert!(info.get_multi_host_support2().is_none());
        assert!(info.get_multihost_supported_host("rapidgator").is_none());

        info.set_multi_host_support(Some(vec!["rapidgator".to_string(), "mega".to_string()]));
        let mhosts = info.get_multi_host_support2().unwrap();
        assert_eq!(mhosts.len(), 2);
        assert_eq!(mhosts[0].get_name(), Some("rapidgator"));
        assert_eq!(mhosts[0].get_domains(), &["rapidgator".to_string()]);
        assert_eq!(mhosts[1].get_domains(), &["mega".to_string()]);

        let found = info.get_multihost_supported_host("MEGA").unwrap();
        assert_eq!(found.get_name(), Some("mega"));
        assert_eq!(found.get_status(), MultihosterHostStatus::Working);
        assert!(info.get_multihost_supported_host("unknown").is_none());

        // 空列表经 get_multi_host_support 已返回 None，getMultiHostSupport2 同样 None。
        info.set_multi_host_support(Some(Vec::new()));
        assert!(info.get_multi_host_support2().is_none());
        assert!(info.get_multihost_supported_host("rapidgator").is_none());
    }

    #[test]
    fn load_user_cookies_parses_browser_export_and_rejects_invalid() {
        let mut account = Account::new(
            "user",
            r#"[{"name":"sid","value":"v1","domain":".example.com","path":"/","hostOnly":false,"expirationDate":4102444800.0},{"key":"k2","value":"v2"}]"#,
        );
        let cookies = account.load_user_cookies().unwrap();
        assert_eq!(cookies.len(), 2);
        assert_eq!(cookies[0].key, "sid");
        assert_eq!(cookies[0].value, "v1");
        assert_eq!(cookies[0].domain.as_deref(), Some(".example.com"));
        assert_eq!(cookies[0].path.as_deref(), Some("/"));
        assert_eq!(cookies[0].expires, Some(4_102_444_800_000));
        assert!(cookies[1].key == "k2" && cookies[1].expires.is_none());
        assert!(account.has_user_cookies());

        account.set_pass(Some("plain-password"), false);
        assert!(account.load_user_cookies().is_none());
        assert!(!account.has_user_cookies());
        account.set_pass(Some("[]"), false);
        assert!(account.load_user_cookies().is_none());
        account.set_pass(Some(r#"[{"value":"missing-key"}]"#), false);
        assert!(account.load_user_cookies().is_none());
        account.set_pass(None, false);
        assert!(account.load_user_cookies().is_none());
    }
}
