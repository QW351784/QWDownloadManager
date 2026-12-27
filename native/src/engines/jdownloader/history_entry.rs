//! 逐行移植自 JDownloader 2 `src/jd/controlling/downloadcontroller/HistoryEntry.java`
//! 的纯状态部分：运行中初始状态、结果原因字段、`getResultStatus` 回退链与
//! `updateResult` 的候选结果映射。
//! 上游 Copyright (C) 2009 JD-Team support@jdownloader.org（GPL-3.0，按 AGPL-3.0-or-later 兼容移植）。
//! 已补 `create` 的账号与代理网关信息采集纯逻辑（`collect_account_info` / `collect_gateway_info` /
//! `create_from_parts`，英文状态文案取自上游 `GuiTranslation` 的 `@Default` 注解与 `_AWU` 翻译表）；
//! 未移植：Swing Icon / WeakReference candidate/session/account 引用；`link` 指针由调用方传入。

use super::account::{Account, AccountError};
use super::contract::current_time_millis;
use super::contract::DownloadLink;
use super::final_link_state::FinalLinkState;
use super::proxy::{HttpProxy, ProxyType};
use super::skip_reason::SkipReason;
use super::waiting_skip_reason::{
    LinkConditionalSkipReason, WaitingCause, WaitingRequestor, WaitingSkipReason,
};

/// 对应 `GeneralSettings.getMaxDownloadLinkHistoryEntries()` 的默认值（`@DefaultIntValue(10)`）。
pub const DEFAULT_MAX_DOWNLOAD_LINK_HISTORY_ENTRIES: i32 = 10;

/// 对应 `AccountCache.ACCOUNTTYPE`（声明顺序一致）。
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum HistoryAccountType {
    Original,
    Multi,
    None,
}

impl HistoryAccountType {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Original => "ORIGINAL",
            Self::Multi => "MULTI",
            Self::None => "NONE",
        }
    }
}

/// 对应 `DownloadLinkCandidateResult.RESULT`（声明顺序一致，`ordinal` 排序依赖该顺序）。
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum HistoryResultKind {
    ConnectionTempUnavailable,
    ConnectionIssues,
    FatalError,
    Retry,
    AccountInvalid,
    AccountError,
    AccountRequired,
    AccountUnavailable,
    HosterUnavailable,
    FileUnavailable,
    ProxyUnavailable,
    IpBlocked,
    Captcha,
    PluginDefect,
    ConditionalSkipped,
    Skipped,
    Finished,
    FinishedExists,
    Failed,
    FailedIncomplete,
    FailedExists,
    OfflineTrusted,
    Stopped,
    CountryBlocked,
}

impl HistoryResultKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::ConnectionTempUnavailable => "CONNECTION_TEMP_UNAVAILABLE",
            Self::ConnectionIssues => "CONNECTION_ISSUES",
            Self::FatalError => "FATAL_ERROR",
            Self::Retry => "RETRY",
            Self::AccountInvalid => "ACCOUNT_INVALID",
            Self::AccountError => "ACCOUNT_ERROR",
            Self::AccountRequired => "ACCOUNT_REQUIRED",
            Self::AccountUnavailable => "ACCOUNT_UNAVAILABLE",
            Self::HosterUnavailable => "HOSTER_UNAVAILABLE",
            Self::FileUnavailable => "FILE_UNAVAILABLE",
            Self::ProxyUnavailable => "PROXY_UNAVAILABLE",
            Self::IpBlocked => "IP_BLOCKED",
            Self::Captcha => "CAPTCHA",
            Self::PluginDefect => "PLUGIN_DEFECT",
            Self::ConditionalSkipped => "CONDITIONAL_SKIPPED",
            Self::Skipped => "SKIPPED",
            Self::Finished => "FINISHED",
            Self::FinishedExists => "FINISHED_EXISTS",
            Self::Failed => "FAILED",
            Self::FailedIncomplete => "FAILED_INCOMPLETE",
            Self::FailedExists => "FAILED_EXISTS",
            Self::OfflineTrusted => "OFFLINE_TRUSTED",
            Self::Stopped => "STOPPED",
            Self::CountryBlocked => "COUNTRY_BLOCKED",
        }
    }
}

