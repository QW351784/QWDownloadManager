//! 逐行移植自 JDownloader 2 `src/org/jdownloader/controlling/linkcrawler/LinkVariant.java`
//! 与 `GenericVariants.java` 的纯模型部分（名称/唯一 ID/扩展名/工具提示）。
//! 上游 Copyright (C) 2009 JD-Team support@jdownloader.org（GPL-3.0，按 AGPL-3.0-or-later 兼容移植）。
//! 未移植：`_getIcon`（Swing Icon）、`runPreDownload`/`runPostDownload`/`ffmpeg`（依赖 FFmpeg 控制层与
//! DownloadWatchDog 文件重命名/本地文件检查）。

use std::fmt;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use super::contract::{link_status, DownloadLink, PluginException};
use super::ffmpeg::FfmpegException;
use super::ffmpeg_runner::{Ffmpeg, FfmpegCommandRunner};
use super::plugin_progress::{FfmpegProgress, PluginProgress, PluginProgressRef};
use super::skip_reason::SkipReason;

/// 对应 `org.jdownloader.controlling.linkcrawler.LinkVariant` 接口（图标方法除外）。
pub trait LinkVariant {
    /// 对应 `_getUniqueId()`。
    fn get_unique_id(&self) -> String;

    /// 对应 `_getName(Object caller)`。
    fn get_name(&self, caller: Option<&dyn std::any::Any>) -> String;

    /// 对应 `_getTooltipDescription(Object caller)`：默认实现为 `name [id]`。
    fn get_tooltip_description(&self, caller: Option<&dyn std::any::Any>) -> String {
        format!("{} [{}]", self.get_name(caller), self.get_unique_id())
    }
}

/// 对应 `GenericVariants` 枚举（声明顺序与 `name()` 一致）。
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum GenericVariants {
    Original,
    DemuxMp3,
    DemuxAac,
    DemuxM4a,
    DemuxGenericAudio,
}

impl GenericVariants {
    /// Java 枚举 `name()` / `_getUniqueId()`。
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Original => "ORIGINAL",
            Self::DemuxMp3 => "DEMUX_MP3",
            Self::DemuxAac => "DEMUX_AAC",
            Self::DemuxM4a => "DEMUX_M4A",
            Self::DemuxGenericAudio => "DEMUX_GENERIC_AUDIO",
        }
    }

    /// 对应 `GenericVariants.valueOf(String)`：未知值返回 None（上游 catch 后跳过）。
    pub fn from_name(name: &str) -> Option<Self> {
        match name {
            "ORIGINAL" => Some(Self::Original),
            "DEMUX_MP3" => Some(Self::DemuxMp3),
            "DEMUX_AAC" => Some(Self::DemuxAac),
            "DEMUX_M4A" => Some(Self::DemuxM4a),
            "DEMUX_GENERIC_AUDIO" => Some(Self::DemuxGenericAudio),
            _ => None,
        }
    }

    /// 对应 `getExtension()`（保留上游 `acc` 拼写）。
    pub fn get_extension(self) -> Option<&'static str> {
        match self {
            Self::Original => None,
            Self::DemuxMp3 => Some("mp3"),
            Self::DemuxAac => Some("acc"),
            Self::DemuxM4a => Some("m4a"),
            Self::DemuxGenericAudio => Some("audio"),
        }
    }

    /// 对应 `_JDT.T.GenericVariants_*()` 英文默认文案。
    pub fn get_localized_name(self) -> &'static str {
        match self {
            Self::Original => "Original Video",
            Self::DemuxMp3 => "Extract Mp3 Audio",
            Self::DemuxAac => "Extract AAC Audio",
            Self::DemuxM4a => "Extract M4A Audio",
            Self::DemuxGenericAudio => "Extract Audio Stream",
        }
    }

    /// 对应枚举常量构造参数里的 `AbstractIcon(IconKey.*, 16)` 图标键：
    /// ORIGINAL 为 `video`，其余音频提取变体为 `audio`。
    pub fn get_icon_key(self) -> &'static str {
        match self {
            Self::Original => "video",
            Self::DemuxMp3 | Self::DemuxAac | Self::DemuxM4a | Self::DemuxGenericAudio => "audio",
        }
    }

    /// 对应 `runPreDownload` 中不依赖 `checkFFmpeg` 的文件名追加动作：
    /// 非 ORIGINAL 变体写入 `.<ENUM_NAME>.tmp` 作为内部临时文件后缀。
    pub fn apply_pre_download_tmp_append(self, link: &mut DownloadLink) {
        if self != Self::Original {
            link.set_internal_tmp_filename_append(Some(&format!(".{}.tmp", self.as_str())));
        }
    }
}

