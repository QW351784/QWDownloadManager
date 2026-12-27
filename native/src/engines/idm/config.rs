//! IDM 兼容层公共配置与分类规则。
//!
//! IDM 为闭源商业软件，本模块按其公开可见的文件格式/命令行/浏览器接管语义实现
//! 兼容层，不复制 IDM 二进制或私有代码；任务下载执行由本项目 Rust 引擎完成。
//!
//! 许可证：AGPL-3.0-or-later。

use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

/// 默认下载分类（对应 IDM 的 Compressed/Documents/Music/Programs/Video/Other）。
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct IdmCategory {
    #[serde(default)]
    pub id: String,
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub folder: String,
    #[serde(default = "default_true")]
    pub enabled: bool,
    #[serde(default = "default_true")]
    pub auto_subfolder: bool,
    #[serde(default)]
    pub extensions: Vec<String>,
}

fn default_true() -> bool {
    true
}

fn exts(items: &[&str]) -> Vec<String> {
    items.iter().map(|item| item.to_string()).collect()
}

pub fn default_categories() -> Vec<IdmCategory> {
    vec![
        IdmCategory {
            id: "compressed".into(),
            name: "压缩文件".into(),
            folder: "Compressed".into(),
            enabled: true,
            auto_subfolder: true,
            extensions: exts(&[
                "zip", "rar", "7z", "tar", "gz", "tgz", "bz2", "xz", "zst", "iso", "cab", "arj",
                "lzh", "lha", "ace", "z", "001", "r00", "sit", "sitx", "jar", "apk",
            ]),
        },
        IdmCategory {
            id: "documents".into(),
            name: "文档".into(),
            folder: "Documents".into(),
            enabled: true,
            auto_subfolder: true,
            extensions: exts(&[
                "doc", "docx", "xls", "xlsx", "ppt", "pptx", "pdf", "txt", "rtf", "odt", "ods",
                "odp", "epub", "mobi", "csv", "md", "chm", "wps", "et", "dps",
            ]),
        },
        IdmCategory {
            id: "music".into(),
            name: "音乐".into(),
            folder: "Music".into(),
            enabled: true,
            auto_subfolder: true,
            extensions: exts(&[
                "mp3", "wav", "flac", "aac", "ogg", "oga", "m4a", "wma", "ape", "opus", "aiff",
                "aif", "mid", "midi", "mka", "dsf", "alac",
            ]),
        },
        IdmCategory {
            id: "programs".into(),
            name: "程序".into(),
            folder: "Programs".into(),
            enabled: true,
            auto_subfolder: true,
            extensions: exts(&[
                "exe", "msi", "msp", "msu", "bat", "cmd", "com", "scr", "dll", "appx", "msix",
                "deb", "rpm", "dmg", "pkg", "run", "sh", "appimage", "ipa", "vbs", "ps1",
            ]),
        },
        IdmCategory {
            id: "video".into(),
            name: "视频".into(),
            folder: "Video".into(),
            enabled: true,
            auto_subfolder: true,
            extensions: exts(&[
                "mp4", "mkv", "avi", "mov", "wmv", "flv", "f4v", "webm", "ts", "m2ts", "mts",
                "m4v", "3gp", "3g2", "mpg", "mpeg", "vob", "rm", "rmvb", "asf", "ogv", "divx",
            ]),
        },
        IdmCategory {
            id: "other".into(),
            name: "其他".into(),
            folder: "Other".into(),
            enabled: true,
            auto_subfolder: false,
            extensions: vec![],
        },
    ]
}

