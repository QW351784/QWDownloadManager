//! 逐行移植自 JDownloader 2 `src/jd/plugins/hoster/DirectHTTP.java` 的纯逻辑/契约部分：
//! `@HostPlugin` 描述与扩展名模式、`isValidURL`/`correctDownloadLink`/`preProcessDirectHTTP`、
//! 断点/并发/镜像/速率/重置语义、`getHost`/referer 校验与 `createURLForThisPlugin`。
//! 上游 Copyright (C) 2009 JD-Team support@jdownloader.org（GPL-3.0，按 AGPL-3.0-or-later 兼容移植）。
//! 未移植（需要网络/Browser/账号/GUI 基础设施）：handleFree 的完整请求重试链、验证码/Cloudflare 处理、
//! 下载接口与 HDS/HLS 分支、插件配置面板。

use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

use super::authentication::AuthenticationController;
use super::connection_verifier::{
    verification_host, ConnectionVerificationInfo, DownloadConnectionVerifier,
    DownloadConnectionVerifierResolver, SharedConnectionVerifierResolver,
};
use super::contract::{
    link_status, AccountView, AvailableStatus, DownloadLink, Feature, HostPlugin,
    HostPluginDescriptor, PluginException, PropertyValue, HOST_PLUGIN_INTERFACE_VERSION,
};
use super::link_crawler_rule::{
    get_link_crawler_rule, update_registered_rule_cookies_from_headers, LinkCrawlerRule, RuleKind,
    PROPERTY_LCR_ID,
};

pub const ENDINGS: &str = "\\.(jdeatme|3gp|7zip|7z|abr|ac3|ace|aiff|aifc|aif|ai|au|avi|avif|appimage|apk|azw3|azw|adf|asc|ape|bin|ass|bmp|bat|bz2|cbr|csv|cab|cbz|ccf|chm|cr2|cso|cue|cpio|cvd|c\\d{2,4}|chd|dta|deb|diz|divx|djvu|dlc|dmg|dms|doc|docx|dot|dx2|eps|epub|exe|ff|flv|flac|f4v|gsd|gif|gpg|gz|hqx|iwd|idx|iso|ipa|ipsw|java|jar|jpe?g|jp2|load|lha|lzh|m2ts|m4v|m4a|md5|midi?|mkv|mp2|mo3|mp3|mp4|mobi|mov|movie|mpeg|mpe|mpg|mpq|msi|msu|msp|mv|mws|nfo|npk|nfs|oga|ogg|ogm|ogv|otrkey|par2|pak|pkg|png|pdf|pptx?|ppsx?|ppz|pdb|pot|psd|ps|qt|rmvb|rm|rar|ra|rev|rnd|rpm|run|rsdf|reg|rtf|shnf|sh(?!tml)|ssa|smi|sig|sub|srt|snd|sfv|sfx|swf|swc|sid|sit|tar\\.(gz|bz2|xz)|tar|tgz|tiff?|ts|txt|viv|vivo|vob|vtt|webm|webp|wav|wad|wmv|wma|wpt|xla|xls|xpi|xtm|zeno|zip|[r-z]\\d{2}|_?[_a-z]{2}|\\d{1,4}(?=\\?|$|#|\"|\r|\n|;))";

pub const DIRECTHTTP_URL_PATTERN: &str = r#"directhttp://.+"#;
pub const HTTP_LINKS_URL_PATTERN: &str = "https?(viajd)?://[^/]+/.*\\.((jdeatme|3gp|7zip|7z|abr|ac3|ace|aiff|aifc|aif|ai|au|avi|avif|appimage|apk|azw3|azw|adf|asc|bin|ape|ass|bmp|bat|bz2|cbr|csv|cab|cbz|ccf|chm|cr2|cso|cue|cpio|cvd|c\\d{2,4}|chd|dta|deb|diz|divx|djvu|dlc|dmg|dms|doc|docx|dot|dx2|eps|epub|exe|ff|flv|flac|f4v|gsd|gif|gpg|gz|hqx|iwd|idx|iso|ipa|ipsw|java|jar|jpe?g|jp2|load|lha|lzh|m2ts|m4v|m4a|md5|midi?|mkv|mp2|mo3|mp3|mp4|mobi|mov|movie|mpeg|mpe|mpg|mpq|msi|msu|msp|mv|mws|nfo|npk|nsf|oga|ogg|ogm|ogv|otrkey|par2|pak|pkg|png|pdf|pptx?|ppsx?|ppz|pdb|pot|psd|ps|qt|rmvb|rm|rar|ra|rev|rnd|rpm|run|rsdf|reg|rtf|shnf|sh(?!tml)|ssa|smi|sig|sub|srt|snd|sfv|sfx|swf|swc|sid|sit|tar\\.(gz|bz2|xz)|tar|tgz|tiff?|ts|txt|viv|vivo|vob|vtt|webm|webp|wav|wad|wmv|wma|wpt|xla|xls|xpi|xtm|zeno|zip|[r-z]\\d{2}|_?[_a-z]{2}|\\d{1,4}$)(\\.\\d{1,4})?(?=\\?|$|#|\"|\r|\n|;))";

pub const NORESUME: &str = "nochunkload";
pub const NOCHUNKS: &str = "nochunk";
pub const FIXNAME: &str = "fixName";
pub const FORCE_NORESUME: &str = "forcenochunkload";
pub const FORCE_NOCHUNKS: &str = "forcenochunk";
pub const FORCE_NOVERIFIEDFILESIZE: &str = "forcenoverifiedfilesize";
pub const TRY_ALL: &str = "tryall";
pub const POSSIBLE_URLPARAM: &str = "POSSIBLE_GETPARAM";
pub const BYPASS_CLOUDFLARE_BGJ: &str = "bpCfBgj";
/// 无头环境下替代上游 `Plugin.requestLogins` 回调的 Basic 凭据属性名。
pub const PROPERTY_HTTP_USERNAME: &str = "HTTP_USERNAME";
pub const PROPERTY_HTTP_PASSWORD: &str = "HTTP_PASSWORD";
pub const PROPERTY_COOKIES: &str = "COOKIES";
pub const PROPERTY_HEADERS: &str = "customHeader";
pub const PROPERTY_MAX_CONCURRENT: &str = "PROPERTY_MAX_CONCURRENT";
pub const PROPERTY_RATE_LIMIT: &str = "PROPERTY_RATE_LIMIT";
pub const PROPERTY_RATE_LIMIT_TLD: &str = "PROPERTY_RATE_LIMIT_TLD";
pub const PROPERTY_CUSTOM_HOST: &str = "PROPERTY_CUSTOM_HOST";
pub const PROPERTY_REQUEST_TYPE: &str = "requestType";
pub const PROPERTY_DISABLE_PREFIX: &str = "disable_";
pub const PROPERTY_AVOID_HEAD_REQUEST: &str = "PROPERTY_AVOID_HEAD_REQUEST";
pub const PROPERTY_ENABLE_PREFIX: &str = "enable_";
pub const PROPERTY_OPTION_SET: &str = "optionSet";
/// 上游拼写保留（ServerComaptible 少一个 t）。
pub const PROPERTY_SERVER_COMPATIBLE_BYTE_RANGE: &str = "ServerComaptibleForByteRangeRequest";
pub const PROPERTY_LAST_REFERER: &str = "lastRefURL";
pub const SSLTRUSTALL: &str = "SSLTRUSTALL";
pub const SSLTRUSTALL_DEFAULT: bool = true;
pub const IOEXCEPTIONS: &str = "IOEXCEPTIONS";
/// 对应 `LinkCrawler.PROPERTY_AUTO_REFERER`。
pub const PROPERTY_AUTO_REFERER: &str = "autoReferer";

/// 运行时匹配模式：把 Java 前瞻/后顾改写成 Rust `regex` 可编译的等价消费写法。
pub fn rust_url_pattern() -> String {
    HTTP_LINKS_URL_PATTERN
        .replace("sh(?!tml)", "sh")
        .replace("(?=\\?|$|#|\"|\r|\n|;)", "(?:\\?|$|#|\"|\r|\n|;)")
}

/// `findUrls` 使用的 Java 正则按原样转成 Rust `regex` 语法（Java `\\` 表示两个反斜杠）。
fn find_urls_pattern() -> &'static str {
    FIND_URLS_PATTERN
}

const FIND_URLS_PATTERN: &str =
    "((https?|ftp):((//)|(\\\\\\\\))+[\\w\\d:#@%/;$()~_?\\+-=\\\\\\.&]*)(\n|\r|$|<|\")";

/// 对应 `applyRateLimits` 写入 Browser 全局请求间隔的规则。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RateLimitRule {
    pub host: String,
    pub include_subdomain: bool,
    /// 毫秒。
    pub interval_ms: i32,
}

/// 对应 `handleRateLimit` 解析 429 Retry-After 后的重试决策。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RateLimitDecision {
    pub wait_seconds: i32,
    pub request_interval_ms: i32,
    pub sleep_allowed: bool,
    pub sleep_ms: u64,
}

/// `WWW-Authenticate: Digest` 的摘要算法（RFC 2617 / RFC 7616）。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DigestAlgorithm {
    Md5,
    Sha256,
    Md5Sess,
    Sha256Sess,
}

impl DigestAlgorithm {
    fn parse(value: &str) -> Option<Self> {
        match value.trim().to_ascii_uppercase().as_str() {
            "MD5" => Some(Self::Md5),
            "SHA-256" => Some(Self::Sha256),
            "MD5-SESS" => Some(Self::Md5Sess),
            "SHA-256-SESS" => Some(Self::Sha256Sess),
            _ => None,
        }
    }

    pub fn token(self) -> &'static str {
        match self {
            Self::Md5 => "MD5",
            Self::Sha256 => "SHA-256",
            Self::Md5Sess => "MD5-sess",
            Self::Sha256Sess => "SHA-256-sess",
        }
    }

    fn is_sess(self) -> bool {
        matches!(self, Self::Md5Sess | Self::Sha256Sess)
    }

    fn hash_hex(self, data: &str) -> String {
        let bytes = match self {
            Self::Md5 | Self::Md5Sess => {
                use md5::Digest as _;
                let mut hasher = md5::Md5::new();
                hasher.update(data.as_bytes());
                hasher.finalize().to_vec()
            }
            Self::Sha256 | Self::Sha256Sess => {
                use sha2::Digest as _;
                let mut hasher = sha2::Sha256::new();
                hasher.update(data.as_bytes());
                hasher.finalize().to_vec()
            }
        };
        bytes.iter().map(|byte| format!("{byte:02x}")).collect()
    }
}

/// 解析后的 `WWW-Authenticate: Digest` challenge。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DigestChallenge {
    pub realm: String,
    pub nonce: String,
    pub opaque: Option<String>,
    pub algorithm: DigestAlgorithm,
    pub qop: Vec<String>,
    pub stale: bool,
}

impl DigestChallenge {
    pub fn uses_auth_qop(&self) -> bool {
        self.qop.is_empty()
            || self
                .qop
                .iter()
                .any(|value| value.eq_ignore_ascii_case("auth"))
    }
}

fn global_request_intervals() -> &'static Mutex<HashMap<(String, bool), i32>> {
    static INTERVALS: OnceLock<Mutex<HashMap<(String, bool), i32>>> = OnceLock::new();
    INTERVALS.get_or_init(|| Mutex::new(HashMap::new()))
}

fn global_request_schedule() -> &'static Mutex<HashMap<String, Instant>> {
    static SCHEDULE: OnceLock<Mutex<HashMap<String, Instant>>> = OnceLock::new();
    SCHEDULE.get_or_init(|| Mutex::new(HashMap::new()))
}

type SessionMap = HashMap<String, HashMap<String, PropertyValue>>;

