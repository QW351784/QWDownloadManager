//! 逐行移植自 JDownloader 2 `src/org/jdownloader/plugins/ConditionalSkipReason.java`、
//! `WaitingSkipReason.java`、`WaitWhileWaitingSkipReasonIsSet.java`、`TimeOutCondition.java` 与
//! `ValidatableConditionalSkipReason.java` 的纯状态/超时/消息部分。
//! 上游 Copyright (C) 2009 JD-Team support@jdownloader.org（GPL-3.0，按 AGPL-3.0-or-later 兼容移植）。
//! 未移植：Swing Icon（保留构造器选择图标键的 `WaitingCause::get_icon_key`）、
//! `finalize(DownloadLink)` 空实现保留、CustomConditionalSkipReasonMessageIcon。

use super::contract::DownloadLink;
use super::formatter::format_seconds;
use super::unique_alltime_id::UniqueAlltimeID;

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

/// 对应 `org.jdownloader.plugins.WaitWhileWaitingSkipReasonIsSet`
/// （`ConditionalSkipReason` + `DownloadLinkCondition` + `ValidatableConditionalSkipReason`
/// + `TimeOutCondition` 的纯逻辑部分）。
///
/// 上游以对象身份比较 `getDownloadLink().getConditionalSkipReason() != this` 与
/// `getDownloadLink() == node`；Rust 移植用 `DownloadLink.get_unique_id()` 表示 source link，
/// 并为每个 WaitWhile 实例分配进程唯一 `identity`，在 `DownloadLink` 中存入枚举包装后即可
/// 保持等价的引用身份语义。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WaitWhileWaitingSkipReasonIsSet {
    reason: WaitingSkipReason,
    source_link_id: i64,
    valid: bool,
    identity: i64,
}

impl WaitWhileWaitingSkipReasonIsSet {
    pub fn new(reason: WaitingSkipReason, source_link_id: i64) -> Self {
        Self {
            reason,
            source_link_id,
            valid: true,
            identity: UniqueAlltimeID::next(),
        }
    }

    /// 对应 `new WaitWhileWaitingSkipReasonIsSet(WaitingSkipReason reason, DownloadLink source)`。
    pub fn for_link(reason: WaitingSkipReason, source: &DownloadLink) -> Self {
        Self::new(reason, source.get_unique_id().get_id())
    }

    pub fn get_identity(&self) -> i64 {
        self.identity
    }

    pub fn get_download_link_id(&self) -> i64 {
        self.source_link_id
    }

    /// 对应 `getConditionalSkipReason()`。
    pub fn get_conditional_skip_reason(&self) -> &WaitingSkipReason {
        &self.reason
    }

    /// 对应 `getCause()`：委托给内部 `WaitingSkipReason`。
    pub fn get_cause(&self) -> WaitingCause {
        self.reason.get_cause()
    }

    /// 对应 `getTimeOutTimeStamp()`。
    pub fn get_time_out_time_stamp(&self) -> i64 {
        self.reason.get_time_out_time_stamp()
    }

    /// 对应 `getTimeOutLeft()`。
    pub fn get_time_out_left_at(&self, now_ms: i64) -> i64 {
        self.reason.get_time_out_left_at(now_ms)
    }

    pub fn get_time_out_left(&self) -> i64 {
        self.reason.get_time_out_left()
    }

    /// 对应 `isValid()`：`valid && getConditionalSkipReason().isValid()`。
    pub fn is_valid(&self) -> bool {
        self.valid && ValidatableConditionalSkipReason::is_valid(&self.reason)
    }

    /// 对应 `invalidate()`：只清除本包装的 valid 位，不修改内部 reason。
    pub fn invalidate(&mut self) {
        self.valid = false;
    }

    /// 对应 `isConditionReached()`：
    /// `getDownloadLink().getConditionalSkipReason() != this || getConditionalSkipReason().isConditionReached()`。
    pub fn is_condition_reached_for(&self, source: &DownloadLink, now_ms: i64) -> bool {
        let same_reason = matches!(
            source.get_conditional_skip_reason(),
            Some(LinkConditionalSkipReason::WaitWhile(current)) if current.identity == self.identity
        );
        !same_reason || self.reason.is_condition_reached_at(now_ms)
    }

    /// `ProxyInfoHistory.getConditionalSkipReason` 缓存校验用的同身份判断：
    /// candidate 记录的 source link id 与当前 link 的 WaitWhile 身份都匹配，且内部原因未到期。
    pub fn is_condition_reached_for_candidate(
        &self,
        source_link_id: i64,
        current_wait_while_id: Option<i64>,
        now_ms: i64,
    ) -> bool {
        source_link_id != self.source_link_id
            || current_wait_while_id != Some(self.identity)
            || self.reason.is_condition_reached_at(now_ms)
    }

