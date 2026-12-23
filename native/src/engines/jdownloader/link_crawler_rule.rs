//! 逐行移植自 JDownloader 2 `src/jd/controlling/linkcrawler/LinkCrawlerRule.java` 与
//! `src/jd/controlling/linkcrawler/LinkCrawler.java` 中 `getLinkCrawlerRule` 的规则查找片段：
//! 规则类型、启用状态、URL 模式、Cookie/Header 列表、`applyCookies`/`applyHeaders`/
//! `applyCookiesAndHeaders`、`matches`、`updateCookies` 语义（Host cookie 存储由下游 Cookie
//! 头合并代替 Browser cookie jar）。
//! 上游 Copyright (C) 2009 JD-Team support@jdownloader.org（GPL-3.0，按 AGPL-3.0-or-later 兼容移植）。

use std::collections::HashMap;
use std::sync::{Mutex, OnceLock};

use serde_json::Value;

/// 对应 `DownloadLink` 上保存 LinkCrawlerRule 主键的属性名。
pub const PROPERTY_LCR_ID: &str = "lcrID";

/// 对应 `LinkCrawlerRule.RULE`。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RuleKind {
    Rewrite,
    SubmitForm,
    DirectHttp,
    DeepDecrypt,
    FollowRedirect,
}

impl RuleKind {
    pub fn parse(value: &str) -> Option<Self> {
        match value.trim().to_ascii_uppercase().as_str() {
            "REWRITE" => Some(Self::Rewrite),
            "SUBMITFORM" => Some(Self::SubmitForm),
            "DIRECTHTTP" => Some(Self::DirectHttp),
            "DEEPDECRYPT" => Some(Self::DeepDecrypt),
            "FOLLOWREDIRECT" => Some(Self::FollowRedirect),
            _ => None,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Rewrite => "REWRITE",
            Self::SubmitForm => "SUBMITFORM",
            Self::DirectHttp => "DIRECTHTTP",
            Self::DeepDecrypt => "DEEPDECRYPT",
            Self::FollowRedirect => "FOLLOWREDIRECT",
        }
    }
}

/// 对应 `LinkCrawlerRule` 中 DirectHTTP 规则用到的字段。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LinkCrawlerRule {
    pub id: i64,
    pub enabled: bool,
    pub name: Option<String>,
    pub pattern: Option<String>,
    pub rule: Option<RuleKind>,
    /// 每项对应上游 `String[]`：`[key]`、`[key, value]` 或 `[key, value, urlRegex]`。
    pub cookies: Option<Vec<Vec<String>>>,
    /// 对应 `List<String[]>`，每项 `[name, value]`。
    pub headers: Option<Vec<(String, String)>>,
    pub update_cookies: bool,
    pub logging: bool,
    pub max_decrypt_depth: i32,
}

impl LinkCrawlerRule {
    pub fn new(id: i64, rule: RuleKind) -> Self {
        Self {
            id,
            enabled: true,
            name: None,
            pattern: None,
            rule: Some(rule),
            cookies: None,
            headers: None,
            update_cookies: false,
            logging: false,
            max_decrypt_depth: 0,
        }
    }

    pub fn is_enabled(&self) -> bool {
        self.enabled
    }

    pub fn set_enabled(&mut self, enabled: bool) {
        self.enabled = enabled;
    }

    pub fn set_rule(&mut self, rule: RuleKind) {
        self.rule = Some(rule);
    }

    pub fn set_pattern(&mut self, pattern: Option<String>) {
        self.pattern = pattern.filter(|value| !value.is_empty());
    }

    pub fn set_update_cookies(&mut self, update: bool) {
        self.update_cookies = update;
    }

    /// 对应 `setMaxDecryptDepth`：负数归一化为 -1。
    pub fn set_max_decrypt_depth(&mut self, depth: i32) {
        self.max_decrypt_depth = if depth < 0 { -1 } else { depth };
    }

