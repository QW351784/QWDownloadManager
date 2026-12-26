//! 逐行移植自 JDownloader 2 `src/jd/plugins/DownloadConnectionVerifier.java`
//! 与 `DirectHTTP.verifyDownloadableContent(Set, URLConnectionAdapter)`：
//! 通过插件查找器按最终 URL host 分配插件，防递归集合去重后调用实现了验证接口的插件。
//! 上游 Copyright (C) 2009 JD-Team support@jdownloader.org（GPL-3.0，按 AGPL-3.0-or-later 兼容移植）。
//! 说明：上游 `Set<LazyHostPlugin>` 以插件标识字符串集合表示；`URLConnectionAdapter`
//! 以 `ConnectionVerificationInfo`（最终 URL/状态码/响应头）表示；`PluginFinder` 与插件实例创建
//! 由 `DownloadConnectionVerifierResolver` 注入。

use std::collections::HashSet;
use std::sync::Arc;

/// `URLConnectionAdapter` 在验证接口中暴露的只读视图。
#[derive(Clone, Copy, Debug)]
pub struct ConnectionVerificationInfo<'a> {
    pub url: &'a str,
    pub status: Option<u16>,
    pub headers: &'a [(String, String)],
}

impl ConnectionVerificationInfo<'_> {
    pub fn header_first(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(key, _)| key.eq_ignore_ascii_case(name))
            .map(|(_, value)| value.as_str())
    }

    pub fn content_type(&self) -> Option<&str> {
        self.header_first("content-type")
    }

    pub fn content_length(&self) -> Option<&str> {
        self.header_first("content-length")
    }
}

/// 对应 `jd.plugins.DownloadConnectionVerifier`。
pub trait DownloadConnectionVerifier: Send {
    /// 返回 `None` = 未表态（不拦截），`Some(true)` = 确认为可下载内容，
    /// `Some(false)` = 不是可下载内容（上游调用方会映射为 ERROR_FILE_NOT_FOUND）。
    fn verify_downloadable_content(
        &mut self,
        plugins: &mut HashSet<String>,
        connection: &ConnectionVerificationInfo<'_>,
    ) -> Option<bool>;
}

/// 对应 `PluginFinder._assignHost(host)` + `Plugin.getNewPluginInstance(...)` 的移植层注入点。
pub trait DownloadConnectionVerifierResolver: Send + Sync {
    /// 按主机名分配插件标识（`LazyHostPlugin`）。
    fn assign_host(&self, host: &str) -> Option<String>;

    /// 创建插件实例；仅当插件实现 `DownloadConnectionVerifier` 时返回 `Some`。
    fn new_verifier(&self, plugin_id: &str) -> Option<Box<dyn DownloadConnectionVerifier>>;
}

/// 供 `DirectHttp` 克隆/调试展示持有的只读解析器句柄。
#[derive(Clone)]
pub struct SharedConnectionVerifierResolver(Arc<dyn DownloadConnectionVerifierResolver>);

impl SharedConnectionVerifierResolver {
    pub fn new(resolver: Box<dyn DownloadConnectionVerifierResolver>) -> Self {
        Self(Arc::from(resolver))
    }

    pub fn as_resolver(&self) -> &dyn DownloadConnectionVerifierResolver {
        self.0.as_ref()
    }
}

impl std::fmt::Debug for SharedConnectionVerifierResolver {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("SharedConnectionVerifierResolver")
    }
}

/// 对应 `XFileSharingProBasic.verifyDownloadableContent(Set<LazyHostPlugin>, URLConnectionAdapter)`：
/// 先向去重集合登记插件自身；7 字节且 `application/octet-stream`/`text/html` 判定为过期文件（false）；
/// 响应带 Content-Disposition 且为 inline、文件名为 `.html`/`.htm` 时同样判定为过期（false）；
/// 其余返回 None。`content_disposition` 为 None 对应 `isContentDisposition()==false`。
pub fn xfilesharing_verify_downloadable_content(
    plugins: Option<&mut HashSet<String>>,
    plugin_id: &str,
    complete_content_length: i64,
    content_type: Option<&str>,
    content_disposition: Option<&str>,
) -> Option<bool> {
    if let Some(plugins) = plugins {
        plugins.insert(plugin_id.to_string());
    }
    let content_type_lower = content_type.unwrap_or("").to_ascii_lowercase();
    if complete_content_length == 7 && content_type_lower.contains("application/octet-stream") {
        // filejoker: Expired = 7 length（application/octet-stream）
        return Some(false);
    } else if complete_content_length == 7 && content_type_lower.contains("text/html") {
        // normal: Expired = 7 length（text/html）
        return Some(false);
    } else if let Some(content_disposition_header) = content_disposition {
        // `contentDispositionHeader.matches("(?i)^\\s*inline\\s*;?.*")`
        let inline_flag = content_disposition_header
            .trim_start()
            .get(..6)
            .is_some_and(|prefix| prefix.eq_ignore_ascii_case("inline"));
        if inline_flag {
            if let Some(file_name) =
                crate::engines::jdownloader::plugin::get_file_name_from_disposition_header(Some(
                    content_disposition_header,
                ))
            {
                let lower = file_name.to_ascii_lowercase();
                if lower.ends_with(".html") || lower.ends_with(".htm") {
                    return Some(false);
                }
            }
        }
    }
    None
}

/// 对应实现 `DownloadConnectionVerifier` 的 `XFileSharingProBasic` 插件最小可移植实现。
#[derive(Clone, Debug)]
pub struct XFileSharingProBasicVerifier {
    plugin_id: String,
}

