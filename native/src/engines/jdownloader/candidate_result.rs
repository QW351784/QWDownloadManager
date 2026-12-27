//! 逐行移植自 JDownloader 2 `src/jd/controlling/downloadcontroller/DownloadLinkCandidateResult.java`：
//! 结果枚举/跳过原因/条件跳过/起止时间/等待时间/剩余时间/`getErrorID()` 与 `toString()`。
//! 上游 Copyright (C) 2009 JD-Team support@jdownloader.org（GPL-3.0，按 AGPL-3.0-or-later 兼容移植）。
//! 说明：Java `Throwable` 以 `CandidateThrowable` 轻量表达（异常类型、消息、字符串堆栈帧）；
//! `BrowserException.removeRequest()` 仅为清理请求引用的副作用，本模型无请求对象，不适用。

use super::contract::{current_time_millis, PluginException};
use super::history_entry::{HistoryResultKind, HistoryResultUpdate};
use super::skip_reason::SkipReason;
use super::waiting_skip_reason::LinkConditionalSkipReason;

/// 对应 Java `StackTraceElement` 中 `getErrorID()` 读取的两个字段。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StackFrame {
    /// 对应 `StackTraceElement.toString()`（如 `jd.plugins.hoster.XYZ.doDownload(XYZ.java:42)`）。
    pub text: String,
    /// 对应 `StackTraceElement.getLineNumber()`；未知为 -1。
    pub line_number: i32,
}

impl StackFrame {
    pub fn new(text: impl Into<String>, line_number: i32) -> Self {
        Self {
            text: text.into(),
            line_number,
        }
    }
}

/// Java `Throwable` 在本模型中的最小分类（`getErrorID()` 仅区分 `PluginException` 与其它）。
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CandidateThrowableKind {
    /// `jd.plugins.PluginException`。
    PluginException(PluginException),
    /// 任意非 `PluginException` 异常；`class_name` 对应 `getClass().getName()`。
    Other {
        class_name: String,
        message: Option<String>,
    },
}

/// 对应 `DownloadLinkCandidateResult.throwable`（Java `Throwable`）。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CandidateThrowable {
    pub kind: CandidateThrowableKind,
    pub stack: Vec<StackFrame>,
}

impl CandidateThrowable {
    pub fn plugin_exception(exception: PluginException, stack: Vec<StackFrame>) -> Self {
        Self {
            kind: CandidateThrowableKind::PluginException(exception),
            stack,
        }
    }

    pub fn other(
        class_name: impl Into<String>,
        message: Option<&str>,
        stack: Vec<StackFrame>,
    ) -> Self {
        Self {
            kind: CandidateThrowableKind::Other {
                class_name: class_name.into(),
                message: message.map(str::to_string),
            },
            stack,
        }
    }

    /// 对应 `Throwable.getMessage()`（`PluginException` 取构造器英文消息字段）。
    pub fn get_message(&self) -> Option<&str> {
        match &self.kind {
            CandidateThrowableKind::PluginException(exception) => exception
                .link_status
                .error_message
                .as_deref()
                .filter(|message| !message.is_empty())
                .or(exception
                    .reason
                    .as_deref()
                    .filter(|reason| !reason.is_empty())),
            CandidateThrowableKind::Other { message, .. } => message.as_deref(),
        }
    }

    /// 对应 `Throwable.toString()`：`PluginException` 走其覆写格式。
    pub fn to_upstream_string(&self) -> String {
        match &self.kind {
            CandidateThrowableKind::PluginException(exception) => {
                let status = exception.link_status.status_label();
                match exception
                    .link_status
                    .error_message
                    .as_deref()
                    .filter(|message| !message.is_empty())
                {
                    Some(message) => format!(
                        "jd.plugins.PluginException: {message}->{status}|Value:{}",
                        exception.value
                    ),
                    None => format!(
                        "jd.plugins.PluginException: {status}|Value:{}",
                        exception.value
                    ),
                }
            }
            CandidateThrowableKind::Other {
                class_name,
                message,
            } => match message {
                Some(message) => format!("{class_name}: {message}"),
                None => class_name.clone(),
            },
        }
    }
}