    /// 对应 `getMessage(Object requestor, AbstractNode node)` 的纯逻辑部分：
    /// - `requestor == this`（`SelfRequestor`）委托内部 reason 以自身为 requestor；
    /// - `node` 是 source link 时按原 requestor 委托内部 reason；
    /// - `TaskColumn`/`FilePackageView`/`HistoryEntry`/`DownloadControllerEventPublisher`/
    ///   `DownloadsAPIV2Impl`/`ChannelCollector` 同样委托；
    /// - 其余 requestor 返回 None（CustomConditionalSkipReasonMessageIcon 未建模）。
    pub fn get_message_at(
        &self,
        now_ms: i64,
        requestor: WaitingRequestor,
        node_matches_source_link: bool,
    ) -> Option<String> {
        let delegated = match requestor {
            WaitingRequestor::SelfRequestor => WaitingRequestor::SelfRequestor,
            _ if node_matches_source_link => requestor,
            WaitingRequestor::TaskColumn
            | WaitingRequestor::FilePackageView
            | WaitingRequestor::HistoryEntry
            | WaitingRequestor::DownloadControllerEventPublisher
            | WaitingRequestor::DownloadsApiV2
            | WaitingRequestor::ChannelCollector => requestor,
            _ => return None,
        };
        <WaitingSkipReason as ConditionalSkipReason>::get_message_at(
            &self.reason,
            now_ms,
            delegated,
        )
    }
}

impl ValidatableConditionalSkipReason for WaitWhileWaitingSkipReasonIsSet {
    fn is_valid(&self) -> bool {
        WaitWhileWaitingSkipReasonIsSet::is_valid(self)
    }

    fn invalidate(&mut self) {
        WaitWhileWaitingSkipReasonIsSet::invalidate(self);
    }
}

/// 对应 `DownloadLink.conditionalSkipReason` 的实际存储类型：
/// 上游接口可指向 `WaitingSkipReason` 或 `WaitWhileWaitingSkipReasonIsSet`（及其它实现），
/// 当前已移植的两种实现用该枚举统一承载；后续新增实现可继续扩展变体。
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum LinkConditionalSkipReason {
    Waiting(WaitingSkipReason),
    WaitWhile(WaitWhileWaitingSkipReasonIsSet),
}

impl From<WaitingSkipReason> for LinkConditionalSkipReason {
    fn from(value: WaitingSkipReason) -> Self {
        Self::Waiting(value)
    }
}

impl From<WaitWhileWaitingSkipReasonIsSet> for LinkConditionalSkipReason {
    fn from(value: WaitWhileWaitingSkipReasonIsSet) -> Self {
        Self::WaitWhile(value)
    }
}

impl LinkConditionalSkipReason {
    pub fn as_waiting(&self) -> Option<&WaitingSkipReason> {
        match self {
            Self::Waiting(reason) => Some(reason),
            Self::WaitWhile(_) => None,
        }
    }

    pub fn as_wait_while(&self) -> Option<&WaitWhileWaitingSkipReasonIsSet> {
        match self {
            Self::Waiting(_) => None,
            Self::WaitWhile(reason) => Some(reason),
        }
    }

    pub fn get_cause(&self) -> WaitingCause {
        match self {
            Self::Waiting(reason) => reason.get_cause(),
            Self::WaitWhile(reason) => reason.get_cause(),
        }
    }

    pub fn get_time_out_time_stamp(&self) -> i64 {
        match self {
            Self::Waiting(reason) => reason.get_time_out_time_stamp(),
            Self::WaitWhile(reason) => reason.get_time_out_time_stamp(),
        }
    }

    pub fn get_time_out_left_at(&self, now_ms: i64) -> i64 {
        match self {
            Self::Waiting(reason) => reason.get_time_out_left_at(now_ms),
            Self::WaitWhile(reason) => reason.get_time_out_left_at(now_ms),
        }
    }

    pub fn get_time_out_left(&self) -> i64 {
        self.get_time_out_left_at(super::contract::current_time_millis())
    }

    pub fn is_valid(&self) -> bool {
        match self {
            Self::Waiting(reason) => ValidatableConditionalSkipReason::is_valid(reason),
            Self::WaitWhile(reason) => WaitWhileWaitingSkipReasonIsSet::is_valid(reason),
        }
    }

    pub fn invalidate(&mut self) {
        match self {
            Self::Waiting(reason) => ValidatableConditionalSkipReason::invalidate(reason),
            Self::WaitWhile(reason) => WaitWhileWaitingSkipReasonIsSet::invalidate(reason),
        }
    }

    /// 对应 `ConditionalSkipReason.isConditionReached()`；WaitWhile 需要 source link 当前
    /// `conditionalSkipReason` 的引用身份。
    pub fn is_condition_reached_at(&self, source: &DownloadLink, now_ms: i64) -> bool {
        match self {
            Self::Waiting(reason) => reason.is_condition_reached_at(now_ms),
            Self::WaitWhile(reason) => reason.is_condition_reached_for(source, now_ms),
        }
    }

