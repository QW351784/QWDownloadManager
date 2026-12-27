//! 逐行移植自 JDownloader 2 `src/jd/controlling/downloadcontroller/ProxyInfoHistory.java`：
//! 按代理选择器/插件 host/账号分组的等待跳过原因历史、同 cause 超时替换、阻塞结果生成、
//! 失效/到期清理与按 cause/代理/host 查询。
//! 上游 Copyright (C) 2009 JD-Team support@jdownloader.org（GPL-3.0，按 AGPL-3.0-or-later 兼容移植）。
//! 说明：上游 `AbstractProxySelectorImpl`/`Account` 引用在移植层以代理键字符串与账号逻辑键表示；
//! `getConditionalSkipReason` 与容器 `waitWhile` 缓存已按 `WaitWhileWaitingSkipReasonIsSet` 移植，
//! 上游 `link.getConditionalSkipReason() != this` 的引用身份用 candidate 的 `link_id` 与
//! `current_wait_while_id` 表达；`finalize` 等 Swing/GUI 部分未移植。

use std::sync::atomic::{AtomicU64, Ordering};

use super::candidate_result::DownloadLinkCandidateResult;
use super::history_entry::HistoryResultKind;
use super::waiting_skip_reason::{
    ValidatableConditionalSkipReason, WaitWhileWaitingSkipReasonIsSet, WaitingCause,
    WaitingSkipReason,
};

static NEXT_CONTAINER_ID: AtomicU64 = AtomicU64::new(1);

/// ProxyInfoHistory API 所需的候选快照：
/// `proxy_selector` 对应 `candidate.getProxySelector()`（None 对应 null）；
/// `plugin_host` 对应 `candidate.getCachedAccount().getPlugin().getHost()`；
/// `dl_host` 对应 `candidate.getLink().getHost()`；
/// `account_key` 对应 `candidate.getCachedAccount().getAccount()`（逻辑身份，None 对应 null）。
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct ProxyHistoryCandidate {
    pub proxy_selector: Option<String>,
    pub plugin_host: String,
    pub dl_host: String,
    pub account_key: Option<String>,
    /// 对应 `candidate.getLink().getUniqueID().getID()`，用于构造/校验
    /// `WaitWhileWaitingSkipReasonIsSet` 的 source link 身份；默认 0（未绑定具体 link）。
    pub link_id: i64,
    /// 对应 source link 当前 `getConditionalSkipReason()` 若为 WaitWhile 时的对象身份；
    /// `None` 表示当前 link 未持有 WaitWhile（因此缓存对象 `isConditionReached()` 为 true）。
    pub current_wait_while_id: Option<i64>,
}

impl ProxyHistoryCandidate {
    pub fn new(
        proxy_selector: Option<&str>,
        plugin_host: impl Into<String>,
        dl_host: impl Into<String>,
        account_key: Option<&str>,
    ) -> Self {
        Self {
            proxy_selector: proxy_selector.map(str::to_string),
            plugin_host: plugin_host.into(),
            dl_host: dl_host.into(),
            account_key: account_key.map(str::to_string),
            link_id: 0,
            current_wait_while_id: None,
        }
    }

    /// 测试/调用方绑定 candidate.getLink() 的 UniqueAlltimeID。
    pub fn with_link_id(mut self, link_id: i64) -> Self {
        self.link_id = link_id;
        self
    }

    /// 测试/调用方同步 source link 当前持有的 WaitWhile 身份（对应 `link.getConditionalSkipReason()`）。
    pub fn with_current_wait_while_id(mut self, identity: Option<i64>) -> Self {
        self.current_wait_while_id = identity;
        self
    }
}

/// 对应 `ProxyInfoHistory.WaitingSkipReasonContainer`。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ProxyWaitingSkipReasonContainer {
    id: u64,
    skip_reason: WaitingSkipReason,
    /// 对应上游 `WaitingSkipReasonContainer.waitWhile` 缓存。
    wait_while: Option<WaitWhileWaitingSkipReasonIsSet>,
    acchost: String,
    dl_host: String,
    proxy_selector: Option<String>,
    account_key: Option<String>,
}

