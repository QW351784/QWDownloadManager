//! 逐行移植自 JDownloader 2 `src/jd/controlling/linkcrawler/LinkCrawler.java`：
//! `cleanURL(String)` 及其依赖的 `HTMLParser.isSupportedProtocol`/`Browser.getHost(url, true)`
//! 纯字符串判定。上游 Copyright (C) 2009 JD-Team support@jdownloader.org（GPL-3.0，
//! 按 AGPL-3.0-or-later 兼容移植）；`Browser.getHost` 的域名/协议探测规则来自
//! JDownloader Browser（同上游版权）。

use regex::Regex;
use std::sync::OnceLock;
use url::Url;

/// 对应 `HTMLParser.protocolPrefixes`（jared 运行时不包含调试用 `jdlog`）。
/// 注意 `directhttp://https?` / `m3u8://https?` 只接受 `directhttp://http(s)://...` 这种双协议 URL。
const PROTOCOL_PREFIXES: &str = "(?:(?:chrome|directhttp://https?|usenet|flashget|https?viajd|m3u8://https?|https?|ccf|dlc|ftp|ftpviajd|jd|rsdf|jdlist|ipfs|nxm|youtubev2)(?:(?::|\\\\x3A|\\\\u003A)(?:/|\\\\x2F|\\\\u002F)(?:/|\\\\x2F|\\\\u002F))|file:/|magnet:|mega:)";

fn supported_protocol_regex() -> &'static Regex {
    static REGEX: OnceLock<Regex> = OnceLock::new();
    REGEX.get_or_init(|| Regex::new(&format!("(?is)^{PROTOCOL_PREFIXES}")).unwrap())
}

fn host_ip_pattern1() -> &'static Regex {
    static REGEX: OnceLock<Regex> = OnceLock::new();
    REGEX.get_or_init(|| {
        Regex::new(r"(?is)^(?:[a-z0-9]{2,64}://)?[a-z0-9]{2,64}://(?:[^\s@/]+?@)?(\d{1,3}\.\d{1,3}\.\d{1,3}\.\d{1,3})(?::\d+)?(?:/|/.+|)$").unwrap()
    })
}

fn host_ip_pattern2() -> &'static Regex {
    static REGEX: OnceLock<Regex> = OnceLock::new();
    REGEX.get_or_init(|| {
        Regex::new(r"(?is)^(\d{1,3}\.\d{1,3}\.\d{1,3}\.\d{1,3})(?::\d+)?(?:/|/.+|)$").unwrap()
    })
}

fn host_domain_pattern() -> &'static Regex {
    static REGEX: OnceLock<Regex> = OnceLock::new();
    REGEX.get_or_init(|| {
        Regex::new(r"(?is)^(?:[a-z0-9]{2,64}://)?[a-z0-9]{2,64}://(?:[^\s@/]+?@)?([a-z0-9\-\.]+?)(/|$|:\d+$|:\d+/)").unwrap()
    })
}

fn host_domain_pattern2() -> &'static Regex {
    static REGEX: OnceLock<Regex> = OnceLock::new();
    REGEX.get_or_init(|| {
        Regex::new(r"(?is)^(?:[^\s@/]+?@)?([a-z0-9\-\.]+?)(/|$|:\d+$|:\d+/)").unwrap()
    })
}

fn jd_prefix_regex() -> &'static Regex {
    static REGEX: OnceLock<Regex> = OnceLock::new();
    REGEX.get_or_init(|| Regex::new(r"(?i)^jd://[^/:]+://").unwrap())
}

/// 对应 `HTMLParser.isSupportedProtocol(url)`：`url` 为空或不匹配协议前缀返回 false。
pub fn is_supported_protocol(url: Option<&str>) -> bool {
    url.is_some_and(|url| supported_protocol_regex().is_match(url))
}

fn standard_url_host(trimmed: &str) -> Option<String> {
    let lower = trimmed.to_ascii_lowercase();
    let scheme = ["http://", "https://", "ftp://", "file:"]
        .into_iter()
        .find(|prefix| lower.starts_with(prefix))?;
    if scheme == "file:" && !lower.starts_with("file:") {
        return None;
    }
    match Url::parse(trimmed) {
        Ok(url) => Some(url.host_str().unwrap_or("").to_string()),
        Err(_) => Some(String::new()),
    }
}

/// 对应 `Browser.getHost(url, includeSubDomains)`（`cleanURL` 固定 `true`）：
/// Java `URL` 可解析的 http/https/ftp/file 用其 host（空 host 返回空串），其余协议按
/// `HOST_IP_PATTERN1/2`、`HOST_DOMAIN_PATTERN/2` 正则取首个分组，最终转小写；
/// 全部失败时原样返回 `url`（保留没有协议/无法解析输入的原始字符串语义）。
pub fn browser_get_host(url: &str, include_subdomains: bool) -> String {
    let trimmed = url.trim();
    if let Some(host) = standard_url_host(trimmed) {
        return host.to_ascii_lowercase();
    }
    let mut captured = host_ip_pattern1()
        .captures(trimmed)
        .and_then(|caps| caps.get(1))
        .map(|m| m.as_str().to_string());
    if captured.is_none() {
        captured = host_ip_pattern2()
            .captures(trimmed)
            .and_then(|caps| caps.get(1))
            .map(|m| m.as_str().to_string());
    }
    if captured.is_none() {
        captured = host_domain_pattern()
            .captures(trimmed)
            .and_then(|caps| caps.get(1))
            .map(|m| m.as_str().to_string());
    }
    if captured.is_none() {
        captured = host_domain_pattern2()
            .captures(trimmed)
            .and_then(|caps| caps.get(1))
            .map(|m| m.as_str().to_string());
    }
    if let Some(mut host) = captured {
        if !include_subdomains {
            let mut index = host.rfind('.');
            if let Some(first) = index {
                index = host[..first].rfind('.');
            }
            if let Some(index) = index {
                host = host[index + 1..].to_string();
            }
        }
        return host.to_ascii_lowercase();
    }
    url.to_string()
}

