//! 逐行移植自 Motrix `src/core/tracker/task-tracker-service.ts`（v2.7.3）的
//! 异步编排层：计划/应用/编辑/恢复、pause→setTaskBtTracker→resume 补偿与创建期归属策略。
//!
//! 上游：<https://github.com/agalwood/Motrix>，MIT License，
//! Copyright (c) 2018-present Dr_rOot。保留上游版权与模块对应关系。

use crate::engines::motrix::aria2_adapter::{
    Aria2Adapter, BtTrackerPolicyInput, BtTrackerPolicyOutput,
};
use crate::engines::motrix::types::TaskStatus as AdapterTaskStatus;
use crate::engines::motrix::task_tracker::{
    build_plan, edit_task_trackers, prepare_creation, reconcile_pending, same_urls, unique_urls,
    ParsedTrackerTorrent, PrepareCreationInput, TaskTrackerLastError, TaskTrackerOwnership,
    TaskTrackerPending, TaskTrackerPlan, TaskTrackerRepository, TaskTrackerState, TrackerTaskStatus,
    TrackerTaskView,
};
use crate::engines::motrix::tracker_host;
use crate::Engine;
use crate::Task;
use serde_json::Value;
use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock};

static OPERATION_GATE: OnceLock<tokio::sync::Mutex<()>> = OnceLock::new();
static CONTROL_INTENTS: OnceLock<Mutex<HashMap<String, bool>>> = OnceLock::new();

fn operation_gate() -> &'static tokio::sync::Mutex<()> {
    OPERATION_GATE.get_or_init(|| tokio::sync::Mutex::new(()))
}

fn control_intents() -> &'static Mutex<HashMap<String, bool>> {
    CONTROL_INTENTS.get_or_init(|| Mutex::new(HashMap::new()))
}

fn control_intent(task_id: &str) -> Option<bool> {
    control_intents()
        .lock()
        .ok()
        .and_then(|guard| guard.get(task_id).copied())
}

fn set_control_intent(task_id: &str, paused: bool) {
    if let Ok(mut guard) = control_intents().lock() {
        guard.insert(task_id.to_string(), paused);
    }
}

fn now_ms() -> f64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|duration| duration.as_millis() as f64)
        .unwrap_or(0.0)
}

fn repo_get(engine: &Engine, task_id: &str) -> Result<Option<TaskTrackerState>, String> {
    let db = engine
        .db
        .lock()
        .map_err(|_| "任务数据库不可用".to_string())?;
    let repository = TaskTrackerRepository::new(&db);
    repository.ensure_schema()?;
    repository.get(task_id)
}

fn repo_save(engine: &Engine, task_id: &str, state: &TaskTrackerState) -> Result<(), String> {
    let db = engine
        .db
        .lock()
        .map_err(|_| "任务数据库不可用".to_string())?;
    let repository = TaskTrackerRepository::new(&db);
    repository.ensure_schema()?;
    repository.save(task_id, state)
}

fn repo_pending_ids(engine: &Engine) -> Result<Vec<String>, String> {
    let db = engine
        .db
        .lock()
        .map_err(|_| "任务数据库不可用".to_string())?;
    let repository = TaskTrackerRepository::new(&db);
    repository.ensure_schema()?;
    repository.pending_task_ids()
}

/// 宿主暂停/恢复任务时同步记录控制意图；对应上游 `TaskTrackerService.noteTaskControl`。
pub fn note_task_control(engine: &Engine, task_id: i64, paused: bool) {
    let task = engine
        .tasks
        .lock()
        .ok()
        .and_then(|tasks| tasks.get(&task_id).cloned());
    let Some(task) = task else {
        return;
    };
    if task.engine != "motrix" {
        return;
    }
    let id = task_id.to_string();
    set_control_intent(&id, paused);
    if let Ok(Some(mut state)) = repo_get(engine, &id) {
        if let Some(pending) = state.pending.as_mut() {
            pending.resume_required = !paused;
            let _ = repo_save(engine, &id, &state);
        }
    }
}

fn task_option_string(task: &Task, keys: &[&str]) -> Option<String> {
    let raw = task.options.lock().ok()?.clone();
    let value: Value = serde_json::from_str(&raw).ok()?;
    for key in keys {
        if let Some(text) = value
            .get(*key)
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|text| !text.is_empty())
        {
            return Some(text.to_string());
        }
    }
    let motrix = value.get("motrix")?;
    for key in keys {
        if let Some(text) = motrix
            .get(*key)
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|text| !text.is_empty())
        {
            return Some(text.to_string());
        }
    }
    None
}

