//! 上游 `features/m3u8_pack/config.py` 的逐行移植（配置项与 N_m3u8DL-RE 运行时路径）。
//!
//! Qt 设置卡片不在此模块，只保留配置值、默认值、合法性约束与二进制运行时解析。

use std::path::{Path, PathBuf};

use super::task::TaskError;

pub const M3U8_REPO: &str = "nilaoda/N_m3u8DL-RE";
pub const M3U8_MIRROR_REPO: &str = "XiaoYouChR/N_m3u8DL-RE-mirror";
pub const M3U8_BINARY_NAME: &str = "N_m3u8DL-RE";
pub const M3U8_OUTPUT_FORMATS: &[&str] = &["mp4", "mkv"];
pub const M3U8_SUBTITLE_FORMATS: &[&str] = &["SRT", "VTT"];
pub const M3U8_AUDIO_SELECTIONS: &[&str] = &["all", "best"];
pub const M3U8_DECRYPTION_ENGINES: &[&str] = &["FFmpeg", "MP4Decrypt", "Shaka Packager"];

/// 对应 `config.py::M3U8Config` 的全部配置项与默认值。
#[derive(Clone, Debug, PartialEq)]
pub struct M3U8Config {
    pub install_folder: PathBuf,
    pub associate_file_types: bool,
    pub output_format: String,
    pub subtitle_format: String,
    pub default_audio_selection: String,
    pub subtitle_languages: String,
    pub ad_keyword: String,
    pub should_omit_date_info: bool,
    pub should_allow_hls_multi_ext_map: bool,
    pub thread_count: i64,
    pub retry_count: i64,
    pub request_timeout: i64,
    pub should_concurrent_download: bool,
    pub should_check_segments_count: bool,
    pub should_append_url_params: bool,
    pub decryption_engine: String,
    pub decryption_binary_path: PathBuf,
    pub decryption_key_file: PathBuf,
    pub should_use_mp4_real_time_decryption: bool,
    pub live_wait_time: i64,
    pub live_take_count: i64,
}

impl Default for M3U8Config {
    fn default() -> Self {
        Self {
            install_folder: default_install_folder(),
            associate_file_types: false,
            output_format: "mp4".to_string(),
            subtitle_format: "SRT".to_string(),
            default_audio_selection: "all".to_string(),
            subtitle_languages: String::new(),
            ad_keyword: String::new(),
            should_omit_date_info: false,
            should_allow_hls_multi_ext_map: false,
            thread_count: 8,
            retry_count: 3,
            request_timeout: 100,
            should_concurrent_download: true,
            should_check_segments_count: true,
            should_append_url_params: false,
            decryption_engine: "FFmpeg".to_string(),
            decryption_binary_path: PathBuf::new(),
            decryption_key_file: PathBuf::new(),
            should_use_mp4_real_time_decryption: false,
            live_wait_time: 0,
            live_take_count: 0,
        }
    }
}

fn default_install_folder() -> PathBuf {
    let base = dirs::data_local_dir()
        .or_else(dirs::config_dir)
        .unwrap_or_else(|| PathBuf::from("."));
    base.join("GhostDownloader").join("M3U8DL")
}

fn clamp_value(value: i64, min: i64, max: i64) -> i64 {
    value.clamp(min, max)
}

fn pick_option(value: &str, allowed: &[&str], fallback: &str) -> String {
    if allowed.contains(&value) {
        value.to_string()
    } else {
        fallback.to_string()
    }
}

impl M3U8Config {
    /// 按上游 `OptionsValidator`/`RangeValidator` 约束归一化配置值。
    pub fn normalized(mut self) -> Self {
        self.output_format = pick_option(&self.output_format, M3U8_OUTPUT_FORMATS, "mp4");
        self.subtitle_format = pick_option(&self.subtitle_format, M3U8_SUBTITLE_FORMATS, "SRT");
        self.default_audio_selection =
            pick_option(&self.default_audio_selection, M3U8_AUDIO_SELECTIONS, "all");
        self.decryption_engine =
            pick_option(&self.decryption_engine, M3U8_DECRYPTION_ENGINES, "FFmpeg");
        self.thread_count = clamp_value(self.thread_count, 1, 64);
        self.retry_count = clamp_value(self.retry_count, 0, 20);
        self.request_timeout = clamp_value(self.request_timeout, 5, 600);
        self.live_wait_time = clamp_value(self.live_wait_time, 0, 100_000);
        self.live_take_count = clamp_value(self.live_take_count, 0, 1000);
        self
    }

    pub fn is_ffmpeg_decryption(&self) -> bool {
        self.decryption_engine == "FFmpeg"
    }

    pub fn decryption_engine_flag(&self) -> &'static str {
        match self.decryption_engine.as_str() {
            "MP4Decrypt" => "MP4DECRYPT",
            "Shaka Packager" => "SHAKA_PACKAGER",
            _ => "FFMPEG",
        }
    }
}

/// 对应 `config.py::M3U8Runtime`。
#[derive(Clone, Debug)]
pub struct M3U8Runtime {
    pub install_folder: PathBuf,
    /// 测试/设置覆盖：`Some("")` 表示明确视为未安装。
    pub path_override: Option<String>,
}

impl Default for M3U8Runtime {
    fn default() -> Self {
        Self {
            install_folder: default_install_folder(),
            path_override: None,
        }
    }
}

impl M3U8Runtime {
    pub fn new(install_folder: impl Into<PathBuf>) -> Self {
        Self {
            install_folder: install_folder.into(),
            path_override: None,
        }
    }

    pub fn with_path(mut self, path: impl Into<String>) -> Self {
        self.path_override = Some(path.into());
        self
    }