    /// 对应 `ConditionalSkipReason.getMessage(requestor, node)`。
    pub fn get_message_at(
        &self,
        now_ms: i64,
        requestor: WaitingRequestor,
        link: Option<&DownloadLink>,
    ) -> Option<String> {
        match self {
            Self::Waiting(reason) => <WaitingSkipReason as ConditionalSkipReason>::get_message_at(
                reason, now_ms, requestor,
            ),
            Self::WaitWhile(reason) => {
                let node_matches = link
                    .map(|link| link.get_unique_id().get_id() == reason.source_link_id)
                    .unwrap_or(false);
                reason.get_message_at(now_ms, requestor, node_matches)
            }
        }
    }
}

impl ValidatableConditionalSkipReason for LinkConditionalSkipReason {
    fn is_valid(&self) -> bool {
        LinkConditionalSkipReason::is_valid(self)
    }

    fn invalidate(&mut self) {
        LinkConditionalSkipReason::invalidate(self);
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
    fn wait_while_identity_validity_and_messages_match_upstream() {
        let mut link = DownloadLink::new("file.bin", "https://example.com/file.bin", "example.com");
        let reason = WaitingSkipReason::with_timeout_timestamp(
            WaitingCause::HostTempUnavailable,
            10_000,
            Some("host wait"),
        );
        let wait = WaitWhileWaitingSkipReasonIsSet::for_link(reason.clone(), &link);
        assert_eq!(wait.get_cause(), WaitingCause::HostTempUnavailable);
        assert_eq!(wait.get_time_out_time_stamp(), 10_000);
        assert_eq!(wait.get_time_out_left_at(7_000), 3_000);
        assert_eq!(wait.get_download_link_id(), link.get_unique_id().get_id());
        assert!(wait.is_valid());

        // 上游 `link.getConditionalSkipReason() != this`：link 未持有该 WaitWhile 时为 true。
        assert!(wait.is_condition_reached_for(&link, 7_000));
        link.set_conditional_skip_reason(Some(wait.clone().into()));
        assert!(!wait.is_condition_reached_for(&link, 7_000));
        assert!(wait.is_condition_reached_for(&link, 10_000));

        // getMessage 分支：Other 不委托；TaskColumn/HistoryEntry 即使 node 非 source 也委托；
        // node==source 时按原 requestor 委托（EtaColumn 得到剩余秒数）。
        assert_eq!(
            wait.get_message_at(7_000, WaitingRequestor::Other, true),
            None
        );
        assert_eq!(
            wait.get_message_at(7_000, WaitingRequestor::TaskColumn, false)
                .as_deref(),
            Some("host wait")
        );
        assert_eq!(
            wait.get_message_at(7_000, WaitingRequestor::SelfRequestor, false)
                .as_deref(),
            Some("host wait")
        );
        assert_eq!(
            wait.get_message_at(7_000, WaitingRequestor::EtaColumn, false),
            None
        );
        assert_eq!(
            wait.get_message_at(7_000, WaitingRequestor::EtaColumn, true)
                .as_deref(),
            Some("3s")
        );

        let wrapped: LinkConditionalSkipReason = wait.clone().into();
        assert!(!wrapped.is_condition_reached_at(&link, 7_000));
        assert_eq!(
            wrapped
                .get_message_at(7_000, WaitingRequestor::HistoryEntry, Some(&link))
                .as_deref(),
            Some("host wait")
        );
        assert_eq!(
            wrapped
                .get_message_at(7_000, WaitingRequestor::EtaColumn, Some(&link))
                .as_deref(),
            Some("3s")
        );
        assert_eq!(wrapped.get_cause(), WaitingCause::HostTempUnavailable);
        assert_eq!(wrapped.get_time_out_left_at(7_000), 3_000);

        // 换成另一个 WaitWhile 后旧对象 isConditionReached() 立即为 true。
        let replacement = WaitWhileWaitingSkipReasonIsSet::for_link(reason.clone(), &link);
        assert_ne!(replacement.get_identity(), wait.get_identity());
        link.set_conditional_skip_reason(Some(replacement.into()));
        assert!(wait.is_condition_reached_for(&link, 7_000));

        // invalidate 只清包装 valid 位；isValid = valid && inner.isValid()。
        let mut invalidated = wait.clone();
        invalidated.invalidate();
        assert!(!invalidated.is_valid());
        assert!(ConditionalSkipReason::is_condition_reached_at(&reason, 7_000) == false);

        // RetryIn 无显式消息：SelfRequestor 委托内部 WaitingSkipReason 生成 Wait 文案。
        let retry = WaitWhileWaitingSkipReasonIsSet::new(
            WaitingSkipReason::with_timeout_timestamp(WaitingCause::RetryIn, 10_000, None),
            1,
        );
        assert_eq!(
            retry
                .get_message_at(7_000, WaitingRequestor::SelfRequestor, false)
                .as_deref(),
            Some("Wait 3s")
        );
        assert_eq!(
            retry.get_message_at(7_000, WaitingRequestor::EtaColumn, false),
            None
        );
        assert_eq!(
            retry
                .get_message_at(7_000, WaitingRequestor::EtaColumn, true)
                .as_deref(),
            Some("3s")
        );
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
