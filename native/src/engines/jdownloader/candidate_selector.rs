//! 逐行移植自 JDownloader 2 `src/jd/controlling/downloadcontroller/`：
//! `DownloadLinkCandidate.java`、`DownloadLinkCandidateHistory.java`、
//! `DownloadLinkCandidateSelector.java` 的纯模型与纯判定部分。
//! 上游 Copyright (C) 2009 JD-Team support@jdownloader.org（GPL-3.0，按 AGPL-3.0-or-later 兼容移植）。
//! 未移植：`DownloadSession`/`DomainRuleController`/`ProxyInfoHistory` 交互、真实
//! `CachedAccount`/`AbstractProxySelectorImpl` 引用与 `WeakReference<DownloadLink>`（本模型用
//! `link_id` 逻辑句柄与 cached account host 键表达）、GUI/日志。

use std::cmp::Ordering;
use std::fmt;
use std::hash::{Hash, Hasher};
use std::sync::atomic::{AtomicUsize, Ordering as AtomicOrdering};
use std::sync::Arc;

use super::account::AccountError;
use super::account_cache::{AccountCacheType, CachedAccount};
use super::candidate_result::DownloadLinkCandidateResult;
use super::domain_info::DomainInfo;
use super::domain_rules::{DomainRuleController, DomainRuleSet};
use super::history_entry::HistoryResultKind;

/// 对应 `GeneralSettings.getDownloadTempUnavailableRetryWaittime()` 默认值 `30 * 60 * 1000`。
pub const DEFAULT_DOWNLOAD_TEMP_UNAVAILABLE_RETRY_WAITTIME_MS: i64 = 30 * 60 * 1000;

/// 对应 `DownloadLinkCandidateSelector.DownloadLinkCandidatePermission`。
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum DownloadLinkCandidatePermission {
    Ok,
    OkForced,
    ConcurrencyLimit,
    ConcurrencyForbidden,
    OkSpeedExtension,
}

impl DownloadLinkCandidatePermission {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Ok => "OK",
            Self::OkForced => "OK_FORCED",
            Self::ConcurrencyLimit => "CONCURRENCY_LIMIT",
            Self::ConcurrencyForbidden => "CONCURRENCY_FORBIDDEN",
            Self::OkSpeedExtension => "OK_SPEED_EXTENSION",
        }
    }
}

/// 对应 `DownloadLinkCandidateSelector.CachedAccountPermission`。
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum CachedAccountPermission {
    Ok,
    Disabled,
    TempDisabled,
    Impossible,
}

impl CachedAccountPermission {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Ok => "OK",
            Self::Disabled => "DISABLED",
            Self::TempDisabled => "TEMP_DISABLED",
            Self::Impossible => "IMPOSSIBLE",
        }
    }
}

/// 对应 `DownloadLinkCandidateSelector.ProxyBalanceMode`。
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum ProxyBalanceMode {
    Disabled,
    Random,
    Cycle,
    Balance,
}

impl ProxyBalanceMode {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Disabled => "DISABLED",
            Self::Random => "RANDOM",
            Self::Cycle => "CYCLE",
            Self::Balance => "BALANCE",
        }
    }
}

#[derive(Debug)]
struct CandidateIdentity {
    link_id: Option<i64>,
    forced: bool,
    cached_account_host: Option<String>,
    proxy_selector: Option<String>,
    customized_account: bool,
}

/// 对应 `jd.controlling.downloadcontroller.DownloadLinkCandidate`。
/// Java 侧 `WeakReference<DownloadLink>`、`CachedAccount`、`AbstractProxySelectorImpl` 在本模型中分别
/// 以逻辑 `link_id`、账号 host 键、代理选择器键保存；身份语义与 Java 默认 `Object.equals` 一致，
/// 克隆共享身份（`Arc::ptr_eq`），不是值相等。
#[derive(Clone)]
pub struct DownloadLinkCandidate {
    inner: Arc<CandidateIdentity>,
}

impl DownloadLinkCandidate {
    /// 对应 `DownloadLinkCandidate(DownloadLink, boolean)`。
    pub fn new(link_id: Option<i64>, forced: bool) -> Self {
        Self::new_full(link_id, forced, None, None, false)
    }

    /// 对应 `DownloadLinkCandidate(DownloadLinkCandidate, CachedAccount, boolean)`。
    pub fn with_cached_account(
        candidate: &DownloadLinkCandidate,
        cached_account_host: Option<&str>,
        customized_account: bool,
    ) -> Self {
        Self::new_full(
            candidate.get_link_id(),
            candidate.is_forced(),
            cached_account_host,
            None,
            customized_account,
        )
    }

    /// 对应 `DownloadLinkCandidate(DownloadLinkCandidate, AbstractProxySelectorImpl)`。
    pub fn with_proxy_selector(
        candidate: &DownloadLinkCandidate,
        proxy_selector: Option<&str>,
    ) -> Self {
        Self::new_full(
            candidate.get_link_id(),
            candidate.is_forced(),
            candidate.get_cached_account_host(),
            proxy_selector,
            candidate.is_customized_account(),
        )
    }

    /// 对应 `DownloadLinkCandidate(DownloadLink, boolean, CachedAccount, AbstractProxySelectorImpl, boolean)`。
    pub fn new_full(
        link_id: Option<i64>,
        forced: bool,
        cached_account_host: Option<&str>,
        proxy_selector: Option<&str>,
        customized_account: bool,
    ) -> Self {
        Self {
            inner: Arc::new(CandidateIdentity {
                link_id,
                forced,
                cached_account_host: cached_account_host.map(str::to_string),
                proxy_selector: proxy_selector.map(str::to_string),
                customized_account,
            }),
        }
    }

    /// 对应 `getLink()`（弱引用为 null 时返回 `None`）。
    pub fn get_link_id(&self) -> Option<i64> {
        self.inner.link_id
    }

    /// 对应 `getCachedAccount()` 的 host 键（未建模时为 `None`）。
    pub fn get_cached_account_host(&self) -> Option<&str> {
        self.inner.cached_account_host.as_deref()
    }

    /// 对应 `getProxySelector()` 的键。
    pub fn get_proxy_selector(&self) -> Option<&str> {
        self.inner.proxy_selector.as_deref()
    }

    /// 对应 `isForced()`。
    pub fn is_forced(&self) -> bool {
        self.inner.forced
    }

    /// 对应 `isCustomizedAccount()`。
    pub fn is_customized_account(&self) -> bool {
        self.inner.customized_account
    }
}

impl PartialEq for DownloadLinkCandidate {
    fn eq(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.inner, &other.inner)
    }
}

impl Eq for DownloadLinkCandidate {}

impl Hash for DownloadLinkCandidate {
    fn hash<H: Hasher>(&self, state: &mut H) {
        (Arc::as_ptr(&self.inner) as usize).hash(state);
    }
}

impl fmt::Debug for DownloadLinkCandidate {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("DownloadLinkCandidate")
            .field("link_id", &self.inner.link_id)
            .field("forced", &self.inner.forced)
            .field("cached_account_host", &self.inner.cached_account_host)
            .field("proxy_selector", &self.inner.proxy_selector)
            .field("customized_account", &self.inner.customized_account)
            .finish()
    }
}

impl fmt::Display for DownloadLinkCandidate {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "DownloadCandidate:{}|Host {:?}|Account:{}|Proxy:{}",
            self.inner
                .link_id
                .map(|id| id.to_string())
                .unwrap_or_else(|| "null".to_string()),
            self.inner.cached_account_host,
            self.inner.cached_account_host.as_deref().unwrap_or("null"),
            self.inner.proxy_selector.as_deref().unwrap_or("null")
        )
    }
}

/// 对应 `DownloadLinkCandidateHistory`：按首次插入顺序保存候选与其最终结果（`LinkedHashMap`）。
#[derive(Clone, Debug, Default)]
pub struct DownloadLinkCandidateHistory {
    history: Vec<(DownloadLinkCandidate, Option<DownloadLinkCandidateResult>)>,
}

impl DownloadLinkCandidateHistory {
    pub fn new() -> Self {
        Self::default()
    }

    /// 对应 `attach(candidate)`：同身份候选已存在返回 false；否则登记 `null` 结果并返回 true。
    /// 上游同步写入 `link.addHistoryEntry(HistoryEntry.create(candidate))`，依赖真实 Link 引用，
    /// 本模型暂以调用方持有 link 后自行写入对应历史条目替代。
    pub fn attach(&mut self, candidate: DownloadLinkCandidate) -> bool {
        if self.history.iter().any(|(key, _)| key == &candidate) {
            return false;
        }
        self.history.push((candidate, None));
        true
    }

    /// 对应 `dettach(candidate, result)`：仅当候选已 attach 且当前结果为空时写入结果并返回 true。
    /// 上游同步 `HistoryEntry.updateResult` 真实链接历史条目，本模型不含该引用。
    pub fn dettach(
        &mut self,
        candidate: &DownloadLinkCandidate,
        result: DownloadLinkCandidateResult,
    ) -> bool {
        for (key, value) in &mut self.history {
            if key == candidate && value.is_none() {
                *value = Some(result);
                return true;
            }
        }
        false
    }