/// IDM 兼容层配置（`idm_config.json`）。
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct IdmConfig {
    #[serde(default = "default_true")]
    pub enabled: bool,
    #[serde(default)]
    pub default_folder: String,
    #[serde(default = "default_true")]
    pub categories_enabled: bool,
    #[serde(default = "default_true")]
    pub use_category_subfolders: bool,
    #[serde(default = "default_categories")]
    pub categories: Vec<IdmCategory>,
    #[serde(default = "default_true")]
    pub browser_integration: bool,
    #[serde(default = "default_true")]
    pub browser_capture_archives: bool,
    #[serde(default = "default_true")]
    pub browser_capture_documents: bool,
    #[serde(default = "default_true")]
    pub browser_capture_music: bool,
    #[serde(default = "default_true")]
    pub browser_capture_programs: bool,
    #[serde(default = "default_true")]
    pub browser_capture_video: bool,
    #[serde(default = "default_true")]
    pub browser_skip_html: bool,
    #[serde(default = "default_true")]
    pub browser_silent_add: bool,
    #[serde(default = "default_true")]
    pub browser_site_grabber: bool,
    #[serde(default = "default_true")]
    pub clipboard_monitor: bool,
    #[serde(default)]
    pub clipboard_auto_add: bool,
    #[serde(default = "default_true")]
    pub clipboard_unwrap_links: bool,
    #[serde(default = "default_true")]
    pub clipboard_batch_pattern: bool,
    #[serde(default = "default_clipboard_interval")]
    pub clipboard_interval_ms: u64,
    #[serde(default = "default_max_conns")]
    pub max_connections: u16,
    #[serde(default = "default_max_tasks")]
    pub max_simultaneous: u32,
    #[serde(default = "default_retry_count")]
    pub retry_count: u32,
    #[serde(default = "default_true")]
    pub resume_support: bool,
    #[serde(default = "default_true")]
    pub unique_filename: bool,
    #[serde(default = "default_user_agent")]
    pub user_agent: String,
    #[serde(default = "default_true")]
    pub send_referrer: bool,
    #[serde(default = "default_true")]
    pub native_messaging: bool,
    #[serde(default = "default_native_host")]
    pub native_host_name: String,
    #[serde(default = "default_bridge_port")]
    pub bridge_port: u16,
    #[serde(default)]
    pub grabber_folder: String,
    #[serde(default = "default_true")]
    pub queue_scheduler_enabled: bool,
    #[serde(default)]
    pub exit_on_complete: bool,
}

fn default_clipboard_interval() -> u64 {
    750
}
fn default_max_conns() -> u16 {
    32
}
fn default_max_tasks() -> u32 {
    2
}
fn default_retry_count() -> u32 {
    5
}
fn default_user_agent() -> String {
    "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/131.0.0.0 Safari/537.36 IDM/6.42.42".into()
}
fn default_native_host() -> String {
    "com.qwdownloadmanager.idm".into()
}
fn default_bridge_port() -> u16 {
    0
}

impl Default for IdmConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            default_folder: String::new(),
            categories_enabled: true,
            use_category_subfolders: true,
            categories: default_categories(),
            browser_integration: true,
            browser_capture_archives: true,
            browser_capture_documents: true,
            browser_capture_music: true,
            browser_capture_programs: true,
            browser_capture_video: true,
            browser_skip_html: true,
            browser_silent_add: true,
            browser_site_grabber: true,
            clipboard_monitor: true,
            clipboard_auto_add: false,
            clipboard_unwrap_links: true,
            clipboard_batch_pattern: true,
            clipboard_interval_ms: 750,
            max_connections: 32,
            max_simultaneous: 2,
            retry_count: 5,
            resume_support: true,
            unique_filename: true,
            user_agent: default_user_agent(),
            send_referrer: true,
            native_messaging: true,
            native_host_name: default_native_host(),
            bridge_port: 0,
            grabber_folder: String::new(),
            queue_scheduler_enabled: true,
            exit_on_complete: false,
        }
    }
}

