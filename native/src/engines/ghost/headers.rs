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

/// 上游 4.7.3 新增 `app/headers.py`：把请求头输入框里的多行 `Name: value`
/// 与浏览器“复制为 cURL”命令统一解析为请求头列表；保留上游顺序。
const CURL_HEADER_FLAGS: &[&str] = &["-H", "--header"];
const CURL_COMMAND_SEPARATORS: &[&str] = &[";", "&", "&&", "|", "||"];

fn curl_value_flag(token: &str) -> Option<&'static str> {
    match token {
        "-b" | "--cookie" => Some("cookie"),
        "-A" | "--user-agent" => Some("user-agent"),
        "-e" | "--referer" => Some("referer"),
        _ => None,
    }
}

fn to_logical_lines(text: &str) -> Vec<String> {
    let merged = text
        .replace("\r\n", "\n")
        .replace("\\\n", " ")
        .replace("^\n", " ");
    merged
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .map(str::to_string)
        .collect()
}

/// 对应 `parseHeaderLine`：伪头（无名称）和请求行（名称含空白）直接丢弃。
pub fn parse_header_line(line: &str) -> Option<(String, String)> {
    let (name, value) = line.split_once(':')?;
    let name = name.trim();
    if name.is_empty() || name.chars().any(char::is_whitespace) {
        return None;
    }
    Some((name.to_string(), value.trim().to_string()))
}

/// 近似 Python `shlex.split(posix=True)` 的令牌切分：支持单/双引号与反斜杠转义，
/// 未闭合引号或末尾悬空转义返回 None（与上游捕获 ValueError 返回空列一致）。
fn split_shell_tokens(input: &str) -> Option<Vec<String>> {
    let chars: Vec<char> = input.chars().collect();
    let mut tokens = Vec::new();
    let mut index = 0;
    while index < chars.len() {
        while index < chars.len() && chars[index].is_whitespace() {
            index += 1;
        }
        if index >= chars.len() {
            break;
        }
        let mut token = String::new();
        while index < chars.len() && !chars[index].is_whitespace() {
            match chars[index] {
                '\'' => {
                    index += 1;
                    let mut closed = false;
                    while index < chars.len() {
                        if chars[index] == '\'' {
                            index += 1;
                            closed = true;
                            break;
                        }
                        token.push(chars[index]);
                        index += 1;
                    }
                    if !closed {
                        return None;
                    }
                }
                '"' => {
                    index += 1;
                    let mut closed = false;
                    while index < chars.len() {
                        if chars[index] == '"' {
                            index += 1;
                            closed = true;
                            break;
                        }
                        if chars[index] == '\\' {
                            index += 1;
                            if index >= chars.len() {
                                return None;
                            }
                            let escaped = chars[index];
                            if matches!(escaped, '"' | '\\' | '$' | '`') {
                                token.push(escaped);
                            } else if escaped == '\n' {
                                // 反斜杠续行不产生字符。
                            } else {
                                token.push('\\');
                                token.push(escaped);
                            }
                            index += 1;
                        } else {
                            token.push(chars[index]);
                            index += 1;
                        }
                    }
                    if !closed {
                        return None;
                    }
                }
                '\\' => {
                    index += 1;
                    if index >= chars.len() {
                        return None;
                    }
                    if chars[index] != '\n' {
                        token.push(chars[index]);
                    }
                    index += 1;
                }
                other => {
                    token.push(other);
                    index += 1;
                }
            }
        }
        tokens.push(token);
    }
    Some(tokens)
}

/// 对应 `parseCurl`：从首条 cURL 命令提取 -H/--header 与 -b/-A/-e 对应头；
/// Windows“复制全部为 cURL”中的 `&`/`&&` 等分隔符之后不再读取。
pub fn parse_curl(line: &str) -> Vec<(String, String)> {
    let Some(tokens) = split_shell_tokens(&line.replace("$'", "'")) else {
        return Vec::new();
    };
    let mut rows = Vec::new();
    let mut index = 1;
    while index + 1 < tokens.len() {
        let token = tokens[index].as_str();
        if CURL_COMMAND_SEPARATORS.contains(&token) {
            break;
        }
        if CURL_HEADER_FLAGS.contains(&token) {
            if let Some(row) = parse_header_line(&tokens[index + 1]) {
                rows.push(row);
            }
        } else if let Some(name) = curl_value_flag(token) {
            rows.push((name.to_string(), tokens[index + 1].trim().to_string()));
        } else {
            index += 1;
            continue;
        }
        index += 2;
    }
    rows
}

/// 对应 `parseHeaders`：逐行分派，cURL 行与后续手写裸头可以混用；
/// 一份标头只属于一个请求，因此仅解析第一条 cURL 命令。
pub fn parse_headers(text: &str) -> Vec<(String, String)> {
    let mut rows = Vec::new();
    let mut has_curl = false;
    for line in to_logical_lines(text) {
        if line
            .get(..5)
            .map(|prefix| prefix.eq_ignore_ascii_case("curl "))
            .unwrap_or(false)
        {
            if has_curl {
                continue;
            }
            has_curl = true;
            rows.extend(parse_curl(&line));
            continue;
        }
        if let Some(row) = parse_header_line(&line) {
            rows.push(row);
        }
    }
    rows
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn parses_curl_and_raw_headers_like_upstream_4_7_3() {
        let text = "curl 'https://example.com/a' -H 'Accept: text/html' -A 'Demo UA' -b 'a=1; b=2' -e 'https://ref.example/' --header 'X-Test:  spaced ' & curl 'https://other.example' -H 'Other: 1'\nX-Manual: yes\r\n: pseudo\nbad name: x\n";
        let rows = parse_headers(text);
        assert_eq!(
            rows,
            vec![
                ("Accept".to_string(), "text/html".to_string()),
                ("user-agent".to_string(), "Demo UA".to_string()),
                ("cookie".to_string(), "a=1; b=2".to_string()),
                ("referer".to_string(), "https://ref.example/".to_string()),
                ("X-Test".to_string(), "spaced".to_string()),
                ("X-Manual".to_string(), "yes".to_string()),
            ]
        );
    }

    #[test]
    fn handles_line_continuations_quotes_and_invalid_curl() {
        assert_eq!(
            parse_headers("curl \\\n 'https://example.com' -H 'A: 1'"),
            vec![("A".to_string(), "1".to_string())]
        );
        assert!(parse_curl("curl 'unterminated -H 'A: 1'").is_empty());
        assert_eq!(
            parse_header_line("Cookie: a=1:2"),
            Some(("Cookie".to_string(), "a=1:2".to_string()))
        );
    }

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
