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
