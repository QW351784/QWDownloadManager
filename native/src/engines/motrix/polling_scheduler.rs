//! 逐行移植自 Motrix `src/core/engine/aria2/polling-scheduler.ts`（MIT License，
//! Copyright (c) 2018-present Dr_rOot）。

use crate::engines::motrix::json_rpc_protocol::JsonRpcCall;
use crate::engines::motrix::task_file_metadata::TaskFileMetadata;
use crate::engines::motrix::task_status_fields::TASK_STATUS_FIELDS;
use crate::engines::motrix::translate::translate_global_stat;
use crate::engines::motrix::types::*;
use serde_json::{json, Value};
use std::collections::HashSet;
use std::future::Future;
use std::pin::Pin;
use std::sync::{Arc, Mutex, Weak};
use std::time::Duration;
use tokio::task::JoinHandle;

pub const ACTIVE_INTERVAL_MS: u64 = 500;
pub const IDLE_INTERVAL_MS: u64 = 10_000;

pub const START_NOTIFICATIONS: &[&str] = &["aria2.onDownloadStart"];
pub const STOP_NOTIFICATIONS: &[&str] = &[
    "aria2.onDownloadPause",
    "aria2.onDownloadComplete",
    "aria2.onDownloadStop",
    "aria2.onDownloadError",
    "aria2.onBtDownloadComplete",
];

pub type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

/// 调度器所需的 `Aria2RpcClient` 最小面。
pub trait PollingRpc: Send + Sync {
    fn multicall(&self, calls: Vec<JsonRpcCall>) -> BoxFuture<'_, Result<Vec<Value>, String>>;
    fn tell_status(
        &self,
        gid: String,
        fields: Vec<String>,
    ) -> BoxFuture<'_, Result<Aria2RawStatus, String>>;
    fn get_global_stat(&self) -> BoxFuture<'_, Result<Aria2RawGlobalStat, String>>;
    fn get_files(&self, gid: String) -> BoxFuture<'_, Result<Vec<Aria2RawFile>, String>>;
    fn on_task_metadata_changed(&self, handler: Arc<dyn Fn(Option<String>) + Send + Sync>);
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PollingTaskUpdateSource {
    AuthoritativePoll,
    Notification,
}

pub type TasksUpdateFn = Arc<
    dyn Fn(Vec<Aria2TaskStatus>, PollingTaskUpdateSource) -> BoxFuture<'static, ()> + Send + Sync,
>;
pub type StatsFn = Arc<dyn Fn(GlobalStats) + Send + Sync>;
pub type ActiveChangedFn = Arc<dyn Fn(bool) + Send + Sync>;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Mode {
    Active,
    Idle,
}

struct SchedulerState {
    mode: Mode,
    timer: Option<JoinHandle<()>>,
    polling: bool,
    stopped: bool,
    pending_poll: bool,
    in_flight: Option<Arc<tokio::sync::Notify>>,
    epoch: u64,
}

pub struct PollingScheduler {
    rpc: Arc<dyn PollingRpc>,
    metadata: TaskFileMetadata,
    on_stats: StatsFn,
    on_tasks_update: TasksUpdateFn,
    on_active_changed: ActiveChangedFn,
    state: Mutex<SchedulerState>,
}

impl PollingScheduler {
    pub fn new(
        rpc: Arc<dyn PollingRpc>,
        on_stats: StatsFn,
        on_tasks_update: TasksUpdateFn,
        on_active_changed: ActiveChangedFn,
    ) -> Self {
        let metadata_rpc = Arc::clone(&rpc);
        let metadata = TaskFileMetadata::new_with_get_files(Arc::new(move |gid| {
            let rpc = Arc::clone(&metadata_rpc);
            Box::pin(async move { rpc.get_files(gid).await })
        }));
        Self {
            rpc,
            metadata,
            on_stats,
            on_tasks_update,
            on_active_changed,
            state: Mutex::new(SchedulerState {
                mode: Mode::Idle,
                timer: None,
                polling: false,
                stopped: true,
                pending_poll: false,
                in_flight: None,
                epoch: 0,
            }),
        }
    }

    pub fn get_mode(&self) -> &'static str {
        match self.state.lock().unwrap().mode {
            Mode::Active => "active",
            Mode::Idle => "idle",
        }
    }

