//! 上游 `app/config/cfg.py` 中 GeneralDownload / Network 相关配置项：
//! `ProxyValidator`、`RecentCustomProxyValidator`、`StringListValidator`、
//! `RangeValidator` 以及 `cfg` 的默认值。
//!
//! 已接入执行层：`autoSpeedUp`、`maxReassignSize`、`shouldPreserveLastModified`、
//! `isSpeedLimitEnabled`/`speedLimitation`（全局 SpeedMeter）；
//! 其余字段先保持配置模型与界面一致，后续逐项接入。

use std::path::{Path, PathBuf};

use super::filesystem::split_stem_ext;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, OnceLock};
use std::thread;
use std::time::Duration;

use regex::Regex;
use serde::{Deserialize, Deserializer, Serialize};
use serde_json::Value;

pub const MAX_TASK_NUM_RANGE: (i64, i64) = (1, 10);
pub const PRE_BLOCK_NUM_RANGE: (i64, i64) = (1, 256);
pub const MAX_REASSIGN_SIZE_RANGE: (i64, i64) = (64, 102400);
pub const SPEED_LIMITATION_RANGE: (i64, i64) = (1024, 104857600);

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct GeneralConfig {
    pub max_task_num: i64,
    pub name_conflict: String,
    pub pre_block_num: i64,
    pub auto_speed_up: bool,
    pub preserve_last_modified: bool,
    pub delete_files_on_remove: bool,
    pub max_reassign_size: i64,
    pub speed_limit_enabled: bool,
    pub speed_limitation: i64,
    pub verify_ssl: bool,
    pub should_use_system_dns: bool,
    pub should_remove_missing_tasks: bool,
    pub should_delete_files_on_remove: bool,
    pub proxy_server: String,
    pub recent_custom_proxy: String,
    pub use_last_folder: bool,
    pub last_output_folder: String,
    #[serde(deserialize_with = "deserialize_string_list")]
    pub recent_folders: Vec<String>,
}

impl Default for GeneralConfig {
    fn default() -> Self {
        Self {
            // 上游 cfg.py 默认值。
            max_task_num: 3,
            name_conflict: "keepBoth".to_string(),
            pre_block_num: 8,
            auto_speed_up: true,
            preserve_last_modified: false,
            delete_files_on_remove: false,
            max_reassign_size: 512,
            speed_limit_enabled: false,
            speed_limitation: 4194304,
            verify_ssl: false,
            should_use_system_dns: true,
            should_remove_missing_tasks: false,
            should_delete_files_on_remove: false,
            proxy_server: "Auto".to_string(),
            recent_custom_proxy: String::new(),
            use_last_folder: false,
            last_output_folder: String::new(),
            recent_folders: Vec::new(),
        }
    }
}

fn proxy_pattern() -> &'static Regex {
    static PATTERN: OnceLock<Regex> = OnceLock::new();
    PATTERN.get_or_init(|| {
        Regex::new(
            r"^(?:http|https|socks4|socks5|socks5h)://(?:\w+:[\w!@#$%^&*()]+@)?(?:(?:(?:25[0-5]|2[0-4]\d|[01]?\d\d?)\.){3}(?:25[0-5]|2[0-4]\d|[01]?\d\d?)|(?:[a-zA-Z0-9](?:[a-zA-Z0-9-]{0,61}[a-zA-Z0-9])?\.)+[a-zA-Z]{2,6}):(\d{1,5})$",
        )
        .expect("proxy regex")
    })
}

/// 对应上游 `ProxyValidator.validate`：`Auto`/`Off` 或带协议和端口的代理地址。
pub fn is_valid_proxy(value: &str) -> bool {
    if value == "Auto" || value == "Off" {
        return true;
    }
    let Some(captures) = proxy_pattern().captures(value) else {
        return false;
    };
    captures
        .get(1)
        .and_then(|port| port.as_str().parse::<i64>().ok())
        .is_some_and(|port| (1..=65535).contains(&port))
}

/// 对应上游 `ProxyValidator.correct`：非法值回落 `Auto`。
pub fn correct_proxy(value: &str) -> String {
    if is_valid_proxy(value) {
        value.to_string()
    } else {
        "Auto".to_string()
    }
}

