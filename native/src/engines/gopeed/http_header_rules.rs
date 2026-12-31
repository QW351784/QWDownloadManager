//! 逐行移植自 Gopeed `pkg/base/http_header_rules.go` 与 `pkg/download/http_header_rules.go`：
//! 域名级 HTTP 请求头规则（`HTTPHeaderRule`）的校验、按 URL 匹配合并，以及
//! 作为默认头合并到任务请求（任务已有同名头优先，规则头随任务保存）。
//!
//! 上游：https://github.com/GopeedLab/gopeed
//! 许可证：GPL-3.0；本模块按 GPL/AGPL 兼容方式移植，保留上游版权。

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

use super::base::Request;
use super::http::ReqExtra;
use super::matcher::{match_http_url, normalize_http_match_pattern};

/// 上游 `HTTPHeaderRule`：为匹配 `pattern` 的 HTTP/HTTPS 请求附加自定义请求头。
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct HttpHeaderRule {
    #[serde(default)]
    pub pattern: String,
    #[serde(default)]
    pub headers: BTreeMap<String, String>,
}

/// 上游 `DownloaderStoreConfig.ValidateHTTPHeaderRules`：空配置有效。
pub fn validate_http_header_rules(rules: &[HttpHeaderRule]) -> Result<(), String> {
    for (i, rule) in rules.iter().enumerate() {
        validate_http_header_rule(rule).map_err(|error| format!("http header rule {i}: {error}"))?;
    }
    Ok(())
}

fn validate_http_header_rule(rule: &HttpHeaderRule) -> Result<(), String> {
    if let Err(error) = normalize_http_match_pattern(&rule.pattern) {
        return Err(format!("pattern \"{}\" is invalid: {error}", rule.pattern));
    }
    let mut seen: BTreeMap<String, String> = BTreeMap::new();
    for (key, value) in &rule.headers {
        if !is_http_header_field_name(key) {
            return Err(format!("invalid header name \"{key}\""));
        }
        if !is_http_header_field_value(value) {
            return Err(format!("invalid header value for \"{key}\""));
        }
        let lower = key.to_ascii_lowercase();
        if let Some(previous) = seen.get(&lower) {
            return Err(format!("duplicate header name \"{previous}\" and \"{key}\""));
        }
        seen.insert(lower, key.clone());
    }
    Ok(())
}

/// 上游 `isHTTPHeaderFieldName`：RFC 7230 token 字符集。
fn is_http_header_field_name(name: &str) -> bool {
    if name.is_empty() {
        return false;
    }
    name.bytes().all(|b| {
        b.is_ascii_alphanumeric()
            || matches!(
                b,
                b'!' | b'#' | b'$' | b'%' | b'&' | b'\'' | b'*' | b'+' | b'-' | b'.' | b'^' | b'_'
                    | b'`' | b'|' | b'~'
            )
    })
}

/// 上游 `isHTTPHeaderFieldValue`：允许 tab，禁止 0x20 以下控制字符与 DEL。
fn is_http_header_field_value(value: &str) -> bool {
    value.bytes().all(|b| b == b'\t' || (b >= 0x20 && b != 0x7f))
}

/// 上游 `HTTPHeaderRulesForURL`：仅 http/https 匹配；无效规则忽略；按列表顺序合并，
/// 后规则覆盖先前规则的同名头（大小写不敏感），最终键为规范头名。
pub fn http_header_rules_for_url(
    rules: &[HttpHeaderRule],
    raw_url: &str,
) -> Option<BTreeMap<String, String>> {
    if rules.is_empty() {
        return None;
    }
    let mut merged: BTreeMap<String, String> = BTreeMap::new();
    for rule in rules {
        if validate_http_header_rule(rule).is_err() {
            continue;
        }
        if !match_http_url(&rule.pattern, raw_url) {
            continue;
        }
        for (key, value) in &rule.headers {
            merged.insert(canonical_header_key(key), value.clone());
        }
    }
    if merged.is_empty() {
        None
    } else {
        Some(merged)
    }
}

/// 上游 Go `http.CanonicalHeaderKey`：`-` 分隔的每个词首字母大写、其余小写；
/// 非法头名原样返回（规则已校验，此处只处理合法头名）。
fn canonical_header_key(key: &str) -> String {
    if !is_http_header_field_name(key) {
        return key.to_string();
    }
    let mut out = String::with_capacity(key.len());
    let mut upper = true;
    for byte in key.bytes() {
        if byte == b'-' {
            out.push('-');
            upper = true;
        } else if upper {
            out.push((byte as char).to_ascii_uppercase());
            upper = false;
        } else {
            out.push((byte as char).to_ascii_lowercase());
        }
    }
    out
}