impl ProxyWaitingSkipReasonContainer {
    fn new(skip_reason: WaitingSkipReason, candidate: &ProxyHistoryCandidate) -> Self {
        Self {
            id: NEXT_CONTAINER_ID.fetch_add(1, Ordering::Relaxed),
            skip_reason,
            wait_while: None,
            acchost: candidate.plugin_host.clone(),
            dl_host: candidate.dl_host.clone(),
            proxy_selector: candidate.proxy_selector.clone(),
            account_key: candidate.account_key.clone(),
        }
    }

    /// 对应 `invalidate()`：`skipReason.invalidate()`。
    pub fn invalidate(&mut self) {
        ValidatableConditionalSkipReason::invalidate(&mut self.skip_reason);
    }

    pub fn get_acc_host(&self) -> &str {
        &self.acchost
    }

    pub fn get_dl_host(&self) -> &str {
        &self.dl_host
    }

    pub fn get_waiting_skip_reason(&self) -> &WaitingSkipReason {
        &self.skip_reason
    }

    /// 对应上游包私有字段 `waitWhile`（缓存最近一次生成的 WaitWhile 包装）。
    pub fn get_wait_while(&self) -> Option<&WaitWhileWaitingSkipReasonIsSet> {
        self.wait_while.as_ref()
    }

    pub fn get_proxy_selector(&self) -> Option<&str> {
        self.proxy_selector.as_deref()
    }