fn task_option_string_list(task: &Task, keys: &[&str]) -> Vec<String> {
    let mut out = Vec::new();
    let raw = task.options.lock().map(|value| value.clone()).unwrap_or_default();
    let Ok(value) = serde_json::from_str::<Value>(&raw) else {
        return out;
    };
    for object in [Some(&value), value.get("motrix")].into_iter().flatten() {
        for key in keys {
            if let Some(items) = object.get(*key).and_then(Value::as_array) {
                out.extend(
                    items
                        .iter()
                        .filter_map(Value::as_str)
                        .map(|item| item.trim().to_string())
                        .filter(|item| !item.is_empty()),
                );
            }
        }
    }
    unique_urls(&out)
}

fn task_is_bt(task: &Task) -> bool {
    let lower = task.url.trim().to_ascii_lowercase();
    if lower.starts_with("magnet:") {
        return true;
    }
    let path = lower.split(['?', '#']).next().unwrap_or(&lower);
    path.ends_with(".torrent")
        || task_option_string(task, &["torrentMetaPath", "torrent_meta_path"]).is_some()
}

fn parse_torrent_summary(bytes: &[u8]) -> Result<ParsedTrackerTorrent, String> {
    let meta = crate::engines::gopeed::bt::parse_torrent(bytes)?;
    Ok(ParsedTrackerTorrent {
        private: meta.private,
        announce: unique_urls(&meta.trackers),
    })
}

fn parse_torrent_file(path: &str) -> Result<ParsedTrackerTorrent, String> {
    let bytes = std::fs::read(path).map_err(|error| error.to_string())?;
    parse_torrent_summary(&bytes)
}

fn magnet_trackers(url: &str) -> Vec<String> {
    if !url.trim().to_ascii_lowercase().starts_with("magnet:") {
        return Vec::new();
    }
    crate::engines::gopeed::bt::parse_magnet(url)
        .map(|magnet| unique_urls(&magnet.trackers))
        .unwrap_or_default()
}

fn qw_status(status: u8) -> TrackerTaskStatus {
    match status {
        0 => TrackerTaskStatus::Queued,
        1 => TrackerTaskStatus::Downloading,
        2 => TrackerTaskStatus::Paused,
        3 => TrackerTaskStatus::Completed,
        4 => TrackerTaskStatus::Error,
        5 => TrackerTaskStatus::Removed,
        _ => TrackerTaskStatus::Error,
    }
}

fn adapter_status(status: AdapterTaskStatus) -> TrackerTaskStatus {
    match status {
        AdapterTaskStatus::Queued => TrackerTaskStatus::Queued,
        AdapterTaskStatus::FetchingMetadata => TrackerTaskStatus::FetchingMetadata,
        AdapterTaskStatus::MetadataReady => TrackerTaskStatus::MetadataReady,
        AdapterTaskStatus::Downloading => TrackerTaskStatus::Downloading,
        AdapterTaskStatus::Finalizing => TrackerTaskStatus::Finalizing,
        AdapterTaskStatus::Seeding => TrackerTaskStatus::Seeding,
        AdapterTaskStatus::Paused => TrackerTaskStatus::Paused,
        AdapterTaskStatus::Completed => TrackerTaskStatus::Completed,
        AdapterTaskStatus::Error => TrackerTaskStatus::Error,
        AdapterTaskStatus::Removed => TrackerTaskStatus::Removed,
    }
}

fn view_for_task(task: &Task, gid: Option<String>) -> TrackerTaskView {
    let engine_task_id = gid
        .or_else(|| {
            task.engine_task_id
                .lock()
                .ok()
                .and_then(|guard| guard.clone())
        })
        .unwrap_or_default();
    TrackerTaskView {
        id: task.id.to_string(),
        engine_task_id,
        status: qw_status(task.status.load(Ordering::Relaxed)),
        legacy_import: false,
        is_private: None,
        torrent_meta_path: task_option_string(task, &["torrentMetaPath", "torrent_meta_path"]),
        magnet_trackers: magnet_trackers(&task.url),
        announce_list: task_option_string_list(task, &["announceList", "announce_list"]),
    }
}

