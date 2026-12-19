//! 上游 `app/config/cfg.py` 的 `ClientProfileValidator` / `IdentityPresetListValidator`
//! 与 `app/client.py::matchIdentityPreset`、`app/services/feature_service.py::toPresetOptions`。
//!
//! 身份预设用于按目标主机自动选择 TLS/HTTP2 模拟指纹与 User-Agent；默认内置
//! 百度网盘客户端预设（与上游一致）。配置值使用上游 camelCase JSON 形态：
//! `{name, clientProfile, userAgent, hosts, isEnabled}`。

use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};

use serde::{Deserialize, Serialize};
use serde_json::Value;

use super::task::TaskOptions;

pub const DEFAULT_CLIENT_PROFILE: &str = "auto";
pub const IDENTITY_PRESET_REQUIRED_KEYS: [&str; 4] =
    ["name", "clientProfile", "userAgent", "hosts"];

fn default_enabled() -> bool {
    true
}

/// 对应上游 `IdentityPresets` 列表里的一个预设对象。
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct IdentityPreset {
    pub name: String,
    pub client_profile: String,
    pub user_agent: String,
    pub hosts: Vec<String>,
    #[serde(default = "default_enabled")]
    pub is_enabled: bool,
}

impl IdentityPreset {
    pub fn new(
        name: impl Into<String>,
        client_profile: impl Into<String>,
        user_agent: impl Into<String>,
        hosts: Vec<String>,
        is_enabled: bool,
    ) -> Self {
        Self {
            name: name.into(),
            client_profile: client_profile.into(),
            user_agent: user_agent.into(),
            hosts,
            is_enabled,
        }
    }
}

/// 上游 `IdentityPresetListValidator` 的默认值：百度网盘客户端预设。
pub fn default_identity_presets() -> Vec<IdentityPreset> {
    vec![IdentityPreset::new(
        "百度网盘客户端",
        "raw",
        "pan.baidu.com",
        vec!["*.pcs.baidu.com".to_string()],
        true,
    )]
}

/// 对应 `ClientProfileValidator.correct`：空串或非字符串回退 `auto`。
pub fn correct_client_profile(value: &Value) -> String {
    match value.as_str() {
        Some(text) if !text.is_empty() => text.to_string(),
        _ => DEFAULT_CLIENT_PROFILE.to_string(),
    }
}

/// 对应 Python 真值判断（用于 `isEnabled` 缺省/异常值）。
fn json_truthy(value: &Value) -> bool {
    match value {
        Value::Null => false,
        Value::Bool(flag) => *flag,
        Value::Number(number) => number.as_f64().map(|n| n != 0.0).unwrap_or(true),
        Value::String(text) => !text.is_empty(),
        Value::Array(items) => !items.is_empty(),
        Value::Object(map) => !map.is_empty(),
    }
}

fn preset_from_value(value: &Value) -> Option<IdentityPreset> {
    let object = value.as_object()?;
    for key in IDENTITY_PRESET_REQUIRED_KEYS {
        if !object.contains_key(key) {
            return None;
        }
    }
    let name = object.get("name")?.as_str()?.to_string();
    let client_profile = object.get("clientProfile")?.as_str()?.to_string();
    let user_agent = object.get("userAgent")?.as_str()?.to_string();
    let hosts: Vec<String> = object
        .get("hosts")?
        .as_array()?
        .iter()
        .map(|item| item.as_str().map(str::to_string))
        .collect::<Option<Vec<String>>>()?;
    let is_enabled = object.get("isEnabled").map(json_truthy).unwrap_or(true);
    Some(IdentityPreset {
        name,
        client_profile,
        user_agent,
        hosts,
        is_enabled,
    })
}

/// 对应 `IdentityPresetListValidator.correct`：非数组回空列表，逐项过滤非法预设。
pub fn correct_identity_presets(value: &Value) -> Vec<IdentityPreset> {
    let Some(items) = value.as_array() else {
        return Vec::new();
    };
    items.iter().filter_map(preset_from_value).collect()
}

/// 校验一个预设对象是否满足上游 `_isValidPreset`（供界面保存前校验/测试）。
pub fn is_valid_identity_preset(value: &Value) -> bool {
    preset_from_value(value).is_some()
}

/// 解析配置 JSON 数组；语法错误返回 `Err`，合法数组内的非法条目按上游校验器丢弃。
pub fn parse_identity_presets_json(text: &str) -> Result<Vec<IdentityPreset>, serde_json::Error> {
    let value: Value = serde_json::from_str(text)?;
    Ok(correct_identity_presets(&value))
}

pub fn identity_presets_to_json(presets: &[IdentityPreset]) -> String {
    serde_json::to_string(presets).unwrap_or_else(|_| "[]".to_string())
}

/// 对应上游 `toHost(url)`：取 URL 主机名并转小写（Python `urlparse(...).hostname`）。
pub fn extract_host(url: &str) -> String {
    let text = url.trim();
    if text.is_empty() {
        return String::new();
    }
    match reqwest::Url::parse(text) {
        Ok(parsed) => parsed
            .host_str()
            .map(|host| host.to_ascii_lowercase())
            .unwrap_or_default(),
        Err(_) => String::new(),
    }
}

