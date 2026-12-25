//! 逐行移植自 JDownloader 2 `AccountController` 构造器中的定时任务部分：
//! - `DelayedRunnable(5000, 30000)`：收到任意 `AccountControllerEvent` 后 `resetAndStart`，
//!   5 秒未再有变化即落盘，连续变化最迟 30 秒强制落盘；`ShutdownEvent` 无条件 `save()`；
//! - `scheduleWithFixedDelay(..., 1, 5, TimeUnit.MINUTES)`：首次 1 分钟后检查
//!   `AccountSettings.isAutoAccountRefreshEnabled()`，启用时调用 `refreshAccountStats()`，
//!   之后每次执行完再间隔 5 分钟。
//! 上游 Copyright (C) JD-Team support@jdownloader.org（GPL-3.0，按 AGPL-3.0-or-later 兼容移植）。

use std::collections::HashMap;

use super::account_checker::{AccountCheckJob, AccountChecker};
use super::account_controller::AccountController;
use super::account_data::AccountData;
use super::account_settings::AccountSettings;

/// `new DelayedRunnable(5000, 30000)` 的最短等待。
pub const ACCOUNT_DELAYED_SAVE_DELAY_MS: i64 = 5_000;
/// `new DelayedRunnable(5000, 30000)` 的最大延迟。
pub const ACCOUNT_DELAYED_SAVE_MAX_DELAY_MS: i64 = 30_000;
/// `scheduleWithFixedDelay(..., 1, 5, TimeUnit.MINUTES)` 的首次延迟。
pub const ACCOUNT_AUTO_REFRESH_INITIAL_DELAY_MS: i64 = 60_000;
/// `scheduleWithFixedDelay(..., 1, 5, TimeUnit.MINUTES)` 的固定间隔。
pub const ACCOUNT_AUTO_REFRESH_INTERVAL_MS: i64 = 5 * 60_000;

/// 对应 `AccountController.delayedSaver` 的状态机（纯时间驱动，不创建后台线程）。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DelayedSaveScheduler {
    delay_ms: i64,
    max_delay_ms: i64,
    first_request_ms: Option<i64>,
    deadline_ms: Option<i64>,
}

impl DelayedSaveScheduler {
    pub fn new(delay_ms: i64, max_delay_ms: i64) -> Self {
        let delay_ms = delay_ms.max(0);
        let max_delay_ms = max_delay_ms.max(delay_ms);
        Self {
            delay_ms,
            max_delay_ms,
            first_request_ms: None,
            deadline_ms: None,
        }
    }

    /// 对应 `new DelayedRunnable(5000, 30000)` 且 `getID()` 为 `"AccountController"`。
    pub fn account_controller_default() -> Self {
        Self::new(
            ACCOUNT_DELAYED_SAVE_DELAY_MS,
            ACCOUNT_DELAYED_SAVE_MAX_DELAY_MS,
        )
    }

    pub fn id(&self) -> &'static str {
        "AccountController"
    }

    pub fn delay_ms(&self) -> i64 {
        self.delay_ms
    }

    pub fn max_delay_ms(&self) -> i64 {
        self.max_delay_ms
    }

    /// 对应 `delayedSaver.resetAndStart()`：在最后一次事件后等待 `delay_ms`，
    /// 但不会晚于首次事件后 `max_delay_ms`。
    pub fn reset_and_start(&mut self, now_ms: i64) {
        let first = *self.first_request_ms.get_or_insert(now_ms);
        let soft_deadline = now_ms.saturating_add(self.delay_ms);
        let hard_deadline = first.saturating_add(self.max_delay_ms);
        self.deadline_ms = Some(soft_deadline.min(hard_deadline));
    }

    pub fn is_pending(&self) -> bool {
        self.deadline_ms.is_some()
    }

    pub fn deadline_ms(&self) -> Option<i64> {
        self.deadline_ms
    }

    /// 到点返回 true 并消费本次落盘请求；未到点返回 false 且保持 pending。
    pub fn take_due(&mut self, now_ms: i64) -> bool {
        match self.deadline_ms {
            Some(deadline) if now_ms >= deadline => {
                self.deadline_ms = None;
                self.first_request_ms = None;
                true
            }
            _ => false,
        }
    }

    /// 对应 `ShutdownEvent.onShutdown` 的同步 `save()`：若有挂起变化立即消费。
    pub fn flush_pending(&mut self) -> bool {
        let pending = self.deadline_ms.take().is_some();
        self.first_request_ms = None;
        pending
    }
}

/// 把 `AccountController` 的事件流接到延迟落盘状态机：新事件到达即 `resetAndStart`。
#[derive(Clone, Debug)]
pub struct AccountPersistenceTracker {
    saver: DelayedSaveScheduler,
    observed_events: usize,
}

impl Default for AccountPersistenceTracker {
    fn default() -> Self {
        Self::new()
    }
}

impl AccountPersistenceTracker {
    pub fn new() -> Self {
        Self {
            saver: DelayedSaveScheduler::account_controller_default(),
            observed_events: 0,
        }
    }