impl IdmConfig {
    /// 与 IDM 选项一致的范围校验与分类归一化。
    pub fn normalized(mut self) -> Self {
        self.clipboard_interval_ms = self.clipboard_interval_ms.clamp(200, 60_000);
        self.max_connections = self.max_connections.clamp(1, 32);
        self.max_simultaneous = self.max_simultaneous.clamp(1, 64);
        self.retry_count = self.retry_count.clamp(0, 100);
        if self.user_agent.trim().is_empty() {
            self.user_agent = default_user_agent();
        }
        if self.native_host_name.trim().is_empty() {
            self.native_host_name = default_native_host();
        }
        for category in &mut self.categories {
            category.id = category.id.trim().to_lowercase();
            if category.id.is_empty() {
                category.id = category.name.trim().to_lowercase();
            }
            let mut normalized = Vec::new();
            for ext in &category.extensions {
                let ext = ext.trim().trim_start_matches('.').to_lowercase();
                if !ext.is_empty() && !normalized.contains(&ext) {
                    normalized.push(ext);
                }
            }
            category.extensions = normalized;
        }
        // 保证内置分类存在，且 other 放最后作为兜底。
        let defaults = default_categories();
        for default in defaults {
            if !self.categories.iter().any(|item| item.id == default.id) {
                self.categories.push(default);
            }
        }
        if let Some(pos) = self.categories.iter().position(|item| item.id == "other") {
            let other = self.categories.remove(pos);
            self.categories.push(other);
        }
        self
    }

    pub fn category_for_extension(&self, extension: &str) -> Option<&IdmCategory> {
        let ext = extension.trim().trim_start_matches('.').to_lowercase();
        if ext.is_empty() {
            return None;
        }
        self.categories.iter().find(|category| {
            category.enabled && category.id != "other" && category.extensions.contains(&ext)
        })
    }

    pub fn category_for_name(&self, name: &str) -> Option<&IdmCategory> {
        let ext = Path::new(name)
            .extension()
            .map(|value| value.to_string_lossy().to_string())
            .unwrap_or_default();
        self.category_for_extension(&ext)
    }

    /// 返回分类对应输出目录；`base_dir` 为任务传入目录或配置默认目录。
    pub fn category_folder(&self, name: &str, base_dir: &str) -> (String, String) {
        let base = if base_dir.trim().is_empty() {
            self.default_folder.trim().to_string()
        } else {
            base_dir.trim().to_string()
        };
        if !self.categories_enabled || !self.use_category_subfolders {
            return (String::new(), base);
        }
        let Some(category) = self.category_for_name(name) else {
            return (String::new(), base);
        };
        let folder = category.folder.trim();
        let folder = if folder.is_empty() {
            category.name.trim()
        } else {
            folder
        };
        if !category.auto_subfolder || folder.is_empty() {
            return (category.id.clone(), base);
        }
        let dir = if Path::new(folder).is_absolute() || base.is_empty() {
            folder.to_string()
        } else {
            Path::new(&base).join(folder).to_string_lossy().to_string()
        };
        (category.id.clone(), dir)
    }

    pub fn browser_capture_enabled(&self, extension: &str) -> bool {
        if !self.browser_integration {
            return false;
        }
        let Some(category) = self.category_for_extension(extension) else {
            return true;
        };
        match category.id.as_str() {
            "compressed" => self.browser_capture_archives,
            "documents" => self.browser_capture_documents,
            "music" => self.browser_capture_music,
            "programs" => self.browser_capture_programs,
            "video" => self.browser_capture_video,
            _ => true,
        }
    }

    pub fn to_value(&self) -> Value {
        serde_json::to_value(self).unwrap_or_else(|_| json!({}))
    }
}

pub fn parse_idm_config_json(text: &str) -> Result<IdmConfig, String> {
    let value: Value = serde_json::from_str(text).map_err(|error| error.to_string())?;
    let object = value
        .as_object()
        .ok_or_else(|| "配置必须是 JSON 对象".to_string())?;
    let mut base = IdmConfig::default().to_value();
    if let Some(target) = base.as_object_mut() {
        for (key, value) in object {
            target.insert(key.clone(), value.clone());
        }
    }
    let config: IdmConfig =
        serde_json::from_value(base).map_err(|error| format!("配置字段错误：{error}"))?;
    Ok(config.normalized())
}

pub fn idm_config_to_json(config: &IdmConfig) -> String {
    serde_json::to_string_pretty(config).unwrap_or_else(|_| "{}".into())
}

