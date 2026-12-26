//! 逐行移植自 JDownloader 2 `src/org/jdownloader/controlling/ffmpeg/FFmpegSetup.java`：
//! `BinayPathValidator` 二进制路径校验与 Linux/macOS 默认 ffmpeg/ffprobe 路径工厂。
//! 上游 Copyright (C) 2009 JD-Team support@jdownloader.org（GPL-3.0，按 AGPL-3.0-or-later 兼容移植）。
//! 配置结构 `FfmpegSetupConfig` 对齐 `FFmpegSetup` 的 JsonConfig 键（camelCase、默认命令数组、
//! 二进制路径 Validator、空/缺失字段回退默认值）；命令数组运行期使用由 `to_commands` 转出。
//! 已补 `AbstractFFmpegBinary.getFullPath` 的路径校验/相对路径解析/Unix 可执行位修复与 canonicalize
//! （`resolve_binary_full_path`，`Ffmpeg`/`Ffprobe` 提供 `resolve_full_path`）。
//! 未移植：`FFmpegBinaryValueEditor` GUI 编辑器、JsonConfig 文件锁/热监听与事件广播。

use std::collections::HashMap;
use std::fmt;
use std::path::Path;

use serde::{Deserialize, Serialize};

use super::ffmpeg::{
    FfmpegCommands, DEFAULT_DASH2_AAC_COMMAND, DEFAULT_DASH2_M4A_COMMAND,
    DEFAULT_DASH2_OGG_AUDIO_COMMAND, DEFAULT_DASH2_OPUS_AUDIO_COMMAND, DEFAULT_DEMUX2_AAC_COMMAND,
    DEFAULT_DEMUX2_M4A_COMMAND, DEFAULT_DEMUX2_MP3_COMMAND, DEFAULT_DEMUX_AND_CONVERT2_OGG_COMMAND,
    DEFAULT_DEMUX_GENERIC_COMMAND, DEFAULT_MUX_TO_MKV_COMMAND, DEFAULT_MUX_TO_MP4_COMMAND,
    DEFAULT_MUX_TO_WEBM_COMMAND,
};

/// Linux/macOS 默认候选目录顺序与上游 `DefaultFFMpegBinary`/`DefaultFFProbeBinary` 一致。
pub const DEFAULT_BINARY_DIRS: &[&str] = &["/usr/bin/", "/usr/local/bin/"];
pub const DEFAULT_FFMPEG_BINARY_NAME: &str = "ffmpeg";
pub const DEFAULT_FFPROBE_BINARY_NAME: &str = "ffprobe";

/// 对应 `FFmpegSetup.BinayPathValidator` 抛出的 `ValidationException`。
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum FfmpegSetupError {
    Missing(Box<str>),
    NotAFile(Box<str>),
    NotExecutable(Box<str>),
}

impl FfmpegSetupError {
    pub fn binary_path(&self) -> &str {
        match self {
            Self::Missing(path) | Self::NotAFile(path) | Self::NotExecutable(path) => path,
        }
    }
}

impl fmt::Display for FfmpegSetupError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Missing(path) => write!(f, "Binary '{path}' does not exist!"),
            Self::NotAFile(path) => write!(f, "Binary '{path}' must be a file!"),
            Self::NotExecutable(path) => write!(f, "Binary '{path}' is not executable!"),
        }
    }
}

impl std::error::Error for FfmpegSetupError {}

/// 对应 `BinayPathValidator.validate(KeyHandler<String>, String)`：
/// 空路径跳过校验；不存在/目录/Unix 不可执行/Windows 非 `.exe` 分别报错。
pub fn validate_binary_path(binary_path: &str) -> Result<(), FfmpegSetupError> {
    if binary_path.is_empty() {
        return Ok(());
    }
    let file = Path::new(binary_path);
    if !file.exists() {
        return Err(FfmpegSetupError::Missing(binary_path.into()));
    }
    if file.is_dir() {
        return Err(FfmpegSetupError::NotAFile(binary_path.into()));
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let executable = std::fs::metadata(file)
            .map(|meta| meta.permissions().mode() & 0o111 != 0)
            .unwrap_or(false);
        if !executable {
            return Err(FfmpegSetupError::NotExecutable(binary_path.into()));
        }
    }
    #[cfg(windows)]
    {
        let name = file
            .file_name()
            .and_then(|value| value.to_str())
            .unwrap_or_default();
        if !name.to_ascii_lowercase().ends_with(".exe") {
            return Err(FfmpegSetupError::NotExecutable(binary_path.into()));
        }
    }
    Ok(())
}

