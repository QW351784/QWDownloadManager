//! 逐行移植自 JDownloader 2 `src/jd/controlling/accountchecker/AccountChecker.java`：
//! 按 hoster 维护 FIFO 队列与单个检查线程、`AccountCheckJob` 的 checking/checked/AccountInfo
//! 状态与 `waitChecked` 阻塞唤醒、按 hoster 的 `contains`、`isRunning`（requested/done 计数）
//! 以及 `CHECK_STARTED`/`CHECK_STOPPED` 事件。
//! Rust 侧将上游对单例 `AccountController.updateAccountInfo(account, force)` 的依赖抽象为
//! `AccountCheckExecutor`，线程/队列/事件语义保持 1:1；上游 Copyright (C) JD-Team support@jdownloader.org
//! （GPL-3.0，按 AGPL-3.0-or-later 兼容移植）。

use std::cell::Cell;
use std::collections::{HashMap, VecDeque};
use std::fmt;
use std::panic::AssertUnwindSafe;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use super::account::AccountInfo;
use super::account_controller::{AccountController, AccountPluginFactory};
use super::contract::current_time_millis;

thread_local! {
    /// 对应上游 `Thread.currentThread() instanceof AccountCheckerThread`。
    static IN_ACCOUNT_CHECKER_THREAD: Cell<bool> = Cell::new(false);
}

/// 当前线程是否对应 `AccountCheckerThread`。
pub fn is_account_checker_thread() -> bool {
    IN_ACCOUNT_CHECKER_THREAD.with(Cell::get)
}

/// 对应 `AccountCheckerEvent.Types`。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AccountCheckerEventType {
    CheckStarted,
    CheckStopped,
}

/// 对应 `AccountCheckerEventSender` 分发的两类事件（按触发顺序保存在 `AccountChecker::events`）。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AccountCheckerEvent {
    pub event_type: AccountCheckerEventType,
}

/// 对应 `AccountChecker.check` 中 `hoster == null` 时抛出的 `WTFException("no hoster?")`。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AccountCheckerError {
    NoHoster,
}

impl fmt::Display for AccountCheckerError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            AccountCheckerError::NoHoster => write!(f, "no hoster?"),
        }
    }
}

impl std::error::Error for AccountCheckerError {}

/// 对应 `AccountController.getInstance().updateAccountInfo(account, force)` 的依赖注入入口。
pub trait AccountCheckExecutor: Send + Sync {
    fn update_account_info(&self, account_id: u64, force: bool) -> Option<AccountInfo>;
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|poison| poison.into_inner())
}

struct AccountCheckJobState {
    account_id: u64,
    hoster: String,
    force: bool,
    is_checking: bool,
    is_checked: bool,
    ai: Option<AccountInfo>,
}

/// 对应 `AccountChecker.AccountCheckJob`。`wait_checked` 可跨线程等待检查完成并取回 AccountInfo。
#[derive(Clone)]
pub struct AccountCheckJob {
    state: Arc<(Mutex<AccountCheckJobState>, Condvar)>,
}

impl fmt::Debug for AccountCheckJob {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let state = lock(&self.state.0);
        f.debug_struct("AccountCheckJob")
            .field("account_id", &state.account_id)
            .field("hoster", &state.hoster)
            .field("force", &state.force)
            .field("is_checking", &state.is_checking)
            .field("is_checked", &state.is_checked)
            .finish()
    }
}

impl AccountCheckJob {
    fn new(account_id: u64, hoster: String, force: bool) -> Self {
        Self {
            state: Arc::new((
                Mutex::new(AccountCheckJobState {
                    account_id,
                    hoster,
                    force,
                    is_checking: false,
                    is_checked: false,
                    ai: None,
                }),
                Condvar::new(),
            )),
        }
    }

    pub fn is_force(&self) -> bool {
        lock(&self.state.0).force
    }

    pub fn account_id(&self) -> u64 {
        lock(&self.state.0).account_id
    }