pub fn read_idm_config_file(path: &Path) -> IdmConfig {
    std::fs::read_to_string(path)
        .ok()
        .and_then(|text| parse_idm_config_json(&text).ok())
        .unwrap_or_default()
}

pub fn write_idm_config_file(path: &Path, config: &IdmConfig) -> std::io::Result<()> {
    if let Some(parent) = path.parent() {
        if !parent.as_os_str().is_empty() {
            std::fs::create_dir_all(parent)?;
        }
    }
    let temp = path.with_extension("json.tmp");
    std::fs::write(&temp, idm_config_to_json(config))?;
    if path.exists() {
        let _ = std::fs::remove_file(path);
    }
    std::fs::rename(&temp, path)
}

static IDM_CONFIG_PATH: OnceLock<Mutex<Option<PathBuf>>> = OnceLock::new();
static IDM_CONFIG: OnceLock<Mutex<IdmConfig>> = OnceLock::new();

fn path_slot() -> &'static Mutex<Option<PathBuf>> {
    IDM_CONFIG_PATH.get_or_init(|| Mutex::new(None))
}

fn config_slot() -> &'static Mutex<IdmConfig> {
    IDM_CONFIG.get_or_init(|| Mutex::new(IdmConfig::default()))
}

pub fn set_idm_config_store_path(path: PathBuf) {
    let loaded = read_idm_config_file(&path);
    if let Ok(mut slot) = config_slot().lock() {
        *slot = loaded;
    }
    if let Ok(mut slot) = path_slot().lock() {
        *slot = Some(path);
    }
}

pub fn current_idm_config() -> IdmConfig {
    config_slot()
        .lock()
        .map(|value| value.clone().normalized())
        .unwrap_or_default()
}

pub fn update_idm_config(config: IdmConfig) -> Result<IdmConfig, String> {
    let normalized = config.normalized();
    let path = path_slot().lock().ok().and_then(|slot| slot.clone());
    if let Some(path) = path {
        write_idm_config_file(&path, &normalized).map_err(|error| error.to_string())?;
    }
    if let Ok(mut slot) = config_slot().lock() {
        *slot = normalized.clone();
    }
    Ok(normalized)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn defaults_cover_idm_categories_and_classification() {
        let config = IdmConfig::default().normalized();
        let (id, folder) = config.category_folder("movie.MKV", "/downloads");
        assert_eq!(id, "video");
        assert_eq!(folder.replace('\\', "/"), "/downloads/Video");
        let (id, folder) = config.category_folder("archive.tar.gz", "/downloads");
        assert_eq!(id, "compressed");
        assert_eq!(folder.replace('\\', "/"), "/downloads/Compressed");
        let (id, folder) = config.category_folder("unknown.xyz", "/downloads");
        assert_eq!(id, "");
        assert_eq!(folder, "/downloads");
    }

    #[test]
    fn config_parse_merges_defaults_and_clamps_ranges() {
        let parsed = parse_idm_config_json(
            r#"{"maxConnections":999,"maxSimultaneous":0,"clipboardIntervalMs":10,"categories":[{"id":"Video","name":"视频","folder":"Videos","extensions":[".MP4","mkv"]}]}"#,
        )
        .unwrap();
        assert_eq!(parsed.max_connections, 32);
        assert_eq!(parsed.max_simultaneous, 1);
        assert_eq!(parsed.clipboard_interval_ms, 200);
        assert!(parsed
            .categories
            .iter()
            .any(|item| item.id == "video" && item.folder == "Videos"));
        assert!(parsed.categories.iter().any(|item| item.id == "other"));
    }

    #[test]
    fn browser_capture_filters_by_category() {
        let mut config = IdmConfig::default();
        config.browser_capture_video = false;
        assert!(!config.browser_capture_enabled("mp4"));
        assert!(config.browser_capture_enabled("zip"));
        assert!(config.browser_capture_enabled("unknown"));
        config.browser_integration = false;
        assert!(!config.browser_capture_enabled("zip"));
    }
}
