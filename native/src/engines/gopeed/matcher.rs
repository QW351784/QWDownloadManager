//! 逐行移植自 Gopeed `pkg/util/matcher.go` 的 HTTP 匹配部分：
//! `NormalizeHTTPMatchPattern`、`MatchHTTPURL` 与 `Match`（Chrome 扩展 match pattern 风格）。
//!
//! 上游：https://github.com/GopeedLab/gopeed
//! 许可证：GPL-3.0；本模块按 GPL/AGPL 兼容方式移植，保留上游版权。

use std::net::IpAddr;

use url::Url;

/// 上游 `MatchHTTPURL`：仅 http/https 且带主机名的 URL 才可能匹配；非法规则不匹配。
pub fn match_http_url(pattern: &str, raw_url: &str) -> bool {
    let Ok(normalized) = normalize_http_match_pattern(pattern) else {
        return false;
    };
    let target = raw_url.trim();
    // Go 的 net/url 对 `http:///file.zip` 解析出空 Host；Rust 的 url crate 会把 file.zip 当成主机。
    // 先按 RFC 3986 原文判定 authority 中是否真的有主机名，保证“缺主机不匹配”的上游用例。
    if !has_authority_host(target) {
        return false;
    }
    let Ok(parsed) = Url::parse(target) else {
        return false;
    };
    let scheme = parsed.scheme().to_ascii_lowercase();
    if scheme != "http" && scheme != "https" {
        return false;
    }
    if url_hostname(&parsed).is_empty() {
        return false;
    }
    match_pattern(&normalized, target)
}

/// 上游 `NormalizeHTTPMatchPattern`：无 scheme 时只接受带可选端口的主机并展开为
/// `*://<host>/*`；带 scheme 时接受 http/https/`*`，缺省路径展开为 `/*`。
pub fn normalize_http_match_pattern(pattern: &str) -> Result<String, String> {
    let raw = pattern.trim();
    if raw.is_empty() {
        return Err("pattern is required".into());
    }
    if let Some((scheme_raw, rest)) = raw.split_once("://") {
        let scheme = scheme_raw.to_ascii_lowercase();
        if scheme != "http" && scheme != "https" && scheme != "*" {
            return Err(format!("scheme \"{scheme}\" is not supported"));
        }
        if rest.is_empty() {
            return Err(format!("pattern \"{pattern}\" is invalid"));
        }
        let (authority, path) = match rest.split_once('/') {
            Some((authority, path)) => (authority, path),
            None => (rest, "*"),
        };
        validate_pattern_authority(authority, true)?;
        if has_control_or_space(path) {
            return Err(format!("pattern \"{pattern}\" contains invalid characters"));
        }
        return Ok(format!("{scheme}://{authority}/{path}"));
    }
    if raw.contains(['/', '?', '#', '@']) || has_control_or_space(raw) {
        return Err(format!("pattern \"{pattern}\" is invalid"));
    }
    validate_pattern_authority(raw, false)?;
    Ok(format!("*://{raw}/*"))
}

fn has_control_or_space(value: &str) -> bool {
    value.bytes().any(|b| b <= 0x20 || b == 0x7f)
}

/// 上游 `validatePatternAuthority`：校验主机（支持前导 `*.` 通配、IP、IPv6 方括号）与端口。
fn validate_pattern_authority(authority: &str, allow_catch_all: bool) -> Result<(), String> {
    if authority.is_empty() {
        return Err("host is required".into());
    }
    if has_control_or_space(authority) {
        return Err(format!("host \"{authority}\" is invalid"));
    }
    let (host, port) = split_host_pattern(authority);
    if !port.is_empty() && port != "*" {
        match port.parse::<u32>() {
            Ok(value) if (1..=65535).contains(&value) => {}
            _ => return Err(format!("port \"{port}\" is invalid")),
        }
    }
    let host = host.to_ascii_lowercase();
    if host == "*" {
        return if allow_catch_all {
            Ok(())
        } else {
            Err("pattern must include a host".into())
        };
    }
    if let Some(base) = host.strip_prefix("*.") {
        if base.is_empty() {
            return Err("wildcard host is invalid".into());
        }
        if base.parse::<IpAddr>().is_ok() {
            return Err("wildcard cannot match an IP address".into());
        }
        return validate_pattern_hostname(base);
    }
    if host.contains('*') {
        return Err("wildcard is only allowed as a leading *.".into());
    }
    if host.parse::<IpAddr>().is_ok() {
        return Ok(());
    }
    validate_pattern_hostname(&host)
}

