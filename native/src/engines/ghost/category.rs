//! 逐行移植自 Ghost Downloader 3 `app/services/category_service.py`
//! 与 `app/config/cfg.py` 的 `Category`/`CategoryRules`/`isCategoryEnabled`。
//!
//! 保留 8 组默认分类、扩展名归一化去重、多后缀优先（`tar.gz` 优先于 `gz`）、
//! 仅当任务位于默认下载目录时按分类移动子目录，以及 `ghost_category_config.json`
//! 原子持久化与 FFI。
//!
//! 上游：https://github.com/XiaoYouChR/Ghost-Downloader-3 （GPL-3.0）
//! 与本体一致按 AGPL-3.0-or-later 兼容方式移植，保留上游版权。

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, OnceLock};
use std::time::{SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

static CATEGORY_SEQ: AtomicU64 = AtomicU64::new(0);

fn new_category_id() -> String {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|value| value.as_nanos() as u64)
        .unwrap_or(0);
    let seq = CATEGORY_SEQ.fetch_add(1, Ordering::SeqCst);
    format!("cat_{nanos:x}{seq:x}")
}

/// 上游 `Category`（camelCase `{categoryId,name,icon,extensions,folder}`）。
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Category {
    #[serde(default)]
    pub category_id: String,
    #[serde(default)]
    pub name: String,
    #[serde(default = "default_icon")]
    pub icon: String,
    #[serde(default)]
    pub extensions: Vec<String>,
    #[serde(default)]
    pub folder: Option<String>,
}

fn default_icon() -> String {
    "DOCUMENT".to_string()
}

impl Default for Category {
    fn default() -> Self {
        Self {
            category_id: new_category_id(),
            name: String::new(),
            icon: default_icon(),
            extensions: Vec::new(),
            folder: None,
        }
    }
}

fn normalize_extensions(raw: &Value) -> Vec<String> {
    let mut extensions = Vec::new();
    let Some(items) = raw.as_array() else {
        return extensions;
    };
    for item in items {
        let Some(value) = item.as_str() else {
            continue;
        };
        let normalized = value.trim().trim_start_matches('.').to_lowercase();
        if !normalized.is_empty() && !extensions.contains(&normalized) {
            extensions.push(normalized);
        }
    }
    extensions
}

impl Category {
    /// 对应上游 `Category.fromDict`：扩展名去空白/前导点/小写并去重，
    /// 缺失 `categoryId` 生成 `cat_<uuid>` 等价唯一值，空 folder 归一为 None。
    pub fn from_value(data: &Value) -> Option<Self> {
        let object = data.as_object()?;
        let name = object.get("name")?.as_str()?.to_string();
        let category_id = object
            .get("categoryId")
            .and_then(Value::as_str)
            .filter(|value| !value.is_empty())
            .map(ToString::to_string)
            .unwrap_or_else(new_category_id);
        let icon = object
            .get("icon")
            .and_then(Value::as_str)
            .filter(|value| !value.is_empty())
            .unwrap_or("DOCUMENT")
            .to_string();
        let extensions = object
            .get("extensions")
            .map(normalize_extensions)
            .unwrap_or_default();
        let folder = object
            .get("folder")
            .and_then(Value::as_str)
            .filter(|value| !value.is_empty())
            .map(ToString::to_string);
        Some(Self {
            category_id,
            name,
            icon,
            extensions,
            folder,
        })
    }

    pub fn to_value(&self) -> Value {
        json!({
            "categoryId": self.category_id,
            "name": self.name,
            "icon": self.icon,
            "extensions": self.extensions,
            "folder": self.folder,
        })
    }
}

fn preset(category_id: &str, name: &str, icon: &str, folder: &str, extensions: &[&str]) -> Value {
    json!({
        "categoryId": category_id,
        "name": name,
        "icon": icon,
        "folder": folder,
        "extensions": extensions,
    })
}