/// 对应 `jd.controlling.downloadcontroller.DownloadLinkCandidateResult`。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DownloadLinkCandidateResult {
    result: HistoryResultKind,
    skip_reason: Option<SkipReason>,
    start_time: i64,
    wait_time: i64,
    message: Option<String>,
    last_plugin_host: Option<String>,
    reached_download_interface: bool,
    time_stamp: i64,
    finish_time: i64,
    conditional_skip: Option<LinkConditionalSkipReason>,
    throwable: Option<CandidateThrowable>,
}

impl DownloadLinkCandidateResult {
    /// 对应 `(RESULT result, ConditionalSkipReason conditionalSkip, SkipReason skipReason,
    /// Throwable throwable, String lastPluginHost, boolean reachedDownloadInterface)` 私有构造器。
    fn private_new(
        result: HistoryResultKind,
        conditional_skip: Option<LinkConditionalSkipReason>,
        skip_reason: Option<SkipReason>,
        throwable: Option<CandidateThrowable>,
        last_plugin_host: Option<&str>,
        reached_download_interface: bool,
    ) -> Self {
        Self {
            result,
            skip_reason,
            start_time: -1,
            wait_time: -1,
            message: None,
            last_plugin_host: last_plugin_host.map(str::to_string),
            reached_download_interface,
            time_stamp: current_time_millis(),
            finish_time: -1,
            conditional_skip,
            throwable,
        }
    }

    /// 对应 `(ConditionalSkipReason, Throwable, String, boolean)`：
    /// 结果为 `CONDITIONAL_SKIPPED`。
    pub fn conditional_skipped(
        conditional_skip: impl Into<LinkConditionalSkipReason>,
        throwable: Option<CandidateThrowable>,
        last_plugin_host: Option<&str>,
        reached_download_interface: bool,
    ) -> Self {
        Self::private_new(
            HistoryResultKind::ConditionalSkipped,
            Some(conditional_skip.into()),
            None,
            throwable,
            last_plugin_host,
            reached_download_interface,
        )
    }

    /// 对应 `(RESULT, Throwable, String, boolean)`。
    pub fn new(
        result: HistoryResultKind,
        throwable: Option<CandidateThrowable>,
        last_plugin_host: Option<&str>,
        reached_download_interface: bool,
    ) -> Self {
        Self::private_new(
            result,
            None,
            None,
            throwable,
            last_plugin_host,
            reached_download_interface,
        )
    }

    /// 对应 `(SkipReason, Throwable, String, boolean)`：结果为 `SKIPPED`。
    pub fn skipped(
        skip_reason: SkipReason,
        throwable: Option<CandidateThrowable>,
        last_plugin_host: Option<&str>,
        reached_download_interface: bool,
    ) -> Self {
        Self::private_new(
            HistoryResultKind::Skipped,
            None,
            Some(skip_reason),
            throwable,
            last_plugin_host,
            reached_download_interface,
        )
    }

    /// 对应 `getResult()`。
    pub fn get_result(&self) -> HistoryResultKind {
        self.result
    }

    /// 对应 `getSkipReason()`。
    pub fn get_skip_reason(&self) -> Option<SkipReason> {
        self.skip_reason
    }

    /// 对应 `getConditionalSkip()`。
    pub fn get_conditional_skip(&self) -> Option<&LinkConditionalSkipReason> {
        self.conditional_skip.as_ref()
    }

    /// 对应 `getThrowable()`。
    pub fn get_throwable(&self) -> Option<&CandidateThrowable> {
        self.throwable.as_ref()
    }

    /// 对应 `getLastPluginHost()`。
    pub fn get_last_plugin_host(&self) -> Option<&str> {
        self.last_plugin_host.as_deref()
    }

