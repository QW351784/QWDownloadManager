//! 逐段移植自 Risuko `crates/risuko-engine/src/engine/cookie_store.rs`（v1.6，commit 5e2c66c，MIT）。
//!
//! 本批先搬主机匹配段：`host_of`、`host_matches`（供 `static_headers_for_uri` 的
//! `risuko-cookie-host` 作用域判断使用）；持久化存储/导入导出等其余部分待搬。

pub(crate) fn host_of(target_url: &str) -> Option<String> {
    if let Ok(url) = reqwest::Url::parse(target_url) {
        return url.host_str().map(|s| s.to_ascii_lowercase());
    }
    let trimmed = target_url
        .trim_start_matches("http://")
        .trim_start_matches("https://");
    let host = trimmed.split('/').next()?.split(':').next()?;
    if host.is_empty() {
        None
    } else {
        Some(host.to_ascii_lowercase())
    }
}

pub(crate) fn host_matches(request_host: &str, entry_host: &str) -> bool {
    if request_host.len() == entry_host.len() {
        return request_host.eq_ignore_ascii_case(entry_host);
    }
    if request_host.len() > entry_host.len() {
        let split = request_host.len() - entry_host.len();
        return request_host.as_bytes()[split - 1] == b'.'
            && request_host[split..].eq_ignore_ascii_case(entry_host);
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn host_of_lowercases_and_falls_back_to_manual_parse() {
        assert_eq!(
            host_of("https://Example.COM:8443/a"),
            Some("example.com".into())
        );
        assert_eq!(
            host_of("http://Sub.Example.org/x?y=1"),
            Some("sub.example.org".into())
        );
        assert_eq!(host_of("https://"), None);
        assert_eq!(host_of("not-a-url"), Some("not-a-url".into()));
    }

    #[test]
    fn host_matches_allows_subdomains_only() {
        assert!(host_matches("example.com", "example.com"));
        assert!(host_matches("a.example.com", "example.com"));
        assert!(host_matches("A.EXAMPLE.COM", "example.com"));
        assert!(!host_matches("badexample.com", "example.com"));
        assert!(!host_matches("example.com", "a.example.com"));
    }
}