/// `HistoryEntry.updateResult` 读取的 `DownloadLinkCandidateResult` 字段子集。
#[derive(Clone, Debug, Default)]
pub struct HistoryResultUpdate {
    pub result: Option<HistoryResultKind>,
    pub message: Option<String>,
    pub wait_time: i64,
    pub skip_reason: Option<SkipReason>,
    pub conditional_skip: Option<LinkConditionalSkipReason>,
    pub throwable_message: Option<String>,
}

/// 对应 `jd.controlling.downloadcontroller.HistoryEntry`。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HistoryEntry {
    account_type: HistoryAccountType,
    result_icon_key: Option<String>,
    result_status: Option<String>,
    account_icon_key: Option<String>,
    gateway_icon_key: Option<String>,
    account_status: Option<String>,
    gateway_status: Option<String>,
    create_time: i64,
    result_skip_reason: Option<SkipReason>,
    result_conditional_skip_reason: Option<LinkConditionalSkipReason>,
    result_final_status: Option<FinalLinkState>,
}

/// 对应 `HistoryEntry.create(DownloadLinkCandidate)` 读取的代理选择器分支。
/// 复合选择器使用其 `toDetailsString()` 结果（调用方从 `ProxySelector::details_string` 取得）。
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum HistoryGatewaySelector<'a> {
    NoProxy,
    SingleDirect(&'a HttpProxy),
    Details(String),
}

fn is_not_empty(value: Option<&str>) -> bool {
    value.is_some_and(|text| !text.is_empty())
}

/// 对应 `HistoryEntry.collectInfo(Account, HistoryEntry)`：
/// 按上游分支写入 `accountIconKey` / `accountStatus`（英文文案与 `GuiTranslation` 默认值一致）。
pub fn collect_account_info(
    account: Option<&mut Account>,
    history: &mut HistoryEntry,
    now_ms: i64,
) {
    let Some(account) = account else {
        history.account_icon_key = Some("download".to_string());
        history.account_status = Some("Free".to_string());
        return;
    };
    if account.is_checking() {
        history.account_icon_key = Some("refresh".to_string());
        return;
    }
    let error = account.get_error();
    let error_string = account.get_error_string().map(str::to_string);
    if error.is_none() {
        history.account_icon_key = Some("ok".to_string());
        let mut ret = account
            .get_account_info()
            .and_then(|info| info.get_status())
            .unwrap_or("")
            .to_string();
        if ret.is_empty() {
            if account.is_temp_disabled_at(now_ms) {
                if is_not_empty(error_string.as_deref()) {
                    history.account_status = error_string;
                    return;
                }
                ret = "Temporarily disabled".to_string();
            } else {
                ret = "Account is ok".to_string();
            }
        } else if account.is_temp_disabled_at(now_ms) {
            if is_not_empty(error_string.as_deref()) {
                history.account_icon_key = Some("wait".to_string());
                history.account_status = error_string;
                return;
            }
            ret = format!("Temporarily disabled: {ret}");
        } else {
            ret = format!("Account is ok: {ret}");
        }
        history.account_status = Some(ret);
    } else if is_not_empty(error_string.as_deref()) {
        history.account_status = error_string;
    } else {
        match error.expect("checked above") {
            AccountError::Expired => {
                history.account_icon_key = Some("expired".to_string());
                history.account_status = Some("Account expired".to_string());
            }
            AccountError::Invalid => {
                history.account_icon_key = Some("error".to_string());
                history.account_status = Some("Invalid logins".to_string());
            }
            AccountError::PluginError => {
                history.account_icon_key = Some("error".to_string());
                history.account_status = Some("Plugin Error".to_string());
            }
            AccountError::TempDisabled => {
                history.account_icon_key = Some("wait".to_string());
                history.account_status = Some("Unknown Error".to_string());
            }
        }
    }
}

