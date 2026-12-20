//! 上游 `app/config/cfg.py` 的 `BASE_HEADERS` / `HeadersValidator` /
//! `HeadersPresetListValidator` 与 `currentHeadersPresetIndex` / `currentHeaders`。
//!
//! 请求头预设对应 Ghost 网络设置里的 `headersPresets` 与
//! `currentHeadersPreset`：每个预设包含 `{name, headers}`，任务未显式提供
//! `headers` 时使用当前选中的预设（与上游 `TaskOptions.headers` 的
//! `default_factory=currentHeaders` 一致）。

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};

use serde::{Deserialize, Serialize};
use serde_json::Value;

/// 上游 `BASE_HEADERS`：默认请求头预设。
pub fn base_headers() -> HashMap<String, String> {
    let mut headers = HashMap::new();
    for (key, value) in [
        ("accept-encoding", "deflate, br, gzip"),
        ("accept-language", "zh-CN,zh;q=0.9"),
        ("cookie", "down_ip=1"),
        ("sec-fetch-dest", "document"),
        ("sec-fetch-mode", "navigate"),
        ("sec-fetch-site", "none"),
        ("sec-fetch-user", "?1"),
        ("upgrade-insecure-requests", "1"),
    ] {
        headers.insert(key.to_string(), value.to_string());
    }
    headers
}

/// 对应上游 `headersPresets` 列表里的一个预设对象。
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct HeadersPreset {
    pub name: String,
    pub headers: HashMap<String, String>,
}

impl HeadersPreset {
    pub fn new(name: impl Into<String>, headers: HashMap<String, String>) -> Self {
        Self {
            name: name.into(),
            headers,
        }
    }
}

/// 上游 `HeadersPresetListValidator` 的默认值：`[{"name": "默认", "headers": BASE_HEADERS}]`。
pub fn default_headers_presets() -> Vec<HeadersPreset> {
    vec![HeadersPreset::new("默认", base_headers())]
}

/// 对应 `HeadersValidator.validate`：对象且所有值都是字符串。
pub fn is_valid_headers(value: &Value) -> bool {
    value
        .as_object()
        .is_some_and(|map| map.values().all(Value::is_string))
}

fn headers_from_value(value: &Value) -> Option<HashMap<String, String>> {
    let map = value.as_object()?;
    let mut headers = HashMap::with_capacity(map.len());
    for (key, item) in map {
        headers.insert(key.clone(), item.as_str()?.to_string());
    }
    Some(headers)
}

fn preset_from_value(value: &Value) -> Option<HeadersPreset> {
    let object = value.as_object()?;
    let name = object.get("name")?.as_str()?.to_string();
    let headers = headers_from_value(object.get("headers")?)?;
    Some(HeadersPreset { name, headers })
}

/// 对应 `HeadersPresetListValidator._isValid`（供界面保存前校验/测试）。
pub fn is_valid_headers_preset(value: &Value) -> bool {
    preset_from_value(value).is_some()
}

/// 对应 `HeadersPresetListValidator.correct`：过滤非法条目，空结果回落默认预设。
pub fn correct_headers_presets(value: &Value) -> Vec<HeadersPreset> {
    let presets: Vec<HeadersPreset> = value
        .as_array()
        .map(|items| items.iter().filter_map(preset_from_value).collect())
        .unwrap_or_default();
    if presets.is_empty() {
        default_headers_presets()
    } else {
        presets
    }
}

/// 当前选中的请求头预设索引，对应 `currentHeadersPresetIndex`。
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct HeadersPresetsConfig {
    pub presets: Vec<HeadersPreset>,
    #[serde(default)]
    pub current_index: i64,
}

impl Default for HeadersPresetsConfig {
    fn default() -> Self {
        Self {
            presets: default_headers_presets(),
            current_index: 0,
        }
    }
}

impl HeadersPresetsConfig {
    /// 归一化：预设列表至少保留默认项，索引钳制到 `0..len-1`。
    pub fn normalized(&self) -> Self {
        let presets = if self.presets.is_empty() {
            default_headers_presets()
        } else {
            self.presets.clone()
        };
        let max_index = presets.len().saturating_sub(1) as i64;
        let current_index = self.current_index.clamp(0, max_index);
        Self {
            presets,
            current_index,
        }
    }