/// 对应 `app/client.py::matchIdentityPreset`：
/// 跳过停用预设；`*.suffix` 匹配 `suffix` 本身及其任意子域名，其余模式精确匹配。
pub fn match_identity_preset<'a>(
    host: &str,
    presets: &'a [IdentityPreset],
) -> Option<&'a IdentityPreset> {
    if host.is_empty() {
        return None;
    }
    for preset in presets {
        if !preset.is_enabled {
            continue;
        }
        for pattern in &preset.hosts {
            if let Some(suffix) = pattern.strip_prefix("*.") {
                if host == suffix || host.ends_with(&format!(".{suffix}")) {
                    return Some(preset);
                }
            } else if host == pattern {
                return Some(preset);
            }
        }
    }
    None
}

/// 对应 `toPresetOptions(options)`：已显式指定 `clientProfile` 时不覆盖；
/// 否则按 URL 主机匹配预设，并把预设中非空的 `clientProfile` / `userAgent` 写入选项。
pub fn to_preset_options(options: &TaskOptions, presets: &[IdentityPreset]) -> TaskOptions {
    if !options.client_profile.is_empty() {
        return options.clone();
    }
    let host = extract_host(&options.url);
    let Some(preset) = match_identity_preset(&host, presets) else {
        return options.clone();
    };
    let mut next = options.clone();
    if !preset.client_profile.is_empty() {
        next.client_profile = preset.client_profile.clone();
    }
    if !preset.user_agent.is_empty() {
        next.user_agent = preset.user_agent.clone();
    }
    next
}

/// 读取持久化的身份预设；文件缺失/语法损坏时回落默认预设。
pub fn read_identity_presets_file(path: &Path) -> Vec<IdentityPreset> {
    std::fs::read_to_string(path)
        .ok()
        .and_then(|text| parse_identity_presets_json(&text).ok())
        .unwrap_or_else(default_identity_presets)
}

/// 原子写回身份预设；Windows 上 rename 不能覆盖已有文件，先删旧文件再换入。
pub fn write_identity_presets_file(path: &Path, presets: &[IdentityPreset]) -> std::io::Result<()> {
    if let Some(parent) = path.parent() {
        if !parent.as_os_str().is_empty() {
            std::fs::create_dir_all(parent)?;
        }
    }
    let temp = path.with_extension("json.tmp");
    std::fs::write(&temp, identity_presets_to_json(presets))?;
    if path.exists() {
        let _ = std::fs::remove_file(path);
    }
    std::fs::rename(&temp, path)
}

static PRESETS_PATH: OnceLock<Mutex<Option<PathBuf>>> = OnceLock::new();
static PRESETS: OnceLock<Mutex<Vec<IdentityPreset>>> = OnceLock::new();

fn presets_path_slot() -> &'static Mutex<Option<PathBuf>> {
    PRESETS_PATH.get_or_init(|| Mutex::new(None))
}

fn presets_slot() -> &'static Mutex<Vec<IdentityPreset>> {
    PRESETS.get_or_init(|| Mutex::new(default_identity_presets()))
}

/// 由 `qw_init` 在数据库旁初始化配置存储路径，并立即加载已有设置。
pub fn set_identity_presets_store_path(path: PathBuf) {
    let loaded = read_identity_presets_file(&path);
    if let Ok(mut slot) = presets_slot().lock() {
        *slot = loaded;
    }
    if let Ok(mut slot) = presets_path_slot().lock() {
        *slot = Some(path);
    }
}

pub fn current_identity_presets() -> Vec<IdentityPreset> {
    presets_slot()
        .lock()
        .map(|value| value.clone())
        .unwrap_or_else(|_| default_identity_presets())
}