#[derive(Clone, Debug)]
pub struct DirectHttp {
    descriptor: HostPluginDescriptor,
    ssl_trust_all: bool,
    custom_download_url: Option<String>,
    use_original_last_modified: bool,
    connection_verifier_resolver: Option<SharedConnectionVerifierResolver>,
}

impl Default for DirectHttp {
    fn default() -> Self {
        Self::new()
    }
}

fn session_map() -> &'static Mutex<SessionMap> {
    static SESSION_MAP: OnceLock<Mutex<SessionMap>> = OnceLock::new();
    SESSION_MAP.get_or_init(|| Mutex::new(HashMap::new()))
}

fn escape_digest_value(value: &str) -> String {
    value.replace('\\', "\\\\").replace('"', "\\\"")
}

/// 解析 Digest challenge 的参数表：支持 quoted-string（含 `\"`/`\\` 转义、逗号）与裸 token。
fn parse_digest_params(input: &str) -> HashMap<String, String> {
    let mut params = HashMap::new();
    let bytes = input.as_bytes();
    let mut index = 0;
    while index < bytes.len() {
        while index < bytes.len() && (bytes[index].is_ascii_whitespace() || bytes[index] == b',') {
            index += 1;
        }
        if index >= bytes.len() {
            break;
        }
        let name_start = index;
        while index < bytes.len()
            && !matches!(bytes[index], b'=' | b',' | b' ' | b'\t' | b'\r' | b'\n')
        {
            index += 1;
        }
        if index == name_start {
            index += 1;
            continue;
        }
        let name = input[name_start..index].to_ascii_lowercase();
        while index < bytes.len() && bytes[index].is_ascii_whitespace() {
            index += 1;
        }
        if index >= bytes.len() || bytes[index] != b'=' {
            // 遇到下一个 auth scheme（例如合并头 `..., Basic realm=...`）时停止。
            break;
        }
        index += 1;
        while index < bytes.len() && bytes[index].is_ascii_whitespace() {
            index += 1;
        }
        let value = if index < bytes.len() && bytes[index] == b'"' {
            index += 1;
            let mut out = String::new();
            while index < bytes.len() {
                let ch = input[index..].chars().next().unwrap_or('"');
                index += ch.len_utf8();
                if ch == '\\' {
                    if index < bytes.len() {
                        let next = input[index..].chars().next().unwrap_or('\\');
                        out.push(next);
                        index += next.len_utf8();
                    }
                } else if ch == '"' {
                    break;
                } else {
                    out.push(ch);
                }
            }
            out
        } else {
            let value_start = index;
            while index < bytes.len() && bytes[index] != b',' && !bytes[index].is_ascii_whitespace()
            {
                index += 1;
            }
            input[value_start..index].to_string()
        };
        params.insert(name, value);
    }
    params
}

/// 近似 `System.nanoTime()`：进程内单调时钟纳秒数，仅用于 `bpCfBgj` 防缓存参数。
pub fn current_nano_time() -> u128 {
    static START: OnceLock<Instant> = OnceLock::new();
    START.get_or_init(Instant::now).elapsed().as_nanos()
}

fn header_key(map: &HashMap<String, String>, name: &str) -> Option<String> {
    map.keys()
        .find(|key| key.eq_ignore_ascii_case(name))
        .cloned()
}

fn header_has(map: &HashMap<String, String>, name: &str) -> bool {
    header_key(map, name).is_some()
}

fn header_get(map: &HashMap<String, String>, name: &str) -> Option<String> {
    header_key(map, name).and_then(|key| map.get(&key).cloned())
}

fn set_header(map: &mut HashMap<String, String>, name: &str, value: impl Into<String>) {
    if let Some(existing) = header_key(map, name) {
        map.remove(&existing);
    }
    map.insert(name.to_string(), value.into());
}

impl DirectHttp {
    pub fn new() -> Self {
        Self::new_with_ssl_trust_all(SSLTRUSTALL_DEFAULT)
    }

    pub fn new_with_ssl_trust_all(ssl_trust_all: bool) -> Self {
        Self {
            descriptor: HostPluginDescriptor {
                names: vec!["DirectHTTP".to_string(), "http links".to_string()],
                urls: vec![
                    DIRECTHTTP_URL_PATTERN.to_string(),
                    HTTP_LINKS_URL_PATTERN.to_string(),
                ],
                interface_version: HOST_PLUGIN_INTERFACE_VERSION,
                revision: "$Revision$".to_string(),
            },
            ssl_trust_all,
            custom_download_url: None,
            use_original_last_modified: false,
            connection_verifier_resolver: None,
        }
    }

    /// 注入插件查找器（对应上游 `PluginFinder` 与插件实例创建）。
    pub fn set_connection_verifier_resolver(
        &mut self,
        resolver: Option<Box<dyn DownloadConnectionVerifierResolver>>,
    ) {
        self.connection_verifier_resolver = resolver.map(SharedConnectionVerifierResolver::new);
    }

    /// 对应 `GeneralSettings.isUseOriginalLastModified()`（默认 false）：
    /// 下载完成重命名后用源文件 Last-Modified/DownloadLink 时间戳写回本地文件 mtime。
    pub fn set_use_original_last_modified(&mut self, value: bool) {
        self.use_original_last_modified = value;
    }

    pub fn is_use_original_last_modified(&self) -> bool {
        self.use_original_last_modified
    }

    /// 对应 `isSSLTrustALL()`；配置层可写入 `SSLTRUSTALL`（默认 true）。
    pub fn is_ssl_trust_all(&self) -> bool {
        self.ssl_trust_all
    }

    pub fn set_ssl_trust_all(&mut self, value: bool) {
        self.ssl_trust_all = value;
    }

    /// 对应 `correctDownloadLink(DownloadLink)`。
    pub fn correct_download_link(&self, link: &mut DownloadLink) {
        let corrected = Self::correct_download_url(link.get_download_url());
        link.set_url_download(corrected);
    }