/// `GenericVariants.runPostDownload` 可抛出的异常分类（对应上游受检异常集合）。
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum LinkVariantError {
    Ffmpeg(FfmpegException),
    Plugin(PluginException),
    Io(String),
}

impl fmt::Display for LinkVariantError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Ffmpeg(error) => write!(f, "{error}"),
            Self::Plugin(error) => write!(f, "{error}"),
            Self::Io(message) => f.write_str(message),
        }
    }
}

impl std::error::Error for LinkVariantError {}

impl From<FfmpegException> for LinkVariantError {
    fn from(error: FfmpegException) -> Self {
        Self::Ffmpeg(error)
    }
}

impl GenericVariants {
    /// 对应 `runPreDownload`：非 ORIGINAL 先经 `checkFFmpeg` 校验 FFmpeg 可用
    /// （缺失/不兼容时对应 `SkipReasonException(FFMPEG_MISSING)`），再写入内部临时后缀。
    pub fn run_pre_download(
        self,
        download_link: &mut DownloadLink,
        ffmpeg_available: bool,
    ) -> Result<(), SkipReason> {
        if self == Self::Original {
            return Ok(());
        }
        if !ffmpeg_available {
            return Err(SkipReason::FfmpegMissing);
        }
        self.apply_pre_download_tmp_append(download_link);
        Ok(())
    }

    /// 对应 `GenericVariants.runPostDownload`：临时输出文件经 FFmpeg 解复用/转换为
    /// `final_file`，成功后删除临时文件、回写大小/进度并清空内部临时后缀；
    /// 插件进度列表期间持有 `FfmpegProgress`，结束（含错误）时移除。
    pub fn run_post_download<R: FfmpegCommandRunner>(
        self,
        download_link: &mut DownloadLink,
        download_directory: &str,
        ffmpeg: &Ffmpeg,
        runner: &mut R,
    ) -> Result<(), LinkVariantError> {
        if self == Self::Original {
            return Ok(());
        }
        let file = download_link
            .get_file_output(download_directory, false, false)
            .ok_or_else(|| LinkVariantError::Io("no file output".to_string()))?;
        let final_file = download_link
            .get_file_output(download_directory, false, true)
            .ok_or_else(|| LinkVariantError::Io("no final file output".to_string()))?;
        let progress = Arc::new(FfmpegProgress::new());
        let progress_ref = PluginProgressRef::new(progress.clone());
        download_link.add_plugin_progress(Some(progress_ref.clone()));
        let result = self.run_post_download_inner(
            download_link,
            Path::new(&file),
            Path::new(&final_file),
            ffmpeg,
            runner,
            progress.as_ref(),
        );
        download_link.remove_plugin_progress(Some(&progress_ref));
        result
    }

    fn run_post_download_inner<R: FfmpegCommandRunner>(
        self,
        download_link: &mut DownloadLink,
        file: &Path,
        final_file: &Path,
        ffmpeg: &Ffmpeg,
        runner: &mut R,
        progress: &FfmpegProgress,
    ) -> Result<(), LinkVariantError> {
        let file_str = file.to_string_lossy().into_owned();
        let final_str = final_file.to_string_lossy().into_owned();
        let converted = match self {
            Self::Original => true,
            Self::DemuxMp3 => ffmpeg.demux_mp3(runner, Some(progress), &final_str, &file_str)?,
            Self::DemuxAac => ffmpeg.demux_aac(runner, Some(progress), &final_str, &file_str)?,
            Self::DemuxM4a => ffmpeg.demux_m4a(runner, Some(progress), &final_str, &file_str)?,
            Self::DemuxGenericAudio => {
                match ffmpeg.demux_audio(runner, Some(progress), &final_str, &file_str)? {
                    Some(files) => {
                        self.rename_generic_audio_outputs(download_link, final_file, &files);
                        true
                    }
                    None => false,
                }
            }
        };
        if !converted {
            return Err(LinkVariantError::Plugin(PluginException::new(
                link_status::ERROR_PLUGIN_DEFECT,
            )));
        }
        let _ = std::fs::remove_file(file);
        let final_len = std::fs::metadata(final_file)
            .map(|metadata| metadata.len() as i64)
            .unwrap_or(0);
        download_link.set_download_size(final_len);
        download_link.set_download_current(final_len);
        download_link.set_internal_tmp_filename_append(None);
        Ok(())
    }