    pub fn hoster(&self) -> String {
        lock(&self.state.0).hoster.clone()
    }

    pub fn is_checked(&self) -> bool {
        lock(&self.state.0).is_checked
    }

    pub fn is_checking(&self) -> bool {
        lock(&self.state.0).is_checking
    }

    pub fn get_account_info(&self) -> Option<AccountInfo> {
        lock(&self.state.0).ai.clone()
    }

    /// 对应 `waitChecked()`：循环等待到 `isChecked == true` 后返回 `ai`。
    /// 上游 `InterruptedException` 返回 null，在 Rust 侧重入锁不产生中断错误。
    pub fn wait_checked(&self) -> Option<AccountInfo> {
        let (mutex, condvar) = &*self.state;
        let mut state = lock(mutex);
        while !state.is_checked {
            state = condvar
                .wait(state)
                .unwrap_or_else(|poison| poison.into_inner());
        }
        state.ai.clone()
    }

    /// 测试/调用方用带超时版本，语义同 `waitChecked()`；超时返回 `Err(())`，未超时返回 `Ok(ai)`。
    pub fn wait_checked_timeout(&self, timeout: Duration) -> Result<Option<AccountInfo>, ()> {
        let deadline = Instant::now() + timeout;
        let (mutex, condvar) = &*self.state;
        let mut state = lock(mutex);
        while !state.is_checked {
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return Err(());
            }
            let (next, result) = condvar
                .wait_timeout(state, remaining)
                .unwrap_or_else(|poison| poison.into_inner());
            state = next;
            if result.timed_out() && !state.is_checked {
                return Err(());
            }
        }
        Ok(state.ai.clone())
    }

    fn set_checking(&self, checking: bool) {
        lock(&self.state.0).is_checking = checking;
    }

    /// 对应 `check()` 的 `finally`：isChecking=false、isChecked=true、`notify()`、返回 ai。
    fn finish(&self, ai: Option<AccountInfo>) -> Option<AccountInfo> {
        let (mutex, condvar) = &*self.state;
        let mut state = lock(mutex);
        state.is_checking = false;
        state.ai = ai;
        state.is_checked = true;
        condvar.notify_all();
        state.ai.clone()
    }
}

struct AccountCheckerState {
    /// 对应 `checkThreads`：当前按 hoster 存活的检查线程。
    check_threads: HashMap<String, ()>,
    /// 对应 `jobs`：`hoster -> LinkedList<AccountCheckJob>`。
    jobs: HashMap<String, VecDeque<AccountCheckJob>>,
    /// 对应 `accountJobs`：已进入队列/正在检查的账号 id（允许同一账号重复入队）。
    account_jobs: Vec<u64>,
    events: Vec<AccountCheckerEvent>,
}

struct AccountCheckerInner {
    state: Mutex<AccountCheckerState>,
    executor: Arc<dyn AccountCheckExecutor>,
    jobs_requested: AtomicU64,
    jobs_done: AtomicU64,
}

/// 对应 `jd.controlling.accountchecker.AccountChecker`（无单例/无 Swing EventSender 的 Rust 形态）。
#[derive(Clone)]
pub struct AccountChecker {
    inner: Arc<AccountCheckerInner>,
}

impl AccountChecker {
    pub fn new(executor: Arc<dyn AccountCheckExecutor>) -> Self {
        Self {
            inner: Arc::new(AccountCheckerInner {
                state: Mutex::new(AccountCheckerState {
                    check_threads: HashMap::new(),
                    jobs: HashMap::new(),
                    account_jobs: Vec::new(),
                    events: Vec::new(),
                }),
                executor,
                jobs_requested: AtomicU64::new(0),
                jobs_done: AtomicU64::new(0),
            }),
        }
    }