    /// 对应 `setCookies(Object)`：只接受 `[key]` / `[key, value]` / `[key, value, hostPattern]`。
    pub fn set_cookies(&mut self, cookies: Option<Vec<Vec<String>>>) {
        self.cookies = cookies.and_then(|items| {
            let filtered: Vec<Vec<String>> = items
                .into_iter()
                .filter(|item| (1..=3).contains(&item.len()))
                .collect();
            if filtered.is_empty() {
                None
            } else {
                Some(filtered)
            }
        });
    }

    pub fn set_headers(&mut self, headers: Option<Vec<(String, String)>>) {
        self.headers = headers.and_then(|items| {
            let filtered: Vec<(String, String)> = items
                .into_iter()
                .filter(|(name, _)| !name.is_empty())
                .collect();
            if filtered.is_empty() {
                None
            } else {
                Some(filtered)
            }
        });
    }

    /// 对应 `matches(String)`：Java `Pattern.matches` 的全串匹配；带 userinfo 的 URL
    /// 再用去掉 userinfo 后的地址尝试一次。
    pub fn matches(&self, input: &str) -> bool {
        let Some(pattern) = self.pattern.as_deref() else {
            return false;
        };
        if regex_full_match(pattern, input) {
            return true;
        }
        if let Ok(mut url) = url::Url::parse(input) {
            if !url.username().is_empty() || url.password().is_some() {
                let _ = url.set_username("");
                let _ = url.set_password(None);
                return regex_full_match(pattern, url.as_str());
            }
        }
        false
    }

    /// 对应 `applyCookies(Browser, String, boolean)`：返回需要写入请求 Cookie 的键值；
    /// 上游通过 `br.setCookie(url, key, value)` 写入 Browser cookie jar，这里由调用方合并进
    /// `Cookie` 请求头。`cookie.length == 1` 对应 `setCookie(url, key, null)`，输出空值。
    pub fn apply_cookies(&self, url: &str, only_on_pattern_match: bool) -> Vec<(String, String)> {
        if only_on_pattern_match && !self.matches(url) {
            return Vec::new();
        }
        let Some(cookies) = self.cookies.as_ref() else {
            return Vec::new();
        };
        let mut result = Vec::new();
        for cookie in cookies {
            if cookie.is_empty() {
                continue;
            }
            match cookie.len() {
                1 => result.push((cookie[0].clone(), String::new())),
                2 => result.push((cookie[0].clone(), cookie[1].clone())),
                3 => {
                    if regex_full_match(&cookie[2], url) {
                        result.push((cookie[0].clone(), cookie[1].clone()));
                    }
                }
                _ => {}
            }
        }
        result
    }

    /// 对应 `applyHeaders(Browser)`：仅接受长度恰为 2 且名称非空的项。
    pub fn apply_headers(&self) -> Vec<(String, String)> {
        let Some(headers) = self.headers.as_ref() else {
            return Vec::new();
        };
        headers
            .iter()
            .filter(|(name, _)| !name.is_empty())
            .cloned()
            .collect()
    }

    /// 对应 `applyCookiesAndHeaders(Browser, String, boolean)`。
    pub fn apply_cookies_and_headers(
        &self,
        url: &str,
        only_on_pattern_match: bool,
    ) -> (Vec<(String, String)>, Vec<(String, String)>) {
        (
            self.apply_cookies(url, only_on_pattern_match),
            self.apply_headers(),
        )
    }

    /// 对应 `updateCookies(Browser, String, boolean, boolean)`：把当前 cookie 列表替换为
    /// 给定键值（上游从 Browser 读取未过期 cookie；这里由调用方提供快照）。
    pub fn update_cookies(
        &mut self,
        url: &str,
        cookies: &[(String, String)],
        force_update: bool,
        only_on_pattern_match: bool,
    ) -> bool {
        if (!only_on_pattern_match || self.matches(url)) && (force_update || self.update_cookies) {
            let updated: Vec<Vec<String>> = cookies
                .iter()
                .map(|(key, value)| vec![key.clone(), value.clone()])
                .collect();
            self.set_cookies(Some(updated));
            return true;
        }
        false
    }