    pub fn get_account_key(&self) -> Option<&str> {
        self.account_key.as_deref()
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
struct ProxyHistoryGroup {
    proxy_selector: String,
    hosts: Vec<(
        String,
        Vec<(Option<String>, Vec<ProxyWaitingSkipReasonContainer>)>,
    )>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct CauseGroup {
    cause: WaitingCause,
    proxies: Vec<(String, Vec<ProxyWaitingSkipReasonContainer>)>,
}

/// 对应 `jd.controlling.downloadcontroller.ProxyInfoHistory`。
/// `history`/`causeMapping` 以有序 `Vec` 模拟上游 `LinkedHashMap` 插入顺序。
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ProxyInfoHistory {
    cause_mapping: Vec<CauseGroup>,
    history: Vec<ProxyHistoryGroup>,
}

impl ProxyInfoHistory {
    pub fn new() -> Self {
        Self::default()
    }

    fn get_internal_waiting_list<'a>(
        &'a mut self,
        candidate: &ProxyHistoryCandidate,
    ) -> &'a mut Vec<ProxyWaitingSkipReasonContainer> {
        let Some(proxy) = candidate.proxy_selector.as_deref() else {
            // 调用方均先保证 proxy 非空；null 时与上游 NPE 一样视为编程错误。
            panic!("candidate.getProxySelector() == null");
        };
        let proxy_index = match self
            .history
            .iter()
            .position(|group| group.proxy_selector == proxy)
        {
            Some(index) => index,
            None => {
                self.history.push(ProxyHistoryGroup {
                    proxy_selector: proxy.to_string(),
                    hosts: Vec::new(),
                });
                self.history.len() - 1
            }
        };
        let hosts = &mut self.history[proxy_index].hosts;
        let host_index = match hosts
            .iter()
            .position(|(host, _)| host == &candidate.plugin_host)
        {
            Some(index) => index,
            None => {
                hosts.push((candidate.plugin_host.clone(), Vec::new()));
                hosts.len() - 1
            }
        };
        let accounts = &mut hosts[host_index].1;
        let account_index = match accounts
            .iter()
            .position(|(account, _)| account == &candidate.account_key)
        {
            Some(index) => index,
            None => {
                accounts.push((candidate.account_key.clone(), Vec::new()));
                accounts.len() - 1
            }
        };
        &mut accounts[account_index].1
    }

    fn add_to_cause_mapping(
        &mut self,
        container: &ProxyWaitingSkipReasonContainer,
        proxy_selector: &str,
    ) {
        let cause = container.skip_reason.get_cause();
        let cause_index = match self
            .cause_mapping
            .iter()
            .position(|group| group.cause == cause)
        {
            Some(index) => index,
            None => {
                self.cause_mapping.push(CauseGroup {
                    cause,
                    proxies: Vec::new(),
                });
                self.cause_mapping.len() - 1
            }
        };
        let proxies = &mut self.cause_mapping[cause_index].proxies;
        let proxy_index = match proxies
            .iter()
            .position(|(proxy, _)| proxy == proxy_selector)
        {
            Some(index) => index,
            None => {
                proxies.push((proxy_selector.to_string(), Vec::new()));
                proxies.len() - 1
            }
        };
        proxies[proxy_index].1.push(container.clone());
    }

    /// 对应 `remove(WaitingSkipReasonContainer waitingSkipReason, AbstractProxySelectorImpl proxyInfo)`：
    /// 先 invalidate，再从 causeMapping 移除；列表/代理/ cause 为空时逐级删除。
    fn remove_from_cause_mapping(
        &mut self,
        container: &ProxyWaitingSkipReasonContainer,
        proxy_selector: &str,
    ) {
        let mut invalidated = container.clone();
        invalidated.invalidate();
        let cause = container.skip_reason.get_cause();
        let Some(cause_index) = self
            .cause_mapping
            .iter()
            .position(|group| group.cause == cause)
        else {
            return;
        };
        let Some(proxy_index) = self.cause_mapping[cause_index]
            .proxies
            .iter()
            .position(|(proxy, _)| proxy == proxy_selector)
        else {
            return;
        };
        let list = &mut self.cause_mapping[cause_index].proxies[proxy_index].1;
        if let Some(index) = list.iter().position(|existing| {
            existing.id == container.id
                || (existing.skip_reason == container.skip_reason
                    && existing.acchost == container.acchost
                    && existing.dl_host == container.dl_host
                    && existing.proxy_selector == container.proxy_selector
                    && existing.account_key == container.account_key)
        }) {
            // 上游 list.remove(waitingSkipReason) 先调用 invalidate 再按对象身份移除。
            *list.get_mut(index).unwrap() = invalidated;
            list.remove(index);
        }
        if list.is_empty() {
            self.cause_mapping[cause_index].proxies.remove(proxy_index);
            if self.cause_mapping[cause_index].proxies.is_empty() {
                self.cause_mapping.remove(cause_index);
            }
        }
    }

    /// 对应 `list(WaitingSkipReason.CAUSE cause)`：返回 causeMapping 中该 cause 的代理键集合
    /// （上游 LinkedHashMap/HashMap 的 keySet，顺序不保证；此处返回按插入顺序）。
    pub fn list_proxies_by_cause(&self, cause: WaitingCause) -> Option<Vec<String>> {
        self.cause_mapping
            .iter()
            .find(|group| group.cause == cause)
            .map(|group| {
                group
                    .proxies
                    .iter()
                    .map(|(proxy, _)| proxy.clone())
                    .collect()
            })
    }

    /// 对应 `list(CAUSE cause, AbstractProxySelectorImpl proxyInfo)`：
    /// cause 不存在返回 None；proxyInfo 为 None 时合并该 cause 全部代理列表（上游 new ArrayList
    /// 即使无代理也返回空列表）；指定代理不存在返回 None。
    pub fn list_by_cause_and_proxy(
        &self,
        cause: WaitingCause,
        proxy_selector: Option<&str>,
    ) -> Option<Vec<ProxyWaitingSkipReasonContainer>> {
        let group = self
            .cause_mapping
            .iter()
            .find(|group| group.cause == cause)?;
        match proxy_selector {
            None => Some(
                group
                    .proxies
                    .iter()
                    .flat_map(|(_, list)| list.iter().cloned())
                    .collect(),
            ),
            Some(proxy) => group
                .proxies
                .iter()
                .find(|(key, _)| key == proxy)
                .map(|(_, list)| list.clone()),
        }
    }

    /// 对应 `list(String host)`：空 host 返回 None；否则遍历 history 中所有代理，合并该插件
    /// host 下全部账号列表（未命中返回空列表）。
    pub fn list_by_host(&self, host: &str) -> Option<Vec<ProxyWaitingSkipReasonContainer>> {
        if host.is_empty() {
            return None;
        }
        let mut out = Vec::new();
        for group in &self.history {
            if let Some((_, accounts)) = group.hosts.iter().find(|(key, _)| key == host) {
                for (_, list) in accounts {
                    out.extend(list.iter().cloned());
                }
            }
        }
        Some(out)
    }

    fn is_expired(container: &ProxyWaitingSkipReasonContainer, now_ms: i64) -> bool {
        !ValidatableConditionalSkipReason::is_valid(&container.skip_reason)
            || container.skip_reason.is_condition_reached_at(now_ms)
    }

    fn cleanup_for_candidate(
        &mut self,
        candidate: &ProxyHistoryCandidate,
        now_ms: i64,
    ) -> Vec<ProxyWaitingSkipReasonContainer> {
        let mut list = self.get_internal_waiting_list(candidate).clone();
        let mut removed = Vec::new();
        let mut kept = Vec::new();
        for mut container in list.drain(..) {
            if Self::is_expired(&container, now_ms) {
                container.invalidate();
                removed.push(container);
            } else {
                kept.push(container);
            }
        }
        for container in &removed {
            self.remove_from_cause_mapping(container, candidate.proxy_selector.as_deref().unwrap());
        }
        *self.get_internal_waiting_list(candidate) = kept.clone();
        kept
    }

    /// 对应 `getBlockingHistory(DownloadLinkCandidate candidate)`：proxySelector 为 null 返回 None；
    /// 清理后列表非空时以首个等待原因生成 `PROXY_UNAVAILABLE` 候选结果，其剩余时间等于该等待
    /// 原因剩余时间（上游匿名子类覆写 `getRemainingTime()`，本模型用 finishTime+waitTime 等价表达）。
    pub fn get_blocking_history(
        &mut self,
        candidate: &ProxyHistoryCandidate,
    ) -> Option<DownloadLinkCandidateResult> {
        self.get_blocking_history_at(candidate, super::contract::current_time_millis())
    }

    pub fn get_blocking_history_at(
        &mut self,
        candidate: &ProxyHistoryCandidate,
        now_ms: i64,
    ) -> Option<DownloadLinkCandidateResult> {
        candidate.proxy_selector.as_deref()?;
        let list = self.cleanup_for_candidate(candidate, now_ms);
        let first = list.first()?;
        let remaining = first.skip_reason.get_time_out_left_at(now_ms);
        let mut result = DownloadLinkCandidateResult::new(
            HistoryResultKind::ProxyUnavailable,
            None,
            None,
            false,
        );
        result.set_finish_time(now_ms);
        result.set_wait_time(remaining);
        Some(result)
    }

    /// 对应 `getConditionalSkipReason(DownloadLinkCandidate candidate)`：
    /// proxySelector 为 null 返回 None；清理后列表非空时取首个等待原因，复用
    /// 容器缓存的 `waitWhile`（仅当 `isValid()` 且 `isConditionReached()` 为 false 时复用，
    /// 否则用候选 link 身份新建并写回缓存）。
    pub fn get_conditional_skip_reason(
        &mut self,
        candidate: &ProxyHistoryCandidate,
    ) -> Option<WaitWhileWaitingSkipReasonIsSet> {
        self.get_conditional_skip_reason_at(candidate, super::contract::current_time_millis())
    }

    pub fn get_conditional_skip_reason_at(
        &mut self,
        candidate: &ProxyHistoryCandidate,
        now_ms: i64,
    ) -> Option<WaitWhileWaitingSkipReasonIsSet> {
        candidate.proxy_selector.as_deref()?;
        let _ = self.cleanup_for_candidate(candidate, now_ms);
        let list = self.get_internal_waiting_list(candidate);
        let first = list.first_mut()?;
        let cached = first.wait_while.clone();
        let reuse = cached.as_ref().is_some_and(|ret| {
            ret.is_valid()
                && !ret.is_condition_reached_for_candidate(
                    candidate.link_id,
                    candidate.current_wait_while_id,
                    now_ms,
                )
        });
        if let Some(ret) = cached {
            if reuse {
                return Some(ret);
            }
        }
        let ret =
            WaitWhileWaitingSkipReasonIsSet::new(first.skip_reason.clone(), candidate.link_id);
        first.wait_while = Some(ret.clone());
        Some(ret)
    }

    /// 对应 `validate()`：清理全部 history 中失效/到期项并移除空账号/host/代理分组。
    pub fn validate(&mut self) {
        self.validate_at(super::contract::current_time_millis());
    }

    pub fn validate_at(&mut self, now_ms: i64) {
        let mut removed = Vec::new();
        for group in &mut self.history {
            for (_, accounts) in &mut group.hosts {
                for (_, list) in accounts.iter_mut() {
                    let mut kept = Vec::new();
                    for mut container in list.drain(..) {
                        if Self::is_expired(&container, now_ms) {
                            container.invalidate();
                            removed.push(container);
                        } else {
                            kept.push(container);
                        }
                    }
                    *list = kept;
                }
                accounts.retain(|(_, list)| !list.is_empty());
            }
            group.hosts.retain(|(_, accounts)| !accounts.is_empty());
        }
        for container in &removed {
            if let Some(proxy) = container.proxy_selector.as_deref() {
                self.remove_from_cause_mapping(container, proxy);
            }
        }
        self.history.retain(|group| !group.hosts.is_empty());
    }

    /// 对应 `putIntoHistory(DownloadLinkCandidate, WaitingSkipReason)`：proxySelector 为 null 或
    /// 原因不是 HOST_TEMP_UNAVAILABLE/IP_BLOCKED 时返回与上游异常一致的错误文本；
    /// 同 cause 已有条目时：已有截止时间更晚则保留旧值返回 false，否则移除旧值并插入新值；
    /// 插入后按 `timeOutTimeStamp` 升序稳定排序并登记 causeMapping。
    pub fn put_into_history(
        &mut self,
        candidate: &ProxyHistoryCandidate,
        waiting_skip_reason: WaitingSkipReason,
    ) -> Result<bool, String> {
        self.put_into_history_at(
            candidate,
            waiting_skip_reason,
            super::contract::current_time_millis(),
        )
    }

    pub fn put_into_history_at(
        &mut self,
        candidate: &ProxyHistoryCandidate,
        waiting_skip_reason: WaitingSkipReason,
        now_ms: i64,
    ) -> Result<bool, String> {
        let Some(proxy_selector) = candidate.proxy_selector.as_deref() else {
            return Err("candidate.getProxy() == null".to_string());
        };
        let cause = waiting_skip_reason.get_cause();
        if cause != WaitingCause::HostTempUnavailable && cause != WaitingCause::IpBlocked {
            return Err(format!(
                "putIntoHistory cannot be used with {}",
                cause.as_str()
            ));
        }
        let _ = self.cleanup_for_candidate(candidate, now_ms);
        let new_timestamp = waiting_skip_reason.get_time_out_time_stamp();
        let mut add = true;
        {
            let list = self.get_internal_waiting_list(candidate);
            let mut index = 0;
            let mut removed_containers = Vec::new();
            while index < list.len() {
                if list[index].skip_reason.get_cause() == cause {
                    if list[index].skip_reason.get_time_out_time_stamp() < new_timestamp {
                        add = false;
                    } else {
                        removed_containers.push(list.remove(index));
                        continue;
                    }
                }
                index += 1;
            }
            for mut removed in removed_containers {
                removed.invalidate();
                self.remove_from_cause_mapping(&removed, proxy_selector);
            }
        }
        if add {
            let container = ProxyWaitingSkipReasonContainer::new(waiting_skip_reason, candidate);
            {
                let list = self.get_internal_waiting_list(candidate);
                list.push(container.clone());
                // 对应 Collections.sort(list, comparator)。Rust slice::sort_by_key 为稳定排序。
                list.sort_by_key(|item| item.skip_reason.get_time_out_time_stamp());
            }
            self.add_to_cause_mapping(&container, proxy_selector);
            Ok(true)
        } else {
            Ok(false)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn candidate(proxy: Option<&str>, account: Option<&str>) -> ProxyHistoryCandidate {
        ProxyHistoryCandidate::new(proxy, "plugin.example", "download.example", account)
    }

    fn reason(cause: WaitingCause, timestamp: i64, message: &str) -> WaitingSkipReason {
        WaitingSkipReason::with_timeout_timestamp(cause, timestamp, Some(message))
    }

    #[test]
    fn put_history_replaces_by_cause_timeout_and_sorts_like_upstream() {
        let mut history = ProxyInfoHistory::new();
        let cand = candidate(Some("proxy-a"), Some("account-1"));
        let now = 1_000;

        // 非 proxy null / 非法 cause 的 IllegalArgumentException 文本。
        let null_proxy = candidate(None, None);
        assert_eq!(
            history.put_into_history_at(
                &null_proxy,
                reason(WaitingCause::HostTempUnavailable, 5_000, "x"),
                now
            ),
            Err("candidate.getProxy() == null".to_string())
        );
        assert_eq!(
            history.put_into_history_at(
                &cand,
                reason(WaitingCause::FileTempUnavailable, 5_000, "x"),
                now
            ),
            Err("putIntoHistory cannot be used with FILE_TEMP_UNAVAILABLE".to_string())
        );

        // 首次插入。
        assert_eq!(
            history.put_into_history_at(
                &cand,
                reason(WaitingCause::HostTempUnavailable, 5_000, "later"),
                now
            ),
            Ok(true)
        );
        // 新截止时间更晚：保留旧值并返回 false。
        assert_eq!(
            history.put_into_history_at(
                &cand,
                reason(WaitingCause::HostTempUnavailable, 9_000, "even-later"),
                now
            ),
            Ok(false)
        );
        assert_eq!(history.list_by_host("plugin.example").unwrap().len(), 1);
        assert_eq!(
            history.list_by_host("plugin.example").unwrap()[0]
                .get_waiting_skip_reason()
                .get_message_at(now),
            "later"
        );
        // 新截止时间 <= 旧值：移除旧值并插入新值；IP_BLOCKED 可与 Host 并存并按时间升序。
        assert_eq!(
            history.put_into_history_at(
                &cand,
                reason(
                    WaitingCause::HostTempUnavailable,
                    5_000,
                    "earlier-replacement"
                ),
                now
            ),
            Ok(true)
        );
        assert_eq!(
            history.put_into_history_at(&cand, reason(WaitingCause::IpBlocked, 3_000, "ip"), now),
            Ok(true)
        );
        assert_eq!(
            history.put_into_history_at(
                &cand,
                reason(WaitingCause::HostTempUnavailable, 4_000, "host-mid"),
                now
            ),
            Ok(true)
        );
        let host_list = history.list_by_host("plugin.example").unwrap();
        let messages: Vec<String> = host_list
            .iter()
            .map(|item| item.get_waiting_skip_reason().get_message_at(now))
            .collect();
        assert_eq!(messages, vec!["ip".to_string(), "host-mid".to_string()]);
        assert_eq!(history.list_by_host(""), None);
        assert_eq!(history.list_by_host("other.example").unwrap().len(), 0);

        // causeMapping list 查询：cause 不存在 None；proxy 为 None 合并全部；具体 proxy 存在/不存在。
        assert!(history
            .list_proxies_by_cause(WaitingCause::RetryIn)
            .is_none());
        assert_eq!(
            history.list_proxies_by_cause(WaitingCause::HostTempUnavailable),
            Some(vec!["proxy-a".to_string()])
        );
        assert_eq!(
            history
                .list_by_cause_and_proxy(WaitingCause::HostTempUnavailable, None)
                .unwrap()
                .len(),
            1
        );
        assert_eq!(
            history
                .list_by_cause_and_proxy(WaitingCause::IpBlocked, Some("proxy-a"))
                .unwrap()
                .len(),
            1
        );
        assert_eq!(
            history.list_by_cause_and_proxy(WaitingCause::IpBlocked, Some("missing")),
            None
        );
    }

    #[test]
    fn blocking_history_cleanup_validate_and_grid_keys_match_upstream() {
        let mut history = ProxyInfoHistory::new();
        let now = 10_000;
        let cand_a = candidate(Some("proxy-a"), Some("account-1"));
        let cand_b = candidate(Some("proxy-b"), Some("account-1"));
        let cand_other_account = candidate(Some("proxy-a"), Some("account-2"));

        history
            .put_into_history_at(
                &cand_a,
                reason(WaitingCause::HostTempUnavailable, 20_000, "alive-20s"),
                now,
            )
            .unwrap();
        history
            .put_into_history_at(
                &cand_a,
                reason(WaitingCause::IpBlocked, 12_000, "alive-2s"),
                now,
            )
            .unwrap();
        history
            .put_into_history_at(
                &cand_b,
                reason(WaitingCause::HostTempUnavailable, 11_000, "expires-1s"),
                now,
            )
            .unwrap();
        history
            .put_into_history_at(
                &cand_other_account,
                reason(WaitingCause::IpBlocked, 20_000, "other-account"),
                now,
            )
            .unwrap();

        // getBlockingHistory：按代理/插件 host/账号分组；最早到期项排第一（IpBlocked 12s）。
        let blocking = history.get_blocking_history_at(&cand_a, now).unwrap();
        assert_eq!(blocking.get_result(), HistoryResultKind::ProxyUnavailable);
        assert_eq!(blocking.get_remaining_time_at(now), 2_000);
        assert_eq!(blocking.get_remaining_time_at(now + 1_500), 500);
        assert_eq!(blocking.get_remaining_time_at(now + 2_000), 0);
        assert!(blocking.get_skip_reason().is_none());
        // 只共享插件 host 与账号但换了代理 -> 不阻塞；共享代理/host 但换账号 -> 不阻塞。
        assert!(history.get_blocking_history_at(&cand_b, now).is_some()); // b has own
        let cand_missing_proxy = candidate(Some("proxy-c"), Some("account-1"));
        assert!(history
            .get_blocking_history_at(&cand_missing_proxy, now)
            .is_none());
        let cand_account2_other_proxy = candidate(Some("proxy-b"), Some("account-2"));
        assert!(history
            .get_blocking_history_at(&cand_account2_other_proxy, now)
            .is_none());
        assert!(history
            .get_blocking_history_at(&candidate(None, None), now)
            .is_none());

        // 过期清理：b 的条目在 now+1000 到期后从 history 与 causeMapping 移除。
        let later = now + 1_000;
        assert!(history.get_blocking_history_at(&cand_b, later).is_none());
        assert_eq!(history.list_by_host("plugin.example").unwrap().len(), 3);
        // a 的 IpBlocked 在 now+2000 到期，干净路径只剩 HostTempUnavailable。
        let after = now + 2_000;
        let blocking = history.get_blocking_history_at(&cand_a, after).unwrap();
        assert_eq!(blocking.get_remaining_time_at(after), 8_000);

        // validate() 清理全部账号/代理中到期项并删除空分组（cand_b 的代理分组在后续清理中删除）。
        history.validate_at(now + 20_000);
        assert_eq!(history.list_by_host("plugin.example").unwrap().len(), 0);
        assert_eq!(history.list_proxies_by_cause(WaitingCause::IpBlocked), None);
        assert_eq!(
            history.list_proxies_by_cause(WaitingCause::HostTempUnavailable),
            None
        );
        assert!(history.history.is_empty());
        assert!(history.cause_mapping.is_empty());
    }

    #[test]
    fn conditional_skip_reason_caches_wait_while_by_link_identity() {
        let mut history = ProxyInfoHistory::new();
        let now = 1_000;
        let cand = candidate(Some("proxy-a"), Some("account-1")).with_link_id(42);
        assert!(history
            .get_conditional_skip_reason_at(&candidate(None, None), now)
            .is_none());
        assert!(history.get_conditional_skip_reason_at(&cand, now).is_none());

        history
            .put_into_history_at(
                &cand,
                reason(WaitingCause::HostTempUnavailable, 5_000, "host wait"),
                now,
            )
            .unwrap();
        let first = history.get_conditional_skip_reason_at(&cand, now).unwrap();
        assert_eq!(first.get_cause(), WaitingCause::HostTempUnavailable);
        assert_eq!(first.get_download_link_id(), 42);
        assert_eq!(first.get_time_out_left_at(now), 4_000);
        assert_eq!(
            first
                .get_message_at(
                    now,
                    crate::engines::jdownloader::WaitingRequestor::HistoryEntry,
                    true
                )
                .as_deref(),
            Some("host wait")
        );
        // 容器缓存已写入 waitWhile。
        assert_eq!(
            history.list_by_host("plugin.example").unwrap()[0]
                .get_wait_while()
                .unwrap()
                .get_identity(),
            first.get_identity()
        );

        // candidate 未把 link 当前 conditionalSkipReason 指回首个 WaitWhile：
        // 上游 isConditionReached() 为 true -> 重新创建（新身份）并覆盖缓存。
        let second = history
            .get_conditional_skip_reason_at(&cand, now + 100)
            .unwrap();
        assert_ne!(first.get_identity(), second.get_identity());
        assert_eq!(
            history.list_by_host("plugin.example").unwrap()[0]
                .get_wait_while()
                .unwrap()
                .get_identity(),
            second.get_identity()
        );

        // 模拟调用方把 link.conditionalSkipReason 设为第二个 WaitWhile：缓存命中可复用。
        let linked = cand
            .clone()
            .with_current_wait_while_id(Some(second.get_identity()));
        let third = history
            .get_conditional_skip_reason_at(&linked, now + 200)
            .unwrap();
        assert_eq!(third.get_identity(), second.get_identity());

        // 内部原因到期：cleanup 移除条目并返回 None。
        assert!(history
            .get_conditional_skip_reason_at(&linked, 5_000)
            .is_none());
        assert_eq!(history.list_by_host("plugin.example").unwrap().len(), 0);
    }
}