    /// 对应上游单例 `AccountChecker.getInstance().check(...)` 实际调用的
    /// `AccountController.getInstance().updateAccountInfo(account, force)`：
    /// 通过共享控制器与插件工厂创建 `ControllerAccountCheckExecutor` 完成接线。
    pub fn with_controller(
        controller: Arc<Mutex<AccountController>>,
        factory: Arc<dyn AccountPluginFactory>,
    ) -> Self {
        Self::new(Arc::new(ControllerAccountCheckExecutor::new(
            controller, factory,
        )))
    }

    pub fn get_event_sender(&self) -> Vec<AccountCheckerEvent> {
        lock(&self.inner.state).events.clone()
    }

    pub fn events(&self) -> Vec<AccountCheckerEvent> {
        self.get_event_sender()
    }

    /// 对应 `check(Account account, boolean force)`：
    /// - `hoster == None` 对应上游 `WTFException("no hoster?")`；
    /// - 以 hoster 为键维护 FIFO 作业队列，同 hoster 已有存活线程则只入队；
    /// - 无存活线程时创建单 hoster 线程，且仅当此前没有任何检查线程时触发 CHECK_STARTED；
    /// - 线程消费到队列为空后移除 jobs/checkThreads 表项，若是最后一个线程则触发 CHECK_STOPPED。
    pub fn check(
        &self,
        account_id: u64,
        hoster: Option<&str>,
        force: bool,
    ) -> Result<AccountCheckJob, AccountCheckerError> {
        let hoster = hoster.ok_or(AccountCheckerError::NoHoster)?;
        let job = AccountCheckJob::new(account_id, hoster.to_string(), force);
        let need_thread = {
            let mut state = lock(&self.inner.state);
            state
                .jobs
                .entry(hoster.to_string())
                .or_default()
                .push_back(job.clone());
            state.account_jobs.push(account_id);
            self.inner.jobs_requested.fetch_add(1, Ordering::SeqCst);
            if !state.check_threads.contains_key(hoster) {
                let started = state.check_threads.is_empty();
                state.check_threads.insert(hoster.to_string(), ());
                if started {
                    state.events.push(AccountCheckerEvent {
                        event_type: AccountCheckerEventType::CheckStarted,
                    });
                }
                true
            } else {
                false
            }
        };
        if need_thread {
            self.spawn_worker(hoster.to_string());
        }
        Ok(job)
    }

    fn spawn_worker(&self, hoster: String) {
        let inner = self.inner.clone();
        let thread_name = format!("AccountChecker: {hoster}");
        let worker = move || {
            IN_ACCOUNT_CHECKER_THREAD.with(|flag| flag.set(true));
            let stopped = 'worker: loop {
                let job = {
                    let mut state = lock(&inner.state);
                    if let Some(job) = state.jobs.get_mut(&hoster).and_then(VecDeque::pop_front) {
                        job
                    } else {
                        state.jobs.remove(&hoster);
                        state.check_threads.remove(&hoster);
                        break 'worker state.check_threads.is_empty();
                    }
                };
                Self::run_job(&inner, &job);
            };
            if stopped {
                lock(&inner.state).events.push(AccountCheckerEvent {
                    event_type: AccountCheckerEventType::CheckStopped,
                });
            }
        };
        let _ = std::thread::Builder::new().name(thread_name).spawn(worker);
    }

    fn run_job(inner: &AccountCheckerInner, job: &AccountCheckJob) {
        job.set_checking(true);
        let account_id = job.account_id();
        let force = job.is_force();
        // 上游 job.check() 抛 Throwable 时由外层线程 catch 并继续消费队列；job.check 的
        // finally 仍会执行 isChecked=true / accountJobs.remove / notify / jobsDone++。
        let ai = std::panic::catch_unwind(AssertUnwindSafe(|| {
            inner.executor.update_account_info(account_id, force)
        }))
        .unwrap_or(None);
        {
            let mut state = lock(&inner.state);
            if let Some(index) = state
                .account_jobs
                .iter()
                .position(|candidate| *candidate == account_id)
            {
                state.account_jobs.remove(index);
            }
        }
        job.finish(ai);
        inner.jobs_done.fetch_add(1, Ordering::SeqCst);
    }

    /// 对应 `isRunning()`：jobsRequested != jobsDone。
    pub fn is_running(&self) -> bool {
        self.inner.jobs_requested.load(Ordering::SeqCst)
            != self.inner.jobs_done.load(Ordering::SeqCst)
    }

    /// 对应 `contains(Account account)`：账号当前是否在 `accountJobs` 中（排队或检查中）。
    pub fn contains(&self, account_id: u64) -> bool {
        lock(&self.inner.state)
            .account_jobs
            .iter()
            .any(|candidate| *candidate == account_id)
    }

    /// 测试/诊断用：当前存活检查线程数。
    pub fn active_threads(&self) -> usize {
        lock(&self.inner.state).check_threads.len()
    }
}