/// 对应 `DefaultFFMpegBinary.getDefaultValue`/`DefaultFFProbeBinary.getDefaultValue`：
/// 仅 Linux 与 macOS 在 `/usr/bin/`、`/usr/local/bin/` 依次校验并返回首个可执行文件；
/// Windows 与其他平台返回 `None`。
pub fn default_binary_path(binary: &str) -> Option<String> {
    if cfg!(target_os = "linux") || cfg!(target_os = "macos") {
        default_binary_path_in(binary, DEFAULT_BINARY_DIRS, validate_binary_path)
    } else {
        None
    }
}

/// 测试与跨平台调用可注入目录/校验器的等价实现：`dir + binary` 直接拼接，
/// 校验失败继续下一个候选。
pub fn default_binary_path_in<F>(binary: &str, dirs: &[&str], mut validator: F) -> Option<String>
where
    F: FnMut(&str) -> Result<(), FfmpegSetupError>,
{
    for dir in dirs {
        let candidate = format!("{dir}{binary}");
        if validator(&candidate).is_ok() {
            return Some(candidate);
        }
    }
    None
}

pub fn default_ffmpeg_binary_path() -> Option<String> {
    default_binary_path(DEFAULT_FFMPEG_BINARY_NAME)
}

pub fn default_ffprobe_binary_path() -> Option<String> {
    default_binary_path(DEFAULT_FFPROBE_BINARY_NAME)
}

/// 对应 `FFmpegSetup.setBinaryPath`/`setBinaryPathProbe` 的校验入口（上游先校验再落配置）。
pub fn set_binary_path(
    current: Option<String>,
    binary_path: &str,
) -> Result<Option<String>, FfmpegSetupError> {
    validate_binary_path(binary_path)?;
    Ok(if binary_path.is_empty() {
        None
    } else {
        Some(binary_path.to_string())
    })
}

fn command_defaults(items: &[&str]) -> Vec<String> {
    items.iter().map(|value| (*value).to_string()).collect()
}

/// 对应 `FFmpegSetup` JsonConfig 配置对象：`binaryPath`、`binaryPathProbe`、全部默认命令数组
/// 与 `extensionToFormatMap`。字段名按 JavaBeans `Introspector.decapitalize` 转为 camelCase。
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct FfmpegSetupConfig {
    /// 对应 `getBinaryPath()`；缺失/null 时 `get_binary_path()` 走 `DefaultFFMpegBinary`。
    pub binary_path: Option<String>,
    /// 对应 `getBinaryPathProbe()`；缺失/null 时 `get_binary_path_probe()` 走 `DefaultFFProbeBinary`。
    pub binary_path_probe: Option<String>,
    pub mux_to_mp4_command: Vec<String>,
    pub mux_to_mkv_command: Vec<String>,
    pub dash2_m4a_command: Vec<String>,
    pub dash2_aac_command: Vec<String>,
    pub demux2_aac_command: Vec<String>,
    pub demux2_m4a_command: Vec<String>,
    pub demux2_mp3_command: Vec<String>,
    pub demux_and_convert2_ogg: Vec<String>,
    pub demux_generic_command: Vec<String>,
    pub mux_to_webm_command: Vec<String>,
    pub dash2_opus_audio_command: Vec<String>,
    pub dash2_ogg_audio_command: Vec<String>,
    pub extension_to_format_map: HashMap<String, String>,
}