    /// 对应 `DEMUX_GENERIC_AUDIO.ffmpeg` 的输出文件改名部分：
    /// 首个输出改名为 `<finalBase>.<ext>` 并设置自定义扩展名/校验大小（上游在 rename 前取
    /// `newFile.length()`，因此新路径不存在时写入 0），后续输出改名为 `<finalBase>.<i>.<ext>`；
    /// 重名时按上游 `while` 递增 `i`（同时影响外层遍历）。
    fn rename_generic_audio_outputs(
        self,
        download_link: &mut DownloadLink,
        final_file: &Path,
        files: &[PathBuf],
    ) {
        let final_abs = final_file.to_string_lossy().into_owned();
        let final_ext =
            super::link_info::get_extension(Some(&final_abs)).unwrap_or("null".to_string());
        let base = if final_abs.ends_with(&format!(".{final_ext}")) {
            final_abs[..final_abs.len() - final_ext.len() - 1].to_string()
        } else {
            final_abs.clone()
        };
        let mut i = 0usize;
        while i < files.len() {
            let out = &files[i];
            let out_abs = out.to_string_lossy().into_owned();
            let extension =
                super::link_info::get_extension(Some(&out_abs)).unwrap_or("null".to_string());
            if i == 0 {
                let new_file = PathBuf::from(format!("{base}.{extension}"));
                download_link.set_custom_extension(Some(&extension));
                let new_len = std::fs::metadata(&new_file)
                    .map(|metadata| metadata.len() as i64)
                    .unwrap_or(0);
                download_link.set_verified_file_size(new_len);
                let _ = std::fs::rename(out, &new_file);
            } else {
                let mut candidate = PathBuf::from(format!("{base}.{}.{extension}", i + 1));
                while out.exists() && std::fs::rename(out, &candidate).is_err() {
                    i += 1;
                    candidate = PathBuf::from(format!("{base}.{}.{extension}", i + 1));
                }
            }
            i += 1;
        }
    }
}

impl LinkVariant for GenericVariants {
    fn get_unique_id(&self) -> String {
        self.as_str().to_string()
    }