    pub fn with_saver(saver: DelayedSaveScheduler) -> Self {
        Self {
            saver,
            observed_events: 0,
        }
    }

    pub fn saver(&self) -> &DelayedSaveScheduler {
        &self.saver
    }

    /// 对应 `onAccountControllerEvent` 开头的 `delayedSaver.resetAndStart()`：
    /// 每观察到新事件调用一次；到点则执行上游 `save()`（`save_accounts` 并写回
    /// `listVersion=now_ms`、`accounts`）。返回值表示本次是否真的落盘。
    pub fn tick(
        &mut self,
        controller: &AccountController,
        settings: &mut AccountSettings,
        now_ms: i64,
    ) -> bool {
        let event_count = controller.get_events().len();
        if event_count != self.observed_events {
            self.observed_events = event_count;
            self.saver.reset_and_start(now_ms);
        }
        if self.saver.take_due(now_ms) {
            controller.save_into_settings(settings, now_ms);
            true
        } else {
            false
        }
    }

    /// 对应 `ShutdownController` 的 `ShutdownEvent: Save AccountController`：
    /// 无论是否有挂起变化都执行一次 `save()`，并清除 pending。
    pub fn shutdown_save(
        &mut self,
        controller: &AccountController,
        settings: &mut AccountSettings,
        now_ms: i64,
    ) -> HashMap<String, Vec<AccountData>> {
        self.saver.flush_pending();
        self.observed_events = controller.get_events().len();
        controller.save_into_settings(settings, now_ms)
    }
}

/// 对应构造器中 `delayedSaver.getService().scheduleWithFixedDelay(..., 1, 5, MINUTES)` 的纯调度状态。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AccountAutoRefreshSchedule {
    next_run_ms: i64,
    interval_ms: i64,
}

impl AccountAutoRefreshSchedule {
    pub fn new(now_ms: i64) -> Self {
        Self::new_with(now_ms, ACCOUNT_AUTO_REFRESH_INTERVAL_MS)
    }

    pub fn new_with(now_ms: i64, interval_ms: i64) -> Self {
        let interval_ms = interval_ms.max(0);
        Self {
            next_run_ms: now_ms.saturating_add(ACCOUNT_AUTO_REFRESH_INITIAL_DELAY_MS),
            interval_ms,
        }
    }

    pub fn next_run_ms(&self) -> i64 {
        self.next_run_ms
    }

    pub fn is_due(&self, now_ms: i64) -> bool {
        now_ms >= self.next_run_ms
    }

    /// 到点返回 true，并把下次执行设为 `now_ms + 5 分钟`（对应 `scheduleWithFixedDelay`）。
    pub fn take_due(&mut self, now_ms: i64) -> bool {
        if now_ms < self.next_run_ms {
            return false;
        }
        self.next_run_ms = now_ms.saturating_add(self.interval_ms);
        true
    }
}

impl AccountController {
    /// 对应 `AccountController.save()`：`save_accounts()` 后写入
    /// `config.setListVersion(System.currentTimeMillis())` 与 `config.setAccounts(ret)`。
    pub fn save_into_settings(
        &self,
        settings: &mut AccountSettings,
        now_ms: i64,
    ) -> HashMap<String, Vec<AccountData>> {
        let accounts = self.save_accounts();
        settings.set_list_version(now_ms);
        settings.set_accounts(accounts.clone());
        accounts
    }

