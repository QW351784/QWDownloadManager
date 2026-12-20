//! 逐行移植自 Ghost Downloader 3 `features/bili_pack/config.py`：
//! `BilibiliConfig` 默认值、选项校验器与持久化（`ghost_bili_config.json`），
//! 以及选项值/文案常量。账号登录与 WBI 签名仍留在上游 `account.py`。
//!
//! 上游：https://github.com/XiaoYouChR/Ghost-Downloader-3 （GPL-3.0）
//! 与本体一致按 AGPL-3.0-or-later 兼容方式移植，保留上游版权。

use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};

use serde::{Deserialize, Serialize};

/// 对应上游 `config.py::QUALITY_VALUES`。
pub const QUALITY_VALUES: &[i64] = &[16, 32, 64, 74, 80, 112, 116, 120, 125, 126, 127];
/// 对应上游 `config.py::QUALITY_LABELS`（`"杜比视界"` 对应 `N("BilibiliConfig", "杜比视界")`）。
pub const QUALITY_LABELS: &[&str] = &[
    "360P",
    "480P",
    "720P",
    "720P60",
    "1080P",
    "1080P+",
    "1080P60",
    "4K",
    "HDR",
    "杜比视界",
    "8K",
];
/// 对应上游 `config.py::AUDIO_QUALITY_VALUES`。
pub const AUDIO_QUALITY_VALUES: &[i64] = &[30216, 30232, 30280, 30250, 30251];
/// 对应上游 `config.py::AUDIO_QUALITY_LABELS`。
pub const AUDIO_QUALITY_LABELS: &[&str] = &["64K", "132K", "192K", "杜比全景声", "Hi-Res"];
/// 对应上游 `config.py::defaultDanmaku` 的 `OptionsValidator` 合法值。
pub const DANMAKU_VALUES: &[&str] = &["none", "ass", "xml"];
/// 对应上游 `config.py::defaultDanmaku` 设置页文案（不下载 / ASS / XML）。
pub const DANMAKU_LABELS: &[(&str, &str)] = &[("none", "不下载"), ("ass", "ASS"), ("xml", "XML")];
/// 对应上游 `config.py::alternativeQuality` 的 `OptionsValidator` 合法值。
pub const ALTERNATIVE_QUALITY_VALUES: &[&str] = &["max", "min"];
/// 对应上游 `config.py::alternativeQuality` 设置页文案（选择最高 / 选择最低）。
pub const ALTERNATIVE_QUALITY_LABELS: &[(&str, &str)] = &[("max", "选择最高"), ("min", "选择最低")];

pub const DEFAULT_QUALITY: i64 = 80;
pub const DEFAULT_AUDIO_QUALITY: i64 = 30280;
pub const DEFAULT_DANMAKU: &str = "none";
pub const DEFAULT_ALTERNATIVE_QUALITY: &str = "max";

/// 对应上游 `config.py::BilibiliConfig` 的配置字段（camelCase JSON，缺省字段走默认）。
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct BiliConfig {
    /// `userCookie`，上游默认空字符串。
    pub user_cookie: String,
    /// `defaultQuality`，上游默认 80（1080P）。
    pub default_quality: i64,
    /// `defaultAudioQuality`，上游默认 30280（192K）。
    pub default_audio_quality: i64,
    /// `defaultDanmaku`，上游默认 `none`。
    pub default_danmaku: String,
    /// `alternativeQuality`，上游默认 `max`。
    pub alternative_quality: String,
}

impl Default for BiliConfig {
    fn default() -> Self {
        Self {
            user_cookie: String::new(),
            default_quality: DEFAULT_QUALITY,
            default_audio_quality: DEFAULT_AUDIO_QUALITY,
            default_danmaku: DEFAULT_DANMAKU.to_string(),
            alternative_quality: DEFAULT_ALTERNATIVE_QUALITY.to_string(),
        }
    }
}

impl BiliConfig {
    /// 对应上游 `OptionsValidator`：非法选项回落默认值（不改动类型合法的其他字段）。
    pub fn normalized(&self) -> Self {
        let default = Self::default();
        Self {
            user_cookie: self.user_cookie.clone(),
            default_quality: if QUALITY_VALUES.contains(&self.default_quality) {
                self.default_quality
            } else {
                default.default_quality
            },
            default_audio_quality: if AUDIO_QUALITY_VALUES.contains(&self.default_audio_quality) {
                self.default_audio_quality
            } else {
                default.default_audio_quality
            },
            default_danmaku: if DANMAKU_VALUES.contains(&self.default_danmaku.as_str()) {
                self.default_danmaku.clone()
            } else {
                default.default_danmaku
            },
            alternative_quality: if ALTERNATIVE_QUALITY_VALUES
                .contains(&self.alternative_quality.as_str())
            {
                self.alternative_quality.clone()
            } else {
                default.alternative_quality
            },
        }
    }

    pub fn quality_label(&self) -> &'static str {
        QUALITY_VALUES
            .iter()
            .position(|value| *value == self.default_quality)
            .map(|index| QUALITY_LABELS[index])
            .unwrap_or("")
    }

    pub fn audio_quality_label(&self) -> &'static str {
        AUDIO_QUALITY_VALUES
            .iter()
            .position(|value| *value == self.default_audio_quality)
            .map(|index| AUDIO_QUALITY_LABELS[index])
            .unwrap_or("")
    }

    /// 默认弹幕格式在下载层使用的空/格式字符串（对应上游 `defaultDanmaku` 的 `none` → `""`）。
    pub fn danmaku_format(&self) -> &'static str {
        match self.default_danmaku.as_str() {
            "ass" => "ass",
            "xml" => "xml",
            _ => "",
        }
    }
}