/// 对应 `LinkCrawler.cleanURL(String)`：先校验支持协议，再排除 decrypted/dummy 主机；
/// 标准协议原样返回，特殊 JD 前缀剥离/改写，`jd://...://` 仅去掉首段包装，其余返回 None。
/// 注意 `startsWith` 保持 Java 的大小写敏感。
pub fn clean_url(c_url: Option<&str>) -> Option<String> {
    let c_url = c_url?;
    if !is_supported_protocol(Some(c_url)) {
        return None;
    }
    let host = browser_get_host(c_url, true);
    let excluded = ["decrypted", "dummydirect.jdownloader.org"];
    let dummy_cnl = "dummycnl.jdownloader.org";
    let yt_not_allowed = "yt.not.allowed";
    let blocked = excluded
        .iter()
        .any(|needle| contains_ignore_ascii_case(&host, needle))
        || contains_ignore_ascii_case(&host, dummy_cnl)
        || contains_ignore_ascii_case(&host, yt_not_allowed);
    if !blocked {
        if c_url.starts_with("http://")
            || c_url.starts_with("https://")
            || c_url.starts_with("ftp://")
            || c_url.starts_with("file:/")
        {
            return Some(c_url.to_string());
        } else if let Some(rest) = c_url.strip_prefix("m3u8://") {
            return Some(rest.to_string());
        } else if let Some(rest) = c_url.strip_prefix("directhttp://") {
            return Some(rest.to_string());
        } else if let Some(rest) = c_url.strip_prefix("httpviajd://") {
            return Some(format!("http://{rest}"));
        } else if let Some(rest) = c_url.strip_prefix("httpsviajd://") {
            return Some(format!("https://{rest}"));
        } else if let Some(rest) = c_url.strip_prefix("ftpviajd://") {
            return Some(format!("ftp://{rest}"));
        } else if c_url.starts_with("jd://") {
            return Some(jd_prefix_regex().replace(c_url, "").to_string());
        }
    }
    None
}

fn contains_ignore_ascii_case(haystack: &str, needle: &str) -> bool {
    haystack
        .to_ascii_lowercase()
        .contains(&needle.to_ascii_lowercase())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn clean_url_handles_protocols_hosts_and_jd_prefixes() {
        assert_eq!(clean_url(None), None);
        assert_eq!(
            clean_url(Some("https://cdn.example.com/a.bin")),
            Some("https://cdn.example.com/a.bin".to_string())
        );
        assert_eq!(
            clean_url(Some("ftp://cdn.example.com/a.bin")),
            Some("ftp://cdn.example.com/a.bin".to_string())
        );
        assert_eq!(
            clean_url(Some("file:/tmp/a.bin")),
            Some("file:/tmp/a.bin".to_string())
        );
        // 大小写敏感 startsWith：协议校验通过但分支不匹配。
        assert_eq!(clean_url(Some("HTTPS://cdn.example.com/a.bin")), None);

        // 双协议包装剥掉外层。
        assert_eq!(
            clean_url(Some("m3u8://https://cdn.example.com/a.m3u8")),
            Some("https://cdn.example.com/a.m3u8".to_string())
        );
        assert_eq!(
            clean_url(Some("directhttp://http://cdn.example.com/a.bin")),
            Some("http://cdn.example.com/a.bin".to_string())
        );
        assert_eq!(
            clean_url(Some("httpviajd://cdn.example.com/a.bin")),
            Some("http://cdn.example.com/a.bin".to_string())
        );
        assert_eq!(
            clean_url(Some("httpsviajd://cdn.example.com/a.bin")),
            Some("https://cdn.example.com/a.bin".to_string())
        );
        assert_eq!(
            clean_url(Some("ftpviajd://cdn.example.com/a.bin")),
            Some("ftp://cdn.example.com/a.bin".to_string())
        );
        assert_eq!(
            clean_url(Some("jd://abc123://cdn.example.com/a.bin")),
            Some("cdn.example.com/a.bin".to_string())
        );

        // 过滤 decrypted / dummy 主机（不区分大小写）。
        for url in [
            "https://decrypted.example.com/x",
            "https://sub.DECRYPTED.example.com/x",
            "https://dummycnl.jdownloader.org/x",
            "https://dummydirect.jdownloader.org/x",
            "https://yt.not.allowed/x",
        ] {
            assert_eq!(clean_url(Some(url)), None, "{url}");
        }

        // 未支持协议或支持但无清洗分支。
        assert_eq!(clean_url(Some("www.example.com/a.bin")), None);
        assert_eq!(clean_url(Some("magnet:?xt=urn:btih:abc")), None);
        assert_eq!(clean_url(Some("chrome://example.com/x")), None);
        assert_eq!(clean_url(Some("directhttp://cdn.example.com/a.bin")), None);

        // Browser.getHost 正则回退：直接 IP、无协议域名、无法解析输入。
        assert_eq!(
            browser_get_host("http://127.0.0.1:8080/a", true),
            "127.0.0.1"
        );
        assert_eq!(
            browser_get_host("sub.example.com/a", true),
            "sub.example.com"
        );
        assert_eq!(browser_get_host("not a url", true), "not a url");
    }
}