    pub fn current_index(&self) -> usize {
        self.normalized().current_index as usize
    }

    pub fn current_headers(&self) -> HashMap<String, String> {
        let normalized = self.normalized();
        normalized.presets[normalized.current_index as usize]
            .headers
            .clone()
    }
}

/// 解析配置 JSON：支持 `{presets, currentIndex}` 对象（也兼容旧数组形态）。
pub fn parse_headers_presets_json(text: &str) -> Result<HeadersPresetsConfig, serde_json::Error> {
    let value: Value = serde_json::from_str(text)?;
    Ok(headers_presets_from_value(&value))
}

fn headers_presets_from_value(value: &Value) -> HeadersPresetsConfig {
    if let Some(items) = value.as_array() {
        return HeadersPresetsConfig {
            presets: correct_headers_presets(&Value::Array(items.clone())),
            current_index: 0,
        };
    }
    let presets_value = value.get("presets").cloned().unwrap_or(Value::Null);
    let current_index = value
        .get("currentIndex")
        .and_then(Value::as_i64)
        .unwrap_or(0);
    HeadersPresetsConfig {
        presets: correct_headers_presets(&presets_value),
        current_index,
    }
    .normalized()
}

pub fn headers_presets_to_json(config: &HeadersPresetsConfig) -> String {
    serde_json::to_string(&config.normalized()).unwrap_or_else(|_| {
        "{\"presets\":[{\"name\":\"默认\",\"headers\":{}}],\"currentIndex\":0}".to_string()
    })
}

/// 读取持久化的请求头预设；文件缺失/语法损坏时回落默认预设。
pub fn read_headers_presets_file(path: &Path) -> HeadersPresetsConfig {
    std::fs::read_to_string(path)
        .ok()
        .and_then(|text| parse_headers_presets_json(&text).ok())
        .map(|config| config.normalized())
        .unwrap_or_default()
}

/// 原子写回请求头预设；Windows 上 rename 不能覆盖已有文件，先删旧文件再换入。
pub fn write_headers_presets_file(
    path: &Path,
    config: &HeadersPresetsConfig,
) -> std::io::Result<()> {
    if let Some(parent) = path.parent() {
        if !parent.as_os_str().is_empty() {
            std::fs::create_dir_all(parent)?;
        }
    }
    let temp = path.with_extension("json.tmp");
    std::fs::write(&temp, headers_presets_to_json(config))?;
    if path.exists() {
        let _ = std::fs::remove_file(path);
    }
    std::fs::rename(&temp, path)
}

static CONFIG_PATH: OnceLock<Mutex<Option<PathBuf>>> = OnceLock::new();
static CONFIG: OnceLock<Mutex<HeadersPresetsConfig>> = OnceLock::new();

fn config_path_slot() -> &'static Mutex<Option<PathBuf>> {
    CONFIG_PATH.get_or_init(|| Mutex::new(None))
}

fn config_slot() -> &'static Mutex<HeadersPresetsConfig> {
    CONFIG.get_or_init(|| Mutex::new(HeadersPresetsConfig::default()))
}

/// 由 `qw_init` 在数据库旁初始化配置存储路径，并立即加载已有设置。
pub fn set_headers_presets_store_path(path: PathBuf) {
    let loaded = read_headers_presets_file(&path);
    if let Ok(mut slot) = config_slot().lock() {
        *slot = loaded;
    }
    if let Ok(mut slot) = config_path_slot().lock() {
        *slot = Some(path);
    }
}

pub fn current_headers_presets_config() -> HeadersPresetsConfig {
    config_slot()
        .lock()
        .map(|value| value.normalized())
        .unwrap_or_default()
}

/// 对应上游 `currentHeadersPresetIndex`：钳制到当前预设列表范围。
pub fn current_headers_preset_index() -> usize {
    current_headers_presets_config().current_index()
}

/// 对应上游 `currentHeaders`：返回当前请求头预设的副本。
pub fn current_headers() -> HashMap<String, String> {
    current_headers_presets_config().current_headers()
}