impl XFileSharingProBasicVerifier {
    pub fn new(plugin_id: impl Into<String>) -> Self {
        Self {
            plugin_id: plugin_id.into(),
        }
    }

    pub fn plugin_id(&self) -> &str {
        &self.plugin_id
    }
}

impl DownloadConnectionVerifier for XFileSharingProBasicVerifier {
    fn verify_downloadable_content(
        &mut self,
        plugins: &mut HashSet<String>,
        connection: &ConnectionVerificationInfo<'_>,
    ) -> Option<bool> {
        let complete_content_length = connection
            .content_length()
            .and_then(|value| value.trim().parse::<i64>().ok())
            .unwrap_or(-1);
        xfilesharing_verify_downloadable_content(
            Some(plugins),
            &self.plugin_id,
            complete_content_length,
            connection.content_type(),
            connection.header_first("content-disposition"),
        )
    }
}

/// 对应 `Browser.getHost(URL)` 在移植层的子集：解析 host 并去掉 `www.`、转小写。
pub fn verification_host(url: &str) -> Option<String> {
    let host = url::Url::parse(url).ok()?.host_str()?.to_string();
    let host = host.trim_start_matches("www.").to_ascii_lowercase();
    (!host.is_empty()).then_some(host)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn xfilesharing_verifier_matches_expired_file_and_inline_html_rules() {
        let mut plugins = HashSet::new();
        assert_eq!(
            xfilesharing_verify_downloadable_content(
                Some(&mut plugins),
                "lazy-xfilesharing",
                7,
                Some("application/octet-stream"),
                None
            ),
            Some(false)
        );
        assert!(plugins.contains("lazy-xfilesharing"));
        assert_eq!(
            xfilesharing_verify_downloadable_content(
                None,
                "lazy-xfilesharing",
                7,
                Some("text/html; charset=UTF-8"),
                None
            ),
            Some(false)
        );
        // 7 字节但其它类型不拦截。
        assert_eq!(
            xfilesharing_verify_downloadable_content(None, "p", 7, Some("video/mp4"), None),
            None
        );
        // 非 7 字节的 html 不拦截。
        assert_eq!(
            xfilesharing_verify_downloadable_content(None, "p", 8, Some("text/html"), None),
            None
        );
        // 仅有 Content-Disposition 且 inline + .html/.htm 才拦截。
        assert_eq!(
            xfilesharing_verify_downloadable_content(
                None,
                "p",
                -1,
                Some("text/html"),
                Some("inline; filename=error.html")
            ),
            Some(false)
        );
        assert_eq!(
            xfilesharing_verify_downloadable_content(
                None,
                "p",
                -1,
                Some("text/html"),
                Some("  INLINE ; filename=\"err.htm\"")
            ),
            Some(false)
        );
        assert_eq!(
            xfilesharing_verify_downloadable_content(
                None,
                "p",
                -1,
                Some("text/html"),
                Some("inline; filename=error.txt")
            ),
            None
        );
        assert_eq!(
            xfilesharing_verify_downloadable_content(
                None,
                "p",
                -1,
                Some("text/html"),
                Some("attachment; filename=error.html")
            ),
            None
        );
        assert_eq!(
            xfilesharing_verify_downloadable_content(None, "p", -1, Some("text/html"), None),
            None
        );
    }

    #[test]
    fn xfilesharing_verifier_struct_implements_download_connection_verifier() {
        let mut verifier = XFileSharingProBasicVerifier::new("hoster-filejoker");
        let mut plugins = HashSet::new();
        let headers = vec![
            (
                "Content-Type".to_string(),
                "application/octet-stream".to_string(),
            ),
            ("Content-Length".to_string(), "7".to_string()),
        ];
        let connection = ConnectionVerificationInfo {
            url: "https://filejoker.example/file",
            status: Some(200),
            headers: &headers,
        };
        assert_eq!(
            verifier.verify_downloadable_content(&mut plugins, &connection),
            Some(false)
        );
        assert!(plugins.contains("hoster-filejoker"));
        assert_eq!(verifier.plugin_id(), "hoster-filejoker");

        let ok_headers = vec![
            ("Content-Type".to_string(), "video/mp4".to_string()),
            ("Content-Length".to_string(), "8".to_string()),
        ];
        let ok_connection = ConnectionVerificationInfo {
            url: "https://filejoker.example/file",
            status: Some(200),
            headers: &ok_headers,
        };
        assert_eq!(
            verifier.verify_downloadable_content(&mut plugins, &ok_connection),
            None
        );
    }

    #[test]
    fn verification_host_trims_www_and_lowercases() {
        assert_eq!(
            verification_host("https://www.Example.COM:8443/path/file.bin?x=1"),
            Some("example.com".to_string())
        );
        assert_eq!(
            verification_host("http://sub.example.com/a"),
            Some("sub.example.com".to_string())
        );
        assert_eq!(verification_host("not a url"), None);
    }

    #[test]
    fn connection_verification_info_exposes_case_insensitive_headers() {
        let headers = vec![
            ("Content-Type".to_string(), "text/html".to_string()),
            ("content-length".to_string(), "12".to_string()),
        ];
        let info = ConnectionVerificationInfo {
            url: "https://example.com/a",
            status: Some(200),
            headers: &headers,
        };
        assert_eq!(info.content_type(), Some("text/html"));
        assert_eq!(info.content_length(), Some("12"));
        assert_eq!(info.header_first("missing"), None);
    }
}