/// 对应上游 `RecentCustomProxyValidator`：空串或非 `Auto`/`Off` 的合法代理。
pub fn is_valid_recent_custom_proxy(value: &str) -> bool {
    value.is_empty() || (value != "Auto" && value != "Off" && is_valid_proxy(value))
}

pub fn correct_recent_custom_proxy(value: &str) -> String {
    if is_valid_recent_custom_proxy(value) {
        value.to_string()
    } else {
        String::new()
    }
}

/// 对应上游 `StringListValidator.correct`。
pub fn correct_string_list(value: &Value) -> Vec<String> {
    value
        .as_array()
        .map(|items| {
            items
                .iter()
                .filter_map(Value::as_str)
                .map(str::to_string)
                .collect()
        })
        .unwrap_or_default()
}

fn deserialize_string_list<'de, D>(deserializer: D) -> Result<Vec<String>, D::Error>
where
    D: Deserializer<'de>,
{
    let value = Value::deserialize(deserializer)?;
    Ok(correct_string_list(&value))
}

fn clamp(value: i64, range: (i64, i64)) -> i64 {
    value.clamp(range.0, range.1)
}

impl GeneralConfig {
    /// 对应上游各校验器的 `correct`：枚举/代理回退默认值，数值钳制到范围。
    pub fn normalized(&self) -> Self {
        Self {
            max_task_num: clamp(self.max_task_num, MAX_TASK_NUM_RANGE),
            name_conflict: match self.name_conflict.as_str() {
                "keepBoth" | "overwrite" | "ask" => self.name_conflict.clone(),
                _ => "keepBoth".to_string(),
            },
            pre_block_num: clamp(self.pre_block_num, PRE_BLOCK_NUM_RANGE),
            auto_speed_up: self.auto_speed_up,
            preserve_last_modified: self.preserve_last_modified,
            delete_files_on_remove: self.delete_files_on_remove,
            max_reassign_size: clamp(self.max_reassign_size, MAX_REASSIGN_SIZE_RANGE),
            speed_limit_enabled: self.speed_limit_enabled,
            speed_limitation: clamp(self.speed_limitation, SPEED_LIMITATION_RANGE),
            verify_ssl: self.verify_ssl,
            should_use_system_dns: self.should_use_system_dns,
            should_remove_missing_tasks: self.should_remove_missing_tasks,
            should_delete_files_on_remove: self.should_delete_files_on_remove,
            proxy_server: correct_proxy(&self.proxy_server),
            recent_custom_proxy: correct_recent_custom_proxy(&self.recent_custom_proxy),
            use_last_folder: self.use_last_folder,
            last_output_folder: self.last_output_folder.clone(),
            recent_folders: self
                .recent_folders
                .iter()
                .map(|item| item.clone())
                .collect(),
        }
    }
}

pub fn parse_general_config_json(text: &str) -> Result<GeneralConfig, serde_json::Error> {
    let config: GeneralConfig = serde_json::from_str(text)?;
    Ok(config.normalized())
}

pub fn general_config_to_json(config: &GeneralConfig) -> String {
    serde_json::to_string(&config.normalized()).unwrap_or_else(|_| "{}".to_string())
}

pub fn read_general_config_file(path: &Path) -> GeneralConfig {
    std::fs::read_to_string(path)
        .ok()
        .and_then(|text| parse_general_config_json(&text).ok())
        .unwrap_or_default()
}

pub fn write_general_config_file(path: &Path, config: &GeneralConfig) -> std::io::Result<()> {
    if let Some(parent) = path.parent() {
        if !parent.as_os_str().is_empty() {
            std::fs::create_dir_all(parent)?;
        }
    }
    let temp = path.with_extension("json.tmp");
    std::fs::write(&temp, general_config_to_json(config))?;
    if path.exists() {
        let _ = std::fs::remove_file(path);
    }
    std::fs::rename(&temp, path)
}

static CONFIG_PATH: OnceLock<Mutex<Option<PathBuf>>> = OnceLock::new();
static CONFIG: OnceLock<Mutex<GeneralConfig>> = OnceLock::new();