    pub fn start(self: &Arc<Self>) {
        {
            let mut state = self.state.lock().unwrap();
            state.epoch += 1;
            state.pending_poll = false;
            state.mode = Mode::Idle;
            state.stopped = false;
        }
        self.metadata.invalidate(None);
        let weak: Weak<Self> = Arc::downgrade(self);
        self.rpc.on_task_metadata_changed(Arc::new(move |gid| {
            let Some(scheduler) = weak.upgrade() else {
                return;
            };
            scheduler.metadata.invalidate(gid.as_deref());
            if gid.is_none() {
                scheduler.state.lock().unwrap().epoch += 1;
            }
            if gid.is_some() {
                scheduler.request_poll();
            }
        }));
        // 立即触发首次轮询，然后按链式定时继续。
        self.poll();
    }

    pub fn stop(self: &Arc<Self>) {
        let scheduler = Arc::clone(self);
        tokio::spawn(async move {
            scheduler.stop_and_drain().await;
        });
    }

    pub async fn stop_and_drain(self: &Arc<Self>) {
        let in_flight = {
            let mut state = self.state.lock().unwrap();
            state.stopped = true;
            state.epoch += 1;
            state.pending_poll = false;
            clear_timer(&mut state);
            state.in_flight.clone()
        };
        self.metadata.invalidate(None);
        let Some(notify) = in_flight else {
            return;
        };
        loop {
            let notified = notify.notified();
            let still_polling = self.state.lock().unwrap().polling;
            if !still_polling {
                break;
            }
            notified.await;
        }
    }

    fn clear_timer_now(&self) {
        clear_timer(&mut self.state.lock().unwrap());
    }

    pub async fn handle_notification(self: &Arc<Self>, method: &str, gid: &str) {
        if self.state.lock().unwrap().stopped {
            return;
        }
        if START_NOTIFICATIONS.contains(&method) {
            self.switch_mode(Mode::Active);
            self.sync_notified_task(gid.to_string()).await;
            if self.state.lock().unwrap().stopped {
                return;
            }
            self.request_poll();
            return;
        }
        if STOP_NOTIFICATIONS.contains(&method) {
            self.sync_notified_task(gid.to_string()).await;
            if self.state.lock().unwrap().stopped {
                return;
            }
            self.check_and_switch_mode().await;
            if self.state.lock().unwrap().stopped {
                return;
            }
            self.request_poll();
        }
    }

    async fn sync_notified_task(self: &Arc<Self>, gid: String) {
        let epoch = self.state.lock().unwrap().epoch;
        let fields: Vec<String> = TASK_STATUS_FIELDS.iter().map(|s| s.to_string()).collect();
        let Ok(raw) = self.rpc.tell_status(gid, fields).await else {
            return;
        };
        if self.state.lock().unwrap().stopped || epoch != self.state.lock().unwrap().epoch {
            return;
        }
        let task = self.metadata.hydrate(raw).await;
        if self.state.lock().unwrap().stopped || epoch != self.state.lock().unwrap().epoch {
            return;
        }
        if let Some(task) = task {
            let mut status = Aria2TaskStatus::polled(task);
            status.file_metadata = Some(status.file_metadata.unwrap_or_default());
            (self.on_tasks_update)(vec![status], PollingTaskUpdateSource::Notification).await;
        }
    }

    fn switch_mode(self: &Arc<Self>, new_mode: Mode) {
        {
            let mut state = self.state.lock().unwrap();
            if state.mode == new_mode {
                return;
            }
            state.mode = new_mode;
            clear_timer(&mut state);
        }
        // 用新间隔重新调度；不在此立即触发。
        self.schedule_next();
        (self.on_active_changed)(new_mode == Mode::Active);
    }

    async fn check_and_switch_mode(self: &Arc<Self>) {
        if let Ok(stats) = self.rpc.get_global_stat().await {
            if self.state.lock().unwrap().stopped {
                return;
            }
            if stats.num_active.trim().parse::<f64>().unwrap_or(0.0) == 0.0 {
                self.switch_mode(Mode::Idle);
            }
        }
    }

    fn schedule_next(self: &Arc<Self>) {
        let interval = {
            let mut state = self.state.lock().unwrap();
            if state.stopped {
                return;
            }
            let mode = state.mode;
            let interval = if mode == Mode::Active {
                ACTIVE_INTERVAL_MS
            } else {
                IDLE_INTERVAL_MS
            };
            if let Some(old) = state.timer.take() {
                old.abort();
            }
            let weak = Arc::downgrade(self);
            let handle = tokio::spawn(async move {
                tokio::time::sleep(Duration::from_millis(interval)).await;
                if let Some(scheduler) = weak.upgrade() {
                    scheduler.on_timer_tick();
                }
            });
            state.timer = Some(handle);
            interval
        };
        let _ = interval;
    }

