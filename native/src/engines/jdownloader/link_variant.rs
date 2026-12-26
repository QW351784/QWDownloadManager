//! 逐行移植自 JDownloader 2 `src/org/jdownloader/controlling/linkcrawler/LinkVariant.java`
//! 与 `GenericVariants.java` 的纯模型部分（名称/唯一 ID/扩展名/工具提示）。
//! 上游 Copyright (C) 2009 JD-Team support@jdownloader.org（GPL-3.0，按 AGPL-3.0-or-later 兼容移植）。
//! 未移植：`_getIcon`（Swing Icon）、`runPreDownload`/`runPostDownload`/`ffmpeg`（依赖 FFmpeg 控制层与
//! DownloadWatchDog 文件重命名/本地文件检查）。

use super::contract::DownloadLink;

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

    /// 对应 `runPreDownload` 中不依赖 `checkFFmpeg` 的文件名追加动作：
    /// 非 ORIGINAL 变体写入 `.<ENUM_NAME>.tmp` 作为内部临时文件后缀。
    pub fn apply_pre_download_tmp_append(self, link: &mut DownloadLink) {
        if self != Self::Original {
            link.set_internal_tmp_filename_append(Some(&format!(".{}.tmp", self.as_str())));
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
}