pub fn update_headers_presets_config(
    config: HeadersPresetsConfig,
) -> Result<HeadersPresetsConfig, String> {
    let normalized = config.normalized();
    let path = config_path_slot().lock().ok().and_then(|slot| slot.clone());
    if let Some(path) = path {
        write_headers_presets_file(&path, &normalized).map_err(|error| error.to_string())?;
    }
    if let Ok(mut slot) = config_slot().lock() {
        *slot = normalized.clone();
    }
    Ok(normalized)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn base_headers_match_upstream_constants() {
        let headers = base_headers();
        assert_eq!(headers.len(), 8);
        assert_eq!(headers["accept-encoding"], "deflate, br, gzip");
        assert_eq!(headers["accept-language"], "zh-CN,zh;q=0.9");
        assert_eq!(headers["cookie"], "down_ip=1");
        assert_eq!(headers["sec-fetch-dest"], "document");
        assert_eq!(headers["sec-fetch-mode"], "navigate");
        assert_eq!(headers["sec-fetch-site"], "none");
        assert_eq!(headers["sec-fetch-user"], "?1");
        assert_eq!(headers["upgrade-insecure-requests"], "1");
    }

    #[test]
    fn validator_filters_invalid_items_and_falls_back_to_default() {
        let value = json!([
            {"name": "ok", "headers": {"X-A": "1"}},
            {"name": "missing-headers"},
            {"name": 1, "headers": {}},
            {"name": "bad-value", "headers": {"X-A": 1}},
            {"name": "not-object", "headers": []}
        ]);
        let presets = correct_headers_presets(&value);
        assert_eq!(presets.len(), 1);
        assert_eq!(presets[0].name, "ok");
        assert_eq!(presets[0].headers["X-A"], "1");
        assert_eq!(
            correct_headers_presets(&json!("bad")),
            default_headers_presets()
        );
        assert_eq!(
            correct_headers_presets(&json!([{"name": "x"}])),
            default_headers_presets()
        );
        assert!(is_valid_headers_preset(
            &json!({"name": "a", "headers": {}})
        ));
        assert!(is_valid_headers_preset(
            &json!({"name": "a", "headers": {"k": "v"}})
        ));
        assert!(!is_valid_headers(&json!({"k": 1})));
    }

    #[test]
    fn current_index_clamps_and_current_headers_follow_selection() {
        let config = HeadersPresetsConfig {
            presets: vec![
                HeadersPreset::new("a", HashMap::from([("X-A".into(), "1".into())])),
                HeadersPreset::new("b", HashMap::from([("X-B".into(), "2".into())])),
            ],
            current_index: 99,
        };
        assert_eq!(config.current_index(), 1);
        assert_eq!(config.current_headers()["X-B"], "2");
        let negative = HeadersPresetsConfig {
            current_index: -5,
            ..config.clone()
        };
        assert_eq!(negative.current_index(), 0);
        assert_eq!(negative.current_headers()["X-A"], "1");
    }

    #[test]
    fn json_roundtrip_and_corrupt_file_fallback() {
        let dir =
            std::env::temp_dir().join(format!("qwget-headers-presets-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let path = dir.join("ghost_headers_presets.json");
        let config = HeadersPresetsConfig {
            presets: vec![
                HeadersPreset::new("默认", base_headers()),
                HeadersPreset::new(
                    "api",
                    HashMap::from([("Authorization".into(), "Bearer t".into())]),
                ),
            ],
            current_index: 1,
        };
        write_headers_presets_file(&path, &config).unwrap();
        assert_eq!(read_headers_presets_file(&path), config.normalized());
        let encoded = headers_presets_to_json(&config);
        assert_eq!(
            parse_headers_presets_json(&encoded).unwrap(),
            config.normalized()
        );

        std::fs::write(&path, b"{broken").unwrap();
        assert_eq!(
            read_headers_presets_file(&path),
            HeadersPresetsConfig::default()
        );
        let legacy = r#"[{"name":"only","headers":{"x-test":"1"}}]"#;
        let parsed = parse_headers_presets_json(legacy).unwrap();
        assert_eq!(parsed.presets.len(), 1);
        assert_eq!(parsed.presets[0].name, "only");
        assert_eq!(parsed.current_index, 0);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
