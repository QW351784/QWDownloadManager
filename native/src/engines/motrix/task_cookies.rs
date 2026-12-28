//! 逐行移植自 Motrix `src/core/engine/aria2/task-cookies.ts` 与
//! `src/core/engine/task-cookie-error.ts`（MIT License，Copyright (c) 2018-present Dr_rOot）。
//!
//! `prepareAria2TaskCookies` 适配已发布的 task-cookie RPC，绝不改写或截断凭据。

use crate::engines::motrix::types::DownloadErrorCode;
use regex::Regex;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::HashMap;
use std::net::IpAddr;
use std::sync::LazyLock;

static TOKEN_NAME: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^[!#$%&'*+\-.^_`|~0-9A-Za-z]+$").unwrap());

const MAX_SAFE_INTEGER: i64 = 9_007_199_254_740_991;

/// 对应上游 `DownloadCookie`。
#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct DownloadCookie {
    pub name: String,
    pub value: String,
    pub domain: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub path: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub host_only: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub secure: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub http_only: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expires_at: Option<i64>,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct PreparedDownloadCookies {
    pub cookies: Vec<DownloadCookie>,
    pub discarded: Vec<TaskCookieDiagnostic>,
}

/// 仅含元数据：绝不保留 cookie、名字、值或校验输入。
#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct TaskCookieDiagnostic {
    pub index: i64,
    pub field: String,
    pub reason: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub byte_length: Option<usize>,
}

impl TaskCookieDiagnostic {
    fn new(index: i64, field: &str, reason: &str) -> Self {
        Self {
            index,
            field: field.to_string(),
            reason: reason.to_string(),
            byte_length: None,
        }
    }

    fn with_len(index: i64, field: &str, reason: &str, byte_length: usize) -> Self {
        Self {
            index,
            field: field.to_string(),
            reason: reason.to_string(),
            byte_length: Some(byte_length),
        }
    }
}

/// 对应上游 `TaskCookieError`（`ErrorCode.TaskCreateFailed` / `task.add.createFailed`）。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TaskCookieError {
    pub diagnostic: TaskCookieDiagnostic,
    pub code: DownloadErrorCode,
    pub message: String,
}

impl TaskCookieError {
    fn new(diagnostic: TaskCookieDiagnostic) -> Self {
        Self {
            diagnostic,
            code: DownloadErrorCode::Unknown,
            message: "task.add.createFailed".to_string(),
        }
    }
}

impl std::fmt::Display for TaskCookieError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "task.add.createFailed ({})", self.diagnostic.reason)
    }
}

impl std::error::Error for TaskCookieError {}

struct Retained {
    cookie: DownloadCookie,
    host: String,
    index: usize,
}

