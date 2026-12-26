//! 逐行移植自 JDownloader 2 `src/org/jdownloader/plugins/ConditionalSkipReason.java`、
//! `WaitingSkipReason.java`、`TimeOutCondition.java` 与 `ValidatableConditionalSkipReason.java`
//! 的纯状态/超时/消息部分。
//! 上游 Copyright (C) 2009 JD-Team support@jdownloader.org（GPL-3.0，按 AGPL-3.0-or-later 兼容移植）。
//! 未移植：Swing Icon（保留构造器选择图标键的 `WaitingCause::get_icon_key`）、
//! `finalize(DownloadLink)` 空实现保留、CustomConditionalSkipReasonMessageIcon。

use super::contract::DownloadLink;
use super::formatter::format_seconds;

/// 对应 `ConditionalSkipReason` 接口（不含 Swing Icon）。
pub trait ConditionalSkipReason {
    fn is_condition_reached_at(&self, now_ms: i64) -> bool;
    fn get_message_at(&self, now_ms: i64, requestor: WaitingRequestor) -> Option<String>;
    fn finalize(&self, _link: &mut DownloadLink) {}
}

/// 对应 `ValidatableConditionalSkipReason` 接口。
pub trait ValidatableConditionalSkipReason {
    fn is_valid(&self) -> bool;
    fn invalidate(&mut self);
}

/// `WaitingSkipReason.getIcon/getMessage` 分支里区分的请求方类型。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WaitingRequestor {
    SelfRequestor,
    HistoryEntry,
    TaskColumn,
    DownloadControllerEventPublisher,
    ChannelCollector,
    DownloadsApiV2,
    FilePackageView,
    EtaColumn,
    Other,
}

/// 对应 `WaitingSkipReason.CAUSE`（声明顺序与 `name()` 一致）。
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum WaitingCause {
    IpBlocked,
    FileTempUnavailable,
    ConnectionTempUnavailable,
    HostTempUnavailable,
    MultihostQueueDownloadPending,
    RetryIn,
}

impl WaitingCause {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::IpBlocked => "IP_BLOCKED",
            Self::FileTempUnavailable => "FILE_TEMP_UNAVAILABLE",
            Self::ConnectionTempUnavailable => "CONNECTION_TEMP_UNAVAILABLE",
            Self::HostTempUnavailable => "HOST_TEMP_UNAVAILABLE",
            Self::MultihostQueueDownloadPending => "MULTIHOST_QUEUE_DOWNLOAD_PENDING",
            Self::RetryIn => "RETRY_IN",
        }
    }

    /// 对应 `WaitingSkipReason` 构造器 `switch (cause)` 选择的 Swing 图标键：
    /// FILE_TEMP_UNAVAILABLE -> warning_green，HOST_TEMP_UNAVAILABLE -> warning_red，
    /// IP_BLOCKED -> auto-reconnect，其余（含 RETRY_IN）-> wait。
    pub fn get_icon_key(self) -> &'static str {
        match self {
            Self::FileTempUnavailable => "warning_green",
            Self::HostTempUnavailable => "warning_red",
            Self::IpBlocked => "auto-reconnect",
            Self::ConnectionTempUnavailable
            | Self::MultihostQueueDownloadPending
            | Self::RetryIn => "wait",
        }
    }

    /// 对应 `CAUSE.getExplanation()`（英文默认文案；RETRY_IN 为 null）。
    pub fn get_explanation(self) -> Option<&'static str> {
        match self {
            Self::IpBlocked => Some("Download Limit reached"),
            Self::FileTempUnavailable => Some("Temp. unavailable"),
            Self::ConnectionTempUnavailable => Some("Network problems"),
            Self::HostTempUnavailable => Some("Download from this host is currently not possible"),
            Self::MultihostQueueDownloadPending => {
                Some("Serverside queue download of this item is pending")
            }
            Self::RetryIn => None,
        }
    }
}