    fn get_name(&self, _caller: Option<&dyn std::any::Any>) -> String {
        self.get_localized_name().to_string()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn generic_variants_names_extensions_and_tooltips_match_upstream() {
        assert_eq!(GenericVariants::Original.as_str(), "ORIGINAL");
        assert_eq!(GenericVariants::Original.get_extension(), None);
        assert_eq!(GenericVariants::DemuxMp3.get_extension(), Some("mp3"));
        assert_eq!(GenericVariants::DemuxAac.get_extension(), Some("acc"));
        assert_eq!(GenericVariants::DemuxM4a.get_extension(), Some("m4a"));
        assert_eq!(
            GenericVariants::DemuxGenericAudio.get_extension(),
            Some("audio")
        );
        assert_eq!(
            GenericVariants::DemuxAac.get_name(None),
            "Extract AAC Audio"
        );
        assert_eq!(
            GenericVariants::DemuxMp3.get_unique_id(),
            "DEMUX_MP3".to_string()
        );
        assert_eq!(
            GenericVariants::DemuxM4a.get_tooltip_description(None),
            "Extract M4A Audio [DEMUX_M4A]"
        );
    }

    #[test]
    fn generic_variant_applies_internal_tmp_append_only_when_not_original() {
        let mut link = DownloadLink::new("clip.mp4", "https://example.com/clip.mp4", "example.com");
        GenericVariants::Original.apply_pre_download_tmp_append(&mut link);
        assert_eq!(link.get_internal_tmp_filename_append(), None);
        GenericVariants::DemuxMp3.apply_pre_download_tmp_append(&mut link);
        assert_eq!(
            link.get_internal_tmp_filename_append(),
            Some(".DEMUX_MP3.tmp")
        );
    }
    #[test]
    fn generic_variant_pre_download_checks_ffmpeg_then_appends_tmp() {
        let mut link = DownloadLink::new("clip.mp4", "https://example.com/clip.mp4", "example.com");
        assert_eq!(
            GenericVariants::DemuxMp3
                .run_pre_download(&mut link, false)
                .unwrap_err(),
            SkipReason::FfmpegMissing
        );
        assert_eq!(link.get_internal_tmp_filename_append(), None);
        GenericVariants::DemuxMp3
            .run_pre_download(&mut link, true)
            .unwrap();
        assert_eq!(
            link.get_internal_tmp_filename_append(),
            Some(".DEMUX_MP3.tmp")
        );
        assert_eq!(
            GenericVariants::Original.run_pre_download(&mut link, false),
            Ok(())
        );
    }

    struct WriteOutputRunner {
        out_if_success: String,
        fail_info_with: Option<String>,
        fail_all: Option<String>,
        calls: Vec<Vec<String>>,
    }

    impl FfmpegCommandRunner for WriteOutputRunner {
        fn run_command(
            &mut self,
            _progress: Option<&FfmpegProgress>,
            command_line: &[String],
        ) -> Result<String, FfmpegException> {
            self.calls.push(command_line.to_vec());
            if let Some(message) = &self.fail_all {
                return Err(FfmpegException::new(message.clone()));
            }
            if let Some(stderr) = &self.fail_info_with {
                if command_line.last().map(String::as_str) == Some("-i")
                    || command_line.contains(&"-i".to_string())
                        && !command_line.contains(&"-vn".to_string())
                {
                    return Err(FfmpegException::with_outputs(
                        "FFmpeg Failed",
                        Some(""),
                        Some(stderr),
                    ));
                }
            }
            let out = command_line
                .iter()
                .position(|arg| arg == "-y")
                .and_then(|index| index.checked_sub(1))
                .map(|index| command_line[index].clone())
                .unwrap_or_else(|| self.out_if_success.clone());
            std::fs::write(&out, b"converted").unwrap();
            Ok("ok".to_string())
        }
    }

    #[test]
    fn generic_variant_post_download_demux_mp3_updates_link_and_progress() {
        let dir = std::env::temp_dir().join(format!(
            "qw_jd_variant_post_{}_{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let mut link = DownloadLink::new("clip.mp3", "https://example.com/clip.mp3", "example.com");
        GenericVariants::DemuxMp3
            .run_pre_download(&mut link, true)
            .unwrap();
        let dir_str = dir.to_string_lossy().into_owned();
        let temp_file = dir.join("clip.mp3.DEMUX_MP3.tmp");
        let final_file = dir.join("clip.mp3");
        std::fs::write(&temp_file, b"raw-audio").unwrap();
        let mut runner = WriteOutputRunner {
            out_if_success: final_file.to_string_lossy().into_owned(),
            fail_info_with: None,
            fail_all: None,
            calls: Vec::new(),
        };
        let ffmpeg = Ffmpeg::new("ffmpeg");
        GenericVariants::DemuxMp3
            .run_post_download(&mut link, &dir_str, &ffmpeg, &mut runner)
            .unwrap();
        assert!(!temp_file.exists(), "temp download file must be deleted");
        assert_eq!(std::fs::read(&final_file).unwrap(), b"converted");
        assert_eq!(link.get_download_size(), 9);
        assert_eq!(link.get_download_current(), 9);
        assert_eq!(link.get_internal_tmp_filename_append(), None);
        assert!(
            link.plugin_progress_entries().is_empty(),
            "progress removed in finally"
        );
        assert_eq!(runner.calls.len(), 1);
        assert!(runner.calls[0]
            .iter()
            .any(|arg| arg == &final_file.to_string_lossy().into_owned()));
        crate::engines::jdownloader::cleanup_test_dir(&dir);
    }

    #[test]
    fn generic_variant_post_download_demux_audio_renames_outputs_and_sets_extension() {
        let dir = std::env::temp_dir().join(format!(
            "qw_jd_variant_audio_{}_{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let mut link = DownloadLink::new("clip.mp4", "https://example.com/clip.mp4", "example.com");
        GenericVariants::DemuxGenericAudio
            .run_pre_download(&mut link, true)
            .unwrap();
        let dir_str = dir.to_string_lossy().into_owned();
        let temp_file = dir.join("clip.mp4.DEMUX_GENERIC_AUDIO.tmp");
        let final_file = dir.join("clip.mp4");
        std::fs::write(&temp_file, b"video-audio").unwrap();
        let mut runner = WriteOutputRunner {
            out_if_success: final_file.to_string_lossy().into_owned(),
            fail_info_with: Some(
                "Stream #0:0[0x1](und): Audio: aac (LC)\nStream #0:2[0x2]: Audio: mp3\n"
                    .to_string(),
            ),
            fail_all: None,
            calls: Vec::new(),
        };
        let ffmpeg = Ffmpeg::new("ffmpeg");
        GenericVariants::DemuxGenericAudio
            .run_post_download(&mut link, &dir_str, &ffmpeg, &mut runner)
            .unwrap();
        assert!(!temp_file.exists());
        assert_eq!(std::fs::read(dir.join("clip.m4a")).unwrap(), b"converted");
        assert_eq!(std::fs::read(dir.join("clip.2.mp3")).unwrap(), b"converted");
        assert_eq!(link.get_custom_extension(), Some("m4a"));
        assert_eq!(link.get_internal_tmp_filename_append(), None);
        assert_eq!(
            link.get_verified_file_size(),
            0,
            "upstream reads newFile.length() before rename"
        );
        assert_eq!(
            link.get_download_size(),
            0,
            "finalFile was removed before sizing"
        );
        assert!(link.plugin_progress_entries().is_empty());
        assert_eq!(runner.calls.len(), 3);
        crate::engines::jdownloader::cleanup_test_dir(&dir);
    }
    #[test]
    fn generic_variant_post_download_failure_removes_progress_and_keeps_temp_file() {
        let dir = std::env::temp_dir().join(format!(
            "qw_jd_variant_err_{}_{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let mut link = DownloadLink::new("clip.mp3", "https://example.com/clip.mp3", "example.com");
        GenericVariants::DemuxMp3
            .run_pre_download(&mut link, true)
            .unwrap();
        let dir_str = dir.to_string_lossy().into_owned();
        let temp_file = dir.join("clip.mp3.DEMUX_MP3.tmp");
        std::fs::write(&temp_file, b"raw-audio").unwrap();
        let mut runner = WriteOutputRunner {
            out_if_success: dir.join("clip.mp3").to_string_lossy().into_owned(),
            fail_info_with: None,
            fail_all: Some("boom".to_string()),
            calls: Vec::new(),
        };
        let ffmpeg = Ffmpeg::new("ffmpeg");
        let error = GenericVariants::DemuxMp3
            .run_post_download(&mut link, &dir_str, &ffmpeg, &mut runner)
            .unwrap_err();
        assert!(matches!(error, LinkVariantError::Ffmpeg(_)));
        assert!(
            temp_file.exists(),
            "failed conversion must keep temp download file"
        );
        assert!(!dir.join("clip.mp3").exists());
        assert!(
            link.plugin_progress_entries().is_empty(),
            "progress removed even on failure"
        );
        assert_eq!(
            link.get_internal_tmp_filename_append(),
            Some(".DEMUX_MP3.tmp")
        );
        crate::engines::jdownloader::cleanup_test_dir(&dir);
    }
    #[test]
    fn generic_variant_icon_keys_match_upstream() {
        assert_eq!(GenericVariants::Original.get_icon_key(), "video");
        for variant in [
            GenericVariants::DemuxMp3,
            GenericVariants::DemuxAac,
            GenericVariants::DemuxM4a,
            GenericVariants::DemuxGenericAudio,
        ] {
            assert_eq!(variant.get_icon_key(), "audio");
        }
    }
}