/// 上游 `CATEGORY_PRESETS` 的 8 组默认分类（顺序与扩展名保持一致）。
pub fn default_category_presets() -> Vec<Value> {
    vec![
        preset(
            "cat_video",
            "视频",
            "VIDEO",
            "{default}/Video",
            &[
                "mp4", "mkv", "avi", "mov", "wmv", "flv", "webm", "m4v", "rmvb", "rm", "mpg",
                "mpeg", "mpe", "mpa", "3gp", "ts", "m2ts", "ogv", "asf", "qt",
            ],
        ),
        preset(
            "cat_audio",
            "音频",
            "MUSIC",
            "{default}/Audio",
            &[
                "mp3", "flac", "wav", "aac", "ogg", "m4a", "wma", "ape", "opus", "mid", "ra", "aif",
            ],
        ),
        preset(
            "cat_image",
            "图片",
            "PHOTO",
            "{default}/Images",
            &[
                "jpg", "jpeg", "png", "gif", "bmp", "webp", "avif", "svg", "tif", "tiff", "ico",
                "heic", "heif",
            ],
        ),
        preset(
            "cat_subtitle",
            "字幕",
            "CHAT",
            "{default}/Subtitles",
            &[
                "srt", "ass", "ssa", "sub", "sup", "idx", "vtt", "lrc", "smi", "psb",
            ],
        ),
        preset(
            "cat_document",
            "文档",
            "DOCUMENT",
            "{default}/Documents",
            &[
                "pdf", "doc", "docx", "xls", "xlsx", "ppt", "pptx", "txt", "epub", "mobi", "azw3",
                "rtf", "odt", "ods", "odp", "md", "csv", "nfo", "chm",
            ],
        ),
        preset(
            "cat_archive",
            "压缩包",
            "ZIP_FOLDER",
            "{default}/Archives",
            &[
                "zip", "rar", "7z", "tar", "gz", "gzip", "bz2", "xz", "tgz", "tbz2", "zst", "ace",
                "arj", "cab", "lzh", "sea", "sit", "sitx", "z", "001", "tar.gz", "tar.bz2",
                "tar.xz", "tar.zst",
            ],
        ),
        preset(
            "cat_program",
            "程序",
            "APPLICATION",
            "{default}/Programs",
            &[
                "exe", "msi", "msu", "msp", "apk", "apks", "apkm", "dmg", "pkg", "deb", "rpm",
                "appimage", "iso", "img", "esd", "wim", "bin", "jar", "bat", "sh", "com",
            ],
        ),
        preset("cat_other", "其他", "HELP", "", &[]),
    ]
}

pub fn default_categories() -> Vec<Category> {
    default_category_presets()
        .iter()
        .filter_map(Category::from_value)
        .collect()
}

/// 上游 `cfg.isCategoryEnabled` + `cfg.categoryRules`。
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct CategoryConfig {
    pub is_category_enabled: bool,
    pub categories: Vec<Category>,
}

impl Default for CategoryConfig {
    fn default() -> Self {
        Self {
            is_category_enabled: false,
            categories: default_categories(),
        }
    }
}

fn normalize_category_config(config: CategoryConfig) -> CategoryConfig {
    let mut categories = Vec::new();
    for category in config.categories {
        let value = category.to_value();
        if let Some(normalized) = Category::from_value(&value) {
            categories.push(normalized);
        }
    }
    if categories.is_empty() {
        categories = default_categories();
    }
    CategoryConfig {
        is_category_enabled: config.is_category_enabled,
        categories,
    }
}

fn category_config_from_value(value: &Value) -> CategoryConfig {
    let Some(object) = value.as_object() else {
        return CategoryConfig::default();
    };
    let enabled = object
        .get("isCategoryEnabled")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let raw = object.get("categories").and_then(Value::as_array);
    // 对应上游 CategoryListValidator：所有条目都必须是带字符串 name 的对象，否则回落空列表。
    let valid = raw
        .map(|items| {
            items.iter().all(|item| {
                item.as_object()
                    .map(|entry| entry.get("name").is_some_and(Value::is_string))
                    .unwrap_or(false)
            })
        })
        .unwrap_or(false);
    let categories = if valid {
        raw.unwrap()
            .iter()
            .filter_map(Category::from_value)
            .collect::<Vec<_>>()
    } else {
        Vec::new()
    };
    normalize_category_config(CategoryConfig {
        is_category_enabled: enabled,
        categories,
    })
}

pub fn parse_category_config_json(text: &str) -> Result<CategoryConfig, serde_json::Error> {
    let value: Value = serde_json::from_str(text)?;
    Ok(category_config_from_value(&value))
}