fn validate_pattern_hostname(host: &str) -> Result<(), String> {
    if host.is_empty() {
        return Err("host is required".into());
    }
    if host.len() > 253 {
        return Err("hostname is too long".into());
    }
    for label in host.split('.') {
        if label.is_empty() {
            return Err("hostname has an empty label".into());
        }
        if label.len() > 63 {
            return Err("hostname label is too long".into());
        }
        if label.starts_with('-') || label.ends_with('-') {
            return Err("hostname label starts or ends with a hyphen".into());
        }
        if !label
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-' || b == b'_')
        {
            return Err("hostname contains invalid characters".into());
        }
    }
    Ok(())
}

/// 上游 `splitHostPattern`：拆出可选端口；IPv6 方括号从主机名上去掉。
fn split_host_pattern(pattern: &str) -> (&str, &str) {
    let mut host = pattern;
    let mut port = "";
    if let Some(i) = pattern.rfind(':') {
        if !pattern[i..].contains(']') {
            host = &pattern[..i];
            port = &pattern[i + 1..];
        }
    }
    host = host.strip_prefix('[').unwrap_or(host);
    host = host.strip_suffix(']').unwrap_or(host);
    (host, port)
}

/// 上游 `Match`（Chrome 扩展 match pattern 风格；HTTP 规则只会传入带 scheme 的规范化模式）。
pub fn match_pattern(pattern: &str, raw_url: &str) -> bool {
    let Ok(url) = Url::parse(raw_url) else {
        return false;
    };
    let (scheme, host_pattern, path_pattern) = parse_pattern(pattern);
    if scheme != "*" && scheme != url.scheme() {
        return false;
    }
    let (host, port) = split_host_pattern(host_pattern);
    let url_host = url_hostname(&url);
    if !match_host(host, &url_host) {
        return false;
    }
    if !match_port(port, &url) {
        return false;
    }
    let path = percent_encoding::percent_decode_str(url.path())
        .decode_utf8_lossy()
        .into_owned();
    match_path(path_pattern, &path)
}

fn parse_pattern(pattern: &str) -> (&str, &str, &str) {
    let (scheme, rest) = match pattern.split_once("://") {
        Some((scheme, rest)) if !rest.contains("://") => (scheme, rest),
        _ => ("", pattern),
    };
    match rest.split_once('/') {
        Some((host, path)) => {
            // 上游 `path = "/" + parts[1]`，这里路径以 `/` 开头以便 matchPath 原样比较。
            (scheme, host, &rest[host.len()..])
        }
        None => (scheme, rest, "/"),
    }
}

fn has_authority_host(raw: &str) -> bool {
    let Some((_, rest)) = raw.split_once("://") else {
        return false;
    };
    let authority = rest.split(['/', '?', '#']).next().unwrap_or("");
    let hostport = authority.rsplit('@').next().unwrap_or("");
    if let Some(inner) = hostport.strip_prefix('[') {
        return inner.split(']').next().map(|h| !h.is_empty()).unwrap_or(false) && hostport.contains(']');
    }
    !hostport.split(':').next().unwrap_or("").is_empty()
}

fn url_hostname(url: &Url) -> String {
    match url.host() {
        Some(url::Host::Domain(domain)) => domain.to_string(),
        Some(url::Host::Ipv4(ip)) => ip.to_string(),
        Some(url::Host::Ipv6(ip)) => ip.to_string(),
        None => String::new(),
    }
}

fn match_host(pattern: &str, host: &str) -> bool {
    let pattern = pattern.to_ascii_lowercase();
    let host = host.to_ascii_lowercase();
    if pattern == "*" {
        return true;
    }
    if let Some(base) = pattern.strip_prefix("*.") {
        return host == base || host.ends_with(&format!(".{base}"));
    }
    pattern == host
}

/// 上游 `matchPort`：模式没有端口或为 `*` 时匹配任意端口；URL 缺省端口按 scheme 补全。
fn match_port(pattern: &str, url: &Url) -> bool {
    if pattern.is_empty() || pattern == "*" {
        return true;
    }
    let port = match url.port() {
        Some(port) => Some(port.to_string()),
        None => match url.scheme() {
            "http" => Some("80".to_string()),
            "https" => Some("443".to_string()),
            _ => None,
        },
    };
    port.as_deref() == Some(pattern)
}