/// 解析并验证上游 JSON 形态的 cookie 数组；返回规范化 cookie 与废弃诊断。
pub fn prepare_aria2_task_cookies(
    cookies: &[Value],
    now: i64,
) -> Result<PreparedDownloadCookies, TaskCookieError> {
    let mut discarded: Vec<TaskCookieDiagnostic> = Vec::new();
    let mut retained: Vec<Retained> = Vec::new();
    let mut positions: HashMap<(String, String, String), usize> = HashMap::new();

    for (index, input) in cookies.iter().enumerate() {
        let index = index as i64;
        let Some(obj) = input.as_object() else {
            discarded.push(TaskCookieDiagnostic::new(index, "cookies", "type"));
            continue;
        };
        let mut bad_shape = false;
        for (field, required) in [("name", true), ("value", true), ("domain", true)] {
            match obj.get(field) {
                Some(Value::String(_)) => {}
                _ if required => {
                    discarded.push(TaskCookieDiagnostic::new(index, field, "type"));
                    bad_shape = true;
                    break;
                }
                _ => {}
            }
        }
        if bad_shape {
            continue;
        }
        let name = obj["name"].as_str().unwrap_or("").to_string();
        let value = obj["value"].as_str().unwrap_or("").to_string();
        let domain = obj["domain"].as_str().unwrap_or("").to_string();

        let mut path = "/".to_string();
        if let Some(raw_path) = obj.get("path") {
            if !raw_path.is_null() {
                match raw_path.as_str() {
                    Some(text) => path = text.to_string(),
                    None => {
                        discarded.push(TaskCookieDiagnostic::new(index, "path", "type"));
                        continue;
                    }
                }
            }
        }
        for field in ["hostOnly", "secure", "httpOnly"] {
            if let Some(raw) = obj.get(field) {
                if !raw.is_null() && !raw.is_boolean() {
                    discarded.push(TaskCookieDiagnostic::new(index, field, "type"));
                    bad_shape = true;
                    break;
                }
            }
        }
        if bad_shape {
            continue;
        }
        let mut expires_at = None;
        if let Some(raw) = obj.get("expiresAt") {
            if !raw.is_null() {
                let Some(value) = raw.as_i64() else {
                    discarded.push(TaskCookieDiagnostic::new(index, "expiresAt", "type"));
                    continue;
                };
                if value < 0 || value > MAX_SAFE_INTEGER {
                    discarded.push(TaskCookieDiagnostic::new(index, "expiresAt", "expiry"));
                    continue;
                }
                expires_at = Some(value);
            }
        }
        if let Some(expires) = expires_at {
            if expires <= now {
                discarded.push(TaskCookieDiagnostic::new(index, "expiresAt", "expired"));
                continue;
            }
        }

        let mut diagnostic: Option<TaskCookieDiagnostic> = None;
        let mut invalid = |field: &str, reason: &str, byte_length: Option<usize>| {
            if diagnostic.is_none() {
                diagnostic = Some(match byte_length {
                    Some(len) => TaskCookieDiagnostic::with_len(index, field, reason, len),
                    None => TaskCookieDiagnostic::new(index, field, reason),
                });
            }
        };

        if !is_well_formed(&name) {
            invalid("name", "syntax", None);
        }
        if !is_well_formed(&value) {
            invalid("value", "syntax", None);
        }
        if !is_well_formed(&domain) {
            invalid("domain", "syntax", None);
        }
        if !is_well_formed(&path) {
            invalid("path", "syntax", None);
        }
        let bytes = name.len() + value.len();
        if bytes > 4096 {
            invalid("nameValue", "size", Some(bytes));
        }
        if !TOKEN_NAME.is_match(&name) {
            invalid("name", "syntax", None);
        }
        if unsafe_value(&value) {
            invalid("value", "syntax", None);
        }
        if unsafe_value(&path) || !path.starts_with('/') {
            invalid("path", "syntax", None);
        }
        if domain.len() > 254 {
            invalid("domain", "size", Some(domain.len()));
        }
        if path.len() > 4096 {
            invalid("path", "size", Some(path.len()));
        }

        // 与引擎一样做 ASCII 大小写折叠；Unicode 小写化会把 U+212A 之类
        // 的非法主机变成看似合法的主机名。
        let host = ascii_fold_domain(&domain);
        if host.is_empty()
            || host.starts_with('.')
            || host.ends_with('.')
            || host.contains("..")
            || (host.parse::<IpAddr>().is_err() && host.chars().any(|c| !is_host_char(c)))
        {
            invalid("domain", "domain", None);
        }
        if let Some(diagnostic) = diagnostic {
            discarded.push(diagnostic);
            continue;
        }

        let cookie = DownloadCookie {
            name,
            value,
            domain,
            path: obj.get("path").and_then(|v| v.as_str()).map(str::to_string),
            host_only: obj.get("hostOnly").and_then(|v| v.as_bool()),
            secure: obj.get("secure").and_then(|v| v.as_bool()),
            http_only: obj.get("httpOnly").and_then(|v| v.as_bool()),
            expires_at,
        };
        let identity = (host.clone(), path.clone(), cookie.name.clone());
        if let Some(&position) = positions.get(&identity) {
            // Map.set 覆盖旧值的 index/内容，但保持原始插入位置。
            discarded.push(TaskCookieDiagnostic::new(
                retained[position].index as i64,
                "cookie",
                "duplicate",
            ));
            retained[position] = Retained {
                cookie,
                host,
                index: index as usize,
            };
        } else {
            positions.insert(identity, retained.len());
            retained.push(Retained {
                cookie,
                host,
                index: index as usize,
            });
        }
    }

    if retained.is_empty()
        && discarded
            .iter()
            .any(|d| d.reason != "expired" && d.reason != "duplicate")
    {
        return Err(TaskCookieError::new(TaskCookieDiagnostic::new(
            -1,
            "cookies",
            "noUsableCookies",
        )));
    }
    if retained.len() > 300 {
        return Err(TaskCookieError::new(TaskCookieDiagnostic::new(
            -1, "cookies", "count",
        )));
    }
    let mut domains: HashMap<String, usize> = HashMap::new();
    for entry in &retained {
        let count = domains.entry(entry.host.clone()).or_insert(0);
        *count += 1;
        if *count > 50 {
            return Err(TaskCookieError::new(TaskCookieDiagnostic::new(
                entry.index as i64,
                "domain",
                "count",
            )));
        }
    }

    Ok(PreparedDownloadCookies {
        cookies: retained.into_iter().map(|entry| entry.cookie).collect(),
        discarded,
    })
}