/// 上游 `Downloader.applyHTTPHeaderRules`：把匹配规则的头作为默认值并入请求；
/// 请求已有的同名头优先；合并后随任务请求保存，后续规则修改不影响已有任务。
pub fn apply_http_header_rules(req: &mut Request, rules: &[HttpHeaderRule]) {
    if req.url.trim().is_empty() {
        return;
    }
    let Some(headers) = http_header_rules_for_url(rules, &req.url) else {
        return;
    };
    let extra = req.extra.get_or_insert_with(ReqExtra::default);
    let existing: std::collections::BTreeSet<String> = extra
        .header
        .keys()
        .map(|key| key.to_ascii_lowercase())
        .collect();
    for (key, value) in headers {
        if existing.contains(&key.to_ascii_lowercase()) {
            continue;
        }
        extra.header.insert(key, value);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rule(pattern: &str, headers: &[(&str, &str)]) -> HttpHeaderRule {
        HttpHeaderRule {
            pattern: pattern.to_string(),
            headers: headers
                .iter()
                .map(|(k, v)| (k.to_string(), v.to_string()))
                .collect(),
        }
    }

    #[test]
    fn json_round_trip_keeps_pattern_and_headers() {
        let rules = vec![
            rule("example.com", &[("X-A", "1")]),
            rule("*.cdn.example.com", &[("Referer", "https://example.com/")]),
        ];
        let raw = serde_json::to_string(&rules).unwrap();
        let decoded: Vec<HttpHeaderRule> = serde_json::from_str(&raw).unwrap();
        assert_eq!(decoded, rules);
    }

    #[test]
    fn validation_matches_upstream_rules() {
        assert!(validate_http_header_rules(&[]).is_ok());
        assert!(validate_http_header_rules(&[
            rule("example.com", &[("X-One", "1"), ("Authorization", "Bearer x")]),
            rule("https://example.com:8443/files/*.zip", &[("X-Tab", "a\tb")]),
        ])
        .is_ok());
        for (rules, want) in [
            (vec![rule("", &[])], "pattern is required"),
            (vec![rule("example.com/file", &[])], "is invalid"),
            (vec![rule("ftp://example.com/*", &[])], "is not supported"),
            (vec![rule("*", &[])], "is invalid"),
            (vec![rule("foo.*.com", &[])], "is invalid"),
            (vec![rule("*.127.0.0.1", &[])], "is invalid"),
            (vec![rule("http://example.com:99999/*", &[])], "is invalid"),
            (vec![rule("example.com", &[("Bad Name", "1")])], "invalid header name"),
            (vec![rule("example.com", &[("X-A", "a\r\nb")])], "invalid header value"),
            (
                vec![rule("example.com", &[("X-A", "1"), ("x-a", "2")])],
                "duplicate header name",
            ),
        ] {
            let error = validate_http_header_rules(&rules).unwrap_err();
            assert!(error.contains(want), "{error} should contain {want}");
        }
    }

    #[test]
    fn rules_merge_in_order_and_later_rules_win() {
        let rules = vec![
            rule("example.com", &[("X-Shorthand", "1"), ("X-Order", "first")]),
            rule("*.example.com", &[("X-Wildcard", "1"), ("X-Order", "wildcard")]),
            rule("https://example.com", &[("X-Origin", "1")]),
            rule("https://example.com:8443/files/*.zip", &[("X-Port", "1")]),
            rule("bad pattern/path", &[("X-Bad", "1")]),
        ];
        let got = http_header_rules_for_url(&rules, "https://example.com:8443/files/a.zip").unwrap();
        assert_eq!(got.get("X-Shorthand").map(String::as_str), Some("1"));
        assert_eq!(got.get("X-Wildcard").map(String::as_str), Some("1"));
        assert_eq!(got.get("X-Order").map(String::as_str), Some("wildcard"));
        assert_eq!(got.get("X-Origin").map(String::as_str), Some("1"));
        assert_eq!(got.get("X-Port").map(String::as_str), Some("1"));
        assert!(!got.contains_key("X-Bad"));

        assert_eq!(
            http_header_rules_for_url(&rules, "http://example.com/file.zip")
                .unwrap()
                .get("X-Origin"),
            None
        );
        assert!(http_header_rules_for_url(&rules, "ftp://example.com/file").is_none());
        assert!(http_header_rules_for_url(&rules, "magnet:?xt=urn:btih:abc").is_none());
        assert!(http_header_rules_for_url(&rules, "https://other.com/a.zip").is_none());
        let only_org = http_header_rules_for_url(&rules, "https://cdn.example.com/a.zip").unwrap();
        assert_eq!(only_org.len(), 2, "{only_org:?}");
        assert_eq!(only_org.get("X-Wildcard").map(String::as_str), Some("1"));
        assert_eq!(only_org.get("X-Order").map(String::as_str), Some("wildcard"));
    }

    #[test]
    fn apply_rules_only_fills_missing_headers() {
        let mut req = Request {
            url: "https://example.com/private/file.zip".into(),
            raw_url: "https://example.com/private/file.zip".into(),
            ..Request::default()
        };
        let rules = vec![rule(
            "*.example.com",
            &[("X-Rule", "from-rule"), ("x-keep", "rule")],
        )];
        apply_http_header_rules(&mut req, &rules);
        let extra = req.extra.clone().unwrap();
        assert_eq!(extra.header.get("X-Rule").map(String::as_str), Some("from-rule"));
        assert_eq!(extra.header.get("X-Keep").map(String::as_str), Some("rule"));

        let mut req = Request {
            url: "https://example.com/private/file.zip".into(),
            raw_url: "https://example.com/private/file.zip".into(),
            extra: Some(ReqExtra {
                header: [("x-rule".to_string(), "from-task".to_string())]
                    .into_iter()
                    .collect(),
                ..ReqExtra::default()
            }),
            ..Request::default()
        };
        apply_http_header_rules(&mut req, &rules);
        let extra = req.extra.unwrap();
        assert_eq!(extra.header.get("x-rule").map(String::as_str), Some("from-task"));
        assert_eq!(extra.header.get("X-Keep").map(String::as_str), Some("rule"));
        assert_eq!(extra.header.len(), 2);
    }
}