/// 对应 `WaitingSkipReason`。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WaitingSkipReason {
    cause: WaitingCause,
    time_out_timestamp: i64,
    message: Option<String>,
    valid: bool,
}

impl WaitingSkipReason {
    /// 对应 `WaitingSkipReason(CAUSE cause, long timeOut, String message)`：
    /// 超时截止时间 = 当前时间 + timeOut。
    pub fn new(cause: WaitingCause, time_out: i64, message: Option<&str>) -> Self {
        Self::with_timeout_timestamp(
            cause,
            super::contract::current_time_millis().saturating_add(time_out),
            message,
        )
    }

    /// 测试用：直接指定超时截止时间（构造器用当前时间 + timeout 的确定性替代）。
    pub fn with_timeout_timestamp(
        cause: WaitingCause,
        time_out_timestamp: i64,
        message: Option<&str>,
    ) -> Self {
        Self {
            cause,
            time_out_timestamp,
            message: message.map(str::to_string),
            valid: true,
        }
    }

    /// 对应 `WaitingSkipReason(CAUSE cause, long timeOut)`。
    pub fn new_without_message(cause: WaitingCause, time_out: i64) -> Self {
        Self::new(cause, time_out, None)
    }

    pub fn get_cause(&self) -> WaitingCause {
        self.cause
    }

    /// 对应 `getIcon()`：返回构造器按 cause 选定的图标键（尺寸固定 16）。
    pub fn get_icon_key(&self) -> &'static str {
        self.cause.get_icon_key()
    }

    pub fn get_time_out_time_stamp(&self) -> i64 {
        self.time_out_timestamp
    }

    /// 对应 `getTimeOutLeft()`。
    pub fn get_time_out_left_at(&self, now_ms: i64) -> i64 {
        (self.time_out_timestamp - now_ms).max(0)
    }

    pub fn get_time_out_left(&self) -> i64 {
        self.get_time_out_left_at(super::contract::current_time_millis())
    }

    /// 对应 `getMessage()`：显式 message 优先；RETRY_IN 用 `Wait <formatSeconds(left/1000)>`。
    pub fn get_message_at(&self, now_ms: i64) -> String {
        if let Some(message) = &self.message {
            return message.clone();
        }
        if self.cause == WaitingCause::RetryIn {
            let left = self.get_time_out_left_at(now_ms);
            if left > 0 {
                return format!("Wait {}", format_seconds(left / 1000));
            }
            return "Wait ".to_string();
        }
        self.cause.get_explanation().unwrap_or_default().to_string()
    }

    pub fn get_message(&self) -> String {
        self.get_message_at(super::contract::current_time_millis())
    }

    pub fn is_condition_reached_at(&self, now_ms: i64) -> bool {
        self.get_time_out_left_at(now_ms) == 0
    }

    /// 对应 `toString()`：`CAUSE:message|Timeout:left`（使用当前时间）。
    pub fn to_upstream_string_at(&self, now_ms: i64) -> String {
        format!(
            "{}:{}|Timeout:{}",
            self.cause.as_str(),
            self.get_message_at(now_ms),
            self.get_time_out_left_at(now_ms)
        )
    }
}

impl ConditionalSkipReason for WaitingSkipReason {
    fn is_condition_reached_at(&self, now_ms: i64) -> bool {
        WaitingSkipReason::is_condition_reached_at(self, now_ms)
    }

    /// 对应 `getMessage(Object requestor, AbstractNode node)`：超时未到时按 requestor 返回
    /// 完整消息或 ETA 秒数；超时已到返回 None。
    fn get_message_at(&self, now_ms: i64, requestor: WaitingRequestor) -> Option<String> {
        let left = self.get_time_out_left_at(now_ms);
        if left <= 0 {
            return None;
        }
        match requestor {
            WaitingRequestor::SelfRequestor
            | WaitingRequestor::HistoryEntry
            | WaitingRequestor::TaskColumn
            | WaitingRequestor::DownloadControllerEventPublisher
            | WaitingRequestor::ChannelCollector
            | WaitingRequestor::DownloadsApiV2
            | WaitingRequestor::FilePackageView => Some(self.get_message_at(now_ms)),
            WaitingRequestor::EtaColumn => Some(format_seconds(left / 1000)),
            WaitingRequestor::Other => None,
        }
    }
}

