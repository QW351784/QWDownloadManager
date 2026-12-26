//! 逐行移植自 JDownloader 2 `src/org/jdownloader/plugins/SkipReason.java`：
//! 16 个枚举项、英文默认说明与 `getExplanation(requestor, link)` 的 NO_ACCOUNT 自定义消息分支。
//! 上游 Copyright (C) 2009 JD-Team support@jdownloader.org（GPL-3.0，按 AGPL-3.0-or-later 兼容移植）。
//! 未移植：`getIcon` 的 Swing Icon 合成/主题缓存（保留 `get_icon_key()` 徽标键）。

use super::contract::DownloadLink;

/// 对应 `org.jdownloader.plugins.SkipReason`（声明顺序与 `name()` 一致）。
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum SkipReason {
    ConnectionUnavailable,
    TooManyRetries,
    Captcha,
    Manual,
    DiskFull,
    NoAccount,
    InvalidDestination,
    InvalidDestinationPermissionIssue,
    InvalidDestinationTooLongFilename,
    InvalidDestinationTooLongPath,
    FileExists,
    UpdateRestartRequired,
    FfmpegMissing,
    FfprobeMissing,
    PhantomJsMissing,
    PluginDefect,
}

impl SkipReason {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::ConnectionUnavailable => "CONNECTION_UNAVAILABLE",
            Self::TooManyRetries => "TOO_MANY_RETRIES",
            Self::Captcha => "CAPTCHA",
            Self::Manual => "MANUAL",
            Self::DiskFull => "DISK_FULL",
            Self::NoAccount => "NO_ACCOUNT",
            Self::InvalidDestination => "INVALID_DESTINATION",
            Self::InvalidDestinationPermissionIssue => "INVALID_DESTINATION_PERMISSION_ISSUE",
            Self::InvalidDestinationTooLongFilename => "INVALID_DESTINATION_TOO_LONG_FILENAME",
            Self::InvalidDestinationTooLongPath => "INVALID_DESTINATION_TOO_LONG_PATH",
            Self::FileExists => "FILE_EXISTS",
            Self::UpdateRestartRequired => "UPDATE_RESTART_REQUIRED",
            Self::FfmpegMissing => "FFMPEG_MISSING",
            Self::FfprobeMissing => "FFPROBE_MISSING",
            Self::PhantomJsMissing => "PHANTOM_JS_MISSING",
            Self::PluginDefect => "PLUGIN_DEFECT",
        }
    }

    pub fn from_name(value: &str) -> Option<Self> {
        match value {
            "CONNECTION_UNAVAILABLE" => Some(Self::ConnectionUnavailable),
            "TOO_MANY_RETRIES" => Some(Self::TooManyRetries),
            "CAPTCHA" => Some(Self::Captcha),
            "MANUAL" => Some(Self::Manual),
            "DISK_FULL" => Some(Self::DiskFull),
            "NO_ACCOUNT" => Some(Self::NoAccount),
            "INVALID_DESTINATION" => Some(Self::InvalidDestination),
            "INVALID_DESTINATION_PERMISSION_ISSUE" => Some(Self::InvalidDestinationPermissionIssue),
            "INVALID_DESTINATION_TOO_LONG_FILENAME" => {
                Some(Self::InvalidDestinationTooLongFilename)
            }
            "INVALID_DESTINATION_TOO_LONG_PATH" => Some(Self::InvalidDestinationTooLongPath),
            "FILE_EXISTS" => Some(Self::FileExists),
            "UPDATE_RESTART_REQUIRED" => Some(Self::UpdateRestartRequired),
            "FFMPEG_MISSING" => Some(Self::FfmpegMissing),
            "FFPROBE_MISSING" => Some(Self::FfprobeMissing),
            "PHANTOM_JS_MISSING" => Some(Self::PhantomJsMissing),
            "PLUGIN_DEFECT" => Some(Self::PluginDefect),
            _ => None,
        }
    }

    /// 对应上游构造器传入的 `IconKey`：`getIcon` 以固定 `skipped` 为主图标，
    /// 该键作为 75% 大小徽标（`MANUAL` 上游用 `IconKey.ICON_SKIPPED`，即 `skipped`）。
    pub fn get_icon_key(self) -> &'static str {
        match self {
            Self::ConnectionUnavailable => "error",
            Self::TooManyRetries => "error",
            Self::Captcha => "ocr",
            Self::Manual => "skipped",
            Self::DiskFull => "save",
            Self::NoAccount => "premium",
            Self::InvalidDestination
            | Self::InvalidDestinationPermissionIssue
            | Self::InvalidDestinationTooLongFilename
            | Self::InvalidDestinationTooLongPath => "saveto",
            Self::FileExists => "copy",
            Self::UpdateRestartRequired => "restart",
            Self::FfmpegMissing | Self::FfprobeMissing => "logo/ffmpeg",
            Self::PhantomJsMissing => "logo/phantomjs-logo",
            Self::PluginDefect => "false",
        }
    }

    /// 对应 `getExplanation(Object requestor)` 的英文默认 `_JDT.T` 文案。
    pub fn get_explanation(self) -> &'static str {
        match self {
            Self::ConnectionUnavailable => "Skipped - No connection available",
            Self::TooManyRetries => "Skipped - Too many retries",
            Self::Captcha => "Skipped - Captcha is required",
            Self::Manual => "Skipped",
            Self::DiskFull => "Skipped - Disk is full",
            Self::NoAccount => "Skipped - Account is missing",
            Self::InvalidDestination => "Invalid download directory",
            Self::InvalidDestinationPermissionIssue => {
                "Invalid download directory: Permission issue"
            }
            Self::InvalidDestinationTooLongFilename => {
                "Invalid download directory: Filename too long"
            }
            Self::InvalidDestinationTooLongPath => "Invalid download directory: Path too long",
            Self::FileExists => "Skipped - File already exists",
            Self::UpdateRestartRequired => "Skipped - Restart Required",
            Self::FfmpegMissing => "Skipped - FFmpeg\u{2122} missing",
            Self::FfprobeMissing => "Skipped - FFprobe\u{2122} missing",
            Self::PhantomJsMissing => "PhantomJS is missing!",
            Self::PluginDefect => "Plugin outdated",
        }
    }

    /// 对应 `getExplanation(Object requestor, DownloadLink link)`：NO_ACCOUNT 且链接设置
    /// `CUSTOM_MESSAGE` 时优先返回自定义消息。
    pub fn get_explanation_for_link(self, link: Option<&DownloadLink>) -> String {
        if self == Self::NoAccount {
            if let Some(message) = link.and_then(DownloadLink::get_custom_message) {
                return message.to_string();
            }
        }
        self.get_explanation().to_string()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engines::jdownloader::contract::{PropertyValue, PROPERTY_CUSTOM_MESSAGE};

    #[test]
    fn skip_reason_names_and_explanations_match_upstream() {
        assert_eq!(SkipReason::Manual.as_str(), "MANUAL");
        assert_eq!(SkipReason::Manual.get_explanation(), "Skipped");
        assert_eq!(
            SkipReason::ConnectionUnavailable.get_explanation(),
            "Skipped - No connection available"
        );
        assert_eq!(
            SkipReason::InvalidDestinationTooLongPath.as_str(),
            "INVALID_DESTINATION_TOO_LONG_PATH"
        );
        assert_eq!(
            SkipReason::from_name("FFMPEG_MISSING"),
            Some(SkipReason::FfmpegMissing)
        );
        assert_eq!(SkipReason::from_name("UNKNOWN"), None);
        assert_eq!(SkipReason::Manual.get_icon_key(), "skipped");
        assert_eq!(SkipReason::ConnectionUnavailable.get_icon_key(), "error");
        assert_eq!(SkipReason::Captcha.get_icon_key(), "ocr");
        assert_eq!(SkipReason::DiskFull.get_icon_key(), "save");
        assert_eq!(SkipReason::NoAccount.get_icon_key(), "premium");
        assert_eq!(
            SkipReason::InvalidDestinationTooLongPath.get_icon_key(),
            "saveto"
        );
        assert_eq!(SkipReason::FileExists.get_icon_key(), "copy");
        assert_eq!(SkipReason::UpdateRestartRequired.get_icon_key(), "restart");
        assert_eq!(SkipReason::FfmpegMissing.get_icon_key(), "logo/ffmpeg");
        assert_eq!(
            SkipReason::PhantomJsMissing.get_icon_key(),
            "logo/phantomjs-logo"
        );
        assert_eq!(SkipReason::PluginDefect.get_icon_key(), "false");
        assert_eq!(
            SkipReason::PluginDefect.get_explanation_for_link(None),
            "Plugin outdated"
        );
    }

    #[test]
    fn no_account_uses_link_custom_message() {
        let mut link = DownloadLink::new("clip.mp4", "https://example.com/clip.mp4", "example.com");
        assert_eq!(
            SkipReason::NoAccount.get_explanation_for_link(Some(&link)),
            "Skipped - Account is missing"
        );
        link.set_property(
            PROPERTY_CUSTOM_MESSAGE,
            PropertyValue::Str("Premium account required".to_string()),
        );
        assert_eq!(
            SkipReason::NoAccount.get_explanation_for_link(Some(&link)),
            "Premium account required"
        );
        assert_eq!(
            SkipReason::Captcha.get_explanation_for_link(Some(&link)),
            "Skipped - Captcha is required"
        );
    }
}