    fn on_timer_tick(self: &Arc<Self>) {
        {
            let mut state = self.state.lock().unwrap();
            state.timer = None;
        }
        self.poll();
    }

    fn poll(self: &Arc<Self>) {
        let epoch = {
            let mut state = self.state.lock().unwrap();
            if state.stopped {
                return;
            }
            if state.polling {
                state.pending_poll = true;
                return;
            }
            state.polling = true;
            let notify = Arc::new(tokio::sync::Notify::new());
            state.in_flight = Some(notify);
            state.epoch
        };
        let scheduler = Arc::clone(self);
        tokio::spawn(async move {
            let _ = scheduler.poll_once(epoch).await;
            scheduler.finish_poll();
        });
    }

    fn finish_poll(self: &Arc<Self>) {
        let (notify, should_poll) = {
            let mut state = self.state.lock().unwrap();
            state.polling = false;
            let notify = state.in_flight.take();
            if state.stopped {
                (notify, false)
            } else if state.pending_poll {
                state.pending_poll = false;
                (notify, true)
            } else {
                if state.timer.is_none() {
                    drop(state);
                    self.schedule_next();
                }
                (notify, false)
            }
        };
        if let Some(notify) = notify {
            notify.notify_waiters();
        }
        if should_poll {
            self.poll();
        }
    }

    fn request_poll(self: &Arc<Self>) {
        if self.state.lock().unwrap().stopped {
            return;
        }
        self.clear_timer_now();
        self.poll();
    }

    /// 一次权威轮询：stats + active + waiting 走同一 multicall，
    /// 仅节奏不同（active 500ms / idle 10s）。
    async fn poll_once(self: &Arc<Self>, epoch: u64) -> Result<(), String> {
        let results = self
            .rpc
            .multicall(vec![
                JsonRpcCall {
                    method: "aria2.getGlobalStat".into(),
                    params: vec![],
                },
                JsonRpcCall {
                    method: "aria2.tellActive".into(),
                    params: vec![json!(TASK_STATUS_FIELDS)],
                },
                JsonRpcCall {
                    method: "aria2.tellWaiting".into(),
                    params: vec![json!(0), json!(1000), json!(TASK_STATUS_FIELDS)],
                },
            ])
            .await?;
        if self.state.lock().unwrap().stopped || epoch != self.state.lock().unwrap().epoch {
            return Ok(());
        }
        let raw_stats: Aria2RawGlobalStat =
            serde_json::from_value(results.first().cloned().unwrap_or(Value::Null))
                .map_err(|e| e.to_string())?;
        let raw_active: Vec<Aria2RawStatus> =
            serde_json::from_value(results.get(1).cloned().unwrap_or_else(|| json!([])))
                .map_err(|e| e.to_string())?;
        let raw_waiting: Vec<Aria2RawStatus> =
            serde_json::from_value(results.get(2).cloned().unwrap_or_else(|| json!([])))
                .map_err(|e| e.to_string())?;

        // 通知只是提示：订阅前已有活动任务时，每次权威 stats 都校准节奏。
        if let Some(active) = raw_stats
            .num_active
            .trim()
            .parse::<f64>()
            .ok()
            .filter(|v| v.is_finite())
        {
            self.switch_mode(if active > 0.0 {
                Mode::Active
            } else {
                Mode::Idle
            });
        }

        (self.on_stats)(translate_global_stat(&raw_stats));
        let mut statuses = raw_active;
        statuses.extend(raw_waiting);
        let gids: HashSet<String> = statuses.iter().map(|task| task.gid.clone()).collect();
        self.metadata.retain(&gids);

        // 恢复期间限制元数据扇出；普通列表轮询不做文件 IO。
        let mut tasks: Vec<Aria2TaskStatus> = Vec::new();
        for chunk in statuses.chunks(4) {
            let mut batch = Vec::new();
            for raw in chunk {
                batch.push(self.metadata.hydrate(raw.clone()).await);
            }
            if self.state.lock().unwrap().stopped || epoch != self.state.lock().unwrap().epoch {
                return Ok(());
            }
            for task in batch.into_iter().flatten() {
                tasks.push(Aria2TaskStatus::polled(task));
            }
        }
        (self.on_tasks_update)(tasks, PollingTaskUpdateSource::AuthoritativePoll).await;
        Ok(())
    }