    /// 解析 JDownloader 规则配置 JSON（`LinkCrawlerRuleStorable` 使用的字段名）。
    pub fn from_json(value: &Value) -> Option<Self> {
        let object = value.as_object()?;
        let id = match object.get("id") {
            Some(Value::Number(number)) => number.as_i64()?,
            Some(Value::String(text)) => text.trim().parse::<i64>().ok()?,
            _ => 0,
        };
        let rule = match object.get("rule") {
            Some(Value::String(text)) => RuleKind::parse(text),
            _ => None,
        };
        let mut parsed = Self {
            id,
            enabled: object
                .get("enabled")
                .and_then(Value::as_bool)
                .unwrap_or(true),
            name: object
                .get("name")
                .and_then(Value::as_str)
                .map(ToString::to_string),
            pattern: None,
            rule,
            cookies: None,
            headers: None,
            update_cookies: object
                .get("updateCookies")
                .or_else(|| object.get("update_cookies"))
                .and_then(Value::as_bool)
                .unwrap_or(false),
            logging: object
                .get("logging")
                .and_then(Value::as_bool)
                .unwrap_or(false),
            max_decrypt_depth: 0,
        };
        if let Some(pattern) = object.get("pattern").and_then(Value::as_str) {
            parsed.set_pattern(Some(pattern.to_string()));
        }
        if let Some(depth) = object.get("maxDecryptDepth").and_then(Value::as_i64) {
            parsed.set_max_decrypt_depth(depth.clamp(i32::MIN as i64, i32::MAX as i64) as i32);
        }
        if let Some(cookies) = object.get("cookies") {
            parsed.set_cookies(parse_cookies_json(cookies));
        }
        if let Some(headers) = object.get("headers") {
            parsed.set_headers(parse_headers_json(headers));
        }
        Some(parsed)
    }
}

fn regex_full_match(pattern: &str, input: &str) -> bool {
    regex::Regex::new(pattern)
        .ok()
        .and_then(|regex| regex.find(input))
        .is_some_and(|found| found.start() == 0 && found.end() == input.len())
}

/// 解析规则 JSON 中的 `cookies`：支持 `[["k","v"],["k","v","regex"]]` 数组、
/// 单个 `["k","v"]` 以及 `"k=v; k2=v2"` 字符串（对应 `Cookies.parseCookiesFromObject`）。
pub fn parse_cookies_json(value: &Value) -> Option<Vec<Vec<String>>> {
    let mut cookies = Vec::new();
    match value {
        Value::Array(items) => {
            let nested = items.iter().any(Value::is_array);
            if nested {
                for item in items {
                    let Some(array) = item.as_array() else {
                        continue;
                    };
                    let mut parts = Vec::new();
                    let mut valid = true;
                    for part in array {
                        match part {
                            Value::String(text) => parts.push(text.clone()),
                            Value::Null => parts.push(String::new()),
                            _ => {
                                valid = false;
                                break;
                            }
                        }
                    }
                    if valid && (1..=3).contains(&parts.len()) && !parts[0].is_empty() {
                        cookies.push(parts);
                    }
                }
            } else {
                let mut parts = Vec::new();
                let mut valid = true;
                for item in items {
                    match item {
                        Value::String(text) => parts.push(text.clone()),
                        Value::Null => parts.push(String::new()),
                        _ => {
                            valid = false;
                            break;
                        }
                    }
                }
                if valid && (1..=3).contains(&parts.len()) && !parts[0].is_empty() {
                    cookies.push(parts);
                }
            }
        }
        Value::String(text) => {
            for item in text.split(';') {
                let item = item.trim();
                if item.is_empty() {
                    continue;
                }
                if let Some((key, value)) = item.split_once('=') {
                    let key = key.trim();
                    if !key.is_empty() {
                        cookies.push(vec![key.to_string(), value.trim().to_string()]);
                    }
                } else {
                    cookies.push(vec![item.to_string()]);
                }
            }
        }
        _ => return None,
    }
    if cookies.is_empty() {
        None
    } else {
        Some(cookies)
    }
}