fn config_path_slot() -> &'static Mutex<Option<PathBuf>> {
    CONFIG_PATH.get_or_init(|| Mutex::new(None))
}

fn config_slot() -> &'static Mutex<GeneralConfig> {
    CONFIG.get_or_init(|| Mutex::new(GeneralConfig::default()))
}

pub fn set_general_config_store_path(path: PathBuf) {
    let loaded = read_general_config_file(&path);
    if let Ok(mut slot) = config_slot().lock() {
        *slot = loaded;
    }
    if let Ok(mut slot) = config_path_slot().lock() {
        *slot = Some(path);
    }
}

pub fn current_general_config() -> GeneralConfig {
    config_slot()
        .lock()
        .map(|value| value.normalized())
        .unwrap_or_default()
}

pub fn update_general_config(config: GeneralConfig) -> Result<GeneralConfig, String> {
    let normalized = config.normalized();
    let path = config_path_slot().lock().ok().and_then(|slot| slot.clone());
    if let Some(path) = path {
        write_general_config_file(&path, &normalized).map_err(|error| error.to_string())?;
    }
    if let Ok(mut slot) = config_slot().lock() {
        *slot = normalized.clone();
    }
    Ok(normalized)
}

/// 对应上游 `TaskStore.add` 的文件名冲突处理：`keepBoth` 生成 `stem(1)ext` 递增后缀，
/// `overwrite` 尝试删除已存在的文件/目录后复用原名（失败回落 `keepBoth`）。
/// `ask` 尚未接冲突确认弹窗，当前保守按 `keepBoth` 处理，避免覆盖用户数据。
pub fn resolve_name_conflict<F>(dir: &Path, name: &str, choice: &str, reserved: F) -> String
where
    F: Fn(&Path) -> bool,
{
    let (stem, ext) = split_stem_ext(name);
    let mut candidate = name.to_string();
    let mut choice = choice;
    let mut index = 0u64;
    loop {
        let path = dir.join(&candidate);
        let is_reserved = reserved(&path);
        let exists = path.symlink_metadata().is_ok();
        if !is_reserved && !exists {
            return candidate;
        }
        if !is_reserved && exists && choice == "overwrite" {
            let removed = match path.symlink_metadata() {
                Ok(meta) if meta.is_dir() && !meta.file_type().is_symlink() => {
                    std::fs::remove_dir_all(&path).is_ok()
                }
                Ok(_) => std::fs::remove_file(&path).is_ok(),
                Err(_) => false,
            };
            if removed {
                let _ = std::fs::remove_file(format!("{}.ghd", path.display()));
                if path.symlink_metadata().is_err() {
                    return candidate;
                }
            }
            // 删除失败：上游同样回落保留两者，避免静默覆盖。
            choice = "keepBoth";
        }
        index += 1;
        candidate = format!("{stem}({index}){ext}");
    }
}

/// 对应上游 `app/services/speed_meter.py::SpeedMeter`：
/// 每秒汇总所有下载任务新增字节数，读取时超过限额则等待下一次 1 秒 tick 清零。
pub struct SpeedMeter {
    bytes: AtomicU64,
    current_speed: AtomicU64,
}

impl Default for SpeedMeter {
    fn default() -> Self {
        Self::new()
    }
}

impl SpeedMeter {
    pub fn new() -> Self {
        Self {
            bytes: AtomicU64::new(0),
            current_speed: AtomicU64::new(0),
        }
    }

    pub fn add_speed(&self, byte_count: u64) {
        self.bytes.fetch_add(byte_count, Ordering::Relaxed);
    }

    pub fn tick(&self) -> u64 {
        let speed = self.bytes.swap(0, Ordering::Relaxed);
        self.current_speed.store(speed, Ordering::Relaxed);
        speed
    }

    pub fn current_speed(&self) -> u64 {
        self.current_speed.load(Ordering::Relaxed)
    }

    pub fn bytes(&self) -> u64 {
        self.bytes.load(Ordering::Relaxed)
    }