    /// 供测试与嵌入式调度：直接执行一次权威轮询（仍需先 start 以设置 epoch）。
    pub async fn poll_once_now(self: &Arc<Self>) -> Result<(), String> {
        let epoch = self.state.lock().unwrap().epoch;
        self.poll_once(epoch).await
    }
}

fn clear_timer(state: &mut SchedulerState) {
    if let Some(timer) = state.timer.take() {
        timer.abort();
    }
}

#[allow(dead_code)]
fn _keep_helper() -> Value {
    json!(null)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engines::motrix::types::{Aria2RawFile, Aria2RawStatus};
    use std::sync::atomic::{AtomicUsize, Ordering};

    struct FakeRpc {
        active: Mutex<Vec<Aria2RawStatus>>,
        num_active: Mutex<String>,
        metadata_handler: Mutex<Option<Arc<dyn Fn(Option<String>) + Send + Sync>>>,
        stats_calls: AtomicUsize,
        file_calls: AtomicUsize,
    }

    impl FakeRpc {
        fn new() -> Arc<Self> {
            Arc::new(Self {
                active: Mutex::new(vec![]),
                num_active: Mutex::new("0".into()),
                metadata_handler: Mutex::new(None),
                stats_calls: AtomicUsize::new(0),
                file_calls: AtomicUsize::new(0),
            })
        }
    }

    impl PollingRpc for FakeRpc {
        fn multicall(&self, calls: Vec<JsonRpcCall>) -> BoxFuture<'_, Result<Vec<Value>, String>> {
            assert_eq!(calls.len(), 3);
            assert_eq!(calls[0].method, "aria2.getGlobalStat");
            assert_eq!(calls[1].method, "aria2.tellActive");
            assert_eq!(calls[2].method, "aria2.tellWaiting");
            assert_eq!(
                calls[2].params,
                vec![json!(0), json!(1000), json!(TASK_STATUS_FIELDS)]
            );
            self.stats_calls.fetch_add(1, Ordering::SeqCst);
            let stats = Aria2RawGlobalStat {
                num_active: self.num_active.lock().unwrap().clone(),
                ..Default::default()
            };
            let active = self.active.lock().unwrap().clone();
            Box::pin(async move {
                Ok(vec![
                    serde_json::to_value(stats).unwrap(),
                    serde_json::to_value(active).unwrap(),
                    json!([]),
                ])
            })
        }

        fn tell_status(
            &self,
            gid: String,
            _fields: Vec<String>,
        ) -> BoxFuture<'_, Result<Aria2RawStatus, String>> {
            let active = self.active.lock().unwrap().clone();
            Box::pin(async move {
                active
                    .into_iter()
                    .find(|t| t.gid == gid)
                    .ok_or_else(|| "not found".to_string())
            })
        }

        fn get_global_stat(&self) -> BoxFuture<'_, Result<Aria2RawGlobalStat, String>> {
            let num_active = self.num_active.lock().unwrap().clone();
            Box::pin(async move {
                Ok(Aria2RawGlobalStat {
                    num_active,
                    ..Default::default()
                })
            })
        }

        fn get_files(&self, _gid: String) -> BoxFuture<'_, Result<Vec<Aria2RawFile>, String>> {
            self.file_calls.fetch_add(1, Ordering::SeqCst);
            Box::pin(async { Ok(vec![]) })
        }

        fn on_task_metadata_changed(&self, handler: Arc<dyn Fn(Option<String>) + Send + Sync>) {
            *self.metadata_handler.lock().unwrap() = Some(handler);
        }
    }

    struct Recorder {
        stats: Mutex<Vec<GlobalStats>>,
        updates: Mutex<Vec<(Vec<Aria2TaskStatus>, PollingTaskUpdateSource)>>,
        active: Mutex<Vec<bool>>,
    }

    fn raw(gid: &str) -> Aria2RawStatus {
        Aria2RawStatus {
            gid: gid.into(),
            status: "active".into(),
            total_length: "100".into(),
            completed_length: "50".into(),
            dir: "/downloads".into(),
            files: Some(vec![Aria2RawFile {
                index: "1".into(),
                path: "/downloads/a.motrix".into(),
                length: "100".into(),
                completed_length: "50".into(),
                selected: "true".into(),
                uris: vec![],
            }]),
            ..Default::default()
        }
    }

    fn scheduler(rpc: Arc<FakeRpc>, recorder: Arc<Recorder>) -> Arc<PollingScheduler> {
        let r = Arc::clone(&recorder);
        let updates_recorder = Arc::clone(&recorder);
        let active_recorder = Arc::clone(&recorder);
        Arc::new(PollingScheduler::new(
            rpc,
            Arc::new(move |s| r.stats.lock().unwrap().push(s)),
            Arc::new(move |tasks, source| {
                updates_recorder
                    .updates
                    .lock()
                    .unwrap()
                    .push((tasks, source));
                Box::pin(async {})
            }),
            Arc::new(move |active| active_recorder.active.lock().unwrap().push(active)),
        ))
    }

    fn empty_recorder() -> Arc<Recorder> {
        Arc::new(Recorder {
            stats: Mutex::new(vec![]),
            updates: Mutex::new(vec![]),
            active: Mutex::new(vec![]),
        })
    }

    #[tokio::test]
    async fn poll_once_switches_mode_publishes_stats_and_hydrates_tasks() {
        let rpc = FakeRpc::new();
        rpc.active.lock().unwrap().push(raw("g1"));
        *rpc.num_active.lock().unwrap() = "1".into();
        let rec = empty_recorder();
        let scheduler = scheduler(Arc::clone(&rpc), Arc::clone(&rec));
        scheduler.start();
        tokio::time::sleep(Duration::from_millis(100)).await;
        assert_eq!(scheduler.get_mode(), "active");
        assert_eq!(rec.stats.lock().unwrap().len(), 1);
        let updates = rec.updates.lock().unwrap();
        assert_eq!(updates.len(), 1);
        assert_eq!(updates[0].1, PollingTaskUpdateSource::AuthoritativePoll);
        assert_eq!(updates[0].0.len(), 1);
        assert_eq!(updates[0].0[0].base.gid, "g1");
        assert!(updates[0].0[0].file_metadata.is_some());
        assert_eq!(rec.active.lock().unwrap().as_slice(), &[true]);
        assert_eq!(rpc.file_calls.load(Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn handle_notification_syncs_task_and_switches_mode() {
        let rpc = FakeRpc::new();
        rpc.active.lock().unwrap().push(raw("g1"));
        *rpc.num_active.lock().unwrap() = "1".into();
        let rec = empty_recorder();
        let scheduler = scheduler(Arc::clone(&rpc), Arc::clone(&rec));
        scheduler.start();
        // start 会立即 poll；等待其完成
        tokio::time::sleep(Duration::from_millis(80)).await;
        let before = rec.updates.lock().unwrap().len();
        scheduler
            .handle_notification("aria2.onDownloadStart", "g1")
            .await;
        tokio::time::sleep(Duration::from_millis(80)).await;
        let updates = rec.updates.lock().unwrap();
        assert!(updates.iter().skip(before).any(|(tasks, source)| {
            *source == PollingTaskUpdateSource::Notification && tasks.len() == 1
        }));
        scheduler.stop_and_drain().await;
    }

    #[tokio::test]
    async fn stop_drains_and_ignores_later_notifications() {
        let rpc = FakeRpc::new();
        let rec = empty_recorder();
        let scheduler = scheduler(Arc::clone(&rpc), Arc::clone(&rec));
        scheduler.start();
        tokio::time::sleep(Duration::from_millis(50)).await;
        scheduler.stop_and_drain().await;
        let before = rec.updates.lock().unwrap().len();
        scheduler
            .handle_notification("aria2.onDownloadStart", "g1")
            .await;
        assert_eq!(rec.updates.lock().unwrap().len(), before);
        assert_eq!(scheduler.get_mode(), "idle");
    }

    #[tokio::test]
    async fn metadata_invalidation_requested_by_rpc_triggers_poll() {
        let rpc = FakeRpc::new();
        let rec = empty_recorder();
        let scheduler = scheduler(Arc::clone(&rpc), Arc::clone(&rec));
        scheduler.start();
        tokio::time::sleep(Duration::from_millis(50)).await;
        let calls_before = rpc.stats_calls.load(Ordering::SeqCst);
        let handler = rpc.metadata_handler.lock().unwrap().clone().unwrap();
        handler(Some("g1".into()));
        tokio::time::sleep(Duration::from_millis(80)).await;
        assert!(rpc.stats_calls.load(Ordering::SeqCst) > calls_before);
        scheduler.stop_and_drain().await;
    }
}