fn parse_headers_json(value: &Value) -> Option<Vec<(String, String)>> {
    let mut headers = Vec::new();
    match value {
        Value::Array(items) => {
            for item in items {
                if let Some(pair) = item.as_array() {
                    if pair.len() == 2 {
                        if let (Some(name), Some(header_value)) =
                            (pair[0].as_str(), pair[1].as_str())
                        {
                            if !name.is_empty() {
                                headers.push((name.to_string(), header_value.to_string()));
                            }
                        }
                    }
                }
            }
        }
        Value::Object(map) => {
            for (name, header_value) in map {
                if let Some(header_value) = header_value.as_str() {
                    if !name.is_empty() {
                        headers.push((name.clone(), header_value.to_string()));
                    }
                }
            }
        }
        _ => return None,
    }
    if headers.is_empty() {
        None
    } else {
        Some(headers)
    }
}

fn rule_registry() -> &'static Mutex<HashMap<i64, LinkCrawlerRule>> {
    static REGISTRY: OnceLock<Mutex<HashMap<i64, LinkCrawlerRule>>> = OnceLock::new();
    REGISTRY.get_or_init(|| Mutex::new(HashMap::new()))
}

/// 对应 `LinkCrawlerConfig.setLinkCrawlerRules` + `getLinkCrawlerRule` 的进程内规则表。
pub fn register_link_crawler_rule(rule: LinkCrawlerRule) {
    if let Ok(mut registry) = rule_registry().lock() {
        registry.insert(rule.id, rule);
    }
}

pub fn get_link_crawler_rule(id: i64) -> Option<LinkCrawlerRule> {
    rule_registry()
        .lock()
        .ok()
        .and_then(|registry| registry.get(&id).cloned())
}

pub fn remove_link_crawler_rule(id: i64) -> Option<LinkCrawlerRule> {
    rule_registry()
        .lock()
        .ok()
        .and_then(|mut registry| registry.remove(&id))
}

