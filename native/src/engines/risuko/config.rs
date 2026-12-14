//! 逐行移植自 Risuko `crates/risuko-engine/src/config/mod.rs` 的代理配置段（v1.6，commit 5e2c66c）。
//!
//! 本批只搬代理归一化与 profile 解析：`normalize_proxy_config`、`proxy_profiles`、
//! `proxy_http_profile_is_explicit`、`proxy_p2p_profile_is_explicit` 及全部私有助手。
//! 配置持久化（`ConfigManager`、RPC secret）属于落盘层，后续按需再搬。

use serde_json::{json, Map, Value};

use super::proxy::NoProxy;

/// 上游 `config/defaults.rs` 的默认做种比例。
pub const DEFAULT_SEED_RATIO: f64 = 1.0;

const PROXY_SCOPES: [&str; 3] = ["download", "update-app", "update-trackers"];

pub fn normalize_proxy_config(value: &Value) -> Value {
    let root = value.as_object().cloned().unwrap_or_default();
    let empty_http = Map::new();
    let has_legacy_fields = proxy_has_legacy_fields(value);
    let mut merged_http = if has_legacy_fields {
        root.clone()
    } else {
        Map::new()
    };
    if let Some(nested) = root.get("http").and_then(Value::as_object) {
        merged_http.extend(nested.clone());
    }
    let http_source = if merged_http.is_empty() {
        &empty_http
    } else {
        &merged_http
    };
    let p2p_source = root
        .get("p2p")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();

    let scopes = normalize_proxy_scopes(http_source.get("scope"));

    let mut http = Map::new();
    http.insert(
        "enable".into(),
        json!(value_as_bool(http_source.get("enable"))),
    );
    http.insert(
        "server".into(),
        json!(http_source
            .get("server")
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim()),
    );
    http.insert(
        "bypass".into(),
        json!(normalize_proxy_bypass_value(http_source.get("bypass"))),
    );
    http.insert(
        "scope".into(),
        Value::Array(scopes.into_iter().map(Value::String).collect()),
    );

    let mut p2p = Map::new();
    p2p.insert(
        "enable".into(),
        json!(value_as_bool(p2p_source.get("enable"))),
    );
    p2p.insert(
        "server".into(),
        json!(p2p_source
            .get("server")
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim()),
    );
    p2p.insert(
        "bypass".into(),
        json!(normalize_proxy_bypass_value(p2p_source.get("bypass"))),
    );

    let udp_source = p2p_source
        .get("udp")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    let mut udp = Map::new();
    udp.insert(
        "server".into(),
        json!(udp_source
            .get("server")
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim()),
    );
    udp.insert(
        "bypass".into(),
        json!(normalize_proxy_bypass_value(udp_source.get("bypass"))),
    );
    p2p.insert("udp".into(), Value::Object(udp));

    json!({ "http": http, "p2p": p2p })
}

pub fn proxy_has_legacy_fields(value: &Value) -> bool {
    value.as_object().is_some_and(|root| {
        ["enable", "server", "bypass", "scope"]
            .iter()
            .any(|key| root.contains_key(*key))
    })
}

pub fn proxy_http_profile_is_explicit(value: &Value) -> bool {
    if proxy_has_legacy_fields(value) {
        return true;
    }

    let normalized = normalize_proxy_config(value);
    let Some(http) = normalized.get("http") else {
        return false;
    };
    http != &json!({
        "enable": false,
        "server": "",
        "bypass": "",
        "scope": PROXY_SCOPES
            .iter()
            .map(|scope| Value::String((*scope).to_string()))
            .collect::<Vec<_>>(),
    })
}