    /// 对应 `getHistory()`。
    pub fn get_history(&self) -> &[(DownloadLinkCandidate, Option<DownloadLinkCandidateResult>)] {
        &self.history
    }

    /// 对应 `size()`。
    pub fn size(&self) -> usize {
        self.history.len()
    }

    /// 对应 `selectResults(selector)`：仅保留候选与结果均非空且 selector 为 null 或返回 true 的项，
    /// 维持原插入顺序。
    pub fn select_results(
        &self,
        selector: Option<&dyn Fn(&DownloadLinkCandidate, &DownloadLinkCandidateResult) -> bool>,
    ) -> Vec<DownloadLinkCandidateResult> {
        let mut out = Vec::new();
        for (candidate, result) in &self.history {
            let Some(result) = result else {
                continue;
            };
            if selector.is_none_or(|select| select(candidate, result)) {
                out.push(result.clone());
            }
        }
        out
    }

    /// 对应 `selectResults(Collection<DownloadLinkCandidateHistory>, selector)`。
    pub fn select_results_from_histories(
        histories: &[DownloadLinkCandidateHistory],
        selector: Option<&dyn Fn(&DownloadLinkCandidate, &DownloadLinkCandidateResult) -> bool>,
    ) -> Vec<DownloadLinkCandidateResult> {
        let mut out = Vec::new();
        for history in histories {
            out.extend(history.select_results(selector));
        }
        out
    }

    /// 对应 `getResults(CachedAccount)`：候选非空且 `cachedAccount.equals(candidate.getCachedAccount())`。
    /// 本模型只保存 CachedAccount 的 host 键，因此按 host 键相等近似（账号类型/插件身份比较在
    /// `AccountCache` 已有，待候选模型接入真实 CachedAccount 引用后替换）。
    pub fn get_results(
        &self,
        cached_account_host: Option<&str>,
    ) -> Vec<DownloadLinkCandidateResult> {
        self.select_results(Some(&|candidate, _result| {
            candidate.get_cached_account_host() == cached_account_host
        }))
    }

    /// 对应 `getBlockingHistory(DownloadLinkCandidateSelector, DownloadLinkCandidate)`。
    /// `blocking_selector` 对应 `selector.getBlockingDownloadLinkCandidateResult(candidate, results, this)`；
    /// 该回调可像上游一样自行 `attach`/`dettach` 本 history 并返回新阻塞结果。
    /// 上游对“本应已移除链接历史”的若干结果抛 `WTFException`，本模型无异常对象，按不阻塞继续处理。
    pub fn get_blocking_history(
        &mut self,
        candidate: &DownloadLinkCandidate,
        blocking_selector: Option<
            &mut dyn FnMut(
                &DownloadLinkCandidate,
                &[DownloadLinkCandidateResult],
                &mut DownloadLinkCandidateHistory,
            ) -> Option<DownloadLinkCandidateResult>,
        >,
    ) -> Option<DownloadLinkCandidateResult> {
        let results = self.get_results(candidate.get_cached_account_host());
        for next in &results {
            match next.get_result() {
                HistoryResultKind::IpBlocked | HistoryResultKind::HosterUnavailable => {
                    // 上游注释：evaluated in onDetach and handled by proxyInfoHistory。
                }
                HistoryResultKind::ConditionalSkipped
                | HistoryResultKind::AccountInvalid
                | HistoryResultKind::AccountError
                | HistoryResultKind::AccountUnavailable => {
                    // 上游注释：already handled in onDetach。
                }
                HistoryResultKind::Finished
                | HistoryResultKind::FinishedExists
                | HistoryResultKind::Skipped
                | HistoryResultKind::Stopped
                | HistoryResultKind::Failed
                | HistoryResultKind::FailedExists
                | HistoryResultKind::OfflineTrusted
                | HistoryResultKind::ProxyUnavailable
                | HistoryResultKind::ConnectionTempUnavailable => {
                    // 上游此处 throw WTFException("This should not happen! ...")。
                }
                HistoryResultKind::FileUnavailable | HistoryResultKind::ConnectionIssues => {
                    if next.get_remaining_time() <= 0 {
                        continue;
                    }
                    return Some(next.clone());
                }
                HistoryResultKind::PluginDefect
                | HistoryResultKind::AccountRequired
                | HistoryResultKind::FatalError => return Some(next.clone()),
                HistoryResultKind::Captcha
                | HistoryResultKind::FailedIncomplete
                | HistoryResultKind::Retry => {
                    // 上游注释：these results(above) do NEVER block。
                }
                HistoryResultKind::CountryBlocked => {}
            }
        }
        if let Some(selector) = blocking_selector {
            return selector(candidate, &results, self);
        }
        None
    }
}

/// 对应 `DownloadLinkCandidateSelector.getBlockingDownloadLinkCandidateResult(candidate, results, history)`
/// 的前置计数段：结果数 >1 时，FILE_UNAVAILABLE/CONNECTION_ISSUES/HOSTER_UNAVAILABLE 清空计数；
/// FAILED_INCOMPLETE/RETRY 计数，任一 >5 时生成 FILE_UNAVAILABLE、设等待时间（默认 30 分钟），
/// 并按上游要求 `history.attach(candidate)` + `history.dettach(candidate, ret)` 后返回。
/// 上游 `maxNumberOfDownloadLinkCandidates = -1` 的停用分支不移植。
pub fn get_blocking_download_link_candidate_result(
    candidate_results: &[DownloadLinkCandidateResult],
    candidate: &DownloadLinkCandidate,
    history: &mut DownloadLinkCandidateHistory,
    retry_wait_time_ms: i64,
) -> Option<DownloadLinkCandidateResult> {
    if candidate_results.len() > 1 {
        let mut counters: Vec<(HistoryResultKind, usize)> = Vec::new();
        for candidate_result in candidate_results {
            match candidate_result.get_result() {
                HistoryResultKind::FileUnavailable
                | HistoryResultKind::ConnectionIssues
                | HistoryResultKind::HosterUnavailable => counters.clear(),
                HistoryResultKind::FailedIncomplete | HistoryResultKind::Retry => {
                    let result = candidate_result.get_result();
                    if let Some((_, count)) = counters.iter_mut().find(|(key, _)| *key == result) {
                        *count += 1;
                    } else {
                        counters.push((result, 1));
                    }
                }
                _ => {}
            }
        }
        for (_, count) in counters {
            if count > 5 {
                let mut ret = DownloadLinkCandidateResult::new(
                    HistoryResultKind::FileUnavailable,
                    None,
                    candidate.get_cached_account_host(),
                    false,
                );
                ret.set_wait_time(retry_wait_time_ms);
                history.attach(candidate.clone());
                history.dettach(candidate, ret.clone());
                return Some(ret);
            }
        }
    }
    None
}

/// 对应 `DownloadLinkCandidateSelector.getCachedAccountPermission(CachedAccount)` 纯判定：
/// 空账号条目 IMPOSSIBLE；会话禁用账号且候选类型非 NONE 则 DISABLED；账号禁用 DISABLED；
/// 账号处于有效临时禁用 TEMP_DISABLED；否则 OK。`now_ms` 对应 `Account.isTempDisabled()` 当前时间。
pub fn get_cached_account_permission(
    use_accounts_enabled: bool,
    cached_account: Option<&CachedAccount<'_>>,
    now_ms: i64,
) -> CachedAccountPermission {
    let Some(cached_account) = cached_account else {
        return CachedAccountPermission::Impossible;
    };
    if !use_accounts_enabled && cached_account.get_type() != AccountCacheType::None {
        return CachedAccountPermission::Disabled;
    }
    if let Some(account) = cached_account.get_account() {
        if !account.is_enabled() {
            return CachedAccountPermission::Disabled;
        }
        if account.get_error() == Some(AccountError::TempDisabled) {
            let timeout = account.get_tmp_disabled_timeout();
            if timeout < 0 || now_ms >= timeout {
                // 对应上游 isTempDisabled() 发现超时后清理超时并返回 false；纯查询不改写账号状态。
                return CachedAccountPermission::Ok;
            }
            return CachedAccountPermission::TempDisabled;
        }
    }
    CachedAccountPermission::Ok
}

/// 对应 `DownloadLinkCandidateSelector.RESULT_SORTER.compare`：最终重要结果
/// （SKIPPED、ACCOUNT_REQUIRED、PLUGIN_DEFECT、FATAL_ERROR）按固定顺序排在前面；
/// 其余按 `getRemainingTime()` 降序（未知 -1 自然靠后）。
pub fn compare_candidate_results_for_cleanup(
    first: &DownloadLinkCandidateResult,
    second: &DownloadLinkCandidateResult,
) -> Ordering {
    const FINAL_RESULT_SORT_ORDER: [HistoryResultKind; 4] = [
        HistoryResultKind::Skipped,
        HistoryResultKind::AccountRequired,
        HistoryResultKind::PluginDefect,
        HistoryResultKind::FatalError,
    ];
    let index_of = |result: HistoryResultKind| {
        FINAL_RESULT_SORT_ORDER
            .iter()
            .position(|kind| *kind == result)
    };
    match (index_of(first.get_result()), index_of(second.get_result())) {
        (Some(left), None) => Ordering::Less,
        (None, Some(_)) => Ordering::Greater,
        (Some(left), Some(right)) => left.cmp(&right),
        (None, None) => second.get_remaining_time().cmp(&first.get_remaining_time()),
    }
}