/// 注册任务 options 中携带的规则（单个对象或数组）；返回规则 id 列表。
pub fn register_link_crawler_rules_from_json(value: &Value) -> Vec<i64> {
    let mut ids = Vec::new();
    match value {
        Value::Array(items) => {
            for item in items {
                if let Some(rule) = LinkCrawlerRule::from_json(item) {
                    ids.push(rule.id);
                    register_link_crawler_rule(rule);
                }
            }
        }
        Value::Object(_) => {
            if let Some(rule) = LinkCrawlerRule::from_json(value) {
                ids.push(rule.id);
                register_link_crawler_rule(rule);
            }
        }
        _ => {}
    }
    ids
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn rule_kind_parse_and_roundtrip() {
        assert_eq!(RuleKind::parse("directhttp"), Some(RuleKind::DirectHttp));
        assert_eq!(
            RuleKind::parse(" FOLLOWREDIRECT "),
            Some(RuleKind::FollowRedirect)
        );
        assert_eq!(RuleKind::parse("unknown"), None);
        assert_eq!(RuleKind::DirectHttp.as_str(), "DIRECTHTTP");
    }

    #[test]
    fn apply_cookies_supports_one_two_and_three_part_entries() {
        let mut rule = LinkCrawlerRule::new(700_001, RuleKind::DirectHttp);
        rule.set_cookies(Some(vec![
            vec!["single".to_string()],
            vec!["session".to_string(), "abc".to_string()],
            vec![
                "scoped".to_string(),
                "yes".to_string(),
                r"https://scoped\.example\.com/.*".to_string(),
            ],
            vec![
                "other".to_string(),
                "no".to_string(),
                r"https://other\.example\.com/.*".to_string(),
            ],
        ]));
        let cookies = rule.apply_cookies("https://scoped.example.com/file.bin", false);
        assert_eq!(
            cookies,
            vec![
                ("single".to_string(), String::new()),
                ("session".to_string(), "abc".to_string()),
                ("scoped".to_string(), "yes".to_string()),
            ]
        );
    }

    #[test]
    fn apply_cookies_only_on_pattern_match_and_matches_userinfo_fallback() {
        let mut rule = LinkCrawlerRule::new(700_002, RuleKind::DirectHttp);
        rule.set_pattern(Some(r"https://[^/]+/secret/.*".to_string()));
        rule.set_cookies(Some(vec![vec!["a".to_string(), "b".to_string()]]));
        assert!(rule.matches("https://example.com/secret/file"));
        assert!(rule.matches("https://user:pass@example.com/secret/file"));
        assert!(!rule.matches("https://example.com/public/file"));
        assert!(rule
            .apply_cookies("https://example.com/public/file", true)
            .is_empty());
        assert_eq!(
            rule.apply_cookies("https://example.com/secret/file", true),
            vec![("a".to_string(), "b".to_string())]
        );
    }

    #[test]
    fn apply_headers_and_update_cookies_follow_upstream_rules() {
        let mut rule = LinkCrawlerRule::new(700_003, RuleKind::DirectHttp);
        rule.set_headers(Some(vec![
            ("X-Test".to_string(), "1".to_string()),
            (String::new(), "skip".to_string()),
        ]));
        assert_eq!(
            rule.apply_headers(),
            vec![("X-Test".to_string(), "1".to_string())]
        );
        rule.set_cookies(Some(vec![vec!["old".to_string(), "1".to_string()]]));
        assert!(!rule.update_cookies(
            "https://example.com/",
            &[("new".to_string(), "2".to_string())],
            false,
            false
        ));
        rule.set_update_cookies(true);
        assert!(rule.update_cookies(
            "https://example.com/",
            &[("new".to_string(), "2".to_string())],
            false,
            false
        ));
        assert_eq!(
            rule.apply_cookies("https://example.com/", false),
            vec![("new".to_string(), "2".to_string())]
        );
    }

    #[test]
    fn from_json_parses_storable_shape_and_registry_roundtrip() {
        let value = json!({
            "id": 700_004,
            "enabled": true,
            "name": "cdn",
            "pattern": "https://cdn\\.example\\.com/.*",
            "rule": "DIRECTHTTP",
            "cookies": [["sid", "abc"], ["only", "x", "https://cdn\\.example\\.com/private/.*"]],
            "headers": [["X-Token", "t"]],
            "updateCookies": true,
            "maxDecryptDepth": -3
        });
        let rule = LinkCrawlerRule::from_json(&value).unwrap();
        assert_eq!(rule.id, 700_004);
        assert_eq!(rule.rule, Some(RuleKind::DirectHttp));
        assert_eq!(rule.max_decrypt_depth, -1);
        assert!(rule.update_cookies);
        assert_eq!(rule.headers.as_ref().unwrap().len(), 1);
        register_link_crawler_rule(rule);
        assert!(get_link_crawler_rule(700_004).is_some());
        assert!(remove_link_crawler_rule(700_004).is_some());
        assert!(get_link_crawler_rule(700_004).is_none());
    }

    #[test]
    fn cookies_json_accepts_cookie_header_string() {
        let parsed = parse_cookies_json(&json!("a=1; b=two")).unwrap();
        assert_eq!(
            parsed,
            vec![
                vec!["a".to_string(), "1".to_string()],
                vec!["b".to_string(), "two".to_string()],
            ]
        );
    }
}