/// 对应 `HistoryEntry.create` 的网关状态分支：优先使用下载控制器的当前代理，
/// 否则按代理选择器类型（NoProxy / SingleDirectGateway / 复合选择器详情）填充。
pub fn collect_gateway_info(
    used_proxy: Option<&HttpProxy>,
    selector: Option<HistoryGatewaySelector<'_>>,
    history: &mut HistoryEntry,
) {
    if let Some(proxy) = used_proxy {
        history.gateway_status = Some(proxy.to_status_string());
        if matches!(
            proxy.proxy_type,
            ProxyType::Http
                | ProxyType::Https
                | ProxyType::Socks4
                | ProxyType::Socks4a
                | ProxyType::Socks5
        ) {
            history.gateway_icon_key = Some("proxy".to_string());
        }
    }
    if history.gateway_status.as_deref().is_none_or(str::is_empty) {
        match selector {
            Some(HistoryGatewaySelector::NoProxy) => {
                history.gateway_status = Some(HttpProxy::none().to_status_string());
            }
            Some(HistoryGatewaySelector::SingleDirect(proxy)) => {
                history.gateway_status = Some(proxy.to_status_string());
            }
            Some(HistoryGatewaySelector::Details(details)) => {
                history.gateway_icon_key = Some("proxy".to_string());
                history.gateway_status = Some(details);
            }
            None => {}
        }
    }
}

impl HistoryEntry {
    /// 对应构造器：`createTime = System.currentTimeMillis()`、
    /// `resultStatus = _GUI.T.CandidateTooltipTableModel_initColumns_running_()`（"Running"）、
    /// `resultIconKey = IconKey.ICON_PLAY`（"play"）。
    pub fn new_running() -> Self {
        Self::new_running_at(current_time_millis())
    }

    /// 测试用：指定创建时间。
    pub fn new_running_at(create_time: i64) -> Self {
        Self {
            account_type: HistoryAccountType::None,
            result_icon_key: Some("play".to_string()),
            result_status: Some("Running".to_string()),
            account_icon_key: None,
            gateway_icon_key: None,
            account_status: None,
            gateway_status: None,
            create_time,
            result_skip_reason: None,
            result_conditional_skip_reason: None,
            result_final_status: None,
        }
    }

    /// 对应 `HistoryEntry.create(DownloadLinkCandidate)` 的无候选版本：
    /// 新运行条目 + 账号信息采集 + accountType + 代理网关采集。
    pub fn create_from_parts(
        account: Option<&mut Account>,
        account_type: HistoryAccountType,
        used_proxy: Option<&HttpProxy>,
        selector: Option<HistoryGatewaySelector<'_>>,
        now_ms: i64,
    ) -> Self {
        let mut entry = Self::new_running_at(now_ms);
        collect_account_info(account, &mut entry, now_ms);
        entry.account_type = account_type;
        collect_gateway_info(used_proxy, selector, &mut entry);
        entry
    }

    /// 对应 `getResultStatus()`：非空显式文本优先，其次 SkipReason、FinalLinkState、
    /// ConditionalSkipReason（HistoryEntry 作为 requestor），都无则 None。
    pub fn get_result_status(&self, link: Option<&DownloadLink>) -> Option<String> {
        if let Some(status) = &self.result_status {
            if !status.is_empty() {
                return Some(status.clone());
            }
        }
        if let Some(reason) = self.result_skip_reason {
            return Some(reason.get_explanation_for_link(link));
        }
        if let Some(status) = self.result_final_status {
            return Some(status.get_explanation(link));
        }
        if let Some(reason) = &self.result_conditional_skip_reason {
            return reason.get_message_at(
                current_time_millis(),
                WaitingRequestor::HistoryEntry,
                link,
            );
        }
        None
    }

