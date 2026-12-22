//! 逐行移植自 JDownloader 2 `src/jd/plugins/hoster/DirectHTTP.java` 的纯逻辑/契约部分：
//! `@HostPlugin` 描述与扩展名模式、`isValidURL`/`correctDownloadLink`/`preProcessDirectHTTP`、
//! 断点/并发/镜像/速率/重置语义、`getHost`/referer 校验与 `createURLForThisPlugin`。
//! 上游 Copyright (C) 2009 JD-Team support@jdownloader.org（GPL-3.0，按 AGPL-3.0-or-later 兼容移植）。
//! 未移植（需要网络/Browser/账号/GUI 基础设施）：handleFree 的完整请求重试链、验证码/Cloudflare 处理、
//! 下载接口与 HDS/HLS 分支、插件配置面板。

use super::contract::{
    link_status, AccountView, AvailableStatus, DownloadLink, Feature, HostPlugin,
    HostPluginDescriptor, PluginException, HOST_PLUGIN_INTERFACE_VERSION,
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

#[derive(Clone, Debug)]
pub struct DirectHttp {
    descriptor: HostPluginDescriptor,
}

impl Default for DirectHttp {
    fn default() -> Self {
        Self::new()
    }
}

impl DirectHttp {
    pub fn new() -> Self {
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
        }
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

    pub fn site_host(url: &str, include_subdomain: bool) -> Option<String> {
        let parsed = url::Url::parse(url).ok()?;
        let host = parsed.host_str()?.to_ascii_lowercase();
        if include_subdomain {
            Some(host.strip_prefix("www.").unwrap_or(&host).to_string())
        } else {
            // 无公共后缀表时的保守回退：取最后两段；IP 原样返回。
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

    fn reset(&mut self) {}

    fn reset_download_link(&mut self, link: &mut DownloadLink) {
        // 上游先 getOptionSet + setPreferHeadRequest(true) 清掉 avoid-head，随后移除整个 optionSet；
        // 可观察结果等价于直接清空该属性。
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
        if let Some(custom_host) = link.get_string_property(PROPERTY_CUSTOM_HOST, None) {
            if !custom_host.is_empty() {
                return custom_host;
            }
        }
        let source = link
            .get_content_url()
            .unwrap_or_else(|| link.get_plugin_pattern_matcher());
        if let Some(host) = Self::site_host(source, include_subdomain) {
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