    /// 对应 `getMessage()`。
    pub fn get_message(&self) -> Option<&str> {
        self.message.as_deref()
    }

    /// 对应 `setMessage(String)`。
    pub fn set_message(&mut self, message: Option<&str>) {
        self.message = message.map(str::to_string);
    }

    /// 对应 `getWaitTime()`。
    pub fn get_wait_time(&self) -> i64 {
        self.wait_time
    }

    /// 对应 `setWaitTime(long)`：下限 -1。
    pub fn set_wait_time(&mut self, wait_time: i64) {
        self.wait_time = wait_time.max(-1);
    }

    /// 对应 `getStartTime()`。
    pub fn get_start_time(&self) -> i64 {
        self.start_time
    }

    /// 对应 `setStartTime(long)`：下限 -1。
    pub fn set_start_time(&mut self, start_time: i64) {
        self.start_time = start_time.max(-1);
    }

    /// 对应 `getFinishTime()`：未显式设置（-1）时返回 `timeStamp`。
    pub fn get_finish_time(&self) -> i64 {
        if self.finish_time == -1 {
            self.time_stamp
        } else {
            self.finish_time
        }
    }

    /// 对应 `setFinishTime(long)`：下限 -1。
    pub fn set_finish_time(&mut self, finish_time: i64) {
        self.finish_time = finish_time.max(-1);
    }

    /// 对应 `getTimeStamp()`。
    pub fn get_time_stamp(&self) -> i64 {
        self.time_stamp
    }

    /// 对应 `isReachedDownloadInterface()`。
    pub fn is_reached_download_interface(&self) -> bool {
        self.reached_download_interface
    }

    /// 对应 `getRemainingTime()`（指定当前时间）：`finishTime > 0 && waitTime > 0` 时
    /// `max(0, finishTime + waitTime - now)`，否则 -1。
    pub fn get_remaining_time_at(&self, now_ms: i64) -> i64 {
        let finish_time = self.get_finish_time();
        let wait_time = self.get_wait_time();
        if finish_time > 0 && wait_time > 0 {
            return (finish_time.saturating_add(wait_time) - now_ms).max(0);
        }
        -1
    }

    pub fn get_remaining_time(&self) -> i64 {
        self.get_remaining_time_at(current_time_millis())
    }

    /// 对应 `getErrorID()`：优先从异常/堆栈构造错误 ID，否则对特定结果返回枚举名。
    pub fn get_error_id(&self) -> Option<String> {
        if let Some(throwable) = &self.throwable {
            if !throwable.stack.is_empty() {
                let mut sb = match &throwable.kind {
                    CandidateThrowableKind::PluginException(exception) => {
                        let message = exception
                            .link_status
                            .error_message
                            .as_deref()
                            .unwrap_or("null");
                        format!(
                            "PluginException: {message}({})",
                            exception.link_status.status_label()
                        )
                    }
                    CandidateThrowableKind::Other {
                        class_name,
                        message,
                    } => format!("{class_name} : {}", message.as_deref().unwrap_or("null")),
                };
                let mut sb2 = sb.clone();
                let mut found = false;
                let mut found2 = false;
                for frame in &throwable.stack {
                    if !sb.is_empty() {
                        sb.push_str("\r\n");
                    }
                    sb.push_str(&frame.text);
                    if !found2 {
                        if !sb2.is_empty() {
                            sb2.push_str("\r\n");
                        }
                        sb2.push_str(&frame.text);
                    }
                    if frame.line_number >= 0 {
                        found2 = true;
                    }
                    if frame.text.starts_with("jd.plugins.hoster.") {
                        found = true;
                        break;
                    }
                }
                if found {
                    return Some(sb);
                } else if found2 {
                    return Some(sb2);
                } else {
                    return Some(throwable.stack[0].text.clone());
                }
            } else {
                return Some(throwable.to_upstream_string());
            }
        }
        match self.result {
            HistoryResultKind::Failed
            | HistoryResultKind::FailedIncomplete
            | HistoryResultKind::FatalError
            | HistoryResultKind::FileUnavailable
            | HistoryResultKind::HosterUnavailable
            | HistoryResultKind::PluginDefect => Some(self.result.as_str().to_string()),
            _ => None,
        }
    }