pub fn proxy_p2p_profile_is_explicit(value: &Value) -> bool {
    let normalized = normalize_proxy_config(value);
    normalized.get("p2p")
        != Some(&json!({
            "enable": false,
            "server": "",
            "bypass": "",
            "udp": {
                "server": "",
                "bypass": ""
            }
        }))
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ProxyHttpProfile {
    pub enabled: bool,
    pub server: String,
    pub bypass: String,
    pub scope: Vec<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ProxyP2pProfile {
    pub enabled: bool,
    pub server: String,
    pub bypass: String,
    pub udp_override_server: String,
    pub udp_override_bypass: String,
}

impl ProxyP2pProfile {
    pub fn udp_server(&self) -> &str {
        if self.udp_override_server.is_empty() {
            &self.server
        } else {
            &self.udp_override_server
        }
    }

    pub fn udp_bypass(&self) -> &str {
        if self.udp_override_server.is_empty() {
            &self.bypass
        } else {
            &self.udp_override_bypass
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ProxyProfiles {
    pub http: Option<ProxyHttpProfile>,
    pub p2p: Option<ProxyP2pProfile>,
}

pub fn proxy_profiles(normalized: &Value) -> ProxyProfiles {
    let http = normalized
        .get("http")
        .and_then(Value::as_object)
        .map(|http| ProxyHttpProfile {
            enabled: value_as_bool(http.get("enable")),
            server: profile_str(Some(http), "server").trim().to_string(),
            bypass: profile_str(Some(http), "bypass").to_string(),
            scope: http
                .get("scope")
                .and_then(Value::as_array)
                .map(|scope| {
                    scope
                        .iter()
                        .filter_map(Value::as_str)
                        .map(str::to_string)
                        .collect()
                })
                .unwrap_or_default(),
        });
    let p2p = normalized.get("p2p").and_then(Value::as_object).map(|p2p| {
        let udp = p2p.get("udp").and_then(Value::as_object);
        ProxyP2pProfile {
            enabled: value_as_bool(p2p.get("enable")),
            server: profile_str(Some(p2p), "server").trim().to_string(),
            bypass: profile_str(Some(p2p), "bypass").to_string(),
            udp_override_server: profile_str(udp, "server").trim().to_string(),
            udp_override_bypass: profile_str(udp, "bypass").to_string(),
        }
    });
    ProxyProfiles { http, p2p }
}

fn profile_str<'a>(profile: Option<&'a Map<String, Value>>, key: &str) -> &'a str {
    profile
        .and_then(|profile| profile.get(key))
        .and_then(Value::as_str)
        .unwrap_or("")
}

fn value_as_bool(value: Option<&Value>) -> bool {
    value.and_then(super::options::json_bool).unwrap_or(false)
}

fn normalize_proxy_bypass_value(value: Option<&Value>) -> String {
    let raw = match value {
        Some(Value::String(value)) => value.clone(),
        Some(Value::Array(values)) => values
            .iter()
            .filter_map(Value::as_str)
            .collect::<Vec<_>>()
            .join(","),
        _ => String::new(),
    };
    NoProxy::normalize(raw)
}

fn normalize_user_map(map: &Map<String, Value>) -> Map<String, Value> {
    map.iter()
        .map(|(key, value)| {
            (
                key.clone(),
                if key == "proxy" {
                    normalize_proxy_config(value)
                } else {
                    value.clone()
                },
            )
        })
        .collect()
}

fn normalize_proxy_scopes(value: Option<&Value>) -> Vec<String> {
    let Some(value) = value.filter(|value| !value.is_null()) else {
        return PROXY_SCOPES
            .iter()
            .map(|scope| (*scope).to_string())
            .collect();
    };

    let mut result = Vec::new();
    let mut add = |raw: &str| {
        for scope in raw.split([',', '\r', '\n']) {
            let scope = scope.trim().to_ascii_lowercase();
            if PROXY_SCOPES.contains(&scope.as_str()) && !result.iter().any(|known| known == &scope)
            {
                result.push(scope);
            }
        }
    };
    match value {
        Value::Array(items) => {
            for item in items {
                if let Some(scope) = item.as_str() {
                    add(scope);
                }
            }
        }
        Value::String(scopes) => add(scopes),
        _ => {}
    }
    result
}