    /// 对应 `M3U8Runtime.path()`：Android 查 `libnm3u8dlre.so`，其余先查安装目录再查 PATH。
    pub fn path(&self) -> String {
        if let Some(value) = &self.path_override {
            return value.clone();
        }
        if cfg!(target_os = "android") {
            let binary = self.install_folder.join("libnm3u8dlre.so");
            return if binary.exists() {
                binary.to_string_lossy().into_owned()
            } else {
                String::new()
            };
        }
        find_executable(&self.install_folder, M3U8_BINARY_NAME)
    }

    pub fn installed_paths(&self) -> Vec<PathBuf> {
        let suffix = if cfg!(windows) { ".exe" } else { "" };
        vec![self
            .install_folder
            .join(format!("{M3U8_BINARY_NAME}{suffix}"))]
    }

    /// 对应 `M3U8Runtime.install()` 的平台目标与资产后缀选择。
    pub fn asset_target(&self) -> Result<String, TaskError> {
        let platform = if cfg!(windows) {
            "win"
        } else if cfg!(target_os = "macos") {
            "osx"
        } else if cfg!(target_os = "linux") {
            "linux"
        } else {
            return Err(
                TaskError::new("当前平台暂不支持一键安装 N_m3u8DL-RE: {platform}")
                    .with_param("platform", std::env::consts::OS),
            );
        };
        let arch = if cfg!(target_arch = "aarch64") {
            "arm64"
        } else {
            "x64"
        };
        Ok(format!("{platform}-{arch}"))
    }

    pub fn archive_extension(&self) -> &'static str {
        if cfg!(windows) {
            ".zip"
        } else {
            ".tar.gz"
        }
    }

    /// 从 release 资产文件名里挑出与当前目标匹配且后缀正确的安装包。
    pub fn select_asset<'a>(&self, asset_names: &'a [String]) -> Result<&'a str, TaskError> {
        let target = self.asset_target()?;
        let extension = self.archive_extension();
        if let Some(name) = asset_names
            .iter()
            .find(|name| name.contains(&target) && name.ends_with(extension))
        {
            return Ok(name.as_str());
        }
        Err(TaskError::new("未找到适配 {target} 的 N_m3u8DL-RE 安装包")
            .with_param("target", target))
    }
}

fn find_executable(install_folder: &Path, name: &str) -> String {
    let exe_name = if cfg!(windows) {
        format!("{name}.exe")
    } else {
        name.to_string()
    };
    let candidate = install_folder.join(&exe_name);
    if candidate.is_file() {
        return candidate.to_string_lossy().into_owned();
    }
    if let Some(paths) = std::env::var_os("PATH") {
        for folder in std::env::split_paths(&paths) {
            let candidate = folder.join(&exe_name);
            if candidate.is_file() {
                return candidate.to_string_lossy().into_owned();
            }
        }
    }
    String::new()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn defaults_and_normalization_match_upstream() {
        let config = M3U8Config::default();
        assert_eq!(config.output_format, "mp4");
        assert_eq!(config.subtitle_format, "SRT");
        assert_eq!(config.default_audio_selection, "all");
        assert_eq!(config.thread_count, 8);
        assert_eq!(config.retry_count, 3);
        assert_eq!(config.request_timeout, 100);
        assert_eq!(config.decryption_engine, "FFmpeg");
        assert_eq!(config.decryption_engine_flag(), "FFMPEG");
        assert!(config.should_concurrent_download);
        assert!(config.should_check_segments_count);
        assert!(!config.should_append_url_params);
        assert!(!config.should_use_mp4_real_time_decryption);

        let fixed = M3U8Config {
            output_format: "webm".to_string(),
            subtitle_format: "ASS".to_string(),
            default_audio_selection: "none".to_string(),
            decryption_engine: "Widevine".to_string(),
            thread_count: 0,
            retry_count: 99,
            request_timeout: 1,
            live_wait_time: -5,
            live_take_count: 5000,
            ..Default::default()
        }
        .normalized();
        assert_eq!(fixed.output_format, "mp4");
        assert_eq!(fixed.subtitle_format, "SRT");
        assert_eq!(fixed.default_audio_selection, "all");
        assert_eq!(fixed.decryption_engine, "FFmpeg");
        assert_eq!(fixed.thread_count, 1);
        assert_eq!(fixed.retry_count, 20);
        assert_eq!(fixed.request_timeout, 5);
        assert_eq!(fixed.live_wait_time, 0);
        assert_eq!(fixed.live_take_count, 1000);

        let engine = M3U8Config {
            decryption_engine: "Shaka Packager".to_string(),
            ..Default::default()
        }
        .normalized();
        assert_eq!(engine.decryption_engine_flag(), "SHAKA_PACKAGER");
    }

    #[test]
    fn runtime_path_override_and_asset_selection() {
        let runtime = M3U8Runtime::new("/tmp/no-such-m3u8").with_path("/opt/N_m3u8DL-RE");
        assert_eq!(runtime.path(), "/opt/N_m3u8DL-RE");
        assert!(runtime.installed_paths()[0].starts_with("/tmp/no-such-m3u8"));
        let target = runtime.asset_target().unwrap();
        let extension = runtime.archive_extension();
        let names = vec![
            "other-os-x64.tar.gz".to_string(),
            format!("N_m3u8DL-RE_{target}_v0.6.0{extension}"),
            format!("N_m3u8DL-RE_{target}_debug.zip"),
        ];
        assert_eq!(
            runtime.select_asset(&names).unwrap(),
            format!("N_m3u8DL-RE_{target}_v0.6.0{extension}")
        );
        let error = runtime.select_asset(&["nope".to_string()]).unwrap_err();
        assert!(error.to_string().contains(&target));
    }
}