impl ValidatableConditionalSkipReason for WaitingSkipReason {
    fn is_valid(&self) -> bool {
        self.valid
    }

    fn invalidate(&mut self) {
        self.valid = false;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn waiting_skip_reason_timeout_and_messages_match_upstream() {
        let reason =
            WaitingSkipReason::with_timeout_timestamp(WaitingCause::IpBlocked, 1_000, None);
        assert!(!reason.is_condition_reached_at(400));
        assert_eq!(reason.get_time_out_left_at(400), 600);
        assert_eq!(reason.get_message_at(400), "Download Limit reached");
        assert_eq!(
            reason.to_upstream_string_at(400),
            "IP_BLOCKED:Download Limit reached|Timeout:600"
        );
        assert!(reason.is_condition_reached_at(1_000));
        assert_eq!(reason.get_time_out_left_at(1_200), 0);
        assert_eq!(
            ConditionalSkipReason::get_message_at(&reason, 1_000, WaitingRequestor::TaskColumn),
            None
        );
        assert_eq!(
            ConditionalSkipReason::get_message_at(&reason, 400, WaitingRequestor::Other),
            None
        );
        assert_eq!(
            ConditionalSkipReason::get_message_at(
                &reason,
                400,
                WaitingRequestor::DownloadControllerEventPublisher
            ),
            Some("Download Limit reached".to_string())
        );

        let retry = WaitingSkipReason::with_timeout_timestamp(WaitingCause::RetryIn, 10_000, None);
        assert_eq!(retry.get_message_at(3_500), "Wait 6s");
        assert_eq!(retry.get_message_at(10_000), "Wait ");
        assert_eq!(
            ConditionalSkipReason::get_message_at(&retry, 3_500, WaitingRequestor::EtaColumn),
            Some("6s".to_string())
        );

        let custom = WaitingSkipReason::with_timeout_timestamp(
            WaitingCause::ConnectionTempUnavailable,
            5_000,
            Some("line reset"),
        );
        assert_eq!(custom.get_message_at(4_000), "line reset");
    }

    #[test]
    fn waiting_skip_reason_cause_explanations_and_valid_flag() {
        assert_eq!(
            WaitingCause::ConnectionTempUnavailable.get_explanation(),
            Some("Network problems")
        );
        assert_eq!(
            WaitingCause::FileTempUnavailable.get_explanation(),
            Some("Temp. unavailable")
        );
        assert_eq!(
            WaitingCause::HostTempUnavailable.get_explanation(),
            Some("Download from this host is currently not possible")
        );
        assert_eq!(WaitingCause::RetryIn.get_explanation(), None);
        assert_eq!(
            WaitingCause::FileTempUnavailable.get_icon_key(),
            "warning_green"
        );
        assert_eq!(
            WaitingCause::HostTempUnavailable.get_icon_key(),
            "warning_red"
        );
        assert_eq!(WaitingCause::IpBlocked.get_icon_key(), "auto-reconnect");
        assert_eq!(
            WaitingCause::ConnectionTempUnavailable.get_icon_key(),
            "wait"
        );
        assert_eq!(
            WaitingCause::MultihostQueueDownloadPending.get_icon_key(),
            "wait"
        );
        assert_eq!(WaitingCause::RetryIn.get_icon_key(), "wait");
        let reason = WaitingSkipReason::with_timeout_timestamp(WaitingCause::RetryIn, 0, None);
        assert_eq!(reason.get_icon_key(), "wait");
        let mut reason = WaitingSkipReason::with_timeout_timestamp(WaitingCause::RetryIn, 0, None);
        assert!(reason.is_valid());
        reason.invalidate();
        assert!(!reason.is_valid());
    }
}