/// 对应 `Collections.sort(results, RESULT_SORTER)`。
pub fn sort_candidate_results_for_cleanup(results: &mut [DownloadLinkCandidateResult]) {
    results.sort_by(compare_candidate_results_for_cleanup);
}

/// 对应 `DownloadLinkCandidateSelector.validateDownloadLinkCandidate` 的守卫结果：
/// `ExcludedWithoutResult` 对应上游 `linkResult`/`proxyResult` 均非空但 `linkResult` 落在
/// default 分支只打印 `FIXME` 且未调用 `addExcluded` 就 `return false` 的原样 quirk。
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CandidateValidationOutcome {
    Valid,
    Excluded(DownloadLinkCandidateResult),
    ExcludedWithoutResult,
}

/// 对应 `DownloadLinkCandidateSelector.validateDownloadLinkCandidate` 的纯判定部分。
pub fn validate_download_link_candidate(
    link_result: Option<DownloadLinkCandidateResult>,
    proxy_result: Option<DownloadLinkCandidateResult>,
) -> CandidateValidationOutcome {
    match (link_result, proxy_result) {
        (None, None) => CandidateValidationOutcome::Valid,
        (Some(link_result), None) => CandidateValidationOutcome::Excluded(link_result),
        (None, Some(proxy_result)) => CandidateValidationOutcome::Excluded(proxy_result),
        (Some(link_result), Some(proxy_result)) => match link_result.get_result() {
            HistoryResultKind::PluginDefect
            | HistoryResultKind::AccountRequired
            | HistoryResultKind::FatalError
            | HistoryResultKind::Skipped => CandidateValidationOutcome::Excluded(link_result),
            HistoryResultKind::FileUnavailable | HistoryResultKind::ConnectionIssues => {
                let link_remaining = link_result.get_remaining_time();
                let proxy_remaining = proxy_result.get_remaining_time();
                if proxy_remaining >= link_remaining {
                    CandidateValidationOutcome::Excluded(proxy_result)
                } else {
                    CandidateValidationOutcome::Excluded(link_result)
                }
            }
            _ => CandidateValidationOutcome::ExcludedWithoutResult,
        },
    }
}

/// 对应 `DownloadLinkCandidateSelector.roundResults`：保持 `LinkedHashMap<DownloadLink,
/// LinkedHashMap<DownloadLinkCandidate, DownloadLinkCandidateResult>>` 的插入顺序。
/// Java 以 `DownloadLink` 对象身份为键，这里以逻辑 `link_id` 近似；值为空 map 对应
/// `setExcluded(link)` 写入 `null` 后 `containsKey` 仍为 true 的语义。
#[derive(Debug, Default, Clone)]
pub struct CandidateRoundResults {
    link_maps: Vec<(
        Option<i64>,
        Vec<(DownloadLinkCandidate, DownloadLinkCandidateResult)>,
    )>,
}

impl CandidateRoundResults {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn link_maps(
        &self,
    ) -> &[(
        Option<i64>,
        Vec<(DownloadLinkCandidate, DownloadLinkCandidateResult)>,
    )] {
        &self.link_maps
    }

    fn find_link_index(&self, link_id: Option<i64>) -> Option<usize> {
        self.link_maps
            .iter()
            .position(|(existing_link_id, _)| *existing_link_id == link_id)
    }

    /// 对应 `isExcluded(DownloadLink link)`：`roundResults.containsKey(link)`。
    pub fn is_excluded(&self, link_id: Option<i64>) -> bool {
        self.find_link_index(link_id).is_some()
    }

    /// 对应 `setExcluded(DownloadLink link)`：`roundResults.put(link, null)`。
    pub fn set_excluded(&mut self, link_id: Option<i64>) {
        if self.find_link_index(link_id).is_none() {
            self.link_maps.push((link_id, Vec::new()));
        }
    }

    /// 对应 `addExcluded(DownloadLinkCandidate candidate, DownloadLinkCandidateResult result)`：
    /// result 非空校验、带 skipReason 时经调用方提供的 history 执行 `attach`/`dettach`、
    /// 按 link 分组写入候选结果 map。`DownloadSession.stopMark` 检查未移植。
    pub fn add_excluded(
        &mut self,
        candidate: &DownloadLinkCandidate,
        result: &DownloadLinkCandidateResult,
        history: Option<&mut DownloadLinkCandidateHistory>,
    ) {
        // 上游 Java 只要求 result 非 null；只有带 skipReason 才写 history。
        if result.get_skip_reason().is_some() {
            if let Some(history) = history {
                history.attach(candidate.clone());
                history.dettach(candidate, result.clone());
            }
        }
        let link_id = candidate.get_link_id();
        let index = self.find_link_index(link_id).unwrap_or_else(|| {
            self.link_maps.push((link_id, Vec::new()));
            self.link_maps.len() - 1
        });
        let map = &mut self.link_maps[index].1;
        if let Some(entry) = map.iter_mut().find(|(existing, _)| existing == candidate) {
            entry.1 = result.clone();
        } else {
            map.push((candidate.clone(), result.clone()));
        }
    }

    /// 对应 `finalizeDownloadLinkCandidatesResults`（保留上游把排序与 `ret.put` 放在内层
    /// `it2` 循环内的原样 quirk：每加入一个候选就排序一次并写入当前最优，因此部分候选
    /// 可能不会出现在最终结果里；`CONNECTION_TEMP_UNAVAILABLE` 跳过整个链接的其它结果，
    /// 但不会回滚本轮已写入 `ret` 的同链结果；非法结果对应上游
    /// `throw WTFException("This should not happen ...")`）。
    pub fn finalize_download_link_candidates_results(
        &self,
    ) -> Result<Vec<(DownloadLinkCandidate, DownloadLinkCandidateResult)>, HistoryResultKind> {
        let mut ret: Vec<(DownloadLinkCandidate, DownloadLinkCandidateResult)> = Vec::new();
        'link_loop: for (_, map) in &self.link_maps {
            if map.is_empty() {
                continue;
            }
            let mut results: Vec<(DownloadLinkCandidate, DownloadLinkCandidateResult)> = Vec::new();
            for (candidate, candidate_result) in map {
                match candidate_result.get_result() {
                    HistoryResultKind::ConnectionTempUnavailable => continue 'link_loop,
                    HistoryResultKind::PluginDefect
                    | HistoryResultKind::AccountRequired
                    | HistoryResultKind::FatalError
                    | HistoryResultKind::Skipped
                    | HistoryResultKind::ProxyUnavailable
                    | HistoryResultKind::FileUnavailable
                    | HistoryResultKind::ConnectionIssues
                    | HistoryResultKind::ConditionalSkipped => {
                        results.push((candidate.clone(), candidate_result.clone()));
                    }
                    other => return Err(other),
                }
                results.sort_by(|(_, left), (_, right)| {
                    compare_candidate_results_for_cleanup(left, right)
                });
                let (best_candidate, best_result) = results[0].clone();
                if let Some(entry) = ret
                    .iter_mut()
                    .find(|(existing, _)| existing == &best_candidate)
                {
                    entry.1 = best_result;
                } else {
                    ret.push((best_candidate, best_result));
                }
            }
        }
        Ok(ret)
    }
}

/// 对应 `DownloadLinkCandidateLoadBalancer` 统计活跃下载所需的最少控制器信息：
/// `controller.getDownloadLinkCandidate().getCachedAccount().getPlugin().getHost()` 与
/// `controller.getDownloadLink().getDomainInfo()`。
#[derive(Clone, Debug)]
pub struct ActiveDownload {
    pub plugin_host: String,
    pub domain_info: Option<Arc<DomainInfo>>,
}

impl ActiveDownload {
    pub fn new(plugin_host: impl Into<String>, domain_info: Option<Arc<DomainInfo>>) -> Self {
        Self {
            plugin_host: plugin_host.into(),
            domain_info,
        }
    }
}

/// 对应 `jd.controlling.downloadcontroller.DownloadLinkCandidateLoadBalancer`：
/// 按代理当前活跃下载数做负载均衡排序。`special_handling` 对应
/// `candidate.getCachedAccount().getPlugin().isHandlingMultipleHosts()`；
/// `domain_info == controller.domain` 对应 Java 引用相等（`Arc::ptr_eq`，双方皆 `None` 亦看作相等）。
#[derive(Clone, Debug)]
pub struct DownloadLinkCandidateLoadBalancer {
    plugin_host: String,
    special_handling: bool,
    domain_info: Option<Arc<DomainInfo>>,
}

impl DownloadLinkCandidateLoadBalancer {
    pub fn new(
        plugin_host: impl Into<String>,
        special_handling: bool,
        domain_info: Option<Arc<DomainInfo>>,
    ) -> Self {
        Self {
            plugin_host: plugin_host.into(),
            special_handling,
            domain_info,
        }
    }