    /// 上游 `waitForSpeedLimit`：开关开启且本轮累计字节超过限额时，每 0.1 秒重查配置，
    /// 直到 1 秒 tick 清零或任务被暂停/取消。
    pub fn wait_for_speed_limit(&self, cancelled: &(dyn Fn() -> bool + Send + Sync)) {
        loop {
            let config = current_general_config();
            if !config.speed_limit_enabled
                || self.bytes() <= config.speed_limitation.max(0) as u64
                || cancelled()
            {
                break;
            }
            thread::sleep(Duration::from_millis(100));
        }
    }
}

/// 对应上游 `app/client.py::buildClient` 的网络配置：`shouldVerifySsl` 默认关闭证书校验，
/// `proxyServer` 为 `Off` 时不走代理、`Auto` 时沿用系统/环境代理、具体地址时显式配置代理。
pub fn configure_ghost_client(
    builder: reqwest::blocking::ClientBuilder,
) -> reqwest::blocking::ClientBuilder {
    let config = current_general_config();
    let builder = builder.danger_accept_invalid_certs(!config.verify_ssl);
    if config.proxy_server == "Off" {
        return builder.no_proxy();
    }
    if config.proxy_server == "Auto" {
        return builder;
    }
    match reqwest::Proxy::all(&config.proxy_server) {
        Ok(proxy) => builder.proxy(proxy),
        Err(_) => builder.no_proxy(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn defaults_match_upstream_cfg() {
        let c = GeneralConfig::default();
        assert_eq!(c.max_task_num, 3);
        assert_eq!(c.name_conflict, "keepBoth");
        assert_eq!(c.pre_block_num, 8);
        assert!(c.auto_speed_up);
        assert!(!c.preserve_last_modified);
        assert!(!c.delete_files_on_remove);
        assert_eq!(c.max_reassign_size, 512);
        assert!(!c.speed_limit_enabled);
        assert_eq!(c.speed_limitation, 4_194_304);
        assert!(!c.verify_ssl);
        assert!(c.should_use_system_dns);
        assert!(!c.should_remove_missing_tasks);
        assert!(!c.should_delete_files_on_remove);
        assert_eq!(c.proxy_server, "Auto");
        assert!(!c.use_last_folder);
    }

    #[test]
    fn proxy_validator_matches_upstream_pattern() {
        assert!(is_valid_proxy("Auto"));
        assert!(is_valid_proxy("Off"));
        assert!(is_valid_proxy("http://127.0.0.1:7890"));
        assert!(is_valid_proxy("socks5://user:p@ss@proxy.example.com:1080"));
        assert!(!is_valid_proxy("socks5://user:p@ss:1080"));
        assert!(is_valid_proxy("socks5h://proxy.example.com:1080"));
        assert!(!is_valid_proxy("http://127.0.0.1:0"));
        assert!(!is_valid_proxy("http://127.0.0.1:65536"));
        assert!(!is_valid_proxy("ftp://127.0.0.1:21"));
        assert!(!is_valid_proxy("127.0.0.1:7890"));
        assert_eq!(correct_proxy("bad"), "Auto");
        assert_eq!(correct_proxy("Off"), "Off");
        assert!(is_valid_recent_custom_proxy(""));
        assert!(!is_valid_recent_custom_proxy("Auto"));
        assert!(!is_valid_recent_custom_proxy("Off"));
        assert_eq!(correct_recent_custom_proxy("Auto"), "");
    }

    #[test]
    fn normalization_clamps_ranges_and_filters_lists() {
        let config = GeneralConfig {
            max_task_num: 99,
            name_conflict: "weird".into(),
            pre_block_num: 0,
            max_reassign_size: 10,
            speed_limitation: 200_000_000,
            proxy_server: "bad".into(),
            recent_custom_proxy: "http://1.1.1.1:7890".into(),
            recent_folders: vec!["/a".into(), "/b".into()],
            ..GeneralConfig::default()
        }
        .normalized();
        assert_eq!(config.max_task_num, 10);
        assert_eq!(config.name_conflict, "keepBoth");
        assert_eq!(config.pre_block_num, 1);
        assert_eq!(config.max_reassign_size, 64);
        assert_eq!(config.speed_limitation, 104857600);
        assert_eq!(config.proxy_server, "Auto");
        assert_eq!(config.recent_custom_proxy, "http://1.1.1.1:7890");
        assert_eq!(config.recent_folders, vec!["/a", "/b"]);
        assert_eq!(
            correct_string_list(&json!(["a", 1, null, "b"])),
            vec!["a", "b"]
        );
    }

    #[test]
    fn json_roundtrip_and_corrupt_file_fallback() {
        let dir = std::env::temp_dir().join(format!("qwget-general-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let path = dir.join("ghost_general_config.json");
        let mut config = GeneralConfig::default();
        config.max_reassign_size = 1024;
        config.preserve_last_modified = true;
        config.auto_speed_up = false;
        write_general_config_file(&path, &config).unwrap();
        assert_eq!(read_general_config_file(&path), config.normalized());
        let text = general_config_to_json(&config);
        assert_eq!(
            parse_general_config_json(&text).unwrap(),
            config.normalized()
        );
        // 缺失字段走默认值。
        let partial = parse_general_config_json(r#"{"maxReassignSize":2048}"#).unwrap();
        assert_eq!(partial.max_reassign_size, 2048);
        assert_eq!(partial.pre_block_num, 8);
        assert!(partial.auto_speed_up);
        std::fs::write(&path, b"{broken").unwrap();
        assert_eq!(read_general_config_file(&path), GeneralConfig::default());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn name_conflict_keep_both_overwrite_and_reserved() {
        let dir = std::env::temp_dir().join(format!("qwget-name-conflict-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("file.tar.gz"), b"old").unwrap();
        std::fs::write(dir.join("file.tar.gz.ghd"), b"rec").unwrap();
        assert_eq!(
            resolve_name_conflict(&dir, "file.tar.gz", "keepBoth", |_| false),
            "file(1).tar.gz"
        );
        std::fs::write(dir.join("file(1).tar.gz"), b"old1").unwrap();
        assert_eq!(
            resolve_name_conflict(&dir, "file.tar.gz", "keepBoth", |_| false),
            "file(2).tar.gz"
        );
        // 未完成任务占用的路径即使 overwrite 也不能删除，必须改名。
        assert_eq!(
            resolve_name_conflict(&dir, "file.tar.gz", "overwrite", |path| {
                path.ends_with("file.tar.gz")
            }),
            "file(1).tar.gz"
        );
        assert_eq!(
            resolve_name_conflict(&dir, "other.bin", "ask", |_| false),
            "other.bin"
        );
        std::fs::write(dir.join("other.bin"), b"x").unwrap();
        assert_eq!(
            resolve_name_conflict(&dir, "other.bin", "ask", |_| false),
            "other(1).bin"
        );
        std::fs::create_dir_all(dir.join("folder")).unwrap();
        std::fs::write(dir.join("folder/child"), b"x").unwrap();
        assert_eq!(
            resolve_name_conflict(&dir, "folder", "overwrite", |_| false),
            "folder"
        );
        assert!(!dir.join("folder").exists());
        assert_eq!(
            resolve_name_conflict(&dir, "file.tar.gz", "overwrite", |_| false),
            "file.tar.gz"
        );
        assert!(!dir.join("file.tar.gz.ghd").exists());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn speed_meter_aggregates_and_resets_each_tick() {
        let meter = SpeedMeter::new();
        meter.add_speed(1500);
        meter.add_speed(500);
        assert_eq!(meter.bytes(), 2000);
        assert_eq!(meter.current_speed(), 0);
        assert_eq!(meter.tick(), 2000);
        assert_eq!(meter.current_speed(), 2000);
        assert_eq!(meter.bytes(), 0);
        assert_eq!(meter.tick(), 0);
        assert_eq!(meter.current_speed(), 0);
    }

    #[test]
    fn client_builder_applies_default_network_config() {
        // 默认配置 verifySsl=false / proxyServer=Auto，客户端应能正常构建（不校验证书）。
        let client = configure_ghost_client(reqwest::blocking::Client::builder()).build();
        assert!(client.is_ok());
    }
}