impl Default for FfmpegSetupConfig {
    fn default() -> Self {
        Self {
            binary_path: None,
            binary_path_probe: None,
            mux_to_mp4_command: command_defaults(DEFAULT_MUX_TO_MP4_COMMAND),
            mux_to_mkv_command: command_defaults(DEFAULT_MUX_TO_MKV_COMMAND),
            dash2_m4a_command: command_defaults(DEFAULT_DASH2_M4A_COMMAND),
            dash2_aac_command: command_defaults(DEFAULT_DASH2_AAC_COMMAND),
            demux2_aac_command: command_defaults(DEFAULT_DEMUX2_AAC_COMMAND),
            demux2_m4a_command: command_defaults(DEFAULT_DEMUX2_M4A_COMMAND),
            demux2_mp3_command: command_defaults(DEFAULT_DEMUX2_MP3_COMMAND),
            demux_and_convert2_ogg: command_defaults(DEFAULT_DEMUX_AND_CONVERT2_OGG_COMMAND),
            demux_generic_command: command_defaults(DEFAULT_DEMUX_GENERIC_COMMAND),
            mux_to_webm_command: command_defaults(DEFAULT_MUX_TO_WEBM_COMMAND),
            dash2_opus_audio_command: command_defaults(DEFAULT_DASH2_OPUS_AUDIO_COMMAND),
            dash2_ogg_audio_command: command_defaults(DEFAULT_DASH2_OGG_AUDIO_COMMAND),
            extension_to_format_map: HashMap::new(),
        }
    }
}

impl FfmpegSetupConfig {
    pub fn to_json(&self) -> Result<String, String> {
        serde_json::to_string_pretty(self)
            .map_err(|error| format!("序列化 FFmpegSetup 失败: {error}"))
    }

    pub fn from_json(json: &str) -> Result<Self, String> {
        serde_json::from_str(json).map_err(|error| format!("解析 FFmpegSetup 失败: {error}"))
    }

    /// 对应 `getBinaryPath()`：已配置值优先，否则 `DefaultFFMpegBinary` 默认工厂。
    pub fn get_binary_path(&self) -> Option<String> {
        self.binary_path.clone().or_else(default_ffmpeg_binary_path)
    }

    /// 对应 `getBinaryPathProbe()`：已配置值优先，否则 `DefaultFFProbeBinary` 默认工厂。
    pub fn get_binary_path_probe(&self) -> Option<String> {
        self.binary_path_probe
            .clone()
            .or_else(default_ffprobe_binary_path)
    }

    /// 对应 `setBinaryPath(String)`：先走 `BinayPathValidator`，再落配置；空路径映射 None。
    pub fn set_binary_path(&mut self, binary_path: Option<&str>) -> Result<(), FfmpegSetupError> {
        let validated = set_binary_path(self.binary_path.clone(), binary_path.unwrap_or(""))?;
        self.binary_path = validated;
        Ok(())
    }

    /// 对应 `setBinaryPathProbe(String)`。
    pub fn set_binary_path_probe(
        &mut self,
        binary_path_probe: Option<&str>,
    ) -> Result<(), FfmpegSetupError> {
        let validated = set_binary_path(
            self.binary_path_probe.clone(),
            binary_path_probe.unwrap_or(""),
        )?;
        self.binary_path_probe = validated;
        Ok(())
    }

    /// 把当前配置转换为运行期 `FfmpegCommands`（已配置 binaryPath 或默认工厂结果）。
    pub fn to_commands(&self) -> FfmpegCommands {
        let mut commands = FfmpegCommands::new(self.get_binary_path().unwrap_or_default());
        commands.mux_to_mp4 = self.mux_to_mp4_command.clone();
        commands.mux_to_mkv = self.mux_to_mkv_command.clone();
        commands.mux_to_webm = self.mux_to_webm_command.clone();
        commands.dash2_m4a = self.dash2_m4a_command.clone();
        commands.dash2_aac = self.dash2_aac_command.clone();
        commands.demux2_aac = self.demux2_aac_command.clone();
        commands.demux2_m4a = self.demux2_m4a_command.clone();
        commands.demux2_mp3 = self.demux2_mp3_command.clone();
        commands.demux_and_convert2_ogg = self.demux_and_convert2_ogg.clone();
        commands.demux_generic = self.demux_generic_command.clone();
        commands.dash2_opus_audio = self.dash2_opus_audio_command.clone();
        commands.dash2_ogg_audio = self.dash2_ogg_audio_command.clone();
        commands
    }
}