    /// 对应定时刷新任务体：每次调度到点都推进下次时间；仅当
    /// `AccountSettings.isAutoAccountRefreshEnabled()` 为真时调用
    /// `refreshAccountStats()`（在 Rust 侧为 `refresh_account_stats_and_schedule`）。
    pub fn auto_refresh_tick(
        &self,
        now_ms: i64,
        settings: &AccountSettings,
        schedule: &mut AccountAutoRefreshSchedule,
        checker: &AccountChecker,
    ) -> Vec<AccountCheckJob> {
        if !schedule.take_due(now_ms) {
            return Vec::new();
        }
        if !settings.is_auto_account_refresh_enabled() {
            return Vec::new();
        }
        self.refresh_account_stats_and_schedule(now_ms, checker)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engines::jdownloader::account::{Account, AccountInfo};
    use crate::engines::jdownloader::account_checker::AccountCheckExecutor;
    use std::sync::{Arc, Mutex};

    struct RecordingExecutor {
        log: Mutex<Vec<(u64, bool)>>,
    }

    impl AccountCheckExecutor for RecordingExecutor {
        fn update_account_info(&self, account_id: u64, force: bool) -> Option<AccountInfo> {
            self.log.lock().unwrap().push((account_id, force));
            Some(AccountInfo::new())
        }
    }

    fn wait_until(mut predicate: impl FnMut() -> bool) {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(3);
        while std::time::Instant::now() < deadline {
            if predicate() {
                return;
            }
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        panic!("condition not reached before timeout");
    }

    #[test]
    fn delayed_save_scheduler_resets_with_cap_and_flushes() {
        let mut saver = DelayedSaveScheduler::account_controller_default();
        assert_eq!(saver.id(), "AccountController");
        assert!(!saver.is_pending());
        assert!(!saver.take_due(1_000));

        saver.reset_and_start(1_000);
        assert_eq!(saver.deadline_ms(), Some(6_000));
        // 持续有新事件时每次重置软延迟，但最迟 1_000 + 30_000 强制落盘。
        saver.reset_and_start(4_000);
        assert_eq!(saver.deadline_ms(), Some(9_000));
        saver.reset_and_start(20_000);
        assert_eq!(saver.deadline_ms(), Some(25_000));
        saver.reset_and_start(28_000);
        assert_eq!(saver.deadline_ms(), Some(31_000));
        assert!(!saver.take_due(30_999));
        assert_eq!(saver.deadline_ms(), Some(31_000));
        assert!(saver.take_due(31_000));
        assert!(!saver.is_pending());
        assert!(!saver.take_due(40_000));

        // shutdown flush 只消费已挂起请求。
        assert!(!saver.flush_pending());
        saver.reset_and_start(50_000);
        assert!(saver.flush_pending());
        assert!(!saver.is_pending());
    }

    #[test]
    fn persistence_tracker_saves_after_events_and_on_shutdown() {
        let mut controller = AccountController::new();
        let mut account = Account::new("persist", "pw");
        account.set_hoster(Some("example.com"));
        let id = controller.add_account(account, true);
        let mut settings = AccountSettings::with_initialized_list_id(1);
        let mut tracker =
            AccountPersistenceTracker::with_saver(DelayedSaveScheduler::new(5_000, 30_000));

        // 首次 tick 观察到 Added 事件 -> resetAndStart，未到 5 秒不落盘。
        assert!(!tracker.tick(&controller, &mut settings, 1_000));
        assert_eq!(tracker.saver().deadline_ms(), Some(6_000));
        assert!(settings.get_accounts().is_empty());
        assert!(!tracker.tick(&controller, &mut settings, 5_999));
        // 到点落盘：账号表写入 settings，listVersion 为落盘时间。
        assert!(tracker.tick(&controller, &mut settings, 6_000));
        assert_eq!(settings.get_list_version(), 6_000);
        assert_eq!(settings.get_accounts().get("example.com").unwrap().len(), 1);
        assert_eq!(
            settings.get_accounts()["example.com"][0].get_id(),
            id as i64
        );
        assert!(!tracker.saver().is_pending());
        assert!(!tracker.tick(&controller, &mut settings, 7_000));

        // 新事件再次重置计时；shutdown 无条件落盘并写最新内容。
        controller.remove_account(id);
        assert!(!tracker.tick(&controller, &mut settings, 8_000));
        assert!(tracker.saver().is_pending());
        let saved = tracker.shutdown_save(&controller, &mut settings, 9_000);
        assert!(saved.is_empty());
        assert!(settings.get_accounts().is_empty());
        assert_eq!(settings.get_list_version(), 9_000);
        assert!(!tracker.saver().is_pending());
    }

    #[test]
    fn auto_refresh_schedule_and_tick_respect_initial_delay_interval_and_switch() {
        let mut schedule = AccountAutoRefreshSchedule::new(0);
        assert_eq!(schedule.next_run_ms(), 60_000);
        assert!(!schedule.take_due(59_999));
        assert!(schedule.take_due(60_000));
        assert_eq!(schedule.next_run_ms(), 360_000);
        assert!(!schedule.take_due(359_999));
        assert!(schedule.take_due(500_000));
        assert_eq!(schedule.next_run_ms(), 800_000);

        let mut controller = AccountController::new();
        let mut account = Account::new("auto", "pw");
        account.set_hoster(Some("example.com"));
        let id = controller.add_account(account, true);
        let executor = Arc::new(RecordingExecutor {
            log: Mutex::new(Vec::new()),
        });
        let checker = AccountChecker::new(executor.clone());
        let mut settings = AccountSettings::default();
        let mut schedule = AccountAutoRefreshSchedule::new(0);

        // 未到首次 1 分钟：不调度账号检查。
        assert!(controller
            .auto_refresh_tick(30_000, &settings, &mut schedule, &checker)
            .is_empty());
        assert_eq!(schedule.next_run_ms(), 60_000);
        // 到点且开关默认开启：刷新到期账号并推进下次到 5 分钟后。
        let jobs = controller.auto_refresh_tick(60_000, &settings, &mut schedule, &checker);
        assert_eq!(jobs.len(), 1);
        wait_until(|| executor.log.lock().unwrap().len() == 1);
        assert_eq!(executor.log.lock().unwrap()[0], (id, false));
        assert_eq!(schedule.next_run_ms(), 360_000);

        // 关闭自动刷新：调度仍推进，但不入队检查。
        settings.set_auto_account_refresh_enabled(false);
        assert!(controller
            .auto_refresh_tick(360_000, &settings, &mut schedule, &checker)
            .is_empty());
        assert_eq!(schedule.next_run_ms(), 660_000);
        assert_eq!(executor.log.lock().unwrap().len(), 1);
    }
}