fn find_task(engine: &Arc<Engine>, task_id: &str) -> Option<Arc<Task>> {
    let id = task_id.parse::<i64>().ok()?;
    engine
        .tasks
        .lock()
        .ok()
        .and_then(|tasks| tasks.get(&id).cloned())
}

fn find_task_by_gid(engine: &Arc<Engine>, gid: &str) -> Option<Arc<Task>> {
    let tasks = engine.tasks.lock().ok()?;
    tasks.values().find_map(|task| {
        let value = task
            .engine_task_id
            .lock()
            .ok()
            .and_then(|guard| guard.clone());
        if value.as_deref() == Some(gid) {
            Some(task.clone())
        } else {
            None
        }
    })
}

/// 对应上游 `TaskTrackerService`。每次 RPC 操作实例化一个轻量服务，
/// 通过进程级异步门串行化单飞操作，并通过 SQLite/schema 保持跨调用状态。
pub struct TaskTrackerService {
    engine: Arc<Engine>,
    adapter: Arc<Aria2Adapter>,
    selected: Arc<dyn Fn() -> Vec<String> + Send + Sync>,
    stopped: AtomicBool,
}

impl TaskTrackerService {
    pub fn new(
        engine: Arc<Engine>,
        adapter: Arc<Aria2Adapter>,
        selected: Arc<dyn Fn() -> Vec<String> + Send + Sync>,
    ) -> Self {
        Self {
            engine,
            adapter,
            selected,
            stopped: AtomicBool::new(false),
        }
    }

    pub fn with_host_selection(engine: Arc<Engine>, adapter: Arc<Aria2Adapter>) -> Self {
        Self::new(engine, adapter, Arc::new(tracker_host::selected_trackers))
    }

    fn ensure_not_stopped(&self) -> Result<(), String> {
        if self.stopped.load(Ordering::SeqCst) {
            Err("Tracker service stopped".into())
        } else {
            Ok(())
        }
    }

    fn current(&self, task_id: &str, gid: &str) -> Result<TrackerTaskView, String> {
        let task = find_task(&self.engine, task_id)
            .ok_or_else(|| "Tracker task changed; refresh and try again".to_string())?;
        let view = view_for_task(&task, None);
        if view.engine_task_id != gid || view.status.terminal() {
            return Err("Tracker task changed; refresh and try again".into());
        }
        Ok(view)
    }

    fn writable(&self, task_id: &str, gid: &str) -> Result<TrackerTaskView, String> {
        let view = self.current(task_id, gid)?;
        if view.legacy_import {
            return Err("legacyImport.trackersReadOnly".into());
        }
        Ok(view)
    }

    fn record_failure(&self, task_id: &str, phase: &str) {
        let Ok(Some(mut state)) = repo_get(&self.engine, task_id) else {
            return;
        };
        if state.pending.is_some() {
            state.last_error = Some(TaskTrackerLastError {
                phase: phase.to_string(),
                at: now_ms(),
            });
            let _ = repo_save(&self.engine, task_id, &state);
        }
    }

    async fn read_task(
        &self,
        task_id: &str,
        gid: &str,
    ) -> Result<(TrackerTaskView, Vec<String>, TaskTrackerState), String> {
        self.current(task_id, gid)?;
        let effective = unique_urls(&self.adapter.get_task_bt_tracker(gid).await?);
        let task_view = self.current(task_id, gid)?;
        let saved = repo_get(&self.engine, task_id)?;
        let matching = saved
            .as_ref()
            .filter(|state| state.engine_gid == gid)
            .cloned();
        let mut original = matching
            .as_ref()
            .map(|state| state.original.clone())
            .unwrap_or_default();
        let mut privacy = matching.as_ref().and_then(|state| state.is_private);
        if matching.is_none() {
            if let Some(path) = task_view.torrent_meta_path.as_deref() {
                match parse_torrent_file(path) {
                    Ok(parsed) => {
                        original = parsed.announce;
                        privacy = Some(parsed.private);
                    }
                    Err(_) => {
                        original = unique_urls(&task_view.announce_list);
                    }
                }
            } else {
                original = unique_urls(&task_view.magnet_trackers);
            }
            self.current(task_id, gid)?;
        }
        let state = matching.unwrap_or_else(|| TaskTrackerState {
            engine_gid: gid.to_string(),
            revision: saved.as_ref().map(|state| state.revision).unwrap_or(0),
            original: original.clone(),
            manual: effective.clone(),
            managed: Vec::new(),
            excluded: saved
                .as_ref()
                .map(|state| state.excluded.clone())
                .unwrap_or_default(),
            is_private: privacy,
            last_error: None,
            pending: None,
        });
        let is_private = if task_view.is_private == Some(true) {
            Some(true)
        } else {
            state.is_private
        };
        let manual = unique_urls(
            &state
                .manual
                .iter()
                .filter(|url| effective.contains(url))
                .cloned()
                .chain(
                    effective
                        .iter()
                        .filter(|url| !state.managed.contains(url))
                        .cloned(),
                )
                .collect::<Vec<_>>(),
        );
        let mut updated = state;
        updated.original = original;
        updated.manual = manual;
        updated.is_private = is_private;
        Ok((task_view, effective, updated))
    }

