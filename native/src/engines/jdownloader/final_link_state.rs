//! 逐行移植自 JDownloader 2 `src/org/jdownloader/plugins/FinalLinkState.java`：
//! 枚举声明顺序、`isFinished`（保留上游把 `FAILED_WHIRLPOOL` 归入 finished 的写法）、
//! `isFailed`/`isFailedHash` 与 `CheckFinished`/`CheckFailed` 静态判定。
//! 上游 Copyright (C) 2009 JD-Team support@jdownloader.org（GPL-3.0，按 AGPL-3.0-or-later 兼容移植）。
//! 未移植：`getIcon`（Swing Icon）；`getExplanation` 仅含英文默认文案与 FAILED_FATAL 链接自定义消息。

use super::contract::DownloadLink;

/// 对应 `org.jdownloader.plugins.FinalLinkState`。
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum FinalLinkState {
    Finished,
    FinishedMirror,
    FinishedCrc32,
    FinishedMd5,
    FinishedSha1,
    FinishedSha224,
    FinishedSha256,
    FinishedSha384,
    FinishedSha512,
    FinishedWhirlpool,
    Failed,
    FailedCrc32,
    FailedMd5,
    FailedSha1,
    FailedSha224,
    FailedSha256,
    FailedSha384,
    FailedSha512,
    FailedWhirlpool,
    FailedExists,
    Offline,
    FailedFatal,
    PluginDefect,
}