/// 对应 `AccountCheckJob.check()` 中 `AccountController.getInstance().updateAccountInfo(account, force)`：
/// 检查线程通过 `Arc<Mutex<AccountController>>` 串行访问共享控制器，并用插件工厂按账号创建
/// 上游 `plugin.getLazyP().newInstance(cl)` 对应实例。
pub struct ControllerAccountCheckExecutor {
    controller: Arc<Mutex<AccountController>>,
    factory: Arc<dyn AccountPluginFactory>,
}

impl ControllerAccountCheckExecutor {
    pub fn new(
        controller: Arc<Mutex<AccountController>>,
        factory: Arc<dyn AccountPluginFactory>,
    ) -> Self {
        Self {
            controller,
            factory,
        }
    }
}

impl AccountCheckExecutor for ControllerAccountCheckExecutor {
    fn update_account_info(&self, account_id: u64, force: bool) -> Option<AccountInfo> {
        let mut controller = lock(&self.controller);
        controller.update_account_info_with_factory(
            account_id,
            force,
            current_time_millis(),
            self.factory.as_ref(),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::mpsc::{self, Receiver, Sender};

    struct GatedExecutor {
        started_tx: Sender<u64>,
        gates: Mutex<HashMap<u64, Arc<(Mutex<bool>, Condvar)>>>,
        log: Mutex<Vec<(u64, bool)>>,
    }

    impl GatedExecutor {
        fn new() -> (Arc<Self>, Receiver<u64>) {
            let (started_tx, started_rx) = mpsc::channel();
            (
                Arc::new(Self {
                    started_tx,
                    gates: Mutex::new(HashMap::new()),
                    log: Mutex::new(Vec::new()),
                }),
                started_rx,
            )
        }

        fn gate(&self, account_id: u64) -> Arc<(Mutex<bool>, Condvar)> {
            lock(&self.gates)
                .entry(account_id)
                .or_insert_with(|| Arc::new((Mutex::new(false), Condvar::new())))
                .clone()
        }

        fn release(&self, account_id: u64) {
            let gate = self.gate(account_id);
            let (mutex, condvar) = &*gate;
            *lock(mutex) = true;
            condvar.notify_all();
        }

        fn log(&self) -> Vec<(u64, bool)> {
            lock(&self.log).clone()
        }
    }

    impl AccountCheckExecutor for GatedExecutor {
        fn update_account_info(&self, account_id: u64, force: bool) -> Option<AccountInfo> {
            let _ = self.started_tx.send(account_id);
            let gate = self.gate(account_id);
            let (mutex, condvar) = &*gate;
            let mut released = lock(mutex);
            while !*released {
                released = condvar
                    .wait(released)
                    .unwrap_or_else(|poison| poison.into_inner());
            }
            drop(released);
            lock(&self.log).push((account_id, force));
            let mut info = AccountInfo::new();
            info.set_traffic_left(account_id as i64);
            Some(info)
        }
    }

    fn wait_until(mut predicate: impl FnMut() -> bool) {
        let deadline = Instant::now() + Duration::from_secs(3);
        while Instant::now() < deadline {
            if predicate() {
                return;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        panic!("condition not reached before timeout");
    }

    #[test]
    fn check_requires_hoster() {
        let (executor, _rx) = GatedExecutor::new();
        let checker = AccountChecker::new(executor);
        assert_eq!(
            checker.check(1, None, false).unwrap_err(),
            AccountCheckerError::NoHoster
        );
        assert!(!checker.is_running());
        assert!(!checker.contains(1));
        assert!(checker.events().is_empty());
    }

    #[test]
    fn per_host_queue_is_fifo_and_emits_started_stopped() {
        let (executor, started_rx) = GatedExecutor::new();
        let checker = AccountChecker::new(executor.clone());
        let job1 = checker.check(1, Some("host-a"), false).unwrap();
        assert_eq!(started_rx.recv_timeout(Duration::from_secs(2)).unwrap(), 1);
        assert!(checker.contains(1));
        assert!(job1.is_checking());
        assert!(!job1.is_checked());
        assert!(checker.is_running());
        assert_eq!(checker.active_threads(), 1);

        let job2 = checker.check(2, Some("host-a"), true).unwrap();
        assert!(job2.is_force());
        assert!(checker.contains(2));
        assert_eq!(checker.active_threads(), 1);
        assert!(started_rx.try_recv().is_err());

        executor.release(1);
        let info1 = job1
            .wait_checked_timeout(Duration::from_secs(2))
            .unwrap()
            .unwrap();
        assert_eq!(info1.get_traffic_left(), 1);
        assert!(!checker.contains(1));
        assert!(checker.contains(2));
        assert_eq!(started_rx.recv_timeout(Duration::from_secs(2)).unwrap(), 2);
        assert!(job2.is_checking());

        executor.release(2);
        let info2 = job2.wait_checked().unwrap();
        assert_eq!(info2.get_traffic_left(), 2);
        assert_eq!(executor.log(), vec![(1, false), (2, true)]);
        wait_until(|| !checker.is_running() && checker.events().len() == 2);
        assert_eq!(
            checker
                .events()
                .iter()
                .map(|event| event.event_type)
                .collect::<Vec<_>>(),
            vec![
                AccountCheckerEventType::CheckStarted,
                AccountCheckerEventType::CheckStopped
            ]
        );
        assert_eq!(checker.active_threads(), 0);
        assert!(!checker.contains(2));
    }

    #[test]
    fn distinct_hosters_run_in_parallel_with_single_event_pair() {
        let (executor, started_rx) = GatedExecutor::new();
        let checker = AccountChecker::new(executor.clone());
        let job_a = checker.check(10, Some("host-a"), false).unwrap();
        let job_b = checker.check(20, Some("host-b"), true).unwrap();
        let mut started = vec![
            started_rx.recv_timeout(Duration::from_secs(2)).unwrap(),
            started_rx.recv_timeout(Duration::from_secs(2)).unwrap(),
        ];
        started.sort_unstable();
        assert_eq!(started, vec![10, 20]);
        assert_eq!(checker.active_threads(), 2);
        assert!(job_a.is_checking());
        assert!(job_b.is_checking());

        // 先完成一个 hoster 时另一个仍在跑，不应触发 CHECK_STOPPED。
        executor.release(10);
        assert!(job_a
            .wait_checked_timeout(Duration::from_secs(2))
            .unwrap()
            .is_some());
        wait_until(|| checker.active_threads() == 1);
        assert!(checker.is_running());
        assert_eq!(
            checker.events().last().map(|event| event.event_type),
            Some(AccountCheckerEventType::CheckStarted)
        );

        executor.release(20);
        assert!(job_b.wait_checked().is_some());
        wait_until(|| !checker.is_running() && checker.events().len() == 2);
        assert_eq!(
            checker
                .events()
                .iter()
                .map(|event| event.event_type)
                .collect::<Vec<_>>(),
            vec![
                AccountCheckerEventType::CheckStarted,
                AccountCheckerEventType::CheckStopped
            ]
        );
        assert_eq!(checker.active_threads(), 0);
    }

    struct PanicOnceExecutor {
        panicked: std::sync::atomic::AtomicBool,
    }

    impl AccountCheckExecutor for PanicOnceExecutor {
        fn update_account_info(&self, account_id: u64, _force: bool) -> Option<AccountInfo> {
            if !self.panicked.swap(true, Ordering::SeqCst) {
                panic!("boom");
            }
            let mut info = AccountInfo::new();
            info.set_traffic_left(account_id as i64);
            Some(info)
        }
    }

    #[test]
    fn panicking_job_finishes_and_worker_continues() {
        let executor = Arc::new(PanicOnceExecutor {
            panicked: std::sync::atomic::AtomicBool::new(false),
        });
        let checker = AccountChecker::new(executor);
        let job1 = checker.check(1, Some("host-a"), false).unwrap();
        assert!(job1
            .wait_checked_timeout(Duration::from_secs(2))
            .unwrap()
            .is_none());
        assert!(job1.is_checked());
        assert!(!job1.is_checking());
        assert!(!checker.contains(1));

        let job2 = checker.check(2, Some("host-a"), false).unwrap();
        let info = job2
            .wait_checked_timeout(Duration::from_secs(2))
            .unwrap()
            .unwrap();
        assert_eq!(info.get_traffic_left(), 2);
        wait_until(|| !checker.is_running() && checker.active_threads() == 0);
    }

    struct StaticAccountPlugin;

    impl super::super::account_controller::AccountPlugin for StaticAccountPlugin {
        fn validate_logins(
            &mut self,
            account: &mut super::super::account::Account,
        ) -> Result<(), String> {
            assert!(account.is_checking());
            Ok(())
        }

        fn fetch_account_info(
            &mut self,
            _account: &mut super::super::account::Account,
        ) -> Result<Option<AccountInfo>, String> {
            let mut info = AccountInfo::new();
            info.set_traffic_left(88);
            Ok(Some(info))
        }
    }

    struct StaticPluginFactory {
        created: std::sync::atomic::AtomicUsize,
    }

    impl AccountPluginFactory for StaticPluginFactory {
        fn create_plugin(
            &self,
            _account: &super::super::account::Account,
        ) -> Result<Option<Box<dyn super::super::account_controller::AccountPlugin>>, String>
        {
            self.created.fetch_add(1, Ordering::SeqCst);
            Ok(Some(Box::new(StaticAccountPlugin)))
        }
    }

    #[test]
    fn with_controller_executor_wires_checker_into_account_controller() {
        let mut account = super::super::account::Account::new("alice", "pw");
        account.set_hoster(Some("example.com"));
        let controller = Arc::new(Mutex::new(AccountController::new()));
        let account_id = lock(&controller).add_account(account, true);
        let factory = Arc::new(StaticPluginFactory {
            created: std::sync::atomic::AtomicUsize::new(0),
        });
        let checker = AccountChecker::with_controller(controller.clone(), factory.clone());
        let job = checker
            .check(account_id, Some("example.com"), true)
            .unwrap();
        let info = job
            .wait_checked_timeout(Duration::from_secs(2))
            .unwrap()
            .unwrap();
        assert_eq!(info.get_traffic_left(), 88);
        assert_eq!(factory.created.load(Ordering::SeqCst), 1);
        wait_until(|| !checker.is_running() && checker.active_threads() == 0);
        let controller = lock(&controller);
        let account = controller.get_account(account_id).unwrap();
        assert!(!account.is_checking());
        assert_eq!(account.get_error(), None);
        assert_eq!(account.last_update_time() > 0, true);
        assert_eq!(account.get_account_info().unwrap().get_traffic_left(), 88);
        assert!(controller.get_events().iter().any(|event| event.event_type
            == super::super::account_controller::AccountControllerEventType::AccountChecked));
    }
}