    /// 对应 `toString()`：`RESULT:<name>|SkipReason:<name|null>|Message:<msg|null>|Wait:<n>|ReachedDownloadInterface:<bool>`。
    pub fn to_upstream_string(&self) -> String {
        let skip_reason = self.skip_reason.map(SkipReason::as_str).unwrap_or("null");
        let message = self.message.as_deref().unwrap_or("null");
        format!(
            "RESULT:{}|SkipReason:{}|Message:{}|Wait:{}|ReachedDownloadInterface:{}",
            self.result.as_str(),
            skip_reason,
            message,
            self.wait_time,
            self.reached_download_interface
        )
    }

    /// 转换为 `HistoryEntry.updateResult` 使用的字段子集。
    pub fn to_history_update(&self) -> HistoryResultUpdate {
        HistoryResultUpdate {
            result: Some(self.result),
            message: self.message.clone(),
            wait_time: self.wait_time,
            skip_reason: self.skip_reason,
            conditional_skip: self.conditional_skip.clone(),
            throwable_message: self
                .throwable
                .as_ref()
                .and_then(CandidateThrowable::get_message)
                .map(str::to_string),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engines::jdownloader::contract::link_status;
    use crate::engines::jdownloader::waiting_skip_reason::WaitingSkipReason;

    #[test]
    fn candidate_result_constructors_and_time_fields_match_upstream() {
        let before = current_time_millis();
        let mut result = DownloadLinkCandidateResult::skipped(
            SkipReason::Captcha,
            None,
            Some("example.com"),
            true,
        );
        assert_eq!(result.get_result(), HistoryResultKind::Skipped);
        assert_eq!(result.get_skip_reason(), Some(SkipReason::Captcha));
        assert_eq!(result.get_last_plugin_host(), Some("example.com"));
        assert!(result.is_reached_download_interface());
        assert_eq!(result.get_start_time(), -1);
        assert_eq!(result.get_wait_time(), -1);
        assert!(result.get_time_stamp() >= before);
        assert_eq!(result.get_finish_time(), result.get_time_stamp());
        assert_eq!(result.get_remaining_time(), -1);

        result.set_wait_time(-5);
        result.set_start_time(-9);
        result.set_finish_time(-2);
        assert_eq!(result.get_wait_time(), -1);
        assert_eq!(result.get_start_time(), -1);
        assert_eq!(result.get_finish_time(), result.get_time_stamp());

        result.set_finish_time(1_000);
        result.set_wait_time(500);
        assert_eq!(result.get_finish_time(), 1_000);
        assert_eq!(result.get_remaining_time_at(1_200), 300);
        assert_eq!(result.get_remaining_time_at(2_000), 0);

        result.set_message(Some("boom"));
        assert_eq!(
            result.to_upstream_string(),
            "RESULT:SKIPPED|SkipReason:CAPTCHA|Message:boom|Wait:500|ReachedDownloadInterface:true"
        );

        let reason = WaitingSkipReason::with_timeout_timestamp(
            super::super::waiting_skip_reason::WaitingCause::IpBlocked,
            2_000,
            None,
        );
        let conditional =
            DownloadLinkCandidateResult::conditional_skipped(reason, None, None, false);
        assert_eq!(
            conditional.get_result(),
            HistoryResultKind::ConditionalSkipped
        );
        assert!(conditional.get_conditional_skip().is_some());
    }

    #[test]
    fn candidate_result_error_id_matches_result_and_throwable_rules() {
        for kind in [
            HistoryResultKind::Failed,
            HistoryResultKind::FailedIncomplete,
            HistoryResultKind::FatalError,
            HistoryResultKind::FileUnavailable,
            HistoryResultKind::HosterUnavailable,
            HistoryResultKind::PluginDefect,
        ] {
            let result = DownloadLinkCandidateResult::new(kind, None, None, false);
            assert_eq!(
                result.get_error_id().as_deref(),
                Some(kind.as_str()),
                "{kind:?}"
            );
        }
        assert_eq!(
            DownloadLinkCandidateResult::new(HistoryResultKind::Finished, None, None, false)
                .get_error_id(),
            None
        );

        let ex = PluginException::with_value(link_status::ERROR_RETRY, Some("try later"), 7);
        let throwable = CandidateThrowable::plugin_exception(
            ex,
            vec![
                StackFrame::new(
                    "jd.plugins.PluginException.<init>(PluginException.java:-1)",
                    -1,
                ),
                StackFrame::new("jd.plugins.hoster.Example.doDownload(Example.java:42)", 42),
                StackFrame::new("after(Other.java:1)", 1),
            ],
        );
        assert_eq!(throwable.get_message(), Some("try later"));
        assert_eq!(
            throwable.to_upstream_string(),
            "jd.plugins.PluginException: try later->ERROR_RETRY|Value:7"
        );
        let result = DownloadLinkCandidateResult::new(
            HistoryResultKind::Failed,
            Some(throwable),
            None,
            false,
        );
        assert_eq!(
            result.get_error_id().as_deref(),
            Some(
                "PluginException: try later(ERROR_RETRY)\r\njd.plugins.PluginException.<init>(PluginException.java:-1)\r\njd.plugins.hoster.Example.doDownload(Example.java:42)"
            )
        );

        let generic = CandidateThrowable::other(
            "java.net.UnknownHostException",
            Some("example.com"),
            vec![
                StackFrame::new("Helper.call(Helper.java:-1)", -1),
                StackFrame::new("Entry.main(Entry.java:10)", 10),
                StackFrame::new("later(Other.java:20)", 20),
            ],
        );
        assert_eq!(
            generic.to_upstream_string(),
            "java.net.UnknownHostException: example.com"
        );
        let result = DownloadLinkCandidateResult::new(
            HistoryResultKind::ConnectionIssues,
            Some(generic.clone()),
            None,
            false,
        );
        assert_eq!(
            result.get_error_id().as_deref(),
            Some("java.net.UnknownHostException : example.com\r\nHelper.call(Helper.java:-1)\r\nEntry.main(Entry.java:10)")
        );

        let no_line_numbers = CandidateThrowable::other(
            "java.io.IOException",
            None,
            vec![StackFrame::new("only(NoLine.java:-1)", -1)],
        );
        let result = DownloadLinkCandidateResult::new(
            HistoryResultKind::ConnectionIssues,
            Some(no_line_numbers),
            None,
            false,
        );
        assert_eq!(
            result.get_error_id().as_deref(),
            Some("only(NoLine.java:-1)")
        );

        let bare = CandidateThrowable::other("java.lang.RuntimeException", None, vec![]);
        let result =
            DownloadLinkCandidateResult::new(HistoryResultKind::Failed, Some(bare), None, false);
        assert_eq!(
            result.get_error_id().as_deref(),
            Some("java.lang.RuntimeException")
        );
    }

    #[test]
    fn candidate_result_history_update_includes_throwable_message() {
        let throwable =
            CandidateThrowable::other("java.io.IOException", Some("disk gone"), Vec::new());
        let result = DownloadLinkCandidateResult::new(
            HistoryResultKind::AccountError,
            Some(throwable),
            None,
            false,
        );
        let update = result.to_history_update();
        assert_eq!(update.result, Some(HistoryResultKind::AccountError));
        assert_eq!(update.throwable_message.as_deref(), Some("disk gone"));
    }
}