pub fn category_config_to_json(config: &CategoryConfig) -> String {
    serde_json::to_string(&normalize_category_config(config.clone()))
        .unwrap_or_else(|_| "{}".to_string())
}

pub fn read_category_config_file(path: &Path) -> CategoryConfig {
    std::fs::read_to_string(path)
        .ok()
        .and_then(|text| parse_category_config_json(&text).ok())
        .unwrap_or_default()
}

pub fn write_category_config_file(path: &Path, config: &CategoryConfig) -> std::io::Result<()> {
    if let Some(parent) = path.parent() {
        if !parent.as_os_str().is_empty() {
            std::fs::create_dir_all(parent)?;
        }
    }
    let temp = path.with_extension("json.tmp");
    std::fs::write(&temp, category_config_to_json(config))?;
    if path.exists() {
        let _ = std::fs::remove_file(path);
    }
    std::fs::rename(&temp, path)
}

static CATEGORY_PATH: OnceLock<Mutex<Option<PathBuf>>> = OnceLock::new();
static CATEGORY_CONFIG: OnceLock<Mutex<CategoryConfig>> = OnceLock::new();

fn category_path_slot() -> &'static Mutex<Option<PathBuf>> {
    CATEGORY_PATH.get_or_init(|| Mutex::new(None))
}

fn category_config_slot() -> &'static Mutex<CategoryConfig> {
    CATEGORY_CONFIG.get_or_init(|| Mutex::new(CategoryConfig::default()))
}

pub fn set_category_config_store_path(path: PathBuf) {
    let loaded = read_category_config_file(&path);
    if let Ok(mut slot) = category_config_slot().lock() {
        *slot = loaded;
    }
    if let Ok(mut slot) = category_path_slot().lock() {
        *slot = Some(path);
    }
}

pub fn current_category_config() -> CategoryConfig {
    category_config_slot()
        .lock()
        .map(|value| value.clone())
        .unwrap_or_default()
}

pub fn update_category_config(config: CategoryConfig) -> Result<CategoryConfig, String> {
    let normalized = normalize_category_config(config);
    let path = category_path_slot()
        .lock()
        .map(|slot| slot.clone())
        .unwrap_or(None);
    if let Some(path) = path {
        write_category_config_file(&path, &normalized).map_err(|error| error.to_string())?;
    }
    if let Ok(mut slot) = category_config_slot().lock() {
        *slot = normalized.clone();
    }
    Ok(normalized)
}

/// Python `Path(filename).suffixes` 的等价实现：返回不含前导点的后缀列表。
fn suffixes(filename: &str) -> Vec<String> {
    let name = filename.rsplit(['/', '\\']).next().unwrap_or(filename);
    if name.is_empty() || name == "." || name == ".." {
        return Vec::new();
    }
    let parts: Vec<&str> = name.split('.').collect();
    // `.bashrc` 这类仅前导点的文件名在 pathlib 中没有 suffix。
    if parts.len() <= 1 || (parts[0].is_empty() && parts.len() == 2) {
        return Vec::new();
    }
    parts
        .into_iter()
        .skip(1)
        .filter(|part| !part.is_empty())
        .map(str::to_lowercase)
        .collect()
}

impl CategoryConfig {
    pub fn categories(&self) -> &[Category] {
        &self.categories
    }

    pub fn category_by_id(&self, category_id: &str) -> Option<&Category> {
        self.categories
            .iter()
            .find(|category| category.category_id == category_id)
    }

    /// 上游 `matchByName`：先尝试最后两段多后缀（如 `tar.gz`），再尝试末段后缀；
    /// 按分类顺序返回首个命中的 `categoryId`，无匹配返回空串。
    pub fn match_by_name(&self, filename: &str) -> String {
        let suffixes = suffixes(filename);
        if suffixes.is_empty() {
            return String::new();
        }
        let mut candidates = Vec::new();
        if suffixes.len() >= 2 {
            candidates.push(format!(
                "{}.{}",
                suffixes[suffixes.len() - 2],
                suffixes[suffixes.len() - 1]
            ));
        }
        candidates.push(suffixes[suffixes.len() - 1].clone());
        for candidate in candidates {
            for category in &self.categories {
                if category.extensions.iter().any(|ext| ext == &candidate) {
                    return category.category_id.clone();
                }
            }
        }
        String::new()
    }