    /// 对应 `countActiveDownloads(AbstractProxySelectorImpl proxy)`：遍历给定代理上的活跃下载，
    /// 插件 host 相同且（非特殊处理或 DomainInfo 引用相同）则计数 +1。
    pub fn count_active_downloads(&self, active_downloads: &[ActiveDownload]) -> usize {
        let mut count = 0;
        for controller in active_downloads {
            if self.plugin_host == controller.plugin_host
                && (!self.special_handling
                    || option_arc_ptr_eq(&self.domain_info, &controller.domain_info))
            {
                count += 1;
            }
        }
        count
    }

    /// 对应 `compare(proxy1, proxy2)`：活跃下载数升序。
    pub fn compare(
        &self,
        proxy1_active_downloads: &[ActiveDownload],
        proxy2_active_downloads: &[ActiveDownload],
    ) -> Ordering {
        self.count_active_downloads(proxy1_active_downloads)
            .cmp(&self.count_active_downloads(proxy2_active_downloads))
    }
}

fn option_arc_ptr_eq<T>(first: &Option<Arc<T>>, second: &Option<Arc<T>>) -> bool {
    match (first, second) {
        (None, None) => true,
        (Some(left), Some(right)) => Arc::ptr_eq(left, right),
        _ => false,
    }
}

/// 对应 `DownloadLinkCandidateSelector.getProxies` 的 CYCLE 分支（共享 `CYCLE` 计数器由调用方传入）。
/// 逐行保留上游循环写法与 quirk：for 循环结束时 `cycleIndex == proxies.len()`，随后
/// `if (cycleIndex > 0) cycle.addAll(ret.subList(0, cycleIndex))` 会把整组代理再次追加，
/// 因此返回值包含两段副本；下一次计数器为 `len` 时归零重新从索引 0 开始。
pub fn cycle_free_proxies<T: Clone>(proxies: &[T], cycle_counter: &AtomicUsize) -> Vec<T> {
    let mut cycle_index = cycle_counter.fetch_add(1, AtomicOrdering::SeqCst);
    if cycle_index >= proxies.len() {
        cycle_counter.store(0, AtomicOrdering::SeqCst);
        cycle_index = 0;
    }
    let mut cycle = Vec::new();
    while cycle_index < proxies.len() {
        cycle.push(proxies[cycle_index].clone());
        cycle_index += 1;
    }
    if cycle_index > 0 {
        cycle.extend_from_slice(&proxies[..cycle_index]);
    }
    cycle
}

/// 对应 `GeneralSettings.getMaxSimultaneDownloads()` 默认值 `3`。
pub const DEFAULT_MAX_SIMULTANEOUS_DOWNLOADS: i32 = 3;
/// 对应 `GeneralSettings.getMaxForcedDownloads()` 默认值 `5`。
pub const DEFAULT_MAX_FORCED_DOWNLOADS: i32 = 5;
/// 对应 `GeneralSettings.getMaxSimultaneDownloadsPerHost()` 默认值 `1`。
pub const DEFAULT_MAX_SIMULTANEOUS_DOWNLOADS_PER_HOST: i32 = 1;

/// `getDownloadLinkCandidatePermission` 的账号快照（`Account` 引用以 `account_id` 身份表达）。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CandidatePermissionAccount {
    pub hoster: Option<String>,
    pub user: Option<String>,
    pub account_id: u64,
    pub concurrent_use_possible: bool,
}

impl CandidatePermissionAccount {
    pub fn new(
        hoster: Option<&str>,
        user: Option<&str>,
        account_id: u64,
        concurrent_use_possible: bool,
    ) -> Self {
        Self {
            hoster: hoster.map(str::to_string),
            user: user.map(str::to_string),
            account_id,
            concurrent_use_possible,
        }
    }
}

/// 被检查候选的输入快照：对应 `candidate.getLink()`/`getCachedAccount()`/`getProxySelector()` 与
/// 插件 `getMaxSimultanDownload` 预先计算的结果（插件实现各异，由调用方查询后填入）。
#[derive(Clone, Debug)]
pub struct CandidatePermissionCandidate {
    pub forced: bool,
    pub link_host: String,
    /// `candidate.getLink().getDomainInfo().getTld()`。
    pub link_domain_tld: String,
    pub link_name: String,
    /// `candidate.getCachedAccount().getHost()`（多主机时为账号 host）。
    pub cached_account_host: String,
    pub cached_account: Option<CandidatePermissionAccount>,
    pub proxy_selector_key: Option<String>,
    /// `candidate.getCachedAccount().getPlugin().getHost()`。
    pub plugin_host: String,
    /// `candidate.getCachedAccount().getPlugin().getLazyP().getClassName()`（仅 WTF 报错文案）。
    pub plugin_class_name: String,
    /// `cachedAccount.getPlugin().getMaxSimultanDownload(null, account, proxy)`。
    pub max_plugin_concurrent_account: i32,
    /// `cachedAccount.getPlugin().getMaxSimultanDownload(link, account, proxy)`。
    pub max_plugin_concurrent_host: i32,
}

/// 下载会话中一个 `SingleDownloadController` 的最小规则快照。
#[derive(Clone, Debug)]
pub struct CandidatePermissionController {
    pub download_account: Option<CandidatePermissionAccount>,
    pub download_proxy_selector_key: Option<String>,
    pub download_link_candidate_forced: bool,
    /// `downloadCandidate.getCachedAccount().getHost()`（规则匹配 pluginDomain）。
    pub download_link_candidate_cached_account_host: String,
    /// `downloadCandidate.getCachedAccount().getPlugin().getHost()`（判断同插件）。
    pub download_link_candidate_plugin_host: String,
    /// `downloadCandidate.getCachedAccount().getAccount().getUser()`（规则匹配 account）。
    pub download_link_candidate_cached_account_user: Option<String>,
    pub download_link_host: String,
    pub download_link_domain_tld: String,
    pub download_link_name: String,
    /// 预计算：candidate 插件 `isSameAccount(downloadAccount, downloadProxy, candidateAccount, candidateProxy)`。
    pub same_account_with_candidate: bool,
}

/// `getDownloadLinkCandidatePermission` 的会话/全局设置输入。
#[derive(Clone, Debug)]
pub struct CandidatePermissionSession {
    pub max_simultaneous_downloads: i32,
    pub max_forced_downloads: i32,
    pub max_concurrent_downloads_per_host: i32,
    pub controllers: Vec<CandidatePermissionController>,
    /// `DownloadWatchDog.getInstance().checkForAdditionalDownloadSlots(session)` 的预计算值。
    pub additional_download_slots: bool,
    pub domain_rule_controller: DomainRuleController,
}

impl CandidatePermissionSession {
    pub fn new(controllers: Vec<CandidatePermissionController>) -> Self {
        Self {
            max_simultaneous_downloads: DEFAULT_MAX_SIMULTANEOUS_DOWNLOADS,
            max_forced_downloads: DEFAULT_MAX_FORCED_DOWNLOADS,
            max_concurrent_downloads_per_host: DEFAULT_MAX_SIMULTANEOUS_DOWNLOADS_PER_HOST,
            controllers,
            additional_download_slots: false,
            domain_rule_controller: DomainRuleController::default(),
        }
    }
}