    async fn build_task(
        &self,
        task_id: &str,
        gid: &str,
    ) -> Result<
        (
            TaskTrackerPlan,
            TaskTrackerState,
            TaskTrackerOwnership,
            Vec<String>,
            Vec<String>,
        ),
        String,
    > {
        let (task_view, effective, state) = self.read_task(task_id, gid).await?;
        if state.pending.is_some() {
            return Err("Tracker update awaits recovery; retry shortly".into());
        }
        let selected = (self.selected)();
        let (plan, next, after) =
            build_plan(task_id, &task_view, gid, &state, &effective, &selected)?;
        Ok((plan, state, next, effective, after))
    }

    pub async fn plan(&self, task_id: &str, gid: &str) -> Result<TaskTrackerPlan, String> {
        self.ensure_not_stopped()?;
        let _gate = operation_gate().lock().await;
        self.writable(task_id, gid)?;
        self.recover_task_inner(task_id).await?;
        Ok(self.build_task(task_id, gid).await?.0)
    }

    pub async fn apply(&self, task_id: &str, gid: &str, fingerprint: &str) -> Result<(), String> {
        self.ensure_not_stopped()?;
        let _gate = operation_gate().lock().await;
        self.writable(task_id, gid)?;
        self.recover_task_inner(task_id).await?;
        let (plan, state, next, effective, after) = self.build_task(task_id, gid).await?;
        if plan.fingerprint != fingerprint {
            return Err("Tracker preview is stale; refresh and try again".into());
        }
        self.write_task(task_id, gid, &state, &next, &effective, &after)
            .await
    }

    pub async fn edit(&self, task_id: &str, gid: &str, urls: &[String]) -> Result<(), String> {
        self.ensure_not_stopped()?;
        let _gate = operation_gate().lock().await;
        self.writable(task_id, gid)?;
        self.recover_task_inner(task_id).await?;
        let (_, effective, state) = self.read_task(task_id, gid).await?;
        let (next, after) = edit_task_trackers(&state, &effective, urls)?;
        self.write_task(task_id, gid, &state, &next, &effective, &after)
            .await
    }

    #[allow(clippy::too_many_arguments)]
    async fn write_task(
        &self,
        task_id: &str,
        gid: &str,
        state: &TaskTrackerState,
        next: &TaskTrackerOwnership,
        before: &[String],
        after: &[String],
    ) -> Result<(), String> {
        self.writable(task_id, gid)?;
        let task_status = self.adapter.get_task_status(gid).await?;
        self.writable(task_id, gid)?;
        let Some(engine_task) = task_status else {
            return Err("Tracker engine task unavailable".into());
        };
        let engine_status = adapter_status(engine_task.status);
        if engine_status.terminal() {
            return Err("Tracker engine task unavailable".into());
        }
        if same_urls(before, after) {
            let mut saved = state.clone();
            saved = saved.with_ownership(next.clone());
            saved.pending = None;
            repo_save(&self.engine, task_id, &saved)?;
            return Ok(());
        }
        let journal = TaskTrackerState {
            last_error: None,
            pending: Some(TaskTrackerPending {
                before: before.to_vec(),
                after: after.to_vec(),
                next: next.clone(),
                resume_required: control_intent(task_id) != Some(true)
                    && engine_status.active(),
            }),
            ..state.clone()
        };
        repo_save(&self.engine, task_id, &journal)?;
        let mut phase = "pause";
        let mut operation_error: Option<String> = None;
        if engine_status.active() {
            if let Err(error) = self.adapter.pause_task(gid).await {
                operation_error = Some(error);
            }
            if operation_error.is_none() {
                if let Err(error) = self.writable(task_id, gid) {
                    operation_error = Some(error);
                }
            }
        }
        if operation_error.is_none() {
            phase = "write";
            if state.is_private == Some(true) && next.is_private == Some(false) {
                operation_error = Some("Torrent privacy changed".into());
            }
        }
        if operation_error.is_none() {
            if let Err(error) = self.adapter.set_task_bt_tracker(gid, after).await {
                operation_error = Some(error);
            } else if let Err(error) = self.writable(task_id, gid) {
                operation_error = Some(error);
            }
        }
        if let Some(error) = &operation_error {
            self.record_failure(task_id, phase);
            let _ = error;
        }
        let recovery_error = self.recover_task_inner(task_id).await.err();
        if let Some(error) = recovery_error {
            return Err(error);
        }
        match operation_error {
            Some(error) => Err(error),
            None => Ok(()),
        }
    }