    /// 上游 `folderOf`：把 `{default}` 替换为默认下载目录。
    pub fn folder_of(&self, category_id: &str, default_folder: &str) -> Option<String> {
        let category = self.category_by_id(category_id)?;
        let folder = category.folder.as_deref()?;
        if folder.is_empty() {
            return None;
        }
        Some(folder.replace("{default}", default_folder))
    }

    /// 上游 `outputFolderOf`：关闭分类时原样返回；开启时按扩展名匹配分类
    /// （已有显式分类优先），且仅当任务保存目录等于默认下载目录时改到分类子目录。
    pub fn output_folder_of(
        &self,
        name: &str,
        folder: &str,
        default_folder: &str,
        explicit_category: Option<&str>,
    ) -> (String, String) {
        if !self.is_category_enabled {
            return (
                explicit_category.unwrap_or("").to_string(),
                folder.to_string(),
            );
        }
        let category_id = explicit_category
            .map(ToString::to_string)
            .unwrap_or_else(|| self.match_by_name(name));
        if category_id.is_empty() {
            return (String::new(), folder.to_string());
        }
        let target = if Path::new(folder) == Path::new(default_folder) {
            self.folder_of(&category_id, default_folder)
                .unwrap_or_else(|| folder.to_string())
        } else {
            folder.to_string()
        };
        (category_id, target)
    }

    pub fn add_category(&mut self, category: Category) {
        self.categories.push(category);
    }

    pub fn update_category(&mut self, category: Category) -> bool {
        if let Some(existing) = self
            .categories
            .iter_mut()
            .find(|item| item.category_id == category.category_id)
        {
            *existing = category;
            return true;
        }
        false
    }

    pub fn remove_category(&mut self, category_id: &str) -> bool {
        let before = self.categories.len();
        self.categories
            .retain(|category| category.category_id != category_id);
        self.categories.len() != before
    }

    pub fn reset(&mut self) {
        self.categories = default_categories();
    }