    pub fn get_agb_link(&self) -> &'static str {
        ""
    }

    /// 对应 `setDownloadURL(String, DownloadLink)`。
    pub fn set_download_url(
        &mut self,
        new_url: &str,
        link: Option<&mut DownloadLink>,
    ) -> Result<(), PluginException> {
        if let Some(link) = link {
            if link.get_download_url() != new_url {
                let parsed = url::Url::parse(new_url).map_err(|_| {
                    PluginException::with_message(
                        link_status::ERROR_FATAL,
                        format!("invalid url:{new_url}"),
                    )
                })?;
                // 对应 `new URL(newURL).getFile()` 为空判断：`scheme://host` 无路径/查询（忽略 fragment）时无效；
                // 末尾 `/` 在 Java URL.getFile() 中为 "/"（非空），视为有效。
                let after_authority = new_url
                    .split_once("://")
                    .map(|(_, rest)| rest)
                    .unwrap_or(new_url);
                let has_file = after_authority
                    .find(['/', '?'])
                    .is_some_and(|index| index > 0);
                if !has_file {
                    return Err(PluginException::with_message(
                        link_status::ERROR_FATAL,
                        format!("invalid url:{new_url}"),
                    ));
                }
                link.set_url_download(new_url);
                self.custom_download_url = None;
                return Ok(());
            }
        }
        self.custom_download_url = Some(new_url.to_string());
        Ok(())
    }

    pub fn has_custom_download_url(&self) -> bool {
        self.custom_download_url.is_some()
    }

    /// 对应 `getDownloadURL(DownloadLink)`：优先插件级自定义 URL，并给 `bpCfBgj` 链接追加防缓存参数。
    pub fn get_download_url(&self, link: &DownloadLink) -> Result<String, PluginException> {
        let mut url = self
            .custom_download_url
            .clone()
            .unwrap_or_else(|| link.get_download_url().to_string());
        if link.get_property(BYPASS_CLOUDFLARE_BGJ).is_some() {
            let mut parsed = url::Url::parse(&url).map_err(|error| {
                PluginException::with_message(
                    link_status::ERROR_FATAL,
                    format!("invalid url:{url}: {error}"),
                )
            })?;
            parsed
                .query_pairs_mut()
                .append_pair("bpcfbgj", &current_nano_time().to_string());
            url = parsed.to_string();
        }
        Ok(url)
    }

    /// 对应 `getMaxChunks(DownloadLink, Set<String>, int)`。
    pub fn get_max_chunks(
        &self,
        _link: &DownloadLink,
        _option_set: Option<&HashSet<String>>,
        chunks: i32,
    ) -> i32 {
        chunks
    }

    /// 对应 `isResumable(DownloadLink, Set<String>, boolean)`。
    pub fn is_resumable(
        &self,
        _link: &DownloadLink,
        _option_set: Option<&HashSet<String>>,
        resume: bool,
    ) -> bool {
        resume
    }

    /// 对应 `isPreferHeadRequest(Set<String>)`：null 集合不启用 HEAD。
    pub fn is_prefer_head_request(option_set: Option<&HashSet<String>>) -> bool {
        option_set.is_some_and(|set| !set.contains(PROPERTY_AVOID_HEAD_REQUEST))
    }

    /// 对应 `setPreferHeadRequest(Set<String>, boolean)`。
    pub fn set_prefer_head_request(option_set: Option<&mut HashSet<String>>, prefer: bool) {
        if let Some(set) = option_set {
            if prefer {
                set.remove(PROPERTY_AVOID_HEAD_REQUEST);
            } else {
                set.insert(PROPERTY_AVOID_HEAD_REQUEST.to_string());
            }
        }
    }

    /// 对应 `getOptionSet(DownloadLink)`：不存在时创建空集合写回 link。
    pub fn get_option_set(link: &mut DownloadLink) -> HashSet<String> {
        match link.get_property(PROPERTY_OPTION_SET) {
            Some(PropertyValue::StringSet(values)) => values.clone(),
            _ => {
                let values = HashSet::new();
                link.set_string_set_property(PROPERTY_OPTION_SET, values.clone());
                values
            }
        }
    }

    pub fn get_possible_url_params(link: &DownloadLink) -> Option<String> {
        link.get_string_property(POSSIBLE_URLPARAM, None)
    }

    /// 对应 `DirectHTTP.verifyDownloadableContent(Set<LazyHostPlugin>, URLConnectionAdapter)`：
    /// 先把 DirectHTTP 自身加入插件集合，再按最终 URL host 分配插件；若该插件尚未在集合中
    /// 且实现验证接口，则委托其判断。无查找器/未分配/非验证插件/已访问过均返回 `None`。
    pub fn verify_downloadable_content(
        &self,
        plugins: &mut std::collections::HashSet<String>,
        connection: &ConnectionVerificationInfo<'_>,
    ) -> Option<bool> {
        plugins.insert(
            self.descriptor
                .names
                .first()
                .cloned()
                .unwrap_or_else(|| "DirectHTTP".to_string()),
        );
        let host = verification_host(connection.url)?;
        let resolver = self.connection_verifier_resolver.as_ref()?.as_resolver();
        let plugin_id = resolver.assign_host(&host)?;
        if !plugins.insert(plugin_id.clone()) {
            return None;
        }
        let mut verifier = resolver.new_verifier(&plugin_id)?;
        verifier.verify_downloadable_content(plugins, connection)
    }

    /// 对应 `retryConnection(DownloadLink, URLConnectionAdapter)` 的状态码判定。
    /// `verify_downloadable` 对应 `verifyDownloadableContent(null, con)` 的布尔结果。
    pub fn retry_connection(
        link: &DownloadLink,
        status: u16,
        is_head: bool,
        verify_downloadable: Option<bool>,
    ) -> bool {
        let has_possible_params = Self::get_possible_url_params(link).is_some();
        match status {
            200 => is_head && verify_downloadable == Some(false),
            400 | 401 | 403 | 404 | 410 | 470 => has_possible_params || is_head,
            500 => has_possible_params,
            _ => false,
        }
    }

    /// 对应 `applyRateLimits(DownloadLink, Browser)` 需要下发的全局间隔规则。
    pub fn apply_rate_limits(&self, link: &DownloadLink) -> Vec<RateLimitRule> {
        let mut rules = Vec::new();
        let tld_limit = link.get_integer_property(PROPERTY_RATE_LIMIT_TLD, -1);
        if tld_limit > 0 {
            if let Some(host) = Self::site_host(link.get_plugin_pattern_matcher(), false) {
                rules.push(RateLimitRule {
                    host,
                    include_subdomain: false,
                    interval_ms: tld_limit,
                });
            }
        }
        let limit = link.get_integer_property(PROPERTY_RATE_LIMIT, -1);
        if limit > 0 {
            if let Some(host) = Self::site_host(link.get_plugin_pattern_matcher(), true) {
                rules.push(RateLimitRule {
                    host,
                    include_subdomain: true,
                    interval_ms: limit,
                });
            }
        }
        rules
    }

    /// 对应 `Browser.setRequestIntervalLimitGlobal(host, includeSubdomain, interval)`：
    /// 记录全局请求间隔，供后续请求查询或测试校验。
    pub fn set_request_interval_limit_global(
        host: &str,
        include_subdomain: bool,
        interval_ms: i32,
    ) {
        if let Ok(mut map) = global_request_intervals().lock() {
            map.insert((host.to_ascii_lowercase(), include_subdomain), interval_ms);
        }
    }

    /// 查询某主机当前生效的全局请求间隔（毫秒）：精确规则或 `*.rule` 包含子域规则
    /// 同时命中时取最大值。
    pub fn request_interval_limit_global(host: &str) -> i32 {
        Self::matching_global_interval_rule(host)
            .map(|(_, interval_ms)| interval_ms)
            .unwrap_or(0)
    }

    fn matching_global_interval_rule(host: &str) -> Option<((String, bool), i32)> {
        let host = host.to_ascii_lowercase();
        global_request_intervals().lock().ok().and_then(|map| {
            map.iter()
                .filter(|((rule_host, include_subdomain), _)| {
                    host == *rule_host
                        || (*include_subdomain && host.ends_with(&format!(".{rule_host}")))
                })
                .max_by_key(|(_, interval_ms)| **interval_ms)
                .map(|(key, interval_ms)| (key.clone(), *interval_ms))
        })
    }

    fn schedule_key(rule_host: &str, include_subdomain: bool) -> String {
        format!("{rule_host}|{include_subdomain}")
    }

    /// 测试与引擎重启用：清空进程内全局请求间隔表。
    pub fn remove_request_interval_limit_global(host: &str, include_subdomain: bool) {
        let host = host.to_ascii_lowercase();
        if let Ok(mut map) = global_request_intervals().lock() {
            map.remove(&(host.clone(), include_subdomain));
        }
        if let Ok(mut schedule) = global_request_schedule().lock() {
            schedule.remove(&Self::schedule_key(&host, include_subdomain));
        }
    }

    /// 对应 `Browser.setRequestIntervalLimitGlobal` 对后续请求的实际节流：按命中的全局规则
    /// 原子预留下一次可发送时刻，返回当前请求需要等待的时长（并发/子域请求共享同一时间槽）。
    pub fn reserve_global_request_slot(host: &str) -> Duration {
        let Some(((rule_host, include_subdomain), interval_ms)) =
            Self::matching_global_interval_rule(host)
        else {
            return Duration::ZERO;
        };
        let interval = Duration::from_millis(interval_ms as u64);
        let schedule_key = Self::schedule_key(&rule_host, include_subdomain);
        let now = Instant::now();
        let Ok(mut schedule) = global_request_schedule().lock() else {
            return Duration::ZERO;
        };
        match schedule.get(&schedule_key).copied() {
            Some(last) => {
                let next = last + interval;
                if next > now {
                    let delay = next - now;
                    schedule.insert(schedule_key, next);
                    delay
                } else {
                    schedule.insert(schedule_key, now);
                    Duration::ZERO
                }
            }
            None => {
                schedule.insert(schedule_key, now);
                Duration::ZERO
            }
        }
    }

    /// 测试与引擎重启用：清空进程内全局请求间隔表。
    pub fn clear_global_request_interval_limits() {
        if let Ok(mut map) = global_request_intervals().lock() {
            map.clear();
        }
        if let Ok(mut schedule) = global_request_schedule().lock() {
            schedule.clear();
        }
    }

    /// 对应 `handleRateLimit` 的 Retry-After 判定：
    /// `waitSeconds = max(1, 纯数字 ? parseInt(trim) : -1)`，
    /// `requestInterval = min(waitSeconds * 1000, 3000) + 1000`，
    /// `waitSeconds < 5` 或 `SingleDownloadController && waitSeconds < 60` 时休眠重试。
    pub fn retry_after_decision(
        retry_after: Option<&str>,
        single_download_controller: bool,
    ) -> RateLimitDecision {
        let wait_seconds = match retry_after.map(str::trim) {
            Some(text) if !text.is_empty() && text.chars().all(|ch| ch.is_ascii_digit()) => text
                .parse::<i64>()
                .ok()
                .map(|value| value.clamp(1, i32::MAX as i64) as i32)
                .unwrap_or(1),
            _ => 1,
        };
        let request_interval_ms = wait_seconds
            .saturating_mul(1000)
            .min(3000)
            .saturating_add(1000);
        let sleep_allowed = wait_seconds < 5 || (single_download_controller && wait_seconds < 60);
        RateLimitDecision {
            wait_seconds,
            request_interval_ms,
            sleep_allowed,
            sleep_ms: (wait_seconds as u64).saturating_mul(1000),
        }
    }

    /// 对应 `handleRateLimit` 最终抛出的
    /// `PluginException(ERROR_HOSTER_TEMPORARILY_UNAVAILABLE, "Error 429 rate limit reached", 5*60*1000)`。
    pub fn rate_limit_exceeded_exception() -> PluginException {
        let mut error = PluginException::with_message(
            link_status::ERROR_HOSTER_TEMPORARILY_UNAVAILABLE,
            "Error 429 rate limit reached",
        );
        error.link_status.value = 5 * 60 * 1000;
        error
    }

    /// 对应 `DirectHTTP.getDirectHTTPRule(DownloadLink)`：读取 `lcrID` 并确认规则类型为
    /// `DIRECTHTTP`。`lcrID == -1` 视为未绑定规则。
    pub fn get_direct_http_rule(&self, link: &DownloadLink) -> Option<LinkCrawlerRule> {
        let id = match link.get_property(PROPERTY_LCR_ID) {
            Some(PropertyValue::Int(value)) => *value,
            Some(PropertyValue::Str(value)) => value.trim().parse::<i64>().ok()?,
            _ => return None,
        };
        if id == -1 {
            return None;
        }
        let rule = get_link_crawler_rule(id)?;
        (rule.rule == Some(RuleKind::DirectHttp)).then_some(rule)
    }

    /// 对应 LinkCrawler 处理完 DirectHTTP 请求后的 `rule.updateCookies(br, url, false, true)`：
    /// 仅当链接绑定了启用的 DIRECTHTTP 规则时，把响应 `Set-Cookie` 合并回注册表中的规则。
    pub fn apply_response_cookie_updates(
        &self,
        link: &DownloadLink,
        url: &str,
        headers: &[(String, String)],
    ) -> bool {
        let id = match link.get_property(PROPERTY_LCR_ID) {
            Some(PropertyValue::Int(value)) => *value,
            Some(PropertyValue::Str(value)) => match value.trim().parse::<i64>() {
                Ok(id) => id,
                Err(_) => return false,
            },
            _ => return false,
        };
        if id == -1 {
            return false;
        }
        let Some(rule) = get_link_crawler_rule(id) else {
            return false;
        };
        if !rule.is_enabled() || rule.rule != Some(RuleKind::DirectHttp) {
            return false;
        }
        update_registered_rule_cookies_from_headers(id, url, headers)
    }

    /// 把规则 Cookie 合并进已有 `Cookie` 请求头；同名键由规则覆盖（对应 Browser cookie jar
    /// 中 `setCookie` 覆盖已有值），保持原有顺序。
    pub fn merge_cookie_header(existing: Option<&str>, cookies: &[(String, String)]) -> String {
        let mut pairs: Vec<(String, String)> = Vec::new();
        if let Some(existing) = existing {
            for item in existing.split(';') {
                let item = item.trim();
                if item.is_empty() {
                    continue;
                }
                let (key, value) = item
                    .split_once('=')
                    .map(|(key, value)| (key.trim(), value.trim()))
                    .unwrap_or((item, ""));
                if key.is_empty() {
                    continue;
                }
                if let Some(entry) = pairs.iter_mut().find(|(name, _)| name == key) {
                    entry.1 = value.to_string();
                } else {
                    pairs.push((key.to_string(), value.to_string()));
                }
            }
        }
        for (key, value) in cookies {
            if key.is_empty() {
                continue;
            }
            if let Some(entry) = pairs.iter_mut().find(|(name, _)| name == key) {
                entry.1 = value.clone();
            } else {
                pairs.push((key.clone(), value.clone()));
            }
        }
        pairs
            .into_iter()
            .map(|(key, value)| format!("{key}={value}"))
            .collect::<Vec<_>>()
            .join("; ")
    }

    /// 解析 `WWW-Authenticate` 是否提供 HTTP Basic challenge（`Basic realm="..."` 形式）。
    pub fn www_authenticate_offers_basic(header: &str) -> bool {
        fn starts_basic(value: &str) -> bool {
            value.len() >= 5
                && value[..5].eq_ignore_ascii_case("basic")
                && value[5..].chars().next().map_or(true, char::is_whitespace)
        }
        let header = header.trim_start();
        if starts_basic(header) {
            return true;
        }
        for (index, _) in header.match_indices(',') {
            if starts_basic(header[index + 1..].trim_start()) {
                return true;
            }
        }
        false
    }

    /// 解析 `WWW-Authenticate` 中 Basic challenge 的 `realm` 参数，用于按 realm 在
    /// `AuthenticationController` 中筛选登录；无 realm 或未找到 Basic scheme 时返回 None。
    pub fn parse_basic_realm(header: &str) -> Option<String> {
        let lower = header.to_ascii_lowercase();
        for (index, _) in lower.match_indices("basic") {
            let before_ok = index == 0
                || header[..index]
                    .chars()
                    .next_back()
                    .is_some_and(|ch| ch.is_whitespace() || ch == ',');
            if !before_ok {
                continue;
            }
            let rest = &header[index + "basic".len()..];
            if !rest.starts_with(char::is_whitespace) {
                continue;
            }
            if let Some(realm) = parse_digest_params(rest).get("realm") {
                return Some(realm.clone());
            }
        }
        None
    }

    /// 对应 `URLUserInfoAuthentication`：从下载 URL 的 userinfo 提取百分号解码后的凭据。
    pub fn url_userinfo(url: &str) -> Option<(String, String)> {
        let parsed = url::Url::parse(url).ok()?;
        if parsed.username().is_empty() && parsed.password().is_none() {
            return None;
        }
        let username = percent_encoding::percent_decode_str(parsed.username())
            .decode_utf8_lossy()
            .into_owned();
        let password = percent_encoding::percent_decode_str(parsed.password().unwrap_or(""))
            .decode_utf8_lossy()
            .into_owned();
        Some((username, password))
    }

    /// 按上游 `DirectHTTP.requestFileInformation` 的顺序解析凭据：
    /// URL userinfo 优先，其次 `AuthenticationController.getSortedAuthenticationFactories(url, realm)`，
    /// 最后回退到无头环境下替代 `requestLogins` 回调的 `HTTP_USERNAME`/`HTTP_PASSWORD` 属性。
    pub fn resolve_credentials(
        &self,
        link: &DownloadLink,
        url: &str,
        realm: Option<&str>,
    ) -> Option<(String, String)> {
        if let Some(credentials) = Self::url_userinfo(url) {
            return Some(credentials);
        }
        if let Some(login) = AuthenticationController::get_best_login(url, realm) {
            return Some((
                login.get_username().unwrap_or_default().to_string(),
                login.get_password().unwrap_or_default().to_string(),
            ));
        }
        let username = link.get_string_property(PROPERTY_HTTP_USERNAME, None)?;
        let password = link
            .get_string_property(PROPERTY_HTTP_PASSWORD, None)
            .unwrap_or_default();
        Some((username, password))
    }

    /// 无头 `requestLogins` 等价实现：URL userinfo 优先，其次全局认证表，再其次链接属性。
    pub fn resolve_basic_credentials(
        &self,
        link: &DownloadLink,
        url: &str,
    ) -> Option<(String, String)> {
        self.resolve_credentials(link, url, None)
    }

    /// 构造 `Authorization: Basic <base64(user:pass)>` 请求头值。
    pub fn basic_authorization(username: &str, password: &str) -> String {
        use base64::Engine as _;
        let encoded = base64::engine::general_purpose::STANDARD
            .encode(format!("{username}:{password}").as_bytes());
        format!("Basic {encoded}")
    }

    /// 解析 `WWW-Authenticate` 中的 Digest challenge（支持与 Basic 合并在同一响应头内、
    /// quoted-string 转义、`qop` 列表、`algorithm=MD5/SHA-256/*-sess`）。不支持 `auth-int`
    /// 或未知算法时返回 None，由调用方继续尝试 Basic。
    pub fn parse_digest_challenge(header: &str) -> Option<DigestChallenge> {
        let lower = header.to_ascii_lowercase();
        let mut start = None;
        for (index, _) in lower.match_indices("digest") {
            let before_ok = index == 0
                || header[..index]
                    .chars()
                    .next_back()
                    .is_some_and(|ch| ch.is_whitespace() || ch == ',');
            if !before_ok {
                continue;
            }
            let rest = &header[index + "digest".len()..];
            if rest.starts_with(char::is_whitespace) {
                start = Some(index + "digest".len());
                break;
            }
        }
        let start = start?;
        let params = parse_digest_params(&header[start..]);
        let nonce = params.get("nonce").cloned()?;
        if nonce.is_empty() {
            return None;
        }
        let realm = params.get("realm").cloned().unwrap_or_default();
        let algorithm = match params.get("algorithm") {
            Some(value) => DigestAlgorithm::parse(value)?,
            None => DigestAlgorithm::Md5,
        };
        let qop = params
            .get("qop")
            .map(|value| {
                value
                    .split(',')
                    .map(|item| item.trim().to_string())
                    .filter(|item| !item.is_empty())
                    .collect::<Vec<_>>()
            })
            .unwrap_or_default();
        if !qop.is_empty() && !qop.iter().any(|item| item.eq_ignore_ascii_case("auth")) {
            return None;
        }
        let stale = params
            .get("stale")
            .is_some_and(|value| value.eq_ignore_ascii_case("true"));
        Some(DigestChallenge {
            realm,
            nonce,
            opaque: params.get("opaque").cloned(),
            algorithm,
            qop,
            stale,
        })
    }

    /// Digest `uri` 参数：请求目标路径 + 查询串。
    pub fn digest_request_uri(url: &str) -> String {
        match url::Url::parse(url) {
            Ok(parsed) => {
                let mut uri = parsed.path().to_string();
                if uri.is_empty() {
                    uri.push('/');
                }
                if let Some(query) = parsed.query() {
                    uri.push('?');
                    uri.push_str(query);
                }
                uri
            }
            Err(_) => url.to_string(),
        }
    }

    /// RFC 2617/7616 Digest response 计算：
    /// - HA1 = H(user:realm:pass)，`*-sess` 时再 H(HA1:nonce:cnonce)
    /// - HA2 = H(METHOD:uri)
    /// - qop=auth 时 response = H(HA1:nonce:nc:cnonce:auth:HA2)，否则 H(HA1:nonce:HA2)
    pub fn digest_authorization(
        challenge: &DigestChallenge,
        username: &str,
        password: &str,
        method: &str,
        uri: &str,
        cnonce: &str,
        nonce_count: u32,
    ) -> Option<String> {
        if !challenge.uses_auth_qop() {
            return None;
        }
        let algorithm = challenge.algorithm;
        let initial_ha1 = algorithm.hash_hex(&format!("{username}:{}:{password}", challenge.realm));
        let ha1 = if algorithm.is_sess() {
            algorithm.hash_hex(&format!("{initial_ha1}:{}:{cnonce}", challenge.nonce))
        } else {
            initial_ha1
        };
        let ha2 = algorithm.hash_hex(&format!("{}:{}", method.to_ascii_uppercase(), uri));
        let nc = format!("{nonce_count:08x}");
        let response = if challenge.qop.is_empty() {
            algorithm.hash_hex(&format!("{ha1}:{}:{ha2}", challenge.nonce))
        } else {
            algorithm.hash_hex(&format!(
                "{ha1}:{}:{nc}:{cnonce}:auth:{ha2}",
                challenge.nonce
            ))
        };
        let mut header = format!(
            "Digest username=\"{}\", realm=\"{}\", nonce=\"{}\", uri=\"{}\", response=\"{}\", algorithm={}",
            escape_digest_value(username),
            escape_digest_value(&challenge.realm),
            escape_digest_value(&challenge.nonce),
            escape_digest_value(uri),
            response,
            algorithm.token()
        );
        if !challenge.qop.is_empty() {
            header.push_str(&format!(
                ", qop=auth, nc={nc}, cnonce=\"{}\"",
                escape_digest_value(cnonce)
            ));
        }
        if let Some(opaque) = challenge.opaque.as_deref() {
            header.push_str(&format!(", opaque=\"{}\"", escape_digest_value(opaque)));
        }
        Some(header)
    }

    /// 生成每次 Digest 请求唯一的客户端 nonce。
    pub fn next_digest_cnonce() -> String {
        static COUNTER: AtomicU64 = AtomicU64::new(1);
        let counter = COUNTER.fetch_add(1, Ordering::Relaxed);
        format!("{:x}{:x}", current_nano_time() as u64, counter)
    }

    /// 对应 `setCustomHeaders` + `downloadWorkaround` 中不依赖 Browser 的头构造部分。
    /// 返回待写入请求头的键值（自定义头、Cookie、Referer、Origin）。
    pub fn build_request_headers(
        &self,
        link: &DownloadLink,
        option_set: Option<&HashSet<String>>,
    ) -> HashMap<String, String> {
        let mut headers = HashMap::new();
        if let Some(custom) = link.get_pairs_property(PROPERTY_HEADERS) {
            for (name, value) in custom {
                if !name.is_empty() {
                    set_header(&mut headers, &name, value);
                }
            }
        }
        let effective_url = self
            .custom_download_url
            .clone()
            .unwrap_or_else(|| link.get_download_url().to_string());
        if let Some(cookie) = link.get_string_property(PROPERTY_COOKIES, None) {
            if !cookie.is_empty() {
                set_header(&mut headers, "Cookie", cookie);
            }
        }
        // 对应 setCustomHeaders 中 `rule.applyCookies(br, url, false)`。
        if let Some(rule) = self.get_direct_http_rule(link) {
            if rule.is_enabled() {
                let cookies = rule.apply_cookies(&effective_url, false);
                if !cookies.is_empty() {
                    let merged = Self::merge_cookie_header(
                        header_get(&headers, "Cookie").as_deref(),
                        &cookies,
                    );
                    set_header(&mut headers, "Cookie", merged);
                }
            }
        }
        let mut referer = Self::get_referer_url(link);
        if referer.is_none() {
            let disabled = option_set.is_some_and(|set| {
                set.contains(&format!("{PROPERTY_DISABLE_PREFIX}{PROPERTY_AUTO_REFERER}"))
            });
            if !disabled {
                let auto = link.get_string_property(PROPERTY_AUTO_REFERER, None);
                if Self::is_valid_referer(auto.as_deref()) {
                    referer = auto;
                }
            }
        }
        let self_referer = option_set
            .is_some_and(|set| set.contains(&format!("{PROPERTY_ENABLE_PREFIX}selfReferer")));
        if self_referer {
            referer = Some(effective_url.clone());
        }
        if let Some(referer) = referer {
            set_header(&mut headers, "Referer", referer);
        } else if effective_url.contains("sites.google.com") {
            // 对应 downloadWorkaround：Google Sites 校验 Referer。
            set_header(&mut headers, "Referer", "https://sites.google.com");
        }
        if link.get_property("allowOrigin").is_some() {
            let origin = header_get(&headers, "Referer")
                .and_then(|referer| url::Url::parse(&referer).ok())
                .and_then(|url| {
                    url.host_str()
                        .map(|host| format!("{}://{}", url.scheme(), host))
                })
                .unwrap_or_else(|| "*".to_string());
            set_header(&mut headers, "Origin", origin);
        }
        // 对应上游 `br.getRequest().getAuthentication()` 在探测成功后写入会话并在后续请求复用。
        if !header_has(&headers, "Authorization") {
            if let Some(PropertyValue::Str(authorization)) =
                self.get_session_value(link, super::connection::SESSION_AUTHORIZATION)
            {
                set_header(&mut headers, "Authorization", authorization);
            }
        }
        headers
    }

    /// 对应 `getSessionValue(DownloadLink, String, Class, T)`。
    pub fn get_session_value(&self, link: &DownloadLink, key: &str) -> Option<PropertyValue> {
        let host = self.get_host(link, None, true);
        session_map()
            .lock()
            .ok()
            .and_then(|map| map.get(&host).and_then(|values| values.get(key).cloned()))
    }

    /// 对应 `putSessionValue(DownloadLink, String, Object)`；key 为 None 时清空该 host。
    pub fn put_session_value(
        &self,
        link: &DownloadLink,
        key: Option<&str>,
        value: Option<PropertyValue>,
    ) {
        let host = self.get_host(link, None, true);
        if let Ok(mut map) = session_map().lock() {
            match key {
                None => {
                    map.remove(&host);
                }
                Some(key) => {
                    let values = map.entry(host).or_default();
                    if let Some(value) = value {
                        values.insert(key.to_string(), value);
                    } else {
                        values.remove(key);
                    }
                }
            }
        }
    }

    /// 对应 `reset()`：清空插件级 `customDownloadURL`。
    pub fn reset_direct_http(&mut self) {
        self.custom_download_url = None;
    }

    pub fn create_url_for_this_plugin(url: Option<&str>) -> Option<String> {
        url.map(|url| format!("directhttp://{url}"))
    }

    pub fn correct_download_url(input: &str) -> String {
        let lower = input.to_ascii_lowercase();
        if lower.starts_with("directhttp://") {
            return input["directhttp://".len()..].to_string();
        }
        let mut output = input.to_string();
        // 上游按 httpviajd://、httpsviajd://（大小写不敏感）替换，再移除末尾 .jdeatme。
        for (needle, replacement) in [("httpviajd://", "http://"), ("httpsviajd://", "https://")] {
            let mut result = String::with_capacity(output.len());
            let mut rest = output.as_str();
            loop {
                let lower_rest = rest.to_ascii_lowercase();
                let Some(pos) = lower_rest.find(needle) else {
                    result.push_str(rest);
                    break;
                };
                result.push_str(&rest[..pos]);
                result.push_str(replacement);
                rest = &rest[pos + needle.len()..];
            }
            output = result;
        }
        let lower = output.to_ascii_lowercase();
        if lower.ends_with(".jdeatme") {
            output.truncate(output.len() - ".jdeatme".len());
        }
        output
    }

    pub fn is_valid_url(url: Option<&str>) -> bool {
        let Some(url) = url else {
            return false;
        };
        if url.to_ascii_lowercase().starts_with("directhttp") {
            return true;
        }
        let lowered = url.to_ascii_lowercase();
        if lowered.contains("facebook.com/l.php")
            || lowered.contains("facebook.com/ajax/sharer/")
            || (lowered.contains("youtube.com/videoplayback") && lowered.starts_with("http"))
        {
            return false;
        }
        true
    }

    pub fn find_urls(source: &str) -> Vec<String> {
        // 对应上游 `new Regex(source, "(...)" ).getColumn(0)`，取第一捕获组并过滤非法 URL。
        let regex = regex::Regex::new(find_urls_pattern()).expect("upstream findUrls regex");
        let mut found = Vec::new();
        for captures in regex.captures_iter(source) {
            if let Some(value) = captures.get(1) {
                let link = value.as_str().to_string();
                if url::Url::parse(&link).is_ok() && !found.contains(&link) {
                    found.push(link);
                }
            }
        }
        Self::remove_duplicates(&found)
    }

    pub fn remove_duplicates(links: &[String]) -> Vec<String> {
        if links.is_empty() {
            return Vec::new();
        }
        let mut result: Vec<String> = Vec::new();
        for link in links {
            if let Some(index) = link.find("...") {
                let prefix = &link[..index];
                let found = links
                    .iter()
                    .find(|other| other.starts_with(prefix) && !other.contains("..."))
                    .unwrap_or(link);
                if !result.contains(found) {
                    result.push(found.clone());
                }
            } else {
                // 上游 removeDuplicates 对非 ... 链接直接追加（不去重）。
                result.push(link.clone());
            }
        }
        result
    }

    pub fn is_valid_referer(referer: Option<&str>) -> bool {
        let Some(referer) = referer else {
            return false;
        };
        let lowered = referer.to_ascii_lowercase();
        if !(lowered.starts_with("http://") || lowered.starts_with("https://")) {
            return false;
        }
        url::Url::parse(referer)
            .map(|url| url.host_str().is_some_and(|host| !host.is_empty()))
            .unwrap_or(false)
    }

    pub fn get_referer_url(link: &DownloadLink) -> Option<String> {
        let mut candidates = vec![
            link.get_string_property(PROPERTY_LAST_REFERER, None),
            link.get_string_property("Referer", None)
                .or_else(|| link.get_string_property("referer", None)),
            link.get_string_property("refURL", None),
            link.get_referrer_url().map(str::to_string),
        ];
        candidates.retain(|candidate| Self::is_valid_referer(candidate.as_deref()));
        candidates.into_iter().flatten().next()
    }

    /// 对应 `Browser.getHost(url, includeSubdomain)` 的无 PSL 保守实现：
    /// includeSubdomain=true 返回完整小写 host；false 返回末两段（IP 原样）。
    pub fn site_host(url: &str, include_subdomain: bool) -> Option<String> {
        let parsed = url::Url::parse(url).ok()?;
        let host = parsed.host_str()?.to_ascii_lowercase();
        if include_subdomain {
            return Some(host);
        }
        if host.parse::<std::net::IpAddr>().is_ok() {
            return Some(host);
        }
        let parts: Vec<&str> = host.split('.').collect();
        if parts.len() <= 2 {
            Some(host)
        } else {
            Some(parts[parts.len() - 2..].join("."))
        }
    }

    pub fn preprocess_data(data: &str, plugin_pattern_matcher: &str) -> PreprocessResult {
        let try_all = data.to_ascii_lowercase().contains(".jdeatme");
        let (is_direct, modified_data) = if data.starts_with("directhttp://") {
            (true, data.replace("directhttp://", ""))
        } else {
            let modified = data
                .replace("httpsviajd://", "https://")
                .replace("httpviajd://", "http://")
                .replace(".jdeatme", "");
            (false, modified)
        };
        let mut possible_url_param = None;
        let idx = modified_data.find(plugin_pattern_matcher);
        if !is_direct {
            if let Some(idx) = idx {
                let start = idx + plugin_pattern_matcher.len();
                if modified_data.len() >= start {
                    let raw_param = &modified_data[start..];
                    let param = raw_param.split(['\r', '\n']).next().unwrap_or("").trim();
                    if !param.is_empty() {
                        possible_url_param = Some(param.to_string());
                    }
                }
            }
        }
        PreprocessResult {
            is_direct,
            modified_data,
            try_all,
            possible_url_param,
        }
    }

    /// 对应 `PluginForHost.getHost(DownloadLink, Account, includeSubdomain)` 的 DirectHTTP 实现；
    /// 独立为固有方法，供 `handleRateLimit` 等非 trait 流程复用。
    pub fn resolve_host(
        &self,
        link: &DownloadLink,
        account: Option<&AccountView>,
        include_subdomain: bool,
    ) -> String {
        if let Some(custom_host) = link.get_string_property(PROPERTY_CUSTOM_HOST, None) {
            if !custom_host.is_empty() {
                return custom_host;
            }
        }
        let source = link
            .get_content_url()
            .unwrap_or_else(|| link.get_plugin_pattern_matcher());
        if let Some(host) = Self::site_host(source, include_subdomain) {
            if include_subdomain {
                return host.strip_prefix("www.").unwrap_or(&host).to_string();
            }
            return host;
        }
        if !link.get_host().is_empty() {
            link.get_host().to_string()
        } else {
            account
                .map(|account| account.hoster.clone())
                .unwrap_or_default()
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PreprocessResult {
    pub is_direct: bool,
    pub modified_data: String,
    pub try_all: bool,
    pub possible_url_param: Option<String>,
}

impl HostPlugin for DirectHttp {
    fn descriptor(&self) -> &HostPluginDescriptor {
        &self.descriptor
    }

    fn features(&self) -> Vec<Feature> {
        vec![Feature::Generic]
    }

    fn is_direct_http_plugin(&self) -> bool {
        true
    }

    fn request_file_information(
        &self,
        _link: &mut DownloadLink,
    ) -> Result<AvailableStatus, PluginException> {
        // 完整 HEAD/Range 探测依赖网络层（上游 prepareConnection），此处先保留契约入口。
        Err(PluginException::with_message(
            link_status::ERROR_PLUGIN_DEFECT,
            "DirectHTTP requestFileInformation 需要 HTTP 连接层",
        ))
    }

    fn handle_free(&self, _link: &mut DownloadLink) -> Result<(), PluginException> {
        Err(PluginException::with_message(
            link_status::ERROR_PLUGIN_DEFECT,
            "DirectHTTP handleFree 需要 HTTP 连接层",
        ))
    }

    fn correct_download_link(&self, link: &mut DownloadLink) {
        DirectHttp::correct_download_link(self, link);
    }

    fn reset(&mut self) {
        self.reset_direct_http();
    }

    fn reset_download_link(&mut self, link: &mut DownloadLink) {
        let mut options = Self::get_option_set(link);
        Self::set_prefer_head_request(Some(&mut options), true);
        link.set_string_set_property(PROPERTY_OPTION_SET, options);
        self.put_session_value(link, None, None);
        link.remove_property(IOEXCEPTIONS);
        link.remove_property(NORESUME);
        link.remove_property(NOCHUNKS);
        link.remove_property(PROPERTY_LAST_REFERER);
        link.remove_property(PROPERTY_REQUEST_TYPE);
        link.remove_property("streamMod");
        link.remove_property("allowOrigin");
        link.remove_property(PROPERTY_OPTION_SET);
        link.remove_property(FORCE_NOVERIFIEDFILESIZE);
        link.remove_property(BYPASS_CLOUDFLARE_BGJ);
        if let Some(fix_name) = link.get_string_property(FIXNAME, None) {
            if !fix_name.is_empty() {
                link.set_final_file_name(fix_name);
            }
        }
    }

    fn is_resumeable(&self, link: &DownloadLink, _account: Option<&AccountView>) -> bool {
        if link.get_boolean_property(NORESUME, false)
            || link.get_boolean_property(FORCE_NORESUME, false)
        {
            false
        } else {
            link.get_boolean_property("PROPERTY_RESUMEABLE", true)
        }
    }

    fn is_speed_limited(&self, _link: &DownloadLink, _account: Option<&AccountView>) -> bool {
        false
    }

    fn get_mirror_id(&self, link: &DownloadLink) -> Option<String> {
        link.get_string_property("mirrorID", None)
    }

    fn get_host(
        &self,
        link: &DownloadLink,
        account: Option<&AccountView>,
        include_subdomain: bool,
    ) -> String {
        self.resolve_host(link, account, include_subdomain)
    }

    fn max_simultan_free_download_num(&self) -> i32 {
        -1
    }

    fn max_simultan_download_override(
        &self,
        link: &DownloadLink,
        _account: Option<&AccountView>,
    ) -> Option<i32> {
        let max = link.get_integer_property(PROPERTY_MAX_CONCURRENT, -1);
        (max > 0).then_some(max)
    }

    fn has_captcha(&self, _link: &DownloadLink, _account: Option<&AccountView>) -> bool {
        false
    }

    fn supports_update_download_link(&self, link: Option<&DownloadLink>) -> bool {
        link.is_some()
    }

    fn is_handling_multiple_hosts(&self) -> bool {
        true
    }

    fn site_tester_disabled(&self) -> Option<bool> {
        Some(true)
    }

    fn matches_url(&self, url: &str) -> bool {
        if DIRECTHTTP_URL_PATTERN
            .strip_suffix(".+")
            .is_some_and(|prefix| url.starts_with(prefix))
        {
            return true;
        }
        regex::Regex::new(&rust_url_pattern())
            .map(|regex| regex.is_match(url))
            .unwrap_or(false)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engines::jdownloader::contract::{
        Feature, HostPlugin, HostPluginRegistry, PropertyValue,
    };

    #[test]
    fn direct_http_descriptor_and_url_matching() {
        let plugin = DirectHttp::new();
        assert!(plugin.descriptor().validate().is_ok());
        assert_eq!(plugin.descriptor().names, vec!["DirectHTTP", "http links"]);
        assert_eq!(plugin.host(), "DirectHTTP");
        assert_eq!(plugin.features(), vec![Feature::Generic]);
        assert!(plugin.matches_url("directhttp://https://example.com/a.bin"));
        assert!(plugin.matches_url("https://example.com/files/movie.mp4?token=1"));
        assert!(plugin.matches_url("https://example.com/files/archive.tar.gz"));
        assert!(!plugin.matches_url("https://example.com/file.unknown-extension-xyz"));
        let mut registry = HostPluginRegistry::new();
        registry.register(Box::new(plugin));
        assert!(registry
            .find_by_url("https://cdn.example.com/a.zip")
            .is_some());
        assert!(registry.find_by_host("directhttp").is_some());
    }

    #[test]
    fn direct_http_url_validation_and_normalization() {
        assert!(DirectHttp::is_valid_url(Some("directhttp://x")));
        assert!(!DirectHttp::is_valid_url(None));
        assert!(!DirectHttp::is_valid_url(Some(
            "https://www.facebook.com/l.php?u=x"
        )));
        assert!(!DirectHttp::is_valid_url(Some(
            "https://www.facebook.com/ajax/sharer/?u=x"
        )));
        assert!(!DirectHttp::is_valid_url(Some(
            "https://www.youtube.com/videoplayback?id=1"
        )));
        assert!(DirectHttp::is_valid_url(Some(
            "https://example.com/video.mp4"
        )));

        assert_eq!(
            DirectHttp::create_url_for_this_plugin(Some("https://e/x")),
            Some("directhttp://https://e/x".to_string())
        );
        assert_eq!(DirectHttp::create_url_for_this_plugin(None), None);
        assert_eq!(
            DirectHttp::correct_download_url("DIRECTHTTP://https://e/x.bin"),
            "https://e/x.bin"
        );
        assert_eq!(
            DirectHttp::correct_download_url("httpsviajd://e/x.bin.jdeatme"),
            "https://e/x.bin"
        );
        assert_eq!(
            DirectHttp::correct_download_url("httpviajd://e/x.bin"),
            "http://e/x.bin"
        );
        assert_eq!(
            DirectHttp::correct_download_url("https://e/x.jdeatme.extra"),
            "https://e/x.jdeatme.extra"
        );
    }

    #[test]
    fn direct_http_preprocess_matches_upstream_rules() {
        let result = DirectHttp::preprocess_data(
            "httpsviajd://cdn.example/file.zip.jdeatme?one=1",
            "https://cdn.example/file.zip",
        );
        assert!(!result.is_direct);
        assert!(result.try_all);
        assert_eq!(result.modified_data, "https://cdn.example/file.zip?one=1");
        assert_eq!(result.possible_url_param, Some("?one=1".to_string()));

        let direct = DirectHttp::preprocess_data(
            "directhttp://https://cdn.example/file.zip?one=1",
            "https://cdn.example/file.zip",
        );
        assert!(direct.is_direct);
        assert!(!direct.try_all);
        assert_eq!(direct.modified_data, "https://cdn.example/file.zip?one=1");
        assert_eq!(direct.possible_url_param, None);
    }

    #[test]
    fn direct_http_find_urls_and_remove_duplicates() {
        let source = "check https://a.example/x.zip\nand http://b.example/y.bin?k=1";
        let urls = DirectHttp::find_urls(source);
        assert_eq!(
            urls,
            vec![
                "https://a.example/x.zip".to_string(),
                "http://b.example/y.bin?k=1".to_string()
            ]
        );
        let links = vec![
            "https://a.example/very...".to_string(),
            "https://a.example/very_long_name.zip".to_string(),
            "https://c.example/plain".to_string(),
            "https://c.example/plain".to_string(),
        ];
        assert_eq!(
            DirectHttp::remove_duplicates(&links),
            vec![
                "https://a.example/very_long_name.zip".to_string(),
                "https://a.example/very_long_name.zip".to_string(),
                "https://c.example/plain".to_string(),
                "https://c.example/plain".to_string()
            ]
        );
    }

    #[test]
    fn direct_http_resumeable_concurrency_and_multihost_flags() {
        let plugin = DirectHttp::new();
        let link = DownloadLink::new("a.bin", "https://cdn.example/a.bin", "cdn.example");
        assert!(plugin.is_resumeable(&link, None));
        assert!(!plugin.is_speed_limited(&link, None));
        assert_eq!(plugin.max_simultan_free_download_num(), -1);
        assert_eq!(plugin.max_simultan_download(&link, None), i32::MAX);
        assert!(plugin.is_handling_multiple_hosts());
        assert_eq!(plugin.site_tester_disabled(), Some(true));
        assert!(plugin.supports_update_download_link(Some(&link)));
        assert!(!plugin.supports_update_download_link(None));
        assert!(!plugin.has_captcha(&link, None));

        let mut limited = link.clone();
        limited.set_property(PROPERTY_MAX_CONCURRENT, PropertyValue::Int(3));
        assert_eq!(plugin.max_simultan_download(&limited, None), 3);
        limited.set_property(PROPERTY_MAX_CONCURRENT, PropertyValue::Int(0));
        assert_eq!(plugin.max_simultan_download(&limited, None), i32::MAX);

        let mut no_resume = link.clone();
        no_resume.set_property(NORESUME, PropertyValue::Bool(true));
        assert!(!plugin.is_resumeable(&no_resume, None));
        let mut force_no_resume = link.clone();
        force_no_resume.set_property(FORCE_NORESUME, PropertyValue::Bool(true));
        assert!(!plugin.is_resumeable(&force_no_resume, None));
        let mut server_no_resume = link.clone();
        server_no_resume.set_property("PROPERTY_RESUMEABLE", PropertyValue::Bool(false));
        assert!(!plugin.is_resumeable(&server_no_resume, None));
    }

    #[test]
    fn direct_http_host_referer_and_reset_semantics() {
        let mut plugin = DirectHttp::new();
        let mut link = DownloadLink::new("a", "http://www.example.com/a.zip", "www.example.com");
        assert_eq!(plugin.get_host(&link, None, true), "example.com");
        assert_eq!(plugin.get_host(&link, None, false), "example.com");
        link.content_url = Some("https://sub.example.com/dir/a.zip".to_string());
        assert_eq!(plugin.get_host(&link, None, true), "sub.example.com");
        link.set_property(
            PROPERTY_CUSTOM_HOST,
            PropertyValue::Str("custom.example".to_string()),
        );
        assert_eq!(plugin.get_host(&link, None, true), "custom.example");
        let empty = DownloadLink::new("x", "", "");
        assert_eq!(
            plugin.get_host(
                &empty,
                Some(&AccountView::new("acct.example", "user")),
                true
            ),
            "acct.example"
        );

        link.set_property(
            PROPERTY_LAST_REFERER,
            PropertyValue::Str("https://ref.example/page".to_string()),
        );
        link.set_property("Referer", PropertyValue::Str("bad-ref".to_string()));
        assert_eq!(
            DirectHttp::get_referer_url(&link),
            Some("https://ref.example/page".to_string())
        );
        assert!(!DirectHttp::is_valid_referer(Some("ftp://x")));
        assert!(!DirectHttp::is_valid_referer(Some("http://")));
        assert!(DirectHttp::is_valid_referer(Some("HTTPS://ref.example/a")));

        link.set_property("Referer", PropertyValue::Str("bad-ref".to_string()));
        link.set_referrer_url("https://plugin-ref.example/");
        link.set_property(
            PROPERTY_LAST_REFERER,
            PropertyValue::Str("not a url".to_string()),
        );
        assert_eq!(
            DirectHttp::get_referer_url(&link),
            Some("https://plugin-ref.example/".to_string())
        );

        link.set_property(FIXNAME, PropertyValue::Str("fixed.bin".to_string()));
        link.set_property(IOEXCEPTIONS, PropertyValue::Int(5));
        link.set_property(NORESUME, PropertyValue::Bool(true));
        link.set_property(NOCHUNKS, PropertyValue::Bool(true));
        link.set_property(PROPERTY_REQUEST_TYPE, PropertyValue::Str("GET".to_string()));
        link.set_property("streamMod", PropertyValue::Bool(true));
        link.set_property("allowOrigin", PropertyValue::Str("x".to_string()));
        link.set_property(PROPERTY_OPTION_SET, PropertyValue::Str("a,b".to_string()));
        link.set_property(FORCE_NOVERIFIEDFILESIZE, PropertyValue::Bool(true));
        link.set_property(BYPASS_CLOUDFLARE_BGJ, PropertyValue::Bool(true));
        plugin.reset_download_link(&mut link);
        for key in [
            IOEXCEPTIONS,
            NORESUME,
            NOCHUNKS,
            PROPERTY_LAST_REFERER,
            PROPERTY_REQUEST_TYPE,
            "streamMod",
            "allowOrigin",
            PROPERTY_OPTION_SET,
            FORCE_NOVERIFIEDFILESIZE,
            BYPASS_CLOUDFLARE_BGJ,
        ] {
            assert!(link.get_property(key).is_none(), "{key} should be removed");
        }
        assert_eq!(link.get_final_file_name(), Some("fixed.bin"));
        assert_eq!(
            plugin.get_mirror_id(&link),
            link.get_string_property("mirrorID", None)
        );
    }
}

#[cfg(test)]
mod runtime_behavior_tests {
    use super::*;
    use crate::engines::jdownloader::authentication::AuthenticationInfo;
    use crate::engines::jdownloader::link_crawler_rule::{
        register_link_crawler_rule, remove_link_crawler_rule,
    };

    #[test]
    fn direct_http_correct_link_and_plugin_url_overrides() {
        let mut plugin = DirectHttp::new();
        assert!(plugin.is_ssl_trust_all());
        assert_eq!(plugin.get_agb_link(), "");
        assert!(plugin.has_custom_download_url() == false);
        plugin.set_ssl_trust_all(false);
        assert!(!plugin.is_ssl_trust_all());

        let mut link = DownloadLink::new("a", "httpviajd://e.example/a.zip", "e.example");
        plugin.correct_download_link(&mut link);
        assert_eq!(link.get_download_url(), "http://e.example/a.zip");

        let other = DownloadLink::new("b", "https://e.example/b.zip", "e.example");
        plugin
            .set_download_url("https://cdn.example/redirect/b.zip", Some(&mut link))
            .unwrap();
        assert_eq!(
            link.get_download_url(),
            "https://cdn.example/redirect/b.zip"
        );
        assert!(!plugin.has_custom_download_url());
        assert_eq!(
            plugin.get_download_url(&other).unwrap(),
            "https://e.example/b.zip"
        );

        plugin
            .set_download_url("https://cdn.example/redirect/b.zip", Some(&mut link))
            .unwrap();
        assert!(plugin.has_custom_download_url());
        assert_eq!(
            plugin.get_download_url(&other).unwrap(),
            "https://cdn.example/redirect/b.zip"
        );
        plugin
            .set_download_url("ftp://files.example/", Some(&mut link))
            .unwrap();
        plugin
            .set_download_url("https://files.example/valid.bin", Some(&mut link))
            .unwrap();
        assert_eq!(link.get_download_url(), "https://files.example/valid.bin");
        let err = plugin
            .set_download_url("https://files.example", Some(&mut link))
            .unwrap_err();
        assert!(err
            .to_string()
            .contains("invalid url:https://files.example"));
        plugin.reset_direct_http();
        assert!(!plugin.has_custom_download_url());

        let mut bypass = DownloadLink::new("c", "https://e.example/c.bin?x=1", "e.example");
        bypass.set_property(BYPASS_CLOUDFLARE_BGJ, PropertyValue::Bool(true));
        let url = plugin.get_download_url(&bypass).unwrap();
        assert!(url.contains("bpcfbgj="), "url={url}");
        assert!(url.contains("x=1"), "url={url}");
    }

    #[test]
    fn direct_http_option_set_and_retry_connection_match_upstream() {
        let mut link = DownloadLink::new("a", "https://e.example/a.bin", "e.example");
        assert!(DirectHttp::get_option_set(&mut link).is_empty());
        assert!(!DirectHttp::is_prefer_head_request(None));
        let empty = HashSet::new();
        assert!(DirectHttp::is_prefer_head_request(Some(&empty)));

        let mut options = DirectHttp::get_option_set(&mut link);
        DirectHttp::set_prefer_head_request(Some(&mut options), false);
        assert!(options.contains(PROPERTY_AVOID_HEAD_REQUEST));
        assert!(!DirectHttp::is_prefer_head_request(Some(&options)));
        DirectHttp::set_prefer_head_request(Some(&mut options), true);
        assert!(!options.contains(PROPERTY_AVOID_HEAD_REQUEST));
        assert!(DirectHttp::is_prefer_head_request(Some(&options)));
        link.set_string_set_property(PROPERTY_OPTION_SET, options);

        assert!(DirectHttp::retry_connection(&link, 200, true, Some(false)));
        assert!(!DirectHttp::retry_connection(
            &link,
            200,
            false,
            Some(false)
        ));
        assert!(!DirectHttp::retry_connection(&link, 200, true, Some(true)));
        for status in [400, 401, 403, 404, 410, 470] {
            assert!(DirectHttp::retry_connection(&link, status, true, None));
            assert!(!DirectHttp::retry_connection(&link, status, false, None));
        }
        assert!(!DirectHttp::retry_connection(&link, 500, true, None));
        link.set_property(POSSIBLE_URLPARAM, PropertyValue::Str("?x=1".to_string()));
        for status in [400, 401, 403, 404, 410, 470, 500] {
            assert!(DirectHttp::retry_connection(&link, status, false, None));
        }
        assert!(!DirectHttp::retry_connection(&link, 302, true, None));
    }

    #[test]
    fn direct_http_rate_limits_and_session_values() {
        let plugin = DirectHttp::new();
        let mut link = DownloadLink::new(
            "a",
            "https://www.sub.example.com/path/a.bin",
            "www.sub.example.com",
        );
        link.set_property(PROPERTY_RATE_LIMIT_TLD, PropertyValue::Int(1500));
        link.set_property(PROPERTY_RATE_LIMIT, PropertyValue::Int(500));
        let rules = plugin.apply_rate_limits(&link);
        assert_eq!(
            rules,
            vec![
                RateLimitRule {
                    host: "example.com".to_string(),
                    include_subdomain: false,
                    interval_ms: 1500,
                },
                RateLimitRule {
                    host: "www.sub.example.com".to_string(),
                    include_subdomain: true,
                    interval_ms: 500,
                },
            ]
        );

        assert!(plugin.get_session_value(&link, "trust").is_none());
        plugin.put_session_value(
            &link,
            Some("trust"),
            Some(PropertyValue::Str("head".to_string())),
        );
        assert_eq!(
            plugin.get_session_value(&link, "trust"),
            Some(PropertyValue::Str("head".to_string()))
        );
        let mut plugin2 = plugin.clone();
        assert!(plugin2.get_session_value(&link, "trust").is_some());
        plugin2.put_session_value(&link, None, None);
        assert!(plugin.get_session_value(&link, "trust").is_none());
    }

    #[test]
    fn direct_http_request_headers_merge_custom_cookie_referer_and_origin() {
        let plugin = DirectHttp::new();
        let mut link = DownloadLink::new("a", "https://cdn.example/a.bin", "cdn.example");
        link.set_pairs_property(
            PROPERTY_HEADERS,
            vec![
                ("User-Agent".to_string(), "DirectHTTP-test".to_string()),
                ("X-Test".to_string(), "ok".to_string()),
                (
                    "referer".to_string(),
                    "https://custom.example/page".to_string(),
                ),
            ],
        );
        link.set_property(
            PROPERTY_COOKIES,
            PropertyValue::Str("sid=abc; theme=dark".to_string()),
        );
        link.set_property(PROPERTY_LAST_REFERER, PropertyValue::Str("bad".to_string()));
        link.set_property(
            PROPERTY_AUTO_REFERER,
            PropertyValue::Str("https://auto.example/".to_string()),
        );
        link.set_property("allowOrigin", PropertyValue::Bool(true));
        let headers = plugin.build_request_headers(&link, None);
        assert_eq!(headers.get("User-Agent").unwrap(), "DirectHTTP-test");
        assert_eq!(headers.get("X-Test").unwrap(), "ok");
        assert_eq!(headers.get("Cookie").unwrap(), "sid=abc; theme=dark");
        // 自定义小写 referer 会被合法 autoReferer 覆盖，保持 Browser headers 大小写不敏感语义。
        assert_eq!(headers.get("Referer").unwrap(), "https://auto.example/");
        assert_eq!(headers.get("Origin").unwrap(), "https://auto.example");
        assert!(!headers.keys().any(|key| key == "referer"));

        let mut options = HashSet::new();
        options.insert(format!("{PROPERTY_DISABLE_PREFIX}{PROPERTY_AUTO_REFERER}"));
        let headers = plugin.build_request_headers(&link, Some(&options));
        // 禁用 autoReferer 后不会再写入 Referer，但自定义小写 referer 仍保留并被 Origin 计算采用。
        assert!(!headers.contains_key("Referer"));
        assert_eq!(headers.get("Origin").unwrap(), "https://custom.example");

        options.insert(format!("{PROPERTY_ENABLE_PREFIX}selfReferer"));
        let headers = plugin.build_request_headers(&link, Some(&options));
        assert_eq!(headers.get("Referer").unwrap(), "https://cdn.example/a.bin");
        assert_eq!(headers.get("Origin").unwrap(), "https://cdn.example");

        let mut google = DownloadLink::new(
            "g",
            "https://sites.google.com/view/page/a.bin",
            "sites.google.com",
        );
        let headers = plugin.build_request_headers(&google, None);
        assert_eq!(headers.get("Referer").unwrap(), "https://sites.google.com");
        google.set_pairs_property(PROPERTY_HEADERS, Vec::new());
        let headers = plugin.build_request_headers(&google, None);
        assert_eq!(headers.get("Referer").unwrap(), "https://sites.google.com");
    }
    #[test]
    fn direct_http_basic_auth_helpers_and_challenge_parsing() {
        assert!(DirectHttp::www_authenticate_offers_basic(
            "Basic realm=\"Restricted\""
        ));
        assert!(DirectHttp::www_authenticate_offers_basic("basic"));
        assert!(DirectHttp::www_authenticate_offers_basic(
            "Digest realm=\"x\", Basic realm=\"y\""
        ));
        assert!(!DirectHttp::www_authenticate_offers_basic(
            "Digest realm=\"x\""
        ));
        assert!(!DirectHttp::www_authenticate_offers_basic(
            "BasicX realm=\"x\""
        ));
        assert_eq!(
            DirectHttp::url_userinfo("https://u%40x:p%3A1@auth.example.com/a.bin"),
            Some(("u@x".to_string(), "p:1".to_string()))
        );
        assert_eq!(
            DirectHttp::url_userinfo("https://auth.example.com/a.bin"),
            None
        );
        assert_eq!(DirectHttp::basic_authorization("u", "p"), "Basic dTpw");
    }

    #[test]
    fn direct_http_rule_cookies_merge_and_override_property_cookies() {
        let plugin = DirectHttp::new();
        let mut rule = LinkCrawlerRule::new(710_001, RuleKind::DirectHttp);
        rule.set_cookies(Some(vec![
            vec!["sid".to_string(), "rule-value".to_string()],
            vec!["theme".to_string(), "dark".to_string()],
            vec![
                "scoped".to_string(),
                "ok".to_string(),
                r"https://rule-cookie\.example\.com/.*".to_string(),
            ],
            vec![
                "other".to_string(),
                "nope".to_string(),
                r"https://other\.example\.com/.*".to_string(),
            ],
        ]));
        register_link_crawler_rule(rule);
        let mut link = DownloadLink::new(
            "file.bin",
            "https://rule-cookie.example.com/file.bin",
            "rule-cookie.example.com",
        );
        link.set_property(PROPERTY_LCR_ID, PropertyValue::Int(710_001));
        link.set_property(
            PROPERTY_COOKIES,
            PropertyValue::Str("existing=1; sid=old".to_string()),
        );
        let headers = plugin.build_request_headers(&link, None);
        assert_eq!(
            headers.get("Cookie").map(String::as_str),
            Some("existing=1; sid=rule-value; theme=dark; scoped=ok")
        );

        // 禁用规则后不再应用规则 Cookie，仅保留链接属性里的 Cookie。
        if let Some(mut rule) = remove_link_crawler_rule(710_001) {
            rule.set_enabled(false);
            register_link_crawler_rule(rule);
        }
        let headers = plugin.build_request_headers(&link, None);
        assert_eq!(
            headers.get("Cookie").map(String::as_str),
            Some("existing=1; sid=old")
        );
        assert!(remove_link_crawler_rule(710_001).is_some());
    }

    #[test]
    fn direct_http_rule_lookup_rejects_other_rule_types_and_missing_rules() {
        let plugin = DirectHttp::new();
        let mut rewrite = LinkCrawlerRule::new(710_002, RuleKind::Rewrite);
        rewrite.set_cookies(Some(vec![vec!["x".to_string(), "1".to_string()]]));
        register_link_crawler_rule(rewrite);
        let mut link = DownloadLink::new(
            "a",
            "https://rule-type.example.com/a",
            "rule-type.example.com",
        );
        link.set_property(PROPERTY_LCR_ID, PropertyValue::Int(710_002));
        assert!(plugin.get_direct_http_rule(&link).is_none());
        assert!(!plugin
            .build_request_headers(&link, None)
            .contains_key("Cookie"));
        link.set_property(PROPERTY_LCR_ID, PropertyValue::Int(-1));
        assert!(plugin.get_direct_http_rule(&link).is_none());
        link.set_property(PROPERTY_LCR_ID, PropertyValue::Int(710_099));
        assert!(plugin.get_direct_http_rule(&link).is_none());
        assert!(remove_link_crawler_rule(710_002).is_some());
    }

    #[test]
    fn merge_cookie_header_preserves_order_and_replaces_duplicates() {
        assert_eq!(
            DirectHttp::merge_cookie_header(
                Some("a=1; b=2; a=3"),
                &[
                    ("b".to_string(), "20".to_string()),
                    ("c".to_string(), String::new()),
                ]
            ),
            "a=3; b=20; c="
        );
        assert_eq!(
            DirectHttp::merge_cookie_header(None, &[("k".to_string(), "v".to_string())]),
            "k=v"
        );
    }

    #[test]
    fn retry_after_decision_matches_handle_rate_limit_rules() {
        assert_eq!(
            DirectHttp::retry_after_decision(None, false),
            RateLimitDecision {
                wait_seconds: 1,
                request_interval_ms: 2000,
                sleep_allowed: true,
                sleep_ms: 1000,
            }
        );
        assert_eq!(
            DirectHttp::retry_after_decision(Some(" 7 "), false),
            RateLimitDecision {
                wait_seconds: 7,
                request_interval_ms: 4000,
                sleep_allowed: false,
                sleep_ms: 7000,
            }
        );
        assert_eq!(
            DirectHttp::retry_after_decision(Some("59"), true),
            RateLimitDecision {
                wait_seconds: 59,
                request_interval_ms: 4000,
                sleep_allowed: true,
                sleep_ms: 59000,
            }
        );
        assert!(!DirectHttp::retry_after_decision(Some("60"), true).sleep_allowed);
        assert_eq!(
            DirectHttp::retry_after_decision(Some("later"), false),
            RateLimitDecision {
                wait_seconds: 1,
                request_interval_ms: 2000,
                sleep_allowed: true,
                sleep_ms: 1000,
            }
        );
    }

    #[test]
    fn global_request_interval_lookup_prefers_longest_matching_interval() {
        DirectHttp::set_request_interval_limit_global("global-rule.example.com", true, 2500);
        DirectHttp::set_request_interval_limit_global("exact-rule.example.com", false, 1800);
        assert_eq!(
            DirectHttp::request_interval_limit_global("a.global-rule.example.com"),
            2500
        );
        assert_eq!(
            DirectHttp::request_interval_limit_global("global-rule.example.com"),
            2500
        );
        assert_eq!(
            DirectHttp::request_interval_limit_global("exact-rule.example.com"),
            1800
        );
        assert_eq!(
            DirectHttp::request_interval_limit_global("other.example.com"),
            0
        );
        DirectHttp::remove_request_interval_limit_global("global-rule.example.com", true);
        DirectHttp::remove_request_interval_limit_global("exact-rule.example.com", false);
        assert_eq!(
            DirectHttp::request_interval_limit_global("a.global-rule.example.com"),
            0
        );
    }

    #[test]
    fn rate_limit_exceeded_exception_matches_upstream_message_and_cooldown() {
        let error = DirectHttp::rate_limit_exceeded_exception();
        assert_eq!(
            error.link_status.status,
            link_status::ERROR_HOSTER_TEMPORARILY_UNAVAILABLE
        );
        assert_eq!(
            error.link_status.error_message.as_deref(),
            Some("Error 429 rate limit reached")
        );
        assert_eq!(error.link_status.value, 5 * 60 * 1000);
    }

    #[test]
    fn reserve_global_request_slot_spaces_consecutive_requests() {
        let host = "reserve-slot.example.com";
        DirectHttp::set_request_interval_limit_global(host, true, 60_000);
        let first = DirectHttp::reserve_global_request_slot(host);
        assert!(first.is_zero());
        let second = DirectHttp::reserve_global_request_slot(&format!("sub.{host}"));
        assert!(second > Duration::ZERO);
        assert!(second <= Duration::from_secs(60));
        DirectHttp::remove_request_interval_limit_global(host, true);
        assert!(DirectHttp::reserve_global_request_slot(host).is_zero());
    }

    #[test]
    fn parse_digest_challenge_handles_quoted_params_and_combined_headers() {
        let challenge = DirectHttp::parse_digest_challenge(
            r#"Basic realm="basic", Digest realm="test \"quoted\", realm", nonce="n123", opaque="op\\aque", qop="auth,auth-int", algorithm=SHA-256, stale=TRUE"#,
        )
        .unwrap();
        assert_eq!(challenge.realm, "test \"quoted\", realm");
        assert_eq!(challenge.nonce, "n123");
        assert_eq!(challenge.opaque.as_deref(), Some("op\\aque"));
        assert_eq!(challenge.algorithm, DigestAlgorithm::Sha256);
        assert_eq!(
            challenge.qop,
            vec!["auth".to_string(), "auth-int".to_string()]
        );
        assert!(challenge.stale);
        assert!(challenge.uses_auth_qop());
    }

    #[test]
    fn parse_digest_challenge_rejects_unsupported_or_incomplete_challenges() {
        assert!(DirectHttp::parse_digest_challenge("Basic realm=\"x\"").is_none());
        assert!(DirectHttp::parse_digest_challenge("Digest realm=\"x\"").is_none());
        assert!(DirectHttp::parse_digest_challenge(
            "Digest realm=\"x\", nonce=\"n\", algorithm=SHA-512-256"
        )
        .is_none());
        assert!(DirectHttp::parse_digest_challenge(
            "Digest realm=\"x\", nonce=\"n\", qop=\"auth-int\""
        )
        .is_none());
        assert!(DirectHttp::parse_digest_challenge(
            "Digest realm=\"x\", nonce=\"\", algorithm=MD5"
        )
        .is_none());
    }

    #[test]
    fn digest_authorization_matches_rfc2617_md5_vector() {
        let challenge = DirectHttp::parse_digest_challenge(
            r#"Digest realm="testrealm@host.com", qop="auth,auth-int", nonce="dcd98b7102dd2f0e8b11d0f600bfb0c093", opaque="5ccc069c403ebaf9f0171e9517f40e41""#,
        )
        .unwrap();
        let auth = DirectHttp::digest_authorization(
            &challenge,
            "Mufasa",
            "Circle Of Life",
            "GET",
            "/dir/index.html",
            "0a4f113b",
            1,
        )
        .unwrap();
        assert!(auth.starts_with("Digest username=\"Mufasa\", realm=\"testrealm@host.com\""));
        assert!(auth.contains("response=\"6629fae49393a05397450978507c4ef1\""));
        assert!(auth.contains("algorithm=MD5"));
        assert!(auth.contains("qop=auth, nc=00000001, cnonce=\"0a4f113b\""));
        assert!(auth.contains("opaque=\"5ccc069c403ebaf9f0171e9517f40e41\""));
    }

    #[test]
    fn digest_authorization_matches_rfc7616_sha256_vector() {
        let challenge = DirectHttp::parse_digest_challenge(
            r#"Digest realm="http-auth@example.org", qop="auth, auth-int", algorithm=SHA-256, nonce="7ypf/xlj9XXwfDPEoM4URrv/xwf94BcCAzFZH4GiTo0v", opaque="FQhe/qaU925kfnzjCev0ciny7QMkPqMAFRtzCUYo5tdS""#,
        )
        .unwrap();
        assert_eq!(challenge.algorithm, DigestAlgorithm::Sha256);
        let auth = DirectHttp::digest_authorization(
            &challenge,
            "Mufasa",
            "Circle of Life",
            "GET",
            "/dir/index.html",
            "f2/wE4q74E6zIJEtWaHKaf5wv/H5QzzpXusqGemxURZJ",
            1,
        )
        .unwrap();
        assert!(auth.contains(
            "response=\"753927fa0e85d155564e2e272a28d1802ca10daf4496794697cf8db5856cb6c1\""
        ));
        assert!(auth.contains("algorithm=SHA-256"));
    }

    #[test]
    fn direct_http_credentials_order_and_basic_realm_parser() {
        let plugin = DirectHttp::new();
        let host = "credentials-order-auth.test";
        let url = format!("https://{host}/a.bin");
        let mut link = DownloadLink::new("a", &url, host);
        link.set_property(
            PROPERTY_HTTP_USERNAME,
            PropertyValue::Str("link-user".to_string()),
        );
        link.set_property(
            PROPERTY_HTTP_PASSWORD,
            PropertyValue::Str("link-pass".to_string()),
        );

        let mut info = AuthenticationInfo::new();
        info.set_hostmask(Some(host.to_string()));
        info.set_realm(Some("global-realm".to_string()));
        info.set_username(Some("global-user".to_string()));
        info.set_password(Some("global-pass".to_string()));
        assert!(AuthenticationController::add(&info));
        assert_eq!(
            plugin.resolve_credentials(&link, &url, Some("global-realm")),
            Some(("global-user".to_string(), "global-pass".to_string()))
        );
        assert_eq!(
            plugin.resolve_credentials(&link, &url, Some("other-realm")),
            Some(("link-user".to_string(), "link-pass".to_string()))
        );
        assert_eq!(
            plugin.resolve_basic_credentials(
                &link,
                &format!("https://url-user:url-pass@{host}/a.bin")
            ),
            Some(("url-user".to_string(), "url-pass".to_string()))
        );
        assert!(AuthenticationController::remove(&info));

        assert_eq!(
            DirectHttp::parse_basic_realm("Basic realm=\"quoted realm\""),
            Some("quoted realm".to_string())
        );
        assert_eq!(
            DirectHttp::parse_basic_realm("Digest realm=\"digest\", Basic realm=\"basic realm\""),
            Some("basic realm".to_string())
        );
        assert_eq!(DirectHttp::parse_basic_realm("Basic"), None);
        assert_eq!(DirectHttp::parse_basic_realm("BasicX realm=\"x\""), None);
    }

    #[test]
    fn digest_authorization_supports_sess_algorithm_and_rfc2069_no_qop() {
        let challenge = DigestChallenge {
            realm: "testrealm@host.com".to_string(),
            nonce: "abc123".to_string(),
            opaque: None,
            algorithm: DigestAlgorithm::Md5Sess,
            qop: vec!["auth".to_string()],
            stale: false,
        };
        let auth = DirectHttp::digest_authorization(
            &challenge,
            "Mufasa",
            "Circle of Life",
            "GET",
            "/dir/index.html",
            "xyz789",
            1,
        )
        .unwrap();
        assert!(auth.contains("response=\"81121b97fdc6d9965eed8db7f5a59563\""));
        assert!(auth.contains("algorithm=MD5-sess"));

        let no_qop = DigestChallenge {
            realm: "r".to_string(),
            nonce: "n".to_string(),
            opaque: None,
            algorithm: DigestAlgorithm::Md5,
            qop: Vec::new(),
            stale: false,
        };
        let auth = DirectHttp::digest_authorization(&no_qop, "u", "p", "GET", "/", "", 1).unwrap();
        assert!(!auth.contains("qop="));
        assert!(!auth.contains("nc="));
        assert_eq!(
            DirectHttp::digest_request_uri("https://example.com/a/b?x=1#frag"),
            "/a/b?x=1"
        );
        assert_eq!(DirectHttp::digest_request_uri("https://example.com"), "/");
    }

    struct RecordingVerifier {
        calls: std::sync::Arc<std::sync::atomic::AtomicUsize>,
        seen_plugins: std::sync::Arc<std::sync::Mutex<Vec<Vec<String>>>>,
        result: Option<bool>,
    }

    impl DownloadConnectionVerifier for RecordingVerifier {
        fn verify_downloadable_content(
            &mut self,
            plugins: &mut std::collections::HashSet<String>,
            connection: &ConnectionVerificationInfo<'_>,
        ) -> Option<bool> {
            self.calls
                .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            let mut sorted: Vec<String> = plugins.iter().cloned().collect();
            sorted.sort();
            self.seen_plugins.lock().unwrap().push(sorted);
            assert_eq!(connection.status, Some(200));
            assert_eq!(connection.content_type(), Some("text/html"));
            assert_eq!(
                verification_host(connection.url).as_deref(),
                Some("example.com")
            );
            self.result
        }
    }

    struct MapVerifierResolver {
        mapping: std::collections::HashMap<String, String>,
        calls: std::sync::Arc<std::sync::atomic::AtomicUsize>,
        seen_plugins: std::sync::Arc<std::sync::Mutex<Vec<Vec<String>>>>,
        result: Option<bool>,
    }

    impl DownloadConnectionVerifierResolver for MapVerifierResolver {
        fn assign_host(&self, host: &str) -> Option<String> {
            self.mapping.get(host).cloned()
        }

        fn new_verifier(&self, _plugin_id: &str) -> Option<Box<dyn DownloadConnectionVerifier>> {
            Some(Box::new(RecordingVerifier {
                calls: self.calls.clone(),
                seen_plugins: self.seen_plugins.clone(),
                result: self.result,
            }))
        }
    }

    #[test]
    fn verify_downloadable_content_resolves_host_and_guards_cycles() {
        let calls = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let seen_plugins = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let mut mapping = std::collections::HashMap::new();
        mapping.insert("example.com".to_string(), "ExampleVerifier".to_string());
        let mut plugin = DirectHttp::default();
        plugin.set_connection_verifier_resolver(Some(Box::new(MapVerifierResolver {
            mapping,
            calls: calls.clone(),
            seen_plugins: seen_plugins.clone(),
            result: Some(false),
        })));
        let headers = vec![("Content-Type".to_string(), "text/html".to_string())];
        let info = ConnectionVerificationInfo {
            url: "https://www.Example.com/file.html",
            status: Some(200),
            headers: &headers,
        };
        let mut plugins = std::collections::HashSet::new();
        assert_eq!(
            plugin.verify_downloadable_content(&mut plugins, &info),
            Some(false)
        );
        assert!(plugins.contains("DirectHTTP"));
        assert!(plugins.contains("ExampleVerifier"));
        assert_eq!(calls.load(std::sync::atomic::Ordering::Relaxed), 1);
        assert_eq!(
            *seen_plugins.lock().unwrap(),
            vec![vec![
                "DirectHTTP".to_string(),
                "ExampleVerifier".to_string()
            ]]
        );

        // 插件集合已包含该 host 插件：不再递归实例化，返回 None（上游 plugins.add 返回 false）。
        let mut visited: std::collections::HashSet<String> =
            ["ExampleVerifier".to_string()].into_iter().collect();
        assert_eq!(
            plugin.verify_downloadable_content(&mut visited, &info),
            None
        );
        assert_eq!(calls.load(std::sync::atomic::Ordering::Relaxed), 1);
        assert!(visited.contains("DirectHTTP"));

        // 未分配插件的 host：只加入 DirectHTTP 自身，返回 None。
        let mut unknown = std::collections::HashSet::new();
        let other_headers = vec![("Content-Type".to_string(), "text/html".to_string())];
        let other = ConnectionVerificationInfo {
            url: "https://unknown.example/x",
            status: Some(200),
            headers: &other_headers,
        };
        assert_eq!(
            plugin.verify_downloadable_content(&mut unknown, &other),
            None
        );
        assert!(unknown.contains("DirectHTTP"));
        assert_eq!(unknown.len(), 1);
        assert_eq!(calls.load(std::sync::atomic::Ordering::Relaxed), 1);

        // 未注入查找器：直接返回 None。
        let plain = DirectHttp::default();
        let mut none_plugins = std::collections::HashSet::new();
        assert_eq!(
            plain.verify_downloadable_content(&mut none_plugins, &info),
            None
        );
        assert!(none_plugins.contains("DirectHTTP"));
    }
}