    async fn recover_task_inner(&self, task_id: &str) -> Result<(), String> {
        match self.reconcile_pending_inner(task_id).await {
            Ok(_) => Ok(()),
            Err(error) => {
                self.record_failure(task_id, "recovery");
                Err(error)
            }
        }
    }

    async fn reconcile_pending_inner(
        &self,
        task_id: &str,
    ) -> Result<Option<()>, String> {
        let Some(state) = repo_get(&self.engine, task_id)? else {
            return Ok(None);
        };
        let Some(pending) = state.pending.as_ref() else {
            return Ok(None);
        };
        let Some(task) = find_task(&self.engine, task_id) else {
            return Ok(None);
        };
        let task_view = view_for_task(&task, None);
        if task_view.legacy_import
            || task_view.engine_task_id != state.engine_gid
            || task_view.status.terminal()
        {
            return Ok(None);
        }
        let gid = state.engine_gid.clone();
        let engine_task = self
            .adapter
            .get_task_status(&gid)
            .await?
            .ok_or_else(|| "Tracker engine task unavailable; recovery pending".to_string())?;
        let engine_status = adapter_status(engine_task.status);
        let actual = unique_urls(&self.adapter.get_task_bt_tracker(&gid).await?);
        self.current(task_id, &gid)?;
        let outcome = reconcile_pending(
            &state,
            Some(&task_view),
            Some(engine_status),
            Some(&actual),
            control_intent(task_id),
        )?;
        let Some(outcome) = outcome else {
            return Ok(None);
        };
        if outcome.resume
            && (task_view.status == TrackerTaskStatus::Paused
                || engine_status == TrackerTaskStatus::Paused)
        {
            if let Err(error) = self.adapter.resume_task(&gid).await {
                self.record_failure(task_id, "resume");
                return Err(error);
            }
            task.pause.store(false, Ordering::Relaxed);
            task.status.store(1, Ordering::Relaxed);
            self.current(task_id, &gid)?;
        }
        let _ = pending;
        repo_save(&self.engine, task_id, &outcome.state)?;
        Ok(Some(()))
    }

    /// 对单个任务执行 pending 恢复（创建完成或外部修改后可立即调用）。
    pub async fn recover_task(&self, task_id: &str) -> Result<(), String> {
        self.ensure_not_stopped()?;
        let _gate = operation_gate().lock().await;
        self.recover_task_inner(task_id).await
    }

    async fn recover_one(&self, task_id: &str) -> Result<(), String> {
        self.recover_task_inner(task_id).await?;
        if repo_get(&self.engine, task_id)?.is_some() {
            return Ok(());
        }
        let Some(task) = find_task(&self.engine, task_id) else {
            return Ok(());
        };
        let view = view_for_task(&task, None);
        if view.legacy_import || view.status.terminal() || view.engine_task_id.is_empty() {
            return Ok(());
        }
        let gid = view.engine_task_id.clone();
        if self.adapter.get_task_status(&gid).await?.is_none() {
            return Ok(());
        }
        let (_, _, state) = self.read_task(task_id, &gid).await?;
        repo_save(&self.engine, task_id, &state)
    }