    pub fn reorder(&mut self, category_ids: &[String]) {
        if category_ids.len() != self.categories.len() {
            return;
        }
        let mut ordered = Vec::with_capacity(category_ids.len());
        for id in category_ids {
            let Some(category) = self.category_by_id(id).cloned() else {
                return;
            };
            ordered.push(category);
        }
        self.categories = ordered;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_presets_match_upstream_order_and_extensions() {
        let config = CategoryConfig::default();
        assert!(!config.is_category_enabled);
        let ids: Vec<&str> = config
            .categories
            .iter()
            .map(|category| category.category_id.as_str())
            .collect();
        assert_eq!(
            ids,
            vec![
                "cat_video",
                "cat_audio",
                "cat_image",
                "cat_subtitle",
                "cat_document",
                "cat_archive",
                "cat_program",
                "cat_other"
            ]
        );
        assert_eq!(
            config
                .category_by_id("cat_archive")
                .unwrap()
                .folder
                .as_deref(),
            Some("{default}/Archives")
        );
        assert!(config
            .category_by_id("cat_archive")
            .unwrap()
            .extensions
            .contains(&"tar.gz".to_string()));
        assert!(config.category_by_id("cat_other").unwrap().folder.is_none());
    }

    #[test]
    fn from_dict_normalizes_extensions_and_requires_name() {
        let category = Category::from_value(&json!({
            "name": "自定义",
            "extensions": [".MP4", " mp4 ", "tar.GZ", "", null, "7z"],
            "folder": ""
        }))
        .unwrap();
        assert!(category.category_id.starts_with("cat_"));
        assert!(category.category_id.len() > 4);
        assert_eq!(category.icon, "DOCUMENT");
        assert_eq!(category.extensions, vec!["mp4", "tar.gz", "7z"]);
        assert_eq!(category.folder, None);
        assert!(Category::from_value(&json!({"extensions": ["mp4"]})).is_none());
    }

    #[test]
    fn match_by_name_prefers_multi_suffix_and_falls_back() {
        let config = CategoryConfig::default();
        assert_eq!(config.match_by_name("movie.mp4"), "cat_video");
        assert_eq!(config.match_by_name("archive.tar.gz"), "cat_archive");
        assert_eq!(config.match_by_name("archive.gz"), "cat_archive");
        assert_eq!(config.match_by_name("notes.xyz"), "");
        assert_eq!(config.match_by_name("README"), "");
        assert_eq!(config.match_by_name(".bashrc"), "");
        assert_eq!(config.match_by_name("dir/sub/file.FLAC"), "cat_audio");
    }

    #[test]
    fn output_folder_of_matches_upstream_add_cases() {
        let default = "/tmp/downloads";
        let mut config = CategoryConfig::default();
        // 未开关分类：保持目录不变。
        let (category, folder) = config.output_folder_of("movie.mp4", default, default, None);
        assert_eq!(category, "");
        assert_eq!(folder, default);
        config.is_category_enabled = true;
        // 默认目录 → 分类子目录。
        let (category, folder) = config.output_folder_of("movie.mp4", default, default, None);
        assert_eq!(category, "cat_video");
        assert_eq!(folder, "/tmp/downloads/Video");
        // 用户自定义目录保持不变。
        let (category, folder) = config.output_folder_of("movie.mp4", "/tmp/custom", default, None);
        assert_eq!(category, "cat_video");
        assert_eq!(folder, "/tmp/custom");
        // 未知扩展名：分类为空，目录保持默认。
        let (category, folder) = config.output_folder_of("notes.xyz", default, default, None);
        assert_eq!(category, "");
        assert_eq!(folder, default);
        // 用户选定的分类优先。
        let (category, folder) =
            config.output_folder_of("notes.xyz", default, default, Some("cat_video"));
        assert_eq!(category, "cat_video");
        assert_eq!(folder, "/tmp/downloads/Video");
    }

    #[test]
    fn parse_config_validates_list_and_persists() {
        let parsed = parse_category_config_json(
            r#"{"isCategoryEnabled":true,"categories":[{"name":"视频","extensions":["mp4"],"folder":"{default}/Video"}]}"#,
        )
        .unwrap();
        assert!(parsed.is_category_enabled);
        assert_eq!(parsed.categories.len(), 1);
        assert_eq!(parsed.categories[0].extensions, vec!["mp4"]);
        // 非全合法条目按 CategoryListValidator 回落默认 8 组。
        let invalid = parse_category_config_json(
            r#"{"isCategoryEnabled":false,"categories":[{"name":"ok"},{"extensions":["mp4"]}]}"#,
        )
        .unwrap();
        assert_eq!(invalid.categories.len(), 8);

        let dir = std::env::temp_dir().join(format!(
            "qwget-category-{}-{}",
            std::process::id(),
            CATEGORY_SEQ.fetch_add(1, Ordering::SeqCst)
        ));
        let path = dir.join("ghost_category_config.json");
        write_category_config_file(&path, &parsed).unwrap();
        assert_eq!(read_category_config_file(&path), parsed);
        std::fs::write(&path, b"{broken").unwrap();
        assert_eq!(read_category_config_file(&path), CategoryConfig::default());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn category_mutations_and_reorder() {
        let mut config = CategoryConfig::default();
        let custom = Category::from_value(&json!({
            "categoryId": "cat_custom",
            "name": "电子书",
            "extensions": ["epub"],
            "folder": "{default}/Books"
        }))
        .unwrap();
        config.add_category(custom.clone());
        assert!(config.update_category(Category {
            name: "电子书2".into(),
            ..custom.clone()
        }));
        assert_eq!(config.category_by_id("cat_custom").unwrap().name, "电子书2");
        let ids: Vec<String> = config
            .categories
            .iter()
            .rev()
            .map(|category| category.category_id.clone())
            .collect();
        config.reorder(&ids);
        assert_eq!(config.categories[0].category_id, "cat_custom");
        // 缺少 id 时 reorder 不生效。
        let before = config.categories.clone();
        config.reorder(&["cat_custom".to_string()]);
        assert_eq!(config.categories, before);
        assert!(config.remove_category("cat_custom"));
        assert!(!config.remove_category("cat_custom"));
        config.reset();
        assert_eq!(config.categories, default_categories());
    }
}