/// 对应 `DownloadLinkCandidateSelector.getDownloadLinkCandidatePermission(DownloadLinkCandidate)`。
/// `Err` 对应上游插件 `getMaxSimultanDownload(null, ...)` 返回 0 时抛出的 `WTFException`。
pub fn get_download_link_candidate_permission(
    candidate: &CandidatePermissionCandidate,
    session: &CandidatePermissionSession,
) -> Result<DownloadLinkCandidatePermission, String> {
    let max_downloads = session.max_simultaneous_downloads.max(1);
    let create_rule_set = || {
        session.domain_rule_controller.create_rule_set(
            candidate
                .cached_account
                .as_ref()
                .and_then(|account| account.user.as_deref()),
            Some(candidate.link_domain_tld.as_str()),
            Some(candidate.cached_account_host.as_str()),
            Some(candidate.link_name.as_str()),
        )
    };
    let mut domain_rule_set: Option<DomainRuleSet> = None;
    if !candidate.forced && session.controllers.len() >= max_downloads as usize {
        let rule_set = create_rule_set();
        if rule_set.is_empty() && !session.additional_download_slots {
            return Ok(DownloadLinkCandidatePermission::ConcurrencyLimit);
        }
        domain_rule_set = Some(rule_set);
    }

    let candidate_account = candidate.cached_account.as_ref();
    let mut max_plugin_concurrent_account = candidate.max_plugin_concurrent_account;
    if max_plugin_concurrent_account == 0 {
        let plugin = candidate.plugin_class_name.as_str();
        return Err(match candidate_account {
            None => format!("{plugin}.getMaxSimultanDownload(null,null) returned 0!"),
            Some(account) => format!(
                "{plugin}.getMaxSimultanDownload(null,{}) returned 0!",
                account.user.as_deref().unwrap_or("null")
            ),
        });
    }
    let mut max_plugin_concurrent_host = candidate.max_plugin_concurrent_host;
    if max_plugin_concurrent_host <= 0 {
        return Ok(DownloadLinkCandidatePermission::ConcurrencyLimit);
    }
    let mut max_concurrent_host = session.max_concurrent_downloads_per_host;
    let candidate_plugin = candidate.plugin_host.as_str();
    let mut forced_downloads = 0usize;

    for download in &session.controllers {
        if let Some(download_account) = &download.download_account {
            if let Some(candidate_account) = candidate_account {
                let same_account_host = download_account.hoster == candidate_account.hoster;
                if same_account_host
                    && download_account.account_id != candidate_account.account_id
                    && !candidate_account.concurrent_use_possible
                {
                    return Ok(DownloadLinkCandidatePermission::ConcurrencyForbidden);
                }
            } else {
                let same_account_host = download_account
                    .hoster
                    .as_deref()
                    .is_some_and(|hoster| hoster == candidate_plugin);
                if same_account_host && !download_account.concurrent_use_possible {
                    return Ok(DownloadLinkCandidatePermission::ConcurrencyForbidden);
                }
            }
        } else if let Some(candidate_account) = candidate_account {
            let same_account_host = candidate_account
                .hoster
                .as_deref()
                .is_some_and(|hoster| hoster == download.download_link_host);
            if same_account_host && !candidate_account.concurrent_use_possible {
                return Ok(DownloadLinkCandidatePermission::ConcurrencyForbidden);
            }
        }
        if download.download_link_candidate_forced {
            forced_downloads += 1;
        }
        if download.download_link_domain_tld == candidate.link_domain_tld {
            // 对应 `downloadLink.getDomainInfo().compareTo(candidateLink.getDomainInfo()) == 0`。
            max_concurrent_host -= 1;
        }
        if download.download_link_candidate_plugin_host == candidate_plugin {
            if download.same_account_with_candidate {
                max_plugin_concurrent_account -= 1;
                if max_plugin_concurrent_account <= 0 {
                    return Ok(DownloadLinkCandidatePermission::ConcurrencyLimit);
                }
                if candidate.link_host == download.download_link_host {
                    max_plugin_concurrent_host -= 1;
                    if max_plugin_concurrent_host <= 0 {
                        return Ok(DownloadLinkCandidatePermission::ConcurrencyLimit);
                    }
                }
            }
        }
        let download_domain = download.download_link_domain_tld.as_str();
        let plugin_domain = download
            .download_link_candidate_cached_account_host
            .as_str();
        let file_name = download.download_link_name.as_str();
        let account_user = download
            .download_link_candidate_cached_account_user
            .as_deref();
        let rule_set = domain_rule_set.get_or_insert_with(create_rule_set);
        for index in 0..rule_set.len() {
            let matches = rule_set.rules()[index].matches(
                account_user,
                Some(download_domain),
                Some(plugin_domain),
                Some(file_name),
            );
            if matches {
                rule_set.increment_counter(index);
            }
        }
    }

    if candidate.forced && forced_downloads < session.max_forced_downloads.max(0) as usize {
        return Ok(DownloadLinkCandidatePermission::OkForced);
    }
    if max_concurrent_host <= 0 || session.controllers.len() >= max_downloads as usize {
        let rule_set = domain_rule_set.get_or_insert_with(create_rule_set);
        for index in 0..rule_set.len() {
            let rule = &rule_set.rules()[index];
            if rule.is_allow_to_exceed_the_global_limit()
                && rule_set.counter(index) < rule.get_max_simultan_downloads().max(0) as usize
            {
                return Ok(DownloadLinkCandidatePermission::Ok);
            }
        }
        if session.additional_download_slots {
            return Ok(DownloadLinkCandidatePermission::OkSpeedExtension);
        }
        return Ok(DownloadLinkCandidatePermission::ConcurrencyLimit);
    }
    let rule_set = domain_rule_set.get_or_insert_with(create_rule_set);
    for index in 0..rule_set.len() {
        let rule = &rule_set.rules()[index];
        if rule_set.counter(index) >= rule.get_max_simultan_downloads().max(0) as usize {
            return Ok(DownloadLinkCandidatePermission::ConcurrencyLimit);
        }
    }
    Ok(DownloadLinkCandidatePermission::Ok)
}

/// 对应 `GeneralSettings.getFreeProxyBalanceMode()` 默认值 `DISABLED`。
pub const DEFAULT_FREE_PROXY_BALANCE_MODE: ProxyBalanceMode = ProxyBalanceMode::Disabled;

