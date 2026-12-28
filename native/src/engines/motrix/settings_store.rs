//! Motrix 设置持久化（对应上游 `EngineSettings` 的 JSON 读写外壳）。
//!
//! 上游：agalwood/Motrix（MIT License，Copyright (c) 2018-present Dr_rOot）。

use crate::engines::motrix::config_builder::EngineSettings;
use serde_json::Value;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};

static STORE_PATH: OnceLock<Mutex<Option<PathBuf>>> = OnceLock::new();

fn store_path_cell() -> &'static Mutex<Option<PathBuf>> {
    STORE_PATH.get_or_init(|| Mutex::new(None))
}

pub fn set_motrix_settings_store_path(path: PathBuf) {
    if let Ok(mut guard) = store_path_cell().lock() {
        *guard = Some(path);
    }
}

pub fn motrix_settings_store_path() -> PathBuf {
    if let Ok(guard) = store_path_cell().lock() {
        if let Some(path) = guard.as_ref() {
            return path.clone();
        }
    }
    PathBuf::from("motrix_settings.json")
}

pub fn validate_motrix_settings(settings: &EngineSettings) -> Result<(), String> {
    if settings.rpc_port == 0 {
        return Err("RPC 端口必须在 1-65535 之间".into());
    }
    if settings.listen_port == 0 {
        return Err("BT 监听端口必须在 1-65535 之间".into());
    }
    if settings.rpc_secret.contains(['\r', '\n']) {
        return Err("RPC 密钥不能包含换行".into());
    }
    if settings.max_concurrent_downloads == 0 {
        return Err("最大并发下载数必须大于 0".into());
    }
    if settings.max_connection_per_server == 0 {
        return Err("每服务器最大连接数必须大于 0".into());
    }
    if settings.split == 0 {
        return Err("单任务最大分片数必须大于 0".into());
    }
    if settings.min_split_size == 0 || settings.min_split_size > 1_073_741_824 {
        return Err("最小分片大小必须在 1-1073741824 字节之间".into());
    }
    if !matches!(
        settings.performance_profile.as_str(),
        "auto" | "balanced" | "performance" | "low-memory"
    ) {
        return Err("性能配置必须为 auto/balanced/performance/low-memory".into());
    }
    if settings.bt_max_peers == 0 {
        return Err("BT 最大连接数必须大于 0".into());
    }
    if !settings.seed_ratio.is_finite() || settings.seed_ratio < 0.0 {
        return Err("做种比率必须为非负数".into());
    }
    if settings.seed_time < 0 {
        return Err("做种时间必须为非负数".into());
    }
    Ok(())
}

pub fn load_motrix_settings() -> EngineSettings {
    let path = motrix_settings_store_path();
    let Ok(text) = std::fs::read_to_string(&path) else {
        return EngineSettings::default();
    };
    serde_json::from_str::<EngineSettings>(&text).unwrap_or_default()
}

pub fn save_motrix_settings(settings: &EngineSettings) -> Result<(), String> {
    validate_motrix_settings(settings)?;
    let path = motrix_settings_store_path();
    write_settings_at(&path, settings)
}

/// 把部分更新合并进当前设置；未知键忽略，类型错误报错。
pub fn apply_motrix_settings_patch(patch: &Value) -> Result<EngineSettings, String> {
    let object = patch
        .as_object()
        .ok_or_else(|| "Motrix 设置格式错误".to_string())?;
    let mut current = serde_json::to_value(load_motrix_settings()).map_err(|e| e.to_string())?;
    if let Some(current_object) = current.as_object_mut() {
        for (key, value) in object {
            current_object.insert(key.clone(), value.clone());
        }
    }
    let settings: EngineSettings =
        serde_json::from_value(current).map_err(|e| format!("Motrix 设置格式错误：{e}"))?;
    validate_motrix_settings(&settings)?;
    Ok(settings)
}

fn write_settings_at(path: &Path, settings: &EngineSettings) -> Result<(), String> {
    if let Some(parent) = path.parent() {
        if !parent.as_os_str().is_empty() {
            std::fs::create_dir_all(parent).map_err(|e| e.to_string())?;
        }
    }
    let contents = serde_json::to_string_pretty(settings).map_err(|e| e.to_string())?;
    let temp = PathBuf::from(format!("{}.tmp-{}", path.display(), std::process::id()));
    std::fs::write(&temp, contents).map_err(|e| e.to_string())?;
    if let Err(error) = std::fs::rename(&temp, path) {
        let _ = std::fs::remove_file(&temp);
        return Err(error.to_string());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn validates_and_merges_defaults() {
        let settings = EngineSettings::default();
        assert!(validate_motrix_settings(&settings).is_ok());
        let patch = serde_json::json!({"rpcPort": 16801, "split": 32});
        let merged = apply_motrix_settings_patch(&patch).unwrap();
        assert_eq!(merged.rpc_port, 16801);
        assert_eq!(merged.split, 32);
        assert_eq!(merged.max_concurrent_downloads, 10);
        let mut bad = settings.clone();
        bad.rpc_port = 0;
        assert!(validate_motrix_settings(&bad).is_err());
        let mut bad = settings.clone();
        bad.performance_profile = "turbo".into();
        assert!(validate_motrix_settings(&bad).is_err());
        let mut bad = settings;
        bad.rpc_secret = "a\nb".into();
        assert!(validate_motrix_settings(&bad).is_err());
    }

    #[test]
    fn saves_and_loads_atomic_json() {
        let dir = std::env::temp_dir().join(format!("qw-motrix-settings-{}", std::process::id()));
        let path = dir.join("motrix_settings.json");
        let mut settings = EngineSettings::default();
        settings.rpc_port = 17888;
        settings.split = 24;
        write_settings_at(&path, &settings).unwrap();
        let text = std::fs::read_to_string(&path).unwrap();
        let loaded: EngineSettings = serde_json::from_str(&text).unwrap();
        assert_eq!(loaded.rpc_port, 17888);
        assert_eq!(loaded.split, 24);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