/// 对应 `AbstractFFmpegBinary.getFullPath()`：空路径/不存在/非文件返回 None；
/// 相对路径先按 `resource_dir`（对应 `Application.getResource`）解析；Unix 无可执行位时
/// 尽力补 owner 可执行位（对应 `File.setExecutable(true)`）；最后返回规范化绝对路径。
pub fn resolve_binary_full_path(binary_path: &str, resource_dir: Option<&Path>) -> Option<String> {
    if binary_path.is_empty() {
        return None;
    }
    let mut file = std::path::PathBuf::from(binary_path);
    if !file.is_absolute() {
        if let Some(resource_dir) = resource_dir {
            file = resource_dir.join(file);
        }
    }
    if !file.is_file() {
        return None;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        if let Ok(metadata) = std::fs::metadata(&file) {
            let mode = metadata.permissions().mode();
            if mode & 0o100 == 0 {
                let _ =
                    std::fs::set_permissions(&file, std::fs::Permissions::from_mode(mode | 0o100));
            }
        }
    }
    std::fs::canonicalize(&file)
        .ok()
        .map(|path| path.to_string_lossy().into_owned())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::time::{SystemTime, UNIX_EPOCH};

    fn temp_dir(tag: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "qw_ffmpeg_setup_{tag}_{}_{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn empty_path_is_valid_and_maps_to_none() {
        assert_eq!(validate_binary_path(""), Ok(()));
        assert_eq!(set_binary_path(None, ""), Ok(None));
        let dir = temp_dir("valid");
        let binary = dir.join(if cfg!(windows) {
            "ffmpeg.exe"
        } else {
            "ffmpeg"
        });
        fs::write(&binary, b"").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&binary, fs::Permissions::from_mode(0o755)).unwrap();
        }
        let binary = binary.to_string_lossy().into_owned();
        assert_eq!(set_binary_path(None, &binary), Ok(Some(binary)));
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn validator_matches_upstream_error_messages() {
        let dir = temp_dir("errors");
        let missing = dir.join("missing-ffmpeg");
        assert_eq!(
            validate_binary_path(missing.to_str().unwrap()),
            Err(FfmpegSetupError::Missing(missing.to_str().unwrap().into()))
        );
        assert_eq!(
            validate_binary_path(dir.to_str().unwrap()),
            Err(FfmpegSetupError::NotAFile(dir.to_str().unwrap().into()))
        );
        assert_eq!(
            FfmpegSetupError::Missing(missing.to_str().unwrap().into()).to_string(),
            format!("Binary '{}' does not exist!", missing.display())
        );
        assert_eq!(
            FfmpegSetupError::NotAFile(dir.to_str().unwrap().into()).to_string(),
            format!("Binary '{}' must be a file!", dir.display())
        );
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let plain = dir.join("ffmpeg");
            fs::write(&plain, b"").unwrap();
            fs::set_permissions(&plain, fs::Permissions::from_mode(0o644)).unwrap();
            assert_eq!(
                validate_binary_path(plain.to_str().unwrap()),
                Err(FfmpegSetupError::NotExecutable(
                    plain.to_str().unwrap().into()
                ))
            );
            assert_eq!(
                FfmpegSetupError::NotExecutable(plain.to_str().unwrap().into()).to_string(),
                format!("Binary '{}' is not executable!", plain.display())
            );
            fs::set_permissions(&plain, fs::Permissions::from_mode(0o755)).unwrap();
            assert_eq!(validate_binary_path(plain.to_str().unwrap()), Ok(()));
        }
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn default_factory_uses_first_valid_directory() {
        let dirs = ["/nonexistent-a/", "/nonexistent-b/", "/valid-dir/"];
        let seen = std::cell::RefCell::new(Vec::new());
        let result = default_binary_path_in("ffmpeg", &dirs, |candidate| {
            seen.borrow_mut().push(candidate.to_string());
            if candidate == "/valid-dir/ffmpeg" {
                Ok(())
            } else {
                Err(FfmpegSetupError::Missing(candidate.into()))
            }
        });
        assert_eq!(result.as_deref(), Some("/valid-dir/ffmpeg"));
        assert_eq!(
            seen.into_inner(),
            vec![
                "/nonexistent-a/ffmpeg",
                "/nonexistent-b/ffmpeg",
                "/valid-dir/ffmpeg"
            ]
        );
    }

    #[test]
    fn default_factory_returns_none_when_all_candidates_invalid() {
        let result = default_binary_path_in("ffprobe", &["/a/", "/b/"], |candidate| {
            Err(FfmpegSetupError::NotExecutable(candidate.into()))
        });
        assert_eq!(result, None);
        if cfg!(not(any(target_os = "linux", target_os = "macos"))) {
            assert_eq!(default_binary_path("ffmpeg"), None);
        }
    }

    #[test]
    fn setup_config_defaults_and_partial_json_match_ffmpeg_setup_contract() {
        let config = FfmpegSetupConfig::default();
        assert_eq!(
            config.mux_to_mp4_command,
            command_defaults(DEFAULT_MUX_TO_MP4_COMMAND)
        );
        assert_eq!(
            config.dash2_ogg_audio_command,
            command_defaults(DEFAULT_DASH2_OGG_AUDIO_COMMAND)
        );
        assert_eq!(
            config.demux_and_convert2_ogg,
            command_defaults(DEFAULT_DEMUX_AND_CONVERT2_OGG_COMMAND)
        );
        assert_eq!(config.extension_to_format_map, HashMap::new());
        let commands = config.to_commands();
        assert_eq!(
            commands.mux_to_mp4,
            command_defaults(DEFAULT_MUX_TO_MP4_COMMAND)
        );
        assert_eq!(
            commands.binary_path,
            config.get_binary_path().unwrap_or_default()
        );

        let partial = FfmpegSetupConfig::from_json(
            r#"{"muxToMp4Command":["-i","%video"],"extensionToFormatMap":{"m4a":"mp4"}}"#,
        )
        .unwrap();
        assert_eq!(partial.mux_to_mp4_command, vec!["-i", "%video"]);
        assert_eq!(
            partial.mux_to_mkv_command,
            command_defaults(DEFAULT_MUX_TO_MKV_COMMAND)
        );
        assert_eq!(
            partial
                .extension_to_format_map
                .get("m4a")
                .map(String::as_str),
            Some("mp4")
        );
        assert_eq!(partial.binary_path, None);
    }

    #[test]
    fn setup_config_binary_path_setters_validate_and_roundtrip_json() {
        let mut config = FfmpegSetupConfig::default();
        let missing = "/definitely/missing/ffmpeg";
        assert!(matches!(
            config.set_binary_path(Some(missing)),
            Err(FfmpegSetupError::Missing(_))
        ));
        assert_eq!(config.binary_path, None);
        assert!(config.set_binary_path(Some("")).is_ok());
        assert_eq!(config.binary_path, None);
        config.binary_path = Some("/custom/ffmpeg".to_string());
        config.binary_path_probe = Some("/custom/ffprobe".to_string());
        let json = config.to_json().unwrap();
        assert!(json.contains("\"binaryPath\": \"/custom/ffmpeg\""));
        assert!(json.contains("\"binaryPathProbe\": \"/custom/ffprobe\""));
        assert!(json.contains("\"muxToMp4Command\""));
        assert!(json.contains("\"demuxAndConvert2Ogg\""));
        assert_eq!(FfmpegSetupConfig::from_json(&json).unwrap(), config);
        assert!(FfmpegSetupConfig::from_json("{bad").is_err());
    }

    #[test]
    fn resolve_binary_full_path_handles_empty_missing_relative_and_permissions() {
        assert_eq!(resolve_binary_full_path("", None), None);
        let dir = temp_dir("resolve");
        assert_eq!(
            resolve_binary_full_path(dir.join("missing").to_str().unwrap(), None),
            None
        );
        assert_eq!(resolve_binary_full_path(dir.to_str().unwrap(), None), None);

        let binary = dir.join(if cfg!(windows) {
            "ffmpeg.exe"
        } else {
            "ffmpeg"
        });
        fs::write(&binary, b"bin").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&binary, fs::Permissions::from_mode(0o644)).unwrap();
        }
        let resolved = resolve_binary_full_path(binary.to_str().unwrap(), None).unwrap();
        assert_eq!(
            resolved,
            fs::canonicalize(&binary).unwrap().to_string_lossy()
        );
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = fs::metadata(&binary).unwrap().permissions().mode();
            assert_ne!(mode & 0o100, 0);
        }
        let relative =
            resolve_binary_full_path(binary.file_name().unwrap().to_str().unwrap(), Some(&dir));
        assert_eq!(relative, Some(resolved));
        fs::remove_dir_all(dir).unwrap();
    }
}