/// 上游 `matchPath`：隐式路径尾斜杠；模式含 `*` 时按通配正则匹配，否则精确匹配。
fn match_path(pattern: &str, path: &str) -> bool {
    if pattern == "*" {
        return true;
    }
    let mut pattern = pattern.to_string();
    if !pattern.ends_with('*') && !pattern.ends_with('/') {
        pattern.push('/');
    }
    let mut path = path.to_string();
    if !path.ends_with('/') {
        path.push('/');
    }
    if pattern.contains('*') {
        let expression = regex::escape(&pattern).replace("\\*", ".*");
        return regex::Regex::new(&format!("^{expression}$"))
            .map(|regex| regex.is_match(&path))
            .unwrap_or(false);
    }
    pattern == path
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalize_http_match_pattern_matches_upstream() {
        assert_eq!(
            normalize_http_match_pattern("example.com").unwrap(),
            "*://example.com/*"
        );
        assert_eq!(
            normalize_http_match_pattern("*.example.com").unwrap(),
            "*://*.example.com/*"
        );
        assert_eq!(
            normalize_http_match_pattern("  HTTPS://Example.com  ").unwrap(),
            "https://Example.com/*"
        );
        assert_eq!(
            normalize_http_match_pattern("https://example.com:8443/files/*.zip").unwrap(),
            "https://example.com:8443/files/*.zip"
        );
        for bad in [
            "",
            "example.com/file",
            "ftp://example.com/*",
            "https://",
            "*",
            "foo.*.com",
            "*.127.0.0.1",
            "http://example.com:99999/*",
            "https://example.com/a b",
        ] {
            assert!(normalize_http_match_pattern(bad).is_err(), "{bad:?} should fail");
        }
        assert!(normalize_http_match_pattern("https://*/*").is_ok());
        assert!(normalize_http_match_pattern("http://[::1]:8080/*").is_ok());
    }

    #[test]
    fn match_http_url_matches_upstream() {
        for (pattern, url, expected) in [
            ("example.com", "http://example.com/file.zip", true),
            ("example.com", "https://example.com:8443/a/b.zip", true),
            ("example.com", "https://cdn.example.com/file.zip", false),
            ("*.example.com", "https://example.com/file.zip", true),
            ("*.example.com", "https://a.b.example.com/file.zip", true),
            ("*.example.com", "https://notexample.com/file.zip", false),
            ("https://example.com", "https://example.com/file.zip", true),
            ("https://example.com", "http://example.com/file.zip", false),
            ("https://example.com/*", "http://example.com/file.zip", false),
            ("https://example.com:8443/*", "https://example.com:9443/file.zip", false),
            ("https://example.com:8443/*", "https://example.com:8443/file.zip", true),
            ("https://example.com/*", "https://example.com:8443/file.zip", true),
            (
                "https://example.com:8443/files/*.zip",
                "https://example.com:8443/files/a.zip",
                true,
            ),
            (
                "https://example.com:8443/files/*.zip",
                "https://example.com:8443/other/a.zip",
                false,
            ),
            (
                "https://example.com:8443/files/*.zip",
                "https://example.com:8443/files/a.txt",
                false,
            ),
            ("*://*.example.com/files/*", "https://cdn.example.com/files/a.zip", true),
            ("*://example.com/*", "ftp://example.com/file.zip", false),
            ("*://*/*", "magnet:?xt=urn:btih:abc", false),
            ("*://*/*", "http:///file.zip", false),
            ("https://", "https://example.com/file.zip", false),
            ("ftp://example.com/*", "http://example.com/file.zip", false),
            ("example.com/file", "https://example.com/file", false),
            ("*", "https://example.com/file", false),
            ("*.127.0.0.1", "http://127.0.0.1/file", false),
            ("http://example.com:99999/*", "http://example.com/file", false),
            ("http://[::1]:8080/*", "http://[::1]:8080/file.zip", true),
            ("http://[::1]/*", "http://[::1]:8080/file.zip", true),
            ("http://[::1]:8080/*", "http://[::2]:8080/file.zip", false),
            ("*://example.org/*", "https://EXAMPLE.org/file.zip", true),
            ("*://*.Example.org/*", "https://CDN.EXAMPLE.ORG/file.zip", true),
            ("http://localhost:8080/*", "http://LOCALHOST:8080/", true),
            ("http://localhost:8080/*", "http://localhost/file.zip", false),
            ("http://localhost:*/*", "http://localhost:8081/file.zip", true),
            ("https://example.org:443/*", "https://example.org/file.zip", true),
        ] {
            assert_eq!(match_http_url(pattern, url), expected, "{pattern} vs {url}");
        }
    }

    #[test]
    fn wildcard_paths_and_path_trailing_slash() {
        for (pattern, url, expected) in [
            (
                "https://example.org/files/*.zip",
                "https://example.org/files/manual.zip",
                true,
            ),
            (
                "https://example.org/files/*.zip",
                "https://example.org/files/manualXzip",
                false,
            ),
            ("https://www.google.com/*/b/*", "https://www.google.com/a/b", true),
            ("https://www.google.com/*abc*", "https://www.google.com/123abc456", true),
            (
                "https://example.org/foo/bar.html",
                "https://example.org/foo/bar.html",
                true,
            ),
            ("*://www.google.com", "https://www.google.com", true),
            ("*://*.google.com/", "https://www.google.com/", true),
            ("https://*.google.com/*", "https://google.com/foo", true),
            ("https://*.google.com/*", "https://google.com.evil.org/", false),
        ] {
            assert_eq!(match_http_url(pattern, url), expected, "{pattern} vs {url}");
        }
    }
}
