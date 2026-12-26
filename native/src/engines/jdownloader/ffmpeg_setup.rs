//! 逐行移植自 JDownloader 2 `src/org/jdownloader/controlling/ffmpeg/FFmpegSetup.java`：
//! `BinayPathValidator` 二进制路径校验与 Linux/macOS 默认 ffmpeg/ffprobe 路径工厂。
//! 上游 Copyright (C) 2009 JD-Team support@jdownloader.org（GPL-3.0，按 AGPL-3.0-or-later 兼容移植）。
//! 未移植：命令数组与 `extensionToFormatMap` 配置项位于 `ffmpeg.rs::FfmpegCommands`（由调用方注入）；
//! JsonConfig 持久化与 `FFmpegBinaryValueEditor` GUI 编辑器未建模。

use std::fmt;
use std::path::Path;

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
}