pub fn parse_bili_config_json(text: &str) -> Result<BiliConfig, serde_json::Error> {
    serde_json::from_str::<BiliConfig>(text).map(|config| config.normalized())
}

pub fn bili_config_to_json(config: &BiliConfig) -> String {
    serde_json::to_string(&config.normalized()).unwrap_or_else(|_| "{}".to_string())
}

pub fn read_bili_config_file(path: &Path) -> BiliConfig {
    std::fs::read_to_string(path)
        .ok()
        .and_then(|text| parse_bili_config_json(&text).ok())
        .unwrap_or_default()
}

/// 原子写回配置；Windows 上 rename 不能覆盖已有文件，先删旧文件再换入。
pub fn write_bili_config_file(path: &Path, config: &BiliConfig) -> std::io::Result<()> {
    if let Some(parent) = path.parent() {
        if !parent.as_os_str().is_empty() {
            std::fs::create_dir_all(parent)?;
        }
    }
    let temp = path.with_extension("json.tmp");
    std::fs::write(&temp, bili_config_to_json(config))?;
    if path.exists() {
        let _ = std::fs::remove_file(path);
    }
    std::fs::rename(&temp, path)
}

static BILI_CONFIG_PATH: OnceLock<Mutex<Option<PathBuf>>> = OnceLock::new();
static BILI_CONFIG: OnceLock<Mutex<BiliConfig>> = OnceLock::new();

fn bili_config_path_slot() -> &'static Mutex<Option<PathBuf>> {
    BILI_CONFIG_PATH.get_or_init(|| Mutex::new(None))
}

fn bili_config_slot() -> &'static Mutex<BiliConfig> {
    BILI_CONFIG.get_or_init(|| Mutex::new(BiliConfig::default()))
}

/// 由 `qw_init` 在数据库旁初始化配置存储路径，并立即加载已有设置。
pub fn set_bili_config_store_path(path: PathBuf) {
    let loaded = read_bili_config_file(&path);
    if let Ok(mut slot) = bili_config_slot().lock() {
        *slot = loaded;
    }
    if let Ok(mut slot) = bili_config_path_slot().lock() {
        *slot = Some(path);
    }
}

pub fn current_bili_config() -> BiliConfig {
    bili_config_slot()
        .lock()
        .map(|value| value.normalized())
        .unwrap_or_default()
}

pub fn update_bili_config(config: BiliConfig) -> Result<BiliConfig, String> {
    let normalized = config.normalized();
    let path = bili_config_path_slot()
        .lock()
        .ok()
        .and_then(|slot| slot.clone());
    if let Some(path) = path {
        write_bili_config_file(&path, &normalized).map_err(|error| error.to_string())?;
    }
    if let Ok(mut slot) = bili_config_slot().lock() {
        *slot = normalized.clone();
    }
    Ok(normalized)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn defaults_match_upstream_values() {
        let config = BiliConfig::default();
        assert_eq!(config.user_cookie, "");
        assert_eq!(config.default_quality, 80);
        assert_eq!(config.default_audio_quality, 30280);
        assert_eq!(config.default_danmaku, "none");
        assert_eq!(config.alternative_quality, "max");
        assert_eq!(config.quality_label(), "1080P");
        assert_eq!(config.audio_quality_label(), "192K");
        assert_eq!(config.danmaku_format(), "");
        assert_eq!(QUALITY_VALUES.len(), QUALITY_LABELS.len());
        assert_eq!(AUDIO_QUALITY_VALUES.len(), AUDIO_QUALITY_LABELS.len());
    }

    #[test]
    fn invalid_option_values_fall_back_to_defaults() {
        let parsed = parse_bili_config_json(
            r#"{"userCookie":"SESSDATA=1","defaultQuality":999,"defaultAudioQuality":1,"defaultDanmaku":"srt","alternativeQuality":"best"}"#,
        )
        .unwrap();
        assert_eq!(parsed.user_cookie, "SESSDATA=1");
        assert_eq!(parsed.default_quality, 80);
        assert_eq!(parsed.default_audio_quality, 30280);
        assert_eq!(parsed.default_danmaku, "none");
        assert_eq!(parsed.alternative_quality, "max");

        let parsed = parse_bili_config_json(
            r#"{"defaultQuality":126,"defaultAudioQuality":30250,"defaultDanmaku":"ass","alternativeQuality":"min"}"#,
        )
        .unwrap();
        assert_eq!(parsed.default_quality, 126);
        assert_eq!(parsed.quality_label(), "杜比视界");
        assert_eq!(parsed.default_audio_quality, 30250);
        assert_eq!(parsed.audio_quality_label(), "杜比全景声");
        assert_eq!(parsed.default_danmaku, "ass");
        assert_eq!(parsed.danmaku_format(), "ass");
        assert_eq!(parsed.alternative_quality, "min");
    }

    #[test]
    fn config_roundtrip_and_persistence() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("ghost_bili_config.json");
        let config = BiliConfig {
            user_cookie: "buvid3=abc".to_string(),
            default_quality: 120,
            default_audio_quality: 30251,
            default_danmaku: "xml".to_string(),
            alternative_quality: "min".to_string(),
        };
        write_bili_config_file(&path, &config).unwrap();
        assert_eq!(read_bili_config_file(&path), config);
        assert_eq!(
            parse_bili_config_json(&bili_config_to_json(&config)).unwrap(),
            config
        );
        // 损坏文件回落默认值。
        std::fs::write(&path, "{broken").unwrap();
        assert_eq!(read_bili_config_file(&path), BiliConfig::default());
    }
}