/// 对应 `DownloadLinkCandidateSelector.getProxies` 除 `ProxyController.getProxySelectors(...)`
/// 外的代理列表重排分支：仅当候选没有账号时按 `freeProxyBalanceMode` 处理；`BALANCE` 与
/// `RANDOM` 分别由调用方注入排序/洗牌动作（上游使用 `DownloadLinkCandidateLoadBalancer`
/// 与 `Collections.shuffle`），`CYCLE` 复用 [`cycle_free_proxies`]。
pub fn apply_free_proxy_balance_mode<T: Clone>(
    mut proxies: Vec<T>,
    candidate_has_account: bool,
    mode: ProxyBalanceMode,
    cycle_counter: &AtomicUsize,
    balance: impl FnOnce(&mut Vec<T>),
    shuffle: impl FnOnce(&mut Vec<T>),
) -> Vec<T> {
    if candidate_has_account {
        return proxies;
    }
    match mode {
        ProxyBalanceMode::Balance => {
            balance(&mut proxies);
            proxies
        }
        ProxyBalanceMode::Random => {
            shuffle(&mut proxies);
            proxies
        }
        ProxyBalanceMode::Cycle => cycle_free_proxies(&proxies, cycle_counter),
        ProxyBalanceMode::Disabled => proxies,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engines::jdownloader::account::Account;
    use crate::engines::jdownloader::contract::current_time_millis;

    fn result(kind: HistoryResultKind) -> DownloadLinkCandidateResult {
        DownloadLinkCandidateResult::new(kind, None, Some("example.test"), false)
    }

    #[test]
    fn candidate_history_attach_dettach_and_blocking_switch_match_upstream() {
        let mut history = DownloadLinkCandidateHistory::new();
        let candidate = DownloadLinkCandidate::new(Some(7), false);
        let clone = candidate.clone();
        assert!(candidate == clone);
        assert!(candidate != DownloadLinkCandidate::new(Some(7), false));
        assert!(candidate.get_link_id() == Some(7));
        assert!(!candidate.is_forced());
        assert!(!candidate.is_customized_account());
        assert_eq!(
            DownloadLinkCandidate::with_cached_account(&candidate, Some("host"), true)
                .get_cached_account_host(),
            Some("host")
        );
        assert_eq!(
            DownloadLinkCandidate::with_proxy_selector(&candidate, Some("direct"))
                .get_proxy_selector(),
            Some("direct")
        );

        assert!(history.attach(candidate.clone()));
        assert!(!history.attach(candidate.clone()));
        assert_eq!(history.size(), 1);
        assert!(history.get_results(Some("host")).is_empty());
        let account_candidate =
            DownloadLinkCandidate::new_full(Some(8), false, Some("host"), None, false);
        assert!(history.attach(account_candidate.clone()));
        assert_eq!(history.get_results(Some("host")).len(), 0);
        assert!(history.dettach(
            &account_candidate,
            DownloadLinkCandidateResult::new(HistoryResultKind::Retry, None, Some("host"), false)
        ));
        assert!(!history.dettach(&account_candidate, result(HistoryResultKind::Retry)));
        assert_eq!(history.get_results(Some("host")).len(), 1);
        assert_eq!(history.select_results(None).len(), 1);
        assert_eq!(history.select_results(Some(&|_, _| false)).len(), 0);
        assert_eq!(
            DownloadLinkCandidateHistory::select_results_from_histories(&[history.clone()], None)
                .len(),
            1
        );

        // 无剩余时间的 FILE_UNAVAILABLE 不阻塞；带未来剩余时间则阻塞。
        let mut history2 = DownloadLinkCandidateHistory::new();
        let c2 = DownloadLinkCandidate::new_full(Some(9), false, Some("acct"), None, false);
        history2.attach(c2.clone());
        history2.dettach(&c2, result(HistoryResultKind::FileUnavailable));
        assert!(history2.get_blocking_history(&c2, None).is_none());

        let mut blocked = DownloadLinkCandidateResult::new(
            HistoryResultKind::ConnectionIssues,
            None,
            Some("acct"),
            false,
        );
        blocked.set_finish_time(current_time_millis());
        blocked.set_wait_time(600_000);
        let c3 = DownloadLinkCandidate::new_full(Some(10), false, Some("acct2"), None, false);
        let mut history3 = DownloadLinkCandidateHistory::new();
        history3.attach(c3.clone());
        history3.dettach(&c3, blocked.clone());
        assert_eq!(
            history3
                .get_blocking_history(&c3, None)
                .unwrap()
                .get_result(),
            HistoryResultKind::ConnectionIssues
        );

        let c4 = DownloadLinkCandidate::new_full(Some(11), false, Some("acct3"), None, false);
        let mut history4 = DownloadLinkCandidateHistory::new();
        history4.attach(c4.clone());
        history4.dettach(&c4, result(HistoryResultKind::FatalError));
        assert_eq!(
            history4
                .get_blocking_history(&c4, None)
                .unwrap()
                .get_result(),
            HistoryResultKind::FatalError
        );

        // selector 回调可自行 attach/dettach 并返回结果。
        let c5 = DownloadLinkCandidate::new_full(Some(12), false, Some("acct5"), None, false);
        let mut history5 = DownloadLinkCandidateHistory::new();
        let mut callback = |cand: &DownloadLinkCandidate,
                            _results: &[DownloadLinkCandidateResult],
                            hist: &mut DownloadLinkCandidateHistory| {
            hist.attach(cand.clone());
            let r = result(HistoryResultKind::FileUnavailable);
            hist.dettach(cand, r.clone());
            Some(r)
        };
        assert_eq!(
            history5
                .get_blocking_history(&c5, Some(&mut callback))
                .unwrap()
                .get_result(),
            HistoryResultKind::FileUnavailable
        );
        assert_eq!(history5.size(), 1);
    }

    #[test]
    fn blocking_counter_threshold_reset_and_history_side_effects_match_upstream() {
        let candidate = DownloadLinkCandidate::new_full(Some(1), false, Some("host"), None, false);
        let mut history = DownloadLinkCandidateHistory::new();
        let five: Vec<_> = (0..5)
            .map(|_| result(HistoryResultKind::FailedIncomplete))
            .collect();
        assert!(get_blocking_download_link_candidate_result(
            &five,
            &candidate,
            &mut history,
            DEFAULT_DOWNLOAD_TEMP_UNAVAILABLE_RETRY_WAITTIME_MS
        )
        .is_none());
        assert_eq!(history.size(), 0);

        let mut six: Vec<_> = (0..6)
            .map(|_| result(HistoryResultKind::FailedIncomplete))
            .collect();
        six.push(result(HistoryResultKind::ConnectionIssues));
        assert!(
            get_blocking_download_link_candidate_result(&six, &candidate, &mut history, 1234)
                .is_none()
        );

        let six_retry: Vec<_> = (0..6).map(|_| result(HistoryResultKind::Retry)).collect();
        assert!(get_blocking_download_link_candidate_result(
            &six_retry[..1],
            &candidate,
            &mut history,
            1234
        )
        .is_none());
        let blocked =
            get_blocking_download_link_candidate_result(&six_retry, &candidate, &mut history, 1234)
                .unwrap();
        assert_eq!(blocked.get_result(), HistoryResultKind::FileUnavailable);
        assert_eq!(blocked.get_wait_time(), 1234);
        assert_eq!(blocked.get_last_plugin_host(), Some("host"));
        assert_eq!(history.size(), 1);
        assert!(history.get_history()[0].1.is_some());
    }

    #[test]
    fn cached_account_permission_and_result_sorter_match_upstream() {
        let mut account = Account::new("user", "pass");
        let cached = CachedAccount::new("example.test", Some(&account), None);
        assert_eq!(
            get_cached_account_permission(true, None, 0),
            CachedAccountPermission::Impossible
        );
        assert_eq!(
            get_cached_account_permission(false, Some(&cached), 0),
            CachedAccountPermission::Disabled
        );
        assert_eq!(
            get_cached_account_permission(true, Some(&cached), 0),
            CachedAccountPermission::Ok
        );
        drop(cached);
        let none = CachedAccount::new("example.test", None, None);
        assert_eq!(
            get_cached_account_permission(false, Some(&none), 0),
            CachedAccountPermission::Ok
        );
        let now = current_time_millis();
        account.set_enabled(false, false);
        let cached = CachedAccount::new("example.test", Some(&account), None);
        assert_eq!(
            get_cached_account_permission(true, Some(&cached), now),
            CachedAccountPermission::Disabled
        );
        drop(cached);
        account.set_enabled(true, false);
        account.set_error(
            Some(AccountError::TempDisabled),
            60_000,
            Some("wait"),
            false,
            now,
        );
        let cached = CachedAccount::new("example.test", Some(&account), None);
        assert_eq!(
            get_cached_account_permission(true, Some(&cached), now + 1_000),
            CachedAccountPermission::TempDisabled
        );
        assert_eq!(
            get_cached_account_permission(true, Some(&cached), now + 60_000),
            CachedAccountPermission::Ok
        );

        let mut earlier = result(HistoryResultKind::ConnectionIssues);
        earlier.set_finish_time(now);
        earlier.set_wait_time(500);
        let mut longer = result(HistoryResultKind::ConnectionIssues);
        longer.set_finish_time(now);
        longer.set_wait_time(5_000);
        let skipped = result(HistoryResultKind::Skipped);
        let fatal = result(HistoryResultKind::FatalError);
        let mut list = vec![
            result(HistoryResultKind::Retry),
            longer.clone(),
            earlier.clone(),
            skipped,
            fatal.clone(),
        ];
        sort_candidate_results_for_cleanup(&mut list);
        assert_eq!(
            list.iter().map(|r| r.get_result()).collect::<Vec<_>>(),
            vec![
                HistoryResultKind::Skipped,
                HistoryResultKind::FatalError,
                HistoryResultKind::ConnectionIssues,
                HistoryResultKind::ConnectionIssues,
                HistoryResultKind::Retry
            ]
        );
        let mut final_list = vec![
            result(HistoryResultKind::FatalError),
            result(HistoryResultKind::PluginDefect),
            result(HistoryResultKind::AccountRequired),
            result(HistoryResultKind::Skipped),
        ];
        sort_candidate_results_for_cleanup(&mut final_list);
        assert_eq!(
            final_list
                .iter()
                .map(|r| r.get_result())
                .collect::<Vec<_>>(),
            vec![
                HistoryResultKind::Skipped,
                HistoryResultKind::AccountRequired,
                HistoryResultKind::PluginDefect,
                HistoryResultKind::FatalError
            ]
        );
        assert_eq!(
            compare_candidate_results_for_cleanup(&longer, &earlier),
            Ordering::Less
        );
    }

    #[test]
    fn load_balancer_active_counts_and_cycle_proxy_order_match_upstream() {
        let domain_a = DomainInfo::get_instance(Some("balance-a.example")).unwrap();
        let domain_b = DomainInfo::get_instance(Some("balance-b.example")).unwrap();
        let active = vec![
            ActiveDownload::new("hoster", Some(domain_a.clone())),
            ActiveDownload::new("hoster", Some(domain_b.clone())),
            ActiveDownload::new("other", Some(domain_a.clone())),
        ];
        let special =
            DownloadLinkCandidateLoadBalancer::new("hoster", true, Some(domain_a.clone()));
        assert_eq!(special.count_active_downloads(&active), 1);
        let generic = DownloadLinkCandidateLoadBalancer::new("hoster", false, None);
        assert_eq!(generic.count_active_downloads(&active), 2);
        let empty_proxy: Vec<ActiveDownload> = Vec::new();
        assert_eq!(special.compare(&empty_proxy, &active), Ordering::Less);
        assert_eq!(special.compare(&active, &active), Ordering::Equal);
        // 同域名重新从缓存取同一实例时按引用相等；值相同但不是同一实例则不等。
        let domain_a_again = DomainInfo::get_instance(Some("balance-a.example")).unwrap();
        let same_instance = vec![ActiveDownload::new("hoster", Some(domain_a_again))];
        assert_eq!(special.count_active_downloads(&same_instance), 1);
        let counter = AtomicUsize::new(0);
        let proxies = vec!["a", "b", "c"];
        assert_eq!(
            cycle_free_proxies(&proxies, &counter),
            vec!["a", "b", "c", "a", "b", "c"]
        );
        assert_eq!(
            cycle_free_proxies(&proxies, &counter),
            vec!["b", "c", "a", "b", "c"]
        );
        assert_eq!(
            cycle_free_proxies(&proxies, &counter),
            vec!["c", "a", "b", "c"]
        );
        assert_eq!(
            cycle_free_proxies(&proxies, &counter),
            vec!["a", "b", "c", "a", "b", "c"]
        );
        assert_eq!(counter.load(AtomicOrdering::SeqCst), 0);
        let empty: Vec<&str> = Vec::new();
        assert!(cycle_free_proxies(&empty, &counter).is_empty());
    }

    #[test]
    fn validation_round_results_and_finalize_match_upstream() {
        use crate::engines::jdownloader::skip_reason::SkipReason;

        let now = current_time_millis();
        let with_wait = |kind: HistoryResultKind, wait_ms: i64| {
            let mut result = result(kind);
            result.set_finish_time(now);
            result.set_wait_time(wait_ms);
            result
        };

        // validateDownloadLinkCandidate 纯判定。
        assert_eq!(
            validate_download_link_candidate(None, None),
            CandidateValidationOutcome::Valid
        );
        let link_block = with_wait(HistoryResultKind::FileUnavailable, 10_000);
        assert_eq!(
            validate_download_link_candidate(Some(link_block.clone()), None),
            CandidateValidationOutcome::Excluded(link_block.clone())
        );
        let proxy_block = with_wait(HistoryResultKind::ProxyUnavailable, 20_000);
        assert_eq!(
            validate_download_link_candidate(None, Some(proxy_block.clone())),
            CandidateValidationOutcome::Excluded(proxy_block.clone())
        );
        // 同为 FILE_UNAVAILABLE/CONNECTION_ISSUES 时剩余时间更长者阻塞（>= 取 proxy）。
        let proxy_long = with_wait(HistoryResultKind::ConnectionIssues, 20_000);
        assert_eq!(
            validate_download_link_candidate(Some(link_block.clone()), Some(proxy_long.clone())),
            CandidateValidationOutcome::Excluded(proxy_long)
        );
        let proxy_short = with_wait(HistoryResultKind::ProxyUnavailable, 5_000);
        assert_eq!(
            validate_download_link_candidate(Some(link_block.clone()), Some(proxy_short.clone())),
            CandidateValidationOutcome::Excluded(link_block)
        );
        let link_defect = with_wait(HistoryResultKind::AccountRequired, 1_000);
        assert_eq!(
            validate_download_link_candidate(Some(link_defect.clone()), Some(proxy_short.clone())),
            CandidateValidationOutcome::Excluded(link_defect)
        );
        let link_retry = with_wait(HistoryResultKind::Retry, 1_000);
        assert_eq!(
            validate_download_link_candidate(Some(link_retry), Some(proxy_short)),
            CandidateValidationOutcome::ExcludedWithoutResult
        );

        // addExcluded：带 skipReason 写 history；同 link 候选 map 保留插入顺序并覆盖同候选。
        let link_key = Some(88);
        let candidate = DownloadLinkCandidate::new(link_key, false);
        let second = DownloadLinkCandidate::new(link_key, true);
        let skipped = DownloadLinkCandidateResult::skipped(
            SkipReason::Manual,
            None,
            Some("example.test"),
            false,
        );
        let mut history = DownloadLinkCandidateHistory::new();
        let mut rounds = CandidateRoundResults::new();
        assert!(!rounds.is_excluded(link_key));
        rounds.add_excluded(&candidate, &skipped, Some(&mut history));
        assert!(rounds.is_excluded(link_key));
        assert_eq!(history.size(), 1);
        assert_eq!(history.get_history()[0].1, Some(skipped.clone()));
        // 不带 skipReason 的结果不写 history。
        let retry = result(HistoryResultKind::Retry);
        rounds.add_excluded(&second, &retry, Some(&mut history));
        assert_eq!(history.size(), 1);
        assert_eq!(rounds.link_maps()[0].1.len(), 2);
        // 覆盖同候选不改变顺序。
        let defect = result(HistoryResultKind::PluginDefect);
        rounds.add_excluded(&candidate, &defect, Some(&mut history));
        assert_eq!(rounds.link_maps()[0].1.len(), 2);
        assert_eq!(rounds.link_maps()[0].1[0].1, defect);

        // 新候选 join 后，内层每步排序/写 ret 的 quirk：先优先后劣时劣者不会进入 ret。
        let quirk_link = Some(99);
        let strong = DownloadLinkCandidate::new(quirk_link, false);
        let weak = DownloadLinkCandidate::new(quirk_link, true);
        let mut quirk = CandidateRoundResults::new();
        quirk.add_excluded(
            &strong,
            &with_wait(HistoryResultKind::FileUnavailable, 20_000),
            None,
        );
        quirk.add_excluded(
            &weak,
            &with_wait(HistoryResultKind::ConnectionIssues, 10_000),
            None,
        );
        let finalized = quirk.finalize_download_link_candidates_results().unwrap();
        assert_eq!(finalized.len(), 1);
        assert_eq!(finalized[0].0, strong);

        // 先劣后优：两者都会按顺序进入 ret。
        let mut quirk2 = CandidateRoundResults::new();
        quirk2.add_excluded(
            &weak,
            &with_wait(HistoryResultKind::ConnectionIssues, 10_000),
            None,
        );
        quirk2.add_excluded(
            &strong,
            &with_wait(HistoryResultKind::FileUnavailable, 20_000),
            None,
        );
        let finalized = quirk2.finalize_download_link_candidates_results().unwrap();
        assert_eq!(finalized.len(), 2);
        assert_eq!(finalized[0].0, weak);
        assert_eq!(finalized[1].0, strong);

        // CONNECTION_TEMP_UNAVAILABLE 跳过整个 link 的其它结果；此前已写入 ret 的同链
        // 结果不会回滚（上游 continue linkLoop 的原样行为）。
        let mut skipped_link = CandidateRoundResults::new();
        skipped_link.add_excluded(
            &strong,
            &with_wait(HistoryResultKind::FileUnavailable, 20_000),
            None,
        );
        skipped_link.add_excluded(
            &weak,
            &result(HistoryResultKind::ConnectionTempUnavailable),
            None,
        );
        let finalized = skipped_link
            .finalize_download_link_candidates_results()
            .unwrap();
        assert_eq!(finalized.len(), 1);
        assert_eq!(finalized[0].0, strong);

        // 若首项就是 CONNECTION_TEMP_UNAVAILABLE，则整条链接不产生结果。
        let temp_link = Some(100);
        let temp_candidate = DownloadLinkCandidate::new(temp_link, false);
        let later_candidate = DownloadLinkCandidate::new(temp_link, true);
        let mut skipped_first = CandidateRoundResults::new();
        skipped_first.add_excluded(
            &temp_candidate,
            &result(HistoryResultKind::ConnectionTempUnavailable),
            None,
        );
        skipped_first.add_excluded(
            &later_candidate,
            &with_wait(HistoryResultKind::FileUnavailable, 20_000),
            None,
        );
        assert!(skipped_first
            .finalize_download_link_candidates_results()
            .unwrap()
            .is_empty());

        // 默认分支抛 WTFException（本模型返回 Err）。
        let mut invalid = CandidateRoundResults::new();
        invalid.add_excluded(&candidate, &result(HistoryResultKind::Retry), None);
        assert_eq!(
            invalid.finalize_download_link_candidates_results(),
            Err(HistoryResultKind::Retry)
        );

        // setExcluded 写入空 map，isExcluded=true，finalize 跳过空 map。
        let mut set_only = CandidateRoundResults::new();
        set_only.set_excluded(Some(1));
        set_only.set_excluded(Some(1));
        assert!(set_only.is_excluded(Some(1)));
        assert_eq!(set_only.link_maps().len(), 1);
        assert!(set_only
            .finalize_download_link_candidates_results()
            .unwrap()
            .is_empty());
    }

    #[test]
    fn candidate_permission_concurrency_account_domain_rules_and_forced_match_upstream() {
        use crate::engines::jdownloader::domain_rules::DomainRule;

        fn account(
            id: u64,
            hoster: &str,
            user: &str,
            concurrent: bool,
        ) -> CandidatePermissionAccount {
            CandidatePermissionAccount::new(Some(hoster), Some(user), id, concurrent)
        }
        fn candidate(forced: bool) -> CandidatePermissionCandidate {
            CandidatePermissionCandidate {
                forced,
                link_host: "file.example".into(),
                link_domain_tld: "file.example".into(),
                link_name: "clip.mp4".into(),
                cached_account_host: "hoster.example".into(),
                cached_account: None,
                proxy_selector_key: Some("direct".into()),
                plugin_host: "HosterPlugin".into(),
                plugin_class_name: "jd.plugins.hoster.Hoster".into(),
                max_plugin_concurrent_account: 2,
                max_plugin_concurrent_host: 2,
            }
        }
        fn controller() -> CandidatePermissionController {
            CandidatePermissionController {
                download_account: None,
                download_proxy_selector_key: Some("direct".into()),
                download_link_candidate_forced: false,
                download_link_candidate_cached_account_host: "OtherPlugin".into(),
                download_link_candidate_plugin_host: "OtherPlugin".into(),
                download_link_candidate_cached_account_user: Some("u".into()),
                download_link_host: "other.example".into(),
                download_link_domain_tld: "other.example".into(),
                download_link_name: "other.mp4".into(),
                same_account_with_candidate: false,
            }
        }

        // 非 forced + 控制器数达到全局上限 + 无匹配规则 + 无额外槽位 -> CONCURRENCY_LIMIT。
        let cand = candidate(false);
        let mut session = CandidatePermissionSession::new(vec![controller()]);
        session.max_simultaneous_downloads = 1;
        assert_eq!(
            get_download_link_candidate_permission(&cand, &session).unwrap(),
            DownloadLinkCandidatePermission::ConcurrencyLimit
        );
        // 允许额外槽位后继续：不同 host/domain 最终 OK_SPEED_EXTENSION。
        session.additional_download_slots = true;
        assert_eq!(
            get_download_link_candidate_permission(&cand, &session).unwrap(),
            DownloadLinkCandidatePermission::OkSpeedExtension
        );

        // maxPluginConcurrentAccount == 0 -> WTFException 文案。
        let mut zero = candidate(true);
        zero.max_plugin_concurrent_account = 0;
        assert_eq!(
            get_download_link_candidate_permission(&zero, &session),
            Err("jd.plugins.hoster.Hoster.getMaxSimultanDownload(null,null) returned 0!".into())
        );
        zero.cached_account = Some(account(1, "hoster.example", "alice", true));
        assert_eq!(
            get_download_link_candidate_permission(&zero, &session),
            Err("jd.plugins.hoster.Hoster.getMaxSimultanDownload(null,alice) returned 0!".into())
        );
        // maxPluginConcurrentHost <= 0 直接 CONCURRENCY_LIMIT。
        let mut host_zero = candidate(false);
        host_zero.max_plugin_concurrent_host = 0;
        assert_eq!(
            get_download_link_candidate_permission(&host_zero, &session).unwrap(),
            DownloadLinkCandidatePermission::ConcurrencyLimit
        );

        // 并发禁止三路：已有下载账号 + 候选账号；已有下载账号 + 无候选账号；无下载账号 + 候选账号。
        let mut cand_with_account = candidate(false);
        cand_with_account.cached_account = Some(account(1, "hoster.example", "alice", false));
        let mut ctrl = controller();
        ctrl.download_account = Some(account(2, "hoster.example", "bob", true));
        let mut s = CandidatePermissionSession::new(vec![ctrl]);
        s.max_simultaneous_downloads = 5;
        assert_eq!(
            get_download_link_candidate_permission(&cand_with_account, &s).unwrap(),
            DownloadLinkCandidatePermission::ConcurrencyForbidden
        );

        let no_cand_account = candidate(false);
        let mut ctrl = controller();
        ctrl.download_account = Some(account(2, "HosterPlugin", "bob", false));
        let s = CandidatePermissionSession::new(vec![ctrl]);
        assert_eq!(
            get_download_link_candidate_permission(&no_cand_account, &s).unwrap(),
            DownloadLinkCandidatePermission::ConcurrencyForbidden
        );

        let mut cand_no_download = candidate(false);
        cand_no_download.cached_account = Some(account(1, "other.example", "alice", false));
        let ctrl = controller();
        let s = CandidatePermissionSession::new(vec![ctrl]);
        assert_eq!(
            get_download_link_candidate_permission(&cand_no_download, &s).unwrap(),
            DownloadLinkCandidatePermission::ConcurrencyForbidden
        );

        // 同插件 sameAccount 扣减：账户并发 1 -> CONCURRENCY_LIMIT；账户并发 2、同链接 host 并发 1 -> 限额。
        let mut same = controller();
        same.download_link_candidate_cached_account_host = "HosterPlugin".into();
        same.download_link_candidate_plugin_host = "HosterPlugin".into();
        same.same_account_with_candidate = true;
        same.download_link_host = "file.example".into();
        let mut cand = candidate(false);
        cand.cached_account = Some(account(1, "hoster.example", "alice", true));
        cand.max_plugin_concurrent_account = 1;
        cand.max_plugin_concurrent_host = 3;
        let s = CandidatePermissionSession::new(vec![same.clone()]);
        assert_eq!(
            get_download_link_candidate_permission(&cand, &s).unwrap(),
            DownloadLinkCandidatePermission::ConcurrencyLimit
        );
        cand.max_plugin_concurrent_account = 2;
        cand.max_plugin_concurrent_host = 1;
        let s = CandidatePermissionSession::new(vec![same]);
        assert_eq!(
            get_download_link_candidate_permission(&cand, &s).unwrap(),
            DownloadLinkCandidatePermission::ConcurrencyLimit
        );

        // 同域扣减 host 并发：controller 与 candidate 同 tld -> maxConcurrentHost 1-1=0 -> 限额。
        let mut same_domain = controller();
        same_domain.download_link_domain_tld = "file.example".into();
        let mut cand = candidate(false);
        cand.max_plugin_concurrent_account = 5;
        cand.max_plugin_concurrent_host = 5;
        let s = CandidatePermissionSession::new(vec![same_domain]);
        assert_eq!(
            get_download_link_candidate_permission(&cand, &s).unwrap(),
            DownloadLinkCandidatePermission::ConcurrencyLimit
        );

        // forced：forcedDownloads < maxForcedDownloads 时 OK_FORCED。
        let mut forced = candidate(true);
        forced.max_plugin_concurrent_account = 5;
        forced.max_plugin_concurrent_host = 5;
        let mut s = CandidatePermissionSession::new(vec![controller()]);
        s.max_forced_downloads = 1;
        assert_eq!(
            get_download_link_candidate_permission(&forced, &s).unwrap(),
            DownloadLinkCandidatePermission::OkForced
        );
        // 若控制器已有 forced 达上限，则继续常规判定（不同 host/domain -> OK）。
        let mut forced_ctrl = controller();
        forced_ctrl.download_link_candidate_forced = true;
        let mut s = CandidatePermissionSession::new(vec![forced_ctrl]);
        s.max_forced_downloads = 1;
        assert_eq!(
            get_download_link_candidate_permission(&forced, &s).unwrap(),
            DownloadLinkCandidatePermission::Ok
        );

        // 域规则：匹配成功计数累加；allowExceed 在超限分支返回 OK；不允许且计数达上限返回限额。
        let mut rule = DomainRule::new();
        rule.set_enabled(true);
        rule.set_max_simultan_downloads(2);
        rule.set_allow_to_exceed_the_global_limit(true);
        rule.set_domain_pattern(Some("(?:other|different)\\.example"));
        // 规则需同时匹配候选侧（getDomainRuleSet 过滤）与控制器侧（计数），
        // 两边的 pluginDomain/filename/account 来源不同，这里用通配覆盖两侧取值。
        rule.set_plugin_pattern(Some(".*"));
        rule.set_filename_pattern(Some(".*"));
        rule.set_account_pattern(Some(".*"));
        let mut s = CandidatePermissionSession::new(vec![controller()]);
        s.domain_rule_controller = DomainRuleController::from_rules(std::slice::from_ref(&rule));
        // 规则集按候选链接域名过滤（getDomainRuleSet），这里让候选域名与规则匹配。
        let mut rule_cand = candidate(false);
        rule_cand.link_domain_tld = "other.example".into();
        assert_eq!(
            get_download_link_candidate_permission(&rule_cand, &s).unwrap(),
            DownloadLinkCandidatePermission::Ok
        );
        // 非 allowExceed max=2 且计数 1 < 2 -> 常规分支 Ok；max=1 时计数 1 >= 1 -> 限额。
        // 控制器域名用 different.example（仍命中规则），避免同域 host 并发先扣到 0。
        let mut ctrl2 = controller();
        ctrl2.download_link_domain_tld = "different.example".into();
        rule.set_allow_to_exceed_the_global_limit(false);
        let mut s2 = CandidatePermissionSession::new(vec![ctrl2.clone()]);
        s2.domain_rule_controller = DomainRuleController::from_rules(std::slice::from_ref(&rule));
        assert_eq!(
            get_download_link_candidate_permission(&rule_cand, &s2).unwrap(),
            DownloadLinkCandidatePermission::Ok
        );
        rule.set_max_simultan_downloads(1);
        let mut s3 = CandidatePermissionSession::new(vec![ctrl2]);
        s3.domain_rule_controller = DomainRuleController::from_rules(&[rule]);
        assert_eq!(
            get_download_link_candidate_permission(&rule_cand, &s3).unwrap(),
            DownloadLinkCandidatePermission::ConcurrencyLimit
        );
    }

    #[test]
    fn free_proxy_balance_mode_dispatches_only_for_accountless_candidates() {
        let counter = AtomicUsize::new(0);
        let mut balance_called = 0;
        let mut shuffle_called = 0;
        // 有账号：绕过所有模式，计数器不变。
        let ordered = apply_free_proxy_balance_mode(
            vec!["a", "b"],
            true,
            ProxyBalanceMode::Cycle,
            &counter,
            |items| {
                balance_called += 1;
                items.reverse();
            },
            |items| {
                shuffle_called += 1;
                items.reverse();
            },
        );
        assert_eq!(ordered, vec!["a", "b"]);
        assert_eq!(counter.load(AtomicOrdering::SeqCst), 0);
        assert_eq!((balance_called, shuffle_called), (0, 0));

        // BALANCE / RANDOM 调用注入动作；DISABLED 原样。
        let balanced = apply_free_proxy_balance_mode(
            vec!["a", "b", "c"],
            false,
            ProxyBalanceMode::Balance,
            &counter,
            |items| {
                balance_called += 1;
                items.reverse();
            },
            |_| shuffle_called += 1,
        );
        assert_eq!(balanced, vec!["c", "b", "a"]);
        assert_eq!(balance_called, 1);
        let shuffled = apply_free_proxy_balance_mode(
            vec!["a", "b", "c"],
            false,
            ProxyBalanceMode::Random,
            &counter,
            |_| balance_called += 1,
            |items| {
                shuffle_called += 1;
                items.reverse();
            },
        );
        assert_eq!(shuffled, vec!["c", "b", "a"]);
        assert_eq!(shuffle_called, 1);
        let disabled = apply_free_proxy_balance_mode(
            vec!["a", "b"],
            false,
            ProxyBalanceMode::Disabled,
            &counter,
            |_| balance_called += 1,
            |_| shuffle_called += 1,
        );
        assert_eq!(disabled, vec!["a", "b"]);
        assert_eq!((balance_called, shuffle_called), (1, 1));
        // CYCLE 走既有 quirk helper。
        assert_eq!(
            apply_free_proxy_balance_mode(
                vec!["a", "b"],
                false,
                ProxyBalanceMode::Cycle,
                &counter,
                |_| {},
                |_| {},
            ),
            vec!["a", "b", "a", "b"]
        );
        assert_eq!(DEFAULT_FREE_PROXY_BALANCE_MODE, ProxyBalanceMode::Disabled);
    }
}