pub fn update_identity_presets(
    presets: Vec<IdentityPreset>,
) -> Result<Vec<IdentityPreset>, String> {
    let path = presets_path_slot()
        .lock()
        .ok()
        .and_then(|slot| slot.clone());
    if let Some(path) = path {
        write_identity_presets_file(&path, &presets).map_err(|error| error.to_string())?;
    }
    if let Ok(mut slot) = presets_slot().lock() {
        *slot = presets.clone();
    }
    Ok(presets)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn default_preset_matches_baidu_pcs_subdomains() {
        let presets = default_identity_presets();
        let preset = match_identity_preset("pan.pcs.baidu.com", &presets).unwrap();
        assert_eq!(preset.client_profile, "raw");
        assert_eq!(preset.user_agent, "pan.baidu.com");
        assert!(match_identity_preset("pcs.baidu.com", &presets).is_some());
        assert!(match_identity_preset("evilpcs.baidu.com", &presets).is_none());
        assert!(match_identity_preset("baidu.com", &presets).is_none());
        assert!(match_identity_preset("", &presets).is_none());
    }

    #[test]
    fn match_skips_disabled_and_supports_exact_hosts() {
        let presets = vec![
            IdentityPreset::new("off", "raw", "off", vec!["*.example.com".into()], false),
            IdentityPreset::new(
                "exact",
                "chrome",
                "ua",
                vec!["files.example.com".into()],
                true,
            ),
        ];
        let matched = match_identity_preset("files.example.com", &presets).unwrap();
        assert_eq!(matched.name, "exact");
        assert!(match_identity_preset("www.example.com", &presets).is_none());
    }

    #[test]
    fn validator_filters_invalid_items_and_defaults_enabled() {
        let value = json!([
            {"name": "ok", "clientProfile": "raw", "userAgent": "ua", "hosts": ["*.a.com"]},
            {"name": "missing", "clientProfile": "raw", "userAgent": "ua"},
            {"name": 1, "clientProfile": "raw", "userAgent": "ua", "hosts": []},
            {"name": "badhosts", "clientProfile": "raw", "userAgent": "ua", "hosts": ["a", 2]},
            {"name": "off", "clientProfile": "", "userAgent": "", "hosts": [], "isEnabled": false}
        ]);
        let presets = correct_identity_presets(&value);
        assert_eq!(presets.len(), 2);
        assert!(presets[0].is_enabled);
        assert!(!presets[1].is_enabled);
        assert!(correct_identity_presets(&json!({"not": "list"})).is_empty());
        assert_eq!(correct_client_profile(&json!("chrome")), "chrome");
        assert_eq!(correct_client_profile(&json!("")), "auto");
        assert_eq!(correct_client_profile(&json!(null)), "auto");
    }

    #[test]
    fn to_preset_options_respects_explicit_profile_and_applies_fields() {
        let presets = vec![
            IdentityPreset::new("partial", "raw", "", vec!["*.partial.test".into()], true),
            IdentityPreset::new("full", "chrome", "CustomUA", vec!["full.test".into()], true),
        ];
        let mut options = TaskOptions::new("https://sub.partial.test/a.bin");
        options.user_agent = "SourceUA".into();
        let applied = to_preset_options(&options, &presets);
        assert_eq!(applied.client_profile, "raw");
        assert_eq!(applied.user_agent, "SourceUA");

        let mut full = TaskOptions::new("https://full.test/a.bin");
        full.client_profile = "firefox".into();
        let kept = to_preset_options(&full, &presets);
        assert_eq!(kept.client_profile, "firefox");
        assert_eq!(kept.user_agent, "");

        let mut full2 = TaskOptions::new("https://full.test/a.bin");
        full2.user_agent = "Old".into();
        let replaced = to_preset_options(&full2, &presets);
        assert_eq!(replaced.client_profile, "chrome");
        assert_eq!(replaced.user_agent, "CustomUA");

        let untouched = to_preset_options(&TaskOptions::new("https://other.test/x"), &presets);
        assert_eq!(untouched.client_profile, "");
        assert_eq!(untouched.user_agent, "");
    }

    #[test]
    fn preset_options_drive_http_client_identity() {
        use super::super::http::HttpTaskStep;
        let presets = default_identity_presets();
        let mut options = TaskOptions::new("https://pan.pcs.baidu.com/file.bin");
        options.headers.insert(
            "user-agent".to_string(),
            "Mozilla/5.0 Chrome/131".to_string(),
        );
        options
            .headers
            .insert("sec-ch-ua".to_string(), "\"Chromium\"".to_string());
        options
            .headers
            .insert("x-keep".to_string(), "1".to_string());
        let applied = to_preset_options(&options, &presets);
        assert_eq!(applied.client_profile, "raw");
        assert_eq!(applied.user_agent, "pan.baidu.com");
        let mut step = HttpTaskStep::new(0);
        step.client_profile = applied.client_profile;
        step.user_agent = applied.user_agent;
        step.headers = applied.headers;
        let (headers, ua) = step.client_identity();
        assert_eq!(ua, "pan.baidu.com");
        assert!(!headers
            .keys()
            .any(|key| key.eq_ignore_ascii_case("user-agent")));
        assert!(!headers
            .keys()
            .any(|key| key.eq_ignore_ascii_case("sec-ch-ua")));
        assert_eq!(headers.get("x-keep").map(String::as_str), Some("1"));
    }

    #[test]
    fn preset_json_roundtrip_and_file_fallback() {
        let presets = default_identity_presets();
        let encoded = identity_presets_to_json(&presets);
        assert!(encoded.contains("\"clientProfile\":\"raw\""));
        assert!(encoded.contains("\"userAgent\":\"pan.baidu.com\""));
        assert_eq!(parse_identity_presets_json(&encoded).unwrap(), presets);

        let root = std::env::temp_dir().join(format!("qwget-identity-{}", std::process::id()));
        let path = root.join("ghost_identity_presets.json");
        write_identity_presets_file(&path, &presets).unwrap();
        assert_eq!(read_identity_presets_file(&path), presets);
        std::fs::write(&path, "{broken").unwrap();
        assert_eq!(
            read_identity_presets_file(&path),
            default_identity_presets()
        );
        let _ = std::fs::remove_dir_all(&root);
    }
}