    /// 对应上游 `recover()`：从 pending 与现有 BT 任务恢复归属，不暂停活动任务。
    pub async fn recover(&self) -> Result<(), String> {
        if self.stopped.load(Ordering::SeqCst) {
            return Ok(());
        }
        let _gate = operation_gate().lock().await;
        let mut ids = repo_pending_ids(&self.engine)?;
        let known: std::collections::HashSet<String> = ids.iter().cloned().collect();
        let candidates: Vec<(String, Option<String>)> = self
            .engine
            .tasks
            .lock()
            .map(|tasks| {
                tasks
                    .values()
                    .filter(|task| task.engine == "motrix" && task_is_bt(task))
                    .filter_map(|task| {
                        let view = view_for_task(task, None);
                        if view.legacy_import
                            || view.status.terminal()
                            || view.engine_task_id.is_empty()
                        {
                            None
                        } else {
                            Some((view.id, Some(view.engine_task_id)))
                        }
                    })
                    .collect()
            })
            .unwrap_or_default();
        for (id, _) in candidates {
            if !known.contains(&id) && !ids.contains(&id) {
                if repo_get(&self.engine, &id)?.is_none() {
                    ids.push(id);
                }
            }
        }
        for id in ids {
            let _ = self.recover_one(&id).await;
        }
        Ok(())
    }

    /// 磁力任务元数据就绪后确认公开/私有属性，并为公开种子补写全局公共 tracker。
    /// 对应上游 `MagnetTracker` 元数据解析完成后的 tracker 协作确认阶段。
    pub async fn confirm_magnet_metadata(
        &self,
        task_id: &str,
        gid: &str,
        is_private: bool,
        announce_list: &[String],
    ) -> Result<bool, String> {
        self.ensure_not_stopped()?;
        let _gate = operation_gate().lock().await;
        self.writable(task_id, gid)?;
        self.recover_task_inner(task_id).await?;
        let Some(state) = repo_get(&self.engine, task_id)? else {
            return Ok(false);
        };
        if state.engine_gid != gid || state.is_private.is_some() {
            return Ok(false);
        }
        let (_, effective, live_state) = self.read_task(task_id, gid).await?;
        let original = unique_urls(announce_list);
        let manual = unique_urls(
            &state
                .manual
                .iter()
                .cloned()
                .chain(live_state.manual.iter().cloned())
                .collect::<Vec<_>>(),
        );
        let excluded = state.excluded.clone();
        let managed = if is_private {
            Vec::new()
        } else {
            unique_urls(
                &(self.selected)()
                    .into_iter()
                    .filter(|url| !excluded.contains(url) && !original.contains(url))
                    .collect::<Vec<_>>(),
            )
        };
        let trackers = unique_urls(
            &manual
                .iter()
                .cloned()
                .chain(managed.iter().cloned())
                .collect::<Vec<_>>(),
        );
        let next = TaskTrackerOwnership {
            engine_gid: gid.to_string(),
            revision: state.revision.saturating_add(1),
            original,
            manual,
            managed,
            excluded,
            is_private: Some(is_private),
        };
        self.write_task(task_id, gid, &state, &next, &effective, &trackers)
            .await?;
        Ok(true)
    }

    pub async fn stop_and_drain(&self) {
        self.stopped.store(true, Ordering::SeqCst);
        let _gate = operation_gate().lock().await;
    }

    /// 同步 `BtTrackerPolicy` 回调：在 `addUri`/`addTorrent` 前持久化创建期归属，
    /// 返回实际写入引擎的 tracker 选项。
    pub fn prepare_creation_sync(&self, input: &BtTrackerPolicyInput) -> BtTrackerPolicyOutput {
        let fallback = BtTrackerPolicyOutput {
            trackers: input.manual.clone(),
            is_private: input.is_private == Some(true),
        };
        let Some(gid) = input.engine_gid.as_deref() else {
            return fallback;
        };
        let task = find_task_by_gid(&self.engine, gid);
        let view = task.as_ref().map(|task| view_for_task(task, Some(gid.to_string())));
        let task_id = task.as_ref().map(|task| task.id.to_string());
        let saved = task_id
            .as_deref()
            .and_then(|id| repo_get(&self.engine, id).ok().flatten());
        let prepared = PrepareCreationInput {
            engine_gid: Some(gid.to_string()),
            metadata_present: input.metadata.is_some(),
            manual: input.manual.clone(),
            is_private: input.is_private,
            parsed_torrent: input
                .metadata
                .as_deref()
                .map(parse_torrent_summary),
        };
        let selected = (self.selected)();
        match prepare_creation(view.as_ref(), saved.as_ref(), &selected, &prepared) {
            Ok(result) => {
                if let (Some(task_id), Some(saved_state)) = (task_id.as_deref(), result.saved_state) {
                    let _ = repo_save(&self.engine, task_id, &saved_state);
                }
                result.output
            }
            Err(_) => fallback,
        }
    }
}