impl FinalLinkState {
    /// Java 枚举 `name()`（与属性/持久化名称一致）。
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Finished => "FINISHED",
            Self::FinishedMirror => "FINISHED_MIRROR",
            Self::FinishedCrc32 => "FINISHED_CRC32",
            Self::FinishedMd5 => "FINISHED_MD5",
            Self::FinishedSha1 => "FINISHED_SHA1",
            Self::FinishedSha224 => "FINISHED_SHA224",
            Self::FinishedSha256 => "FINISHED_SHA256",
            Self::FinishedSha384 => "FINISHED_SHA384",
            Self::FinishedSha512 => "FINISHED_SHA512",
            Self::FinishedWhirlpool => "FINISHED_WHIRLPOOL",
            Self::Failed => "FAILED",
            Self::FailedCrc32 => "FAILED_CRC32",
            Self::FailedMd5 => "FAILED_MD5",
            Self::FailedSha1 => "FAILED_SHA1",
            Self::FailedSha224 => "FAILED_SHA224",
            Self::FailedSha256 => "FAILED_SHA256",
            Self::FailedSha384 => "FAILED_SHA384",
            Self::FailedSha512 => "FAILED_SHA512",
            Self::FailedWhirlpool => "FAILED_WHIRLPOOL",
            Self::FailedExists => "FAILED_EXISTS",
            Self::Offline => "OFFLINE",
            Self::FailedFatal => "FAILED_FATAL",
            Self::PluginDefect => "PLUGIN_DEFECT",
        }
    }

    pub fn from_name(value: &str) -> Option<Self> {
        match value {
            "FINISHED" => Some(Self::Finished),
            "FINISHED_MIRROR" => Some(Self::FinishedMirror),
            "FINISHED_CRC32" => Some(Self::FinishedCrc32),
            "FINISHED_MD5" => Some(Self::FinishedMd5),
            "FINISHED_SHA1" => Some(Self::FinishedSha1),
            "FINISHED_SHA224" => Some(Self::FinishedSha224),
            "FINISHED_SHA256" => Some(Self::FinishedSha256),
            "FINISHED_SHA384" => Some(Self::FinishedSha384),
            "FINISHED_SHA512" => Some(Self::FinishedSha512),
            "FINISHED_WHIRLPOOL" => Some(Self::FinishedWhirlpool),
            "FAILED" => Some(Self::Failed),
            "FAILED_CRC32" => Some(Self::FailedCrc32),
            "FAILED_MD5" => Some(Self::FailedMd5),
            "FAILED_SHA1" => Some(Self::FailedSha1),
            "FAILED_SHA224" => Some(Self::FailedSha224),
            "FAILED_SHA256" => Some(Self::FailedSha256),
            "FAILED_SHA384" => Some(Self::FailedSha384),
            "FAILED_SHA512" => Some(Self::FailedSha512),
            "FAILED_WHIRLPOOL" => Some(Self::FailedWhirlpool),
            "FAILED_EXISTS" => Some(Self::FailedExists),
            "OFFLINE" => Some(Self::Offline),
            "FAILED_FATAL" => Some(Self::FailedFatal),
            "PLUGIN_DEFECT" => Some(Self::PluginDefect),
            _ => None,
        }
    }

    /// 对应 `isFinished()`：逐项照搬上游 switch（包含 `FAILED_WHIRLPOOL`，
    /// 不含 `FINISHED_WHIRLPOOL`）。
    pub fn is_finished(self) -> bool {
        matches!(
            self,
            Self::Finished
                | Self::FinishedMirror
                | Self::FinishedCrc32
                | Self::FinishedMd5
                | Self::FinishedSha1
                | Self::FinishedSha224
                | Self::FinishedSha256
                | Self::FinishedSha384
                | Self::FinishedSha512
                | Self::FailedWhirlpool
        )
    }

    /// 对应 `isFailed()`：`!isFinished()`。
    pub fn is_failed(self) -> bool {
        !self.is_finished()
    }

    /// 对应 `isFailedHash()`：仅 8 个 FAILED 哈希状态。
    pub fn is_failed_hash(self) -> bool {
        matches!(
            self,
            Self::FailedCrc32
                | Self::FailedMd5
                | Self::FailedSha1
                | Self::FailedSha224
                | Self::FailedSha256
                | Self::FailedSha384
                | Self::FailedSha512
                | Self::FailedWhirlpool
        )
    }

    /// 对应 `getIconKey()`（IconKey 字符串）。
    pub fn get_icon_key(self) -> &'static str {
        match self {
            Self::Finished => "true",
            Self::FinishedMirror => "true-orange",
            Self::FinishedCrc32
            | Self::FinishedMd5
            | Self::FinishedSha1
            | Self::FinishedSha224
            | Self::FinishedSha256
            | Self::FinishedSha384
            | Self::FinishedSha512
            | Self::FinishedWhirlpool => "ok",
            _ => "false",
        }
    }

    /// 对应 `getExplanation(Object requestor, DownloadLink link)`：
    /// 英文默认文案；FAILED_FATAL 优先读取链接 `CUSTOM_MESSAGE`。
    pub fn get_explanation(self, link: Option<&DownloadLink>) -> String {
        if self == Self::FailedFatal {
            if let Some(message) = link.and_then(DownloadLink::get_custom_message) {
                return message.to_string();
            }
        }
        match self {
            Self::Finished => "Finished".to_string(),
            Self::FinishedMirror => "Finished(Mirror)".to_string(),
            Self::FinishedCrc32 => "[CRC32] CRC OK".to_string(),
            Self::FinishedMd5 => "[MD5] CRC OK".to_string(),
            Self::FinishedSha1 => "[SHA1] CRC OK".to_string(),
            Self::FinishedSha224 => "[SHA224] CRC OK".to_string(),
            Self::FinishedSha256 => "[SHA256] CRC OK".to_string(),
            Self::FinishedSha384 => "[SHA384] CRC OK".to_string(),
            Self::FinishedSha512 => "[SHA512] CRC OK".to_string(),
            Self::FinishedWhirlpool => "[WHIRLPOOL] CRC OK".to_string(),
            Self::Failed => "Download failed".to_string(),
            Self::FailedCrc32 => "[CRC32] CRC FAILED".to_string(),
            Self::FailedMd5 => "[MD5] CRC FAILED".to_string(),
            Self::FailedSha1 => "[SHA1] CRC FAILED".to_string(),
            Self::FailedSha224 => "[SHA224] CRC FAILED".to_string(),
            Self::FailedSha256 => "[SHA256] CRC FAILED".to_string(),
            Self::FailedSha384 => "[SHA384] CRC FAILED".to_string(),
            Self::FailedSha512 => "[SHA512] CRC FAILED".to_string(),
            Self::FailedWhirlpool => "[WHIRLPOOL] CRC FAILED".to_string(),
            Self::FailedExists => "File exists".to_string(),
            Self::Offline => "File not found".to_string(),
            Self::FailedFatal => "Fatal Error".to_string(),
            Self::PluginDefect => "Plugin outdated".to_string(),
        }
    }

    /// 对应 `FinalLinkState.CheckFinished(FinalLinkState)`。
    pub fn check_finished(state: Option<FinalLinkState>) -> bool {
        state.is_some_and(Self::is_finished)
    }

    /// 对应 `FinalLinkState.CheckFailed(FinalLinkState)`。
    pub fn check_failed(state: Option<FinalLinkState>) -> bool {
        state.is_some_and(Self::is_failed)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn final_link_state_preserves_upstream_finished_and_hash_quirks() {
        assert!(FinalLinkState::check_finished(Some(
            FinalLinkState::Finished
        )));
        assert!(FinalLinkState::check_finished(Some(
            FinalLinkState::FailedWhirlpool
        )));
        assert!(!FinalLinkState::check_finished(Some(
            FinalLinkState::FinishedWhirlpool
        )));
        assert!(!FinalLinkState::check_finished(Some(
            FinalLinkState::FailedSha256
        )));
        assert!(!FinalLinkState::check_finished(None));
        assert!(FinalLinkState::check_failed(Some(FinalLinkState::Offline)));
        assert!(FinalLinkState::check_failed(Some(
            FinalLinkState::FinishedWhirlpool
        )));
        assert!(!FinalLinkState::check_failed(None));
        assert!(FinalLinkState::FailedWhirlpool.is_failed_hash());
        assert!(FinalLinkState::FailedCrc32.is_failed_hash());
        assert!(!FinalLinkState::Failed.is_failed_hash());
        assert!(!FinalLinkState::Offline.is_failed_hash());
        assert_eq!(FinalLinkState::from_name("ERRROR_FILE_NOT_FOUND"), None);
        assert_eq!(
            FinalLinkState::from_name("FAILED_SHA512"),
            Some(FinalLinkState::FailedSha512)
        );
        assert_eq!(FinalLinkState::PluginDefect.as_str(), "PLUGIN_DEFECT");
    }

    #[test]
    fn final_link_state_explanations_and_icons_match_upstream_english() {
        assert_eq!(FinalLinkState::Finished.get_explanation(None), "Finished");
        assert_eq!(
            FinalLinkState::FinishedMirror.get_explanation(None),
            "Finished(Mirror)"
        );
        assert_eq!(
            FinalLinkState::FinishedSha256.get_explanation(None),
            "[SHA256] CRC OK"
        );
        assert_eq!(
            FinalLinkState::FailedWhirlpool.get_explanation(None),
            "[WHIRLPOOL] CRC FAILED"
        );
        assert_eq!(
            FinalLinkState::Offline.get_explanation(None),
            "File not found"
        );
        assert_eq!(
            FinalLinkState::PluginDefect.get_explanation(None),
            "Plugin outdated"
        );
        assert_eq!(FinalLinkState::FinishedSha256.get_icon_key(), "ok");
        assert_eq!(FinalLinkState::FinishedMirror.get_icon_key(), "true-orange");
        assert_eq!(FinalLinkState::Failed.get_icon_key(), "false");

        let mut link = DownloadLink::new("clip.mp4", "https://example.com/clip.mp4", "example.com");
        assert_eq!(
            FinalLinkState::FailedFatal.get_explanation(Some(&link)),
            "Fatal Error"
        );
        link.set_property(
            crate::engines::jdownloader::contract::PROPERTY_CUSTOM_MESSAGE,
            crate::engines::jdownloader::contract::PropertyValue::Str("disk exploded".into()),
        );
        assert_eq!(
            FinalLinkState::FailedFatal.get_explanation(Some(&link)),
            "disk exploded"
        );
        assert_eq!(
            FinalLinkState::Failed.get_explanation(Some(&link)),
            "Download failed"
        );
    }
}