    pub fn get_result_status_at(&self, now_ms: i64, link: Option<&DownloadLink>) -> Option<String> {
        if let Some(status) = &self.result_status {
            if !status.is_empty() {
                return Some(status.clone());
            }
        }
        if let Some(reason) = self.result_skip_reason {
            return Some(reason.get_explanation_for_link(link));
        }
        if let Some(status) = self.result_final_status {
            return Some(status.get_explanation(link));
        }
        if let Some(reason) = &self.result_conditional_skip_reason {
            return reason.get_message_at(now_ms, WaitingRequestor::HistoryEntry, link);
        }
        None
    }

    /// 对应 `getGatewayStatus()` / `getAccountStatus()` / `getAccountType()` / `getCreateTime()`。
    pub fn get_account_status(&self) -> Option<&str> {
        self.account_status.as_deref()
    }

    pub fn get_gateway_status(&self) -> Option<&str> {
        self.gateway_status.as_deref()
    }

    pub fn get_account_type(&self) -> HistoryAccountType {
        self.account_type
    }

    pub fn get_create_time(&self) -> i64 {
        self.create_time
    }

    pub fn get_result_icon_key(&self) -> Option<&str> {
        self.result_icon_key.as_deref()
    }

    pub fn get_account_icon_key(&self) -> Option<&str> {
        self.account_icon_key.as_deref()
    }

    pub fn get_gateway_icon_key(&self) -> Option<&str> {
        self.gateway_icon_key.as_deref()
    }

    pub fn get_result_skip_reason(&self) -> Option<SkipReason> {
        self.result_skip_reason
    }

    pub fn get_result_conditional_skip_reason(&self) -> Option<&LinkConditionalSkipReason> {
        self.result_conditional_skip_reason.as_ref()
    }

    pub fn get_result_final_status(&self) -> Option<FinalLinkState> {
        self.result_final_status
    }

    /// 测试用设置器（对应上游反射/测试直接写字段）。
    pub fn set_account_type(&mut self, account_type: HistoryAccountType) {
        self.account_type = account_type;
    }

    /// 对应 `HistoryEntry.updateResult(history, candidate, DownloadLinkCandidateResult)`：
    /// 由完整候选结果对象转换为字段子集后复用同一映射。
    pub fn update_result_from_candidate(
        &mut self,
        result: Option<&super::candidate_result::DownloadLinkCandidateResult>,
    ) {
        let update = result.map(|result| result.to_history_update());
        self.update_result(update.as_ref());
    }