/// 便捷入口：对已反序列化的强类型 cookie 求解（等价于内部序列化后校验）。
pub fn prepare_aria2_task_cookies_typed(
    cookies: &[DownloadCookie],
    now: i64,
) -> Result<PreparedDownloadCookies, TaskCookieError> {
    let values: Vec<Value> = cookies
        .iter()
        .filter_map(|cookie| serde_json::to_value(cookie).ok())
        .collect();
    prepare_aria2_task_cookies(&values, now)
}

fn is_well_formed(text: &str) -> bool {
    // Rust `str` 天然拒绝未配对 UTF-16 代理项；额外排除 NUL/控制字符由
    // 后续字段规则分别处理。
    !text.contains('\u{FFFD}')
}

fn unsafe_value(text: &str) -> bool {
    text.chars()
        .any(|c| (c as u32) <= 0x1f || (c as u32) == 0x7f || c == ';')
}

fn ascii_fold_domain(domain: &str) -> String {
    let trimmed = domain.strip_prefix('.').unwrap_or(domain);
    trimmed
        .chars()
        .map(|c| {
            if c.is_ascii_uppercase() {
                c.to_ascii_lowercase()
            } else {
                c
            }
        })
        .collect()
}

fn is_host_char(c: char) -> bool {
    c.is_ascii_lowercase() || c.is_ascii_digit() || c == '.' || c == '-'
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    const NOW: i64 = 1_800_000_000_000;

    fn cookie() -> Value {
        json!({"name": "sid", "value": "synthetic-secret", "domain": ".example.com", "path": "/"})
    }

    #[test]
    fn keeps_usable_credentials_and_filters_incompatible_records() {
        let input = vec![
            json!({"name":"sid","value":"synthetic-secret","domain":".example.com","path":"/","sameSite":"lax","secure":true,"httpOnly":true}),
            json!({"name":"","value":"synthetic-secret","domain":".example.com","path":"/"}),
            json!({"name":"中文","value":"synthetic-secret","domain":".example.com","path":"/"}),
            json!({"name":"a b","value":"synthetic-secret","domain":".example.com","path":"/"}),
            json!({"name":"a:b","value":"synthetic-secret","domain":".example.com","path":"/"}),
            json!({"name":"unicodeValue","value":"中文=原值","domain":".example.com","path":"/"}),
        ];
        let result = prepare_aria2_task_cookies(&input, NOW).unwrap();
        assert_eq!(
            result.cookies,
            vec![
                DownloadCookie {
                    name: "sid".into(),
                    value: "synthetic-secret".into(),
                    domain: ".example.com".into(),
                    path: Some("/".into()),
                    host_only: None,
                    secure: Some(true),
                    http_only: Some(true),
                    expires_at: None,
                },
                DownloadCookie {
                    name: "unicodeValue".into(),
                    value: "中文=原值".into(),
                    domain: ".example.com".into(),
                    path: Some("/".into()),
                    host_only: None,
                    secure: None,
                    http_only: None,
                    expires_at: None,
                }
            ]
        );
        assert_eq!(
            result.discarded.iter().map(|d| d.index).collect::<Vec<_>>(),
            vec![1, 2, 3, 4]
        );
    }

    #[test]
    fn rejects_bad_names_values_paths_domains_and_expiry() {
        let cases = vec![
            json!({"name":"","value":""}),
            json!({"name":"bad=name"}),
            json!({"name":"a\nb"}),
            json!({"value":"a\0b"}),
            json!({"value":"a\rb"}),
            json!({"value":"a\tb"}),
            json!({"value":"a\u{7f}b"}),
            json!({"value":"a;b"}),
            json!({"path":""}),
            json!({"path":"relative"}),
            json!({"path":"/a;b"}),
            json!({"domain":""}),
            json!({"domain":"..example.com"}),
            json!({"domain":"a..com"}),
            json!({"domain":"example.com."}),
            json!({"domain":"bad/domain"}),
            json!({"domain":"K.com"}),
            json!({"expiresAt":-1}),
            json!({"expiresAt":9_007_199_254_740_992i64}),
            json!({"value":"界".repeat(1365)}),
            json!({"secure":"true"}),
        ];
        for override_value in cases {
            let mut entry = cookie();
            if let (Some(dst), Some(src)) = (entry.as_object_mut(), override_value.as_object()) {
                for (k, v) in src {
                    dst.insert(k.clone(), v.clone());
                }
            }
            let result = prepare_aria2_task_cookies(&[cookie(), entry.clone()], NOW).unwrap();
            assert_eq!(result.cookies.len(), 1, "{override_value}");
            assert_eq!(result.discarded.len(), 1, "{override_value}");
            assert_eq!(result.discarded[0].index, 1, "{override_value}");
            let serialized = serde_json::to_string(&result.discarded).unwrap();
            assert!(!serialized.contains("synthetic-secret"));
            assert!(!serialized.contains("example.com"));
        }
    }

    #[test]
    fn refuses_fully_incompatible_jar_but_allows_empty_and_expired() {
        let err = prepare_aria2_task_cookies(
            &[json!({"name":"","value":"synthetic-secret","domain":".example.com","path":"/"})],
            NOW,
        )
        .unwrap_err();
        assert_eq!(err.diagnostic.reason, "noUsableCookies");
        let empty = prepare_aria2_task_cookies(&[], NOW).unwrap();
        assert!(empty.cookies.is_empty() && empty.discarded.is_empty());
        let expired = prepare_aria2_task_cookies(
            &[json!({"name":"sid","value":"synthetic-secret","domain":".example.com","expiresAt":NOW})],
            NOW,
        )
        .unwrap();
        assert!(expired.cookies.is_empty());
        assert_eq!(expired.discarded[0].reason, "expired");
    }

    #[test]
    fn enforces_byte_limits_without_truncating_multibyte_values() {
        let long =
            json!({"name":"sid","value":"a".repeat(4093),"domain":".example.com","path":"/"});
        assert_eq!(
            prepare_aria2_task_cookies(&[long], NOW)
                .unwrap()
                .cookies
                .len(),
            1
        );
        let result = prepare_aria2_task_cookies(
            &[
                cookie(),
                json!({"name":"long","value":"a".repeat(4093),"domain":".example.com","path":"/"}),
            ],
            NOW,
        )
        .unwrap();
        assert_eq!(result.cookies.len(), 1);
        assert_eq!(
            result.discarded[0],
            TaskCookieDiagnostic::with_len(1, "nameValue", "size", 4097)
        );
    }

    #[test]
    fn deduplicates_preserving_last_scope_and_ignores_expired() {
        let result = prepare_aria2_task_cookies(
            &[
                json!({"name":"sid","value":"synthetic-secret","domain":".EXAMPLE.com","hostOnly":false}),
                json!({"name":"sid","value":"last","domain":"example.com","secure":true,"hostOnly":true}),
                json!({"name":"sid","value":"expired","domain":".example.com","expiresAt":NOW-1}),
                json!({"name":"","value":"expired","domain":".example.com","expiresAt":0}),
            ],
            NOW,
        )
        .unwrap();
        assert_eq!(result.cookies.len(), 1);
        assert_eq!(result.cookies[0].value, "last");
        assert_eq!(result.cookies[0].domain, "example.com");
        assert_eq!(
            result
                .discarded
                .iter()
                .map(|d| d.reason.as_str())
                .collect::<Vec<_>>(),
            vec!["duplicate", "expired", "expired"]
        );
    }

    #[test]
    fn enforces_jar_and_per_domain_capacity() {
        let fifty: Vec<Value> = (0..50)
            .map(|i| json!({"name":format!("c{i}"),"value":"synthetic-secret","domain":".example.com"}))
            .collect();
        let mut with_bad = fifty.clone();
        with_bad.push(json!({"name":"","value":"synthetic-secret","domain":".example.com"}));
        assert_eq!(
            prepare_aria2_task_cookies(&with_bad, NOW)
                .unwrap()
                .cookies
                .len(),
            50
        );
        let mut too_many = fifty.clone();
        too_many.push(cookie());
        assert!(prepare_aria2_task_cookies(&too_many, NOW).is_err());
        let many: Vec<Value> = (0..300)
            .map(|i| {
                json!({"name":format!("c{i}"),"value":"synthetic-secret","domain":format!("host{}.example.com", i / 50)})
            })
            .collect();
        assert_eq!(
            prepare_aria2_task_cookies(&many, NOW)
                .unwrap()
                .cookies
                .len(),
            300
        );
        let mut overflow = many.clone();
        overflow.push(cookie());
        assert_eq!(
            prepare_aria2_task_cookies(&overflow, NOW)
                .unwrap_err()
                .diagnostic
                .reason,
            "count"
        );
    }
}