    /// 对应 `HistoryEntry.updateResult(HistoryEntry, DownloadLinkCandidate, DownloadLinkCandidateResult)`。
    ///
    /// 注意：与上游一致，只清 `resultStatus`/`resultIconKey`，不预先清空旧的
    /// skip/final/conditionalSkipReason 字段。
    pub fn update_result(&mut self, result: Option<&HistoryResultUpdate>) {
        self.result_status = None;
        self.result_icon_key = None;
        let Some(result) = result else {
            self.result_icon_key = Some("play".to_string());
            self.result_status = Some("Running".to_string());
            return;
        };
        let Some(kind) = result.result else {
            self.result_icon_key = Some("play".to_string());
            self.result_status = Some("Running".to_string());
            return;
        };
        match kind {
            HistoryResultKind::ProxyUnavailable => {}
            HistoryResultKind::ConditionalSkipped => {
                self.result_conditional_skip_reason = result.conditional_skip.clone();
            }
            HistoryResultKind::IpBlocked => {
                self.result_conditional_skip_reason = Some(
                    WaitingSkipReason::new(
                        WaitingCause::IpBlocked,
                        result.wait_time,
                        result.message.as_deref(),
                    )
                    .into(),
                );
            }
            HistoryResultKind::HosterUnavailable => {
                self.result_conditional_skip_reason = Some(
                    WaitingSkipReason::new(
                        WaitingCause::HostTempUnavailable,
                        result.wait_time,
                        result.message.as_deref(),
                    )
                    .into(),
                );
            }
            HistoryResultKind::FileUnavailable => {
                self.result_conditional_skip_reason = Some(
                    WaitingSkipReason::new(
                        WaitingCause::FileTempUnavailable,
                        result.wait_time,
                        result.message.as_deref(),
                    )
                    .into(),
                );
            }
            HistoryResultKind::ConnectionIssues => {
                self.result_conditional_skip_reason = Some(
                    WaitingSkipReason::new(
                        WaitingCause::ConnectionTempUnavailable,
                        result.wait_time,
                        result.message.as_deref(),
                    )
                    .into(),
                );
            }
            HistoryResultKind::Skipped => {
                self.result_skip_reason = result.skip_reason;
            }
            HistoryResultKind::PluginDefect => {
                self.result_final_status = Some(FinalLinkState::PluginDefect);
            }
            HistoryResultKind::OfflineTrusted => {
                self.result_final_status = Some(FinalLinkState::Offline);
            }
            HistoryResultKind::FinishedExists => {
                self.result_final_status = Some(FinalLinkState::FinishedMirror);
            }
            HistoryResultKind::Finished => {
                self.result_final_status = Some(FinalLinkState::Finished);
            }
            HistoryResultKind::FailedExists => {
                self.result_final_status = Some(FinalLinkState::FailedExists);
            }
            HistoryResultKind::Failed => {
                self.result_final_status = Some(FinalLinkState::Failed);
            }
            HistoryResultKind::Stopped => {
                self.result_status = Some("Interrupted".to_string());
                self.result_icon_key = Some("cancel".to_string());
            }
            HistoryResultKind::AccountError | HistoryResultKind::AccountInvalid => {
                self.result_status = result.throwable_message.clone();
                self.result_icon_key = Some("false".to_string());
            }
            HistoryResultKind::AccountUnavailable => {
                self.result_status = Some("Account unavailable".to_string());
                self.result_icon_key = Some("false".to_string());
            }
            HistoryResultKind::AccountRequired => {
                self.result_status = Some("Account required".to_string());
                self.result_icon_key = Some("false".to_string());
            }
            HistoryResultKind::Captcha => {
                self.result_skip_reason = Some(SkipReason::Captcha);
            }
            HistoryResultKind::FatalError => {
                self.result_final_status = Some(FinalLinkState::FailedFatal);
                if let Some(message) = &result.message {
                    if !message.is_empty() {
                        self.result_status = Some(message.clone());
                    }
                }
                self.result_icon_key = Some("false".to_string());
            }
            _ => {
                self.result_status = Some(kind.as_str().to_string());
                if let Some(message) = &result.message {
                    if !message.is_empty() {
                        self.result_status = Some(message.clone());
                    }
                }
            }
        }
        if self.result_status.as_deref().is_none_or(str::is_empty) {
            self.result_status = result.message.clone();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn history_entry_running_status_and_reason_fallbacks() {
        let entry = HistoryEntry::new_running_at(42);
        assert_eq!(entry.get_create_time(), 42);
        assert_eq!(entry.get_result_status(None).as_deref(), Some("Running"));
        assert_eq!(entry.get_result_icon_key(), Some("play"));
        assert_eq!(entry.get_account_type(), HistoryAccountType::None);

        let mut link = DownloadLink::new("clip.mp4", "https://example.com/clip.mp4", "example.com");
        link.set_property(
            crate::engines::jdownloader::contract::PROPERTY_CUSTOM_MESSAGE,
            crate::engines::jdownloader::contract::PropertyValue::Str("login needed".into()),
        );
        let mut entry = HistoryEntry::new_running_at(1);
        entry.update_result(Some(&HistoryResultUpdate {
            result: Some(HistoryResultKind::Skipped),
            skip_reason: Some(SkipReason::NoAccount),
            ..Default::default()
        }));
        assert_eq!(
            entry.get_result_status(Some(&link)).as_deref(),
            Some("login needed")
        );
        assert_eq!(entry.get_result_skip_reason(), Some(SkipReason::NoAccount));
        assert_eq!(entry.get_result_icon_key(), None);
    }

    #[test]
    fn history_entry_update_result_accepts_full_candidate_result() {
        use super::super::candidate_result::{CandidateThrowable, DownloadLinkCandidateResult};

        let mut entry = HistoryEntry::new_running_at(1);
        let candidate = DownloadLinkCandidateResult::new(
            HistoryResultKind::ConnectionIssues,
            Some(CandidateThrowable::other(
                "java.net.SocketTimeoutException",
                Some("read timed out"),
                Vec::new(),
            )),
            Some("example.com"),
            true,
        );
        entry.update_result_from_candidate(Some(&candidate));
        assert_eq!(entry.get_result_icon_key(), None);
        assert_eq!(entry.get_result_status(None).as_deref(), None);
        assert!(entry.get_result_conditional_skip_reason().is_some());

        let skipped = DownloadLinkCandidateResult::skipped(SkipReason::DiskFull, None, None, false);
        entry.update_result_from_candidate(Some(&skipped));
        assert_eq!(entry.get_result_skip_reason(), Some(SkipReason::DiskFull));
        assert_eq!(
            entry.get_result_status(None).as_deref(),
            Some("Skipped - Disk is full")
        );

        entry.update_result_from_candidate(None);
        assert_eq!(entry.get_result_status(None).as_deref(), Some("Running"));
        assert_eq!(entry.get_result_icon_key(), Some("play"));
    }

    #[test]
    fn history_entry_update_result_maps_candidate_outcomes() {
        let mut entry = HistoryEntry::new_running_at(1);
        entry.update_result(Some(&HistoryResultUpdate {
            result: Some(HistoryResultKind::Stopped),
            ..Default::default()
        }));
        assert_eq!(
            entry.get_result_status(None).as_deref(),
            Some("Interrupted")
        );
        assert_eq!(entry.get_result_icon_key(), Some("cancel"));

        entry.update_result(Some(&HistoryResultUpdate {
            result: Some(HistoryResultKind::Finished),
            ..Default::default()
        }));
        assert_eq!(entry.get_result_status(None).as_deref(), Some("Finished"));
        assert_eq!(
            entry.get_result_final_status(),
            Some(FinalLinkState::Finished)
        );

        entry.update_result(Some(&HistoryResultUpdate {
            result: Some(HistoryResultKind::FatalError),
            message: Some("fatal detail".into()),
            ..Default::default()
        }));
        assert_eq!(
            entry.get_result_final_status(),
            Some(FinalLinkState::FailedFatal)
        );
        assert_eq!(
            entry.get_result_status(None).as_deref(),
            Some("fatal detail")
        );
        assert_eq!(entry.get_result_icon_key(), Some("false"));

        entry.update_result(Some(&HistoryResultUpdate {
            result: Some(HistoryResultKind::FileUnavailable),
            wait_time: 10_000,
            message: Some("gone".into()),
            ..Default::default()
        }));
        assert_eq!(entry.get_result_status(None).as_deref(), Some("gone"));
        let reason = entry.get_result_conditional_skip_reason().unwrap();
        assert_eq!(reason.get_cause(), WaitingCause::FileTempUnavailable);

        entry.update_result(Some(&HistoryResultUpdate {
            result: Some(HistoryResultKind::Retry),
            message: Some(String::new()),
            ..Default::default()
        }));
        assert_eq!(entry.get_result_status(None).as_deref(), Some("RETRY"));

        entry.update_result(Some(&HistoryResultUpdate {
            result: Some(HistoryResultKind::AccountError),
            throwable_message: Some("bad login".into()),
            ..Default::default()
        }));
        assert_eq!(entry.get_result_status(None).as_deref(), Some("bad login"));
        assert_eq!(entry.get_result_icon_key(), Some("false"));

        entry.update_result(None);
        assert_eq!(entry.get_result_status(None).as_deref(), Some("Running"));
        assert_eq!(entry.get_result_icon_key(), Some("play"));
    }

    fn account_with_status(status: Option<&str>) -> Account {
        let mut info = crate::engines::jdownloader::account::AccountInfo::new();
        info.set_status(status);
        let mut account = Account::new("user", "pass");
        account.set_account_info(Some(info));
        account
    }

    #[test]
    fn collect_account_info_matches_upstream_status_and_icon_branches() {
        let mut entry = HistoryEntry::new_running_at(1);
        collect_account_info(None, &mut entry, 1);
        assert_eq!(entry.get_account_icon_key(), Some("download"));
        assert_eq!(entry.get_account_status(), Some("Free"));

        // isChecking 分支只设置 refresh 图标，不改状态文本。
        let mut checking = Account::new("u", "p");
        checking.set_checking(true);
        let mut entry = HistoryEntry::new_running_at(1);
        collect_account_info(Some(&mut checking), &mut entry, 1);
        assert_eq!(entry.get_account_icon_key(), Some("refresh"));
        assert_eq!(entry.get_account_status(), None);

        // 账号正常、无状态文本。
        let mut ok = Account::new("u", "p");
        let mut entry = HistoryEntry::new_running_at(1);
        collect_account_info(Some(&mut ok), &mut entry, 1);
        assert_eq!(entry.get_account_icon_key(), Some("ok"));
        assert_eq!(entry.get_account_status(), Some("Account is ok"));

        // 账号正常、有状态文本。
        let mut ok_status = account_with_status(Some("Premium"));
        let mut entry = HistoryEntry::new_running_at(1);
        collect_account_info(Some(&mut ok_status), &mut entry, 1);
        assert_eq!(entry.get_account_icon_key(), Some("ok"));
        assert_eq!(entry.get_account_status(), Some("Account is ok: Premium"));

        // 临时禁用实际由 AccountError::TempDisabled 表示，走上游 error 分支。
        let mut disabled = Account::new("u", "p");
        disabled.set_temp_disabled(true, 100);
        let mut entry = HistoryEntry::new_running_at(1);
        collect_account_info(Some(&mut disabled), &mut entry, 200);
        assert_eq!(entry.get_account_icon_key(), Some("wait"));
        assert_eq!(entry.get_account_status(), Some("Unknown Error"));

        let mut disabled_status = account_with_status(Some("Premium"));
        disabled_status.set_temp_disabled(true, 100);
        let mut entry = HistoryEntry::new_running_at(1);
        collect_account_info(Some(&mut disabled_status), &mut entry, 200);
        assert_eq!(entry.get_account_icon_key(), Some("wait"));
        assert_eq!(entry.get_account_status(), Some("Unknown Error"));

        // 有错误文本时优先展示错误文本，不写图标。
        let mut disabled_with_status = account_with_status(Some("Premium"));
        disabled_with_status.set_error(
            Some(AccountError::TempDisabled),
            300,
            Some("try later"),
            false,
            100,
        );
        let mut entry = HistoryEntry::new_running_at(1);
        collect_account_info(Some(&mut disabled_with_status), &mut entry, 200);
        assert_eq!(entry.get_account_icon_key(), None);
        assert_eq!(entry.get_account_status(), Some("try later"));
    }

    #[test]
    fn collect_account_info_maps_error_types_and_custom_error_text() {
        let cases = [
            (AccountError::Expired, "expired", "Account expired"),
            (AccountError::Invalid, "error", "Invalid logins"),
            (AccountError::PluginError, "error", "Plugin Error"),
            (AccountError::TempDisabled, "wait", "Unknown Error"),
        ];
        for (error, icon, status) in cases {
            let mut account = Account::new("u", "p");
            account.set_error(Some(error), 1000, None, false, 100);
            let mut entry = HistoryEntry::new_running_at(1);
            collect_account_info(Some(&mut account), &mut entry, 200);
            assert_eq!(entry.get_account_icon_key(), Some(icon));
            assert_eq!(entry.get_account_status(), Some(status));
        }

        let mut custom = Account::new("u", "p");
        custom.set_error(Some(AccountError::Invalid), -1, Some("captcha"), false, 100);
        let mut entry = HistoryEntry::new_running_at(1);
        collect_account_info(Some(&mut custom), &mut entry, 200);
        assert_eq!(entry.get_account_icon_key(), None);
        assert_eq!(entry.get_account_status(), Some("captcha"));
    }

    #[test]
    fn collect_gateway_info_prefers_used_proxy_then_selector_variants() {
        let mut entry = HistoryEntry::new_running_at(1);
        let http = HttpProxy::new(ProxyType::Http, "proxy.local", 8080);
        collect_gateway_info(
            Some(&http),
            Some(HistoryGatewaySelector::Details("ignored".into())),
            &mut entry,
        );
        assert_eq!(
            entry.get_gateway_status(),
            Some("proxy.local:8080 (Http Proxy)")
        );
        assert_eq!(entry.get_gateway_icon_key(), Some("proxy"));

        let mut entry = HistoryEntry::new_running_at(1);
        collect_gateway_info(Some(&HttpProxy::none()), None, &mut entry);
        assert_eq!(entry.get_gateway_status(), Some("Direct"));
        assert_eq!(entry.get_gateway_icon_key(), None);

        let mut entry = HistoryEntry::new_running_at(1);
        collect_gateway_info(None, Some(HistoryGatewaySelector::NoProxy), &mut entry);
        assert_eq!(entry.get_gateway_status(), Some("Direct"));
        assert_eq!(entry.get_gateway_icon_key(), None);

        let direct = HttpProxy::new(ProxyType::Direct, "gw", 0).with_local("127.0.0.1");
        let mut entry = HistoryEntry::new_running_at(1);
        collect_gateway_info(
            None,
            Some(HistoryGatewaySelector::SingleDirect(&direct)),
            &mut entry,
        );
        assert_eq!(entry.get_gateway_status(), Some("Direct 127.0.0.1"));
        assert_eq!(entry.get_gateway_icon_key(), None);

        let mut entry = HistoryEntry::new_running_at(1);
        collect_gateway_info(
            None,
            Some(HistoryGatewaySelector::Details("Custom gateway".into())),
            &mut entry,
        );
        assert_eq!(entry.get_gateway_status(), Some("Custom gateway"));
        assert_eq!(entry.get_gateway_icon_key(), Some("proxy"));

        let mut entry = HistoryEntry::new_running_at(1);
        collect_gateway_info(None, None, &mut entry);
        assert_eq!(entry.get_gateway_status(), None);
        assert_eq!(entry.get_gateway_icon_key(), None);
    }

    #[test]
    fn create_from_parts_combines_account_type_and_gateway() {
        let mut account = account_with_status(Some("Premium"));
        let entry = HistoryEntry::create_from_parts(
            Some(&mut account),
            HistoryAccountType::Original,
            None,
            Some(HistoryGatewaySelector::NoProxy),
            1234,
        );
        assert_eq!(entry.get_create_time(), 1234);
        assert_eq!(entry.get_account_type(), HistoryAccountType::Original);
        assert_eq!(entry.get_account_icon_key(), Some("ok"));
        assert_eq!(entry.get_account_status(), Some("Account is ok: Premium"));
        assert_eq!(entry.get_gateway_status(), Some("Direct"));
        assert_eq!(entry.get_result_status(None).as_deref(), Some("Running"));
    }

    #[test]
    fn wait_while_conditional_skip_status_uses_inner_message() {
        let mut entry = HistoryEntry::new_running_at(0);
        let wait = super::super::waiting_skip_reason::WaitWhileWaitingSkipReasonIsSet::new(
            WaitingSkipReason::with_timeout_timestamp(
                WaitingCause::HostTempUnavailable,
                10_000,
                Some("wait host"),
            ),
            7,
        );
        entry.update_result(Some(&HistoryResultUpdate {
            result: Some(HistoryResultKind::ConditionalSkipped),
            conditional_skip: Some(wait.into()),
            ..Default::default()
        }));
        assert_eq!(
            entry.get_result_status_at(5_000, None).as_deref(),
            Some("wait host")
        );
        assert!(entry
            .get_result_conditional_skip_reason()
            .unwrap()
            .as_wait_while()
            .is_some());
    }
}
