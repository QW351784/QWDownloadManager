//! Motrix 2.7.3 Tracker 子系统宿主壳：设置持久化、周期同步定时器、
//! 引擎恢复/断开生命周期与 `changeGlobalOption` 推送接线。
//!
//! 上游：<https://github.com/agalwood/Motrix>，MIT License，
//! Copyright (c) 2018-present Dr_rOot。保留上游版权与模块对应关系。

use crate::engines::motrix::aria2_adapter::connect_motrix_adapter;
use crate::engines::motrix::settings_store::{
    load_motrix_settings, motrix_settings_store_path,
};
use crate::engines::motrix::task_tracker::TaskTrackerRepository;
use crate::engines::motrix::task_tracker_service::TaskTrackerService;
use crate::engines::motrix::tracker_manager::{EnginePush, SyncAndCurateResult, TrackerManager};
use crate::engines::motrix::tracker_selector::{
    validate_tracker_settings, TrackerSettings, TrackerState,
};
use crate::engines::motrix::tracker_store::TrackerStore;
use crate::Engine;
use serde_json::Value;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{SystemTime, UNIX_EPOCH};

const STARTUP_SYNC_DELAY_MS: f64 = 3_000.0;
const FAILURE_RETRY_DELAY_MS: f64 = 5.0 * 60_000.0;
const TICK_MS: u64 = 500;

static EXPLICIT_SETTINGS_PATH: OnceLock<Mutex<Option<PathBuf>>> = OnceLock::new();
static EXPLICIT_STATE_PATH: OnceLock<Mutex<Option<PathBuf>>> = OnceLock::new();
static HOST: OnceLock<Mutex<Option<Arc<TrackerHost>>>> = OnceLock::new();

fn explicit_path_cell(cell: &'static OnceLock<Mutex<Option<PathBuf>>>) -> &'static Mutex<Option<PathBuf>> {
    cell.get_or_init(|| Mutex::new(None))
}

/// `qw_init` 在数据库目录旁设置 tracker 状态/设置文件路径。
pub fn set_motrix_tracker_store_paths(settings_path: PathBuf, state_path: PathBuf) {
    if let Ok(mut guard) = explicit_path_cell(&EXPLICIT_SETTINGS_PATH).lock() {
        *guard = Some(settings_path);
    }
    if let Ok(mut guard) = explicit_path_cell(&EXPLICIT_STATE_PATH).lock() {
        *guard = Some(state_path);
    }
}

fn fallback_path(name: &str) -> PathBuf {
    motrix_settings_store_path()
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .map(|parent| parent.join(name))
        .unwrap_or_else(|| PathBuf::from(name))
}

pub fn tracker_settings_store_path() -> PathBuf {
    if let Ok(guard) = explicit_path_cell(&EXPLICIT_SETTINGS_PATH).lock() {
        if let Some(path) = guard.as_ref() {
            return path.clone();
        }
    }
    fallback_path("motrix_tracker_settings.json")
}

pub fn tracker_state_store_path() -> PathBuf {
    if let Ok(guard) = explicit_path_cell(&EXPLICIT_STATE_PATH).lock() {
        if let Some(path) = guard.as_ref() {
            return path.clone();
        }
    }
    fallback_path("motrix_tracker_state.json")
}

fn now_ms() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_millis() as f64)
        .unwrap_or(0.0)
}

/// 把部分更新合并进当前 TrackerSettings；未知键保留为忽略，类型错误报错。
pub fn merge_tracker_settings_patch(
    current: &TrackerSettings,
    patch: &Value,
) -> Result<TrackerSettings, String> {
    let object = patch
        .as_object()
        .ok_or_else(|| "Motrix tracker 设置格式错误".to_string())?;
    let mut merged = serde_json::to_value(current).map_err(|error| error.to_string())?;
    if let Some(merged_object) = merged.as_object_mut() {
        for (key, value) in object {
            merged_object.insert(key.clone(), value.clone());
        }
    }
    let settings: TrackerSettings =
        serde_json::from_value(merged).map_err(|error| format!("Motrix tracker 设置格式错误：{error}"))?;
    Ok(validate_tracker_settings(settings))
}

pub fn load_tracker_settings() -> TrackerSettings {
    let path = tracker_settings_store_path();
    let Ok(text) = std::fs::read_to_string(&path) else {
        return validate_tracker_settings(TrackerSettings::default());
    };
    match serde_json::from_str::<TrackerSettings>(&text) {
        Ok(settings) => validate_tracker_settings(settings),
        Err(_) => validate_tracker_settings(TrackerSettings::default()),
    }
}

fn write_v2_json(path: &Path, value: &Value) -> Result<(), String> {
    if let Some(parent) = path.parent() {
        if !parent.as_os_str().is_empty() {
            std::fs::create_dir_all(parent).map_err(|error| error.to_string())?;
        }
    }
    let text = serde_json::to_string_pretty(value).map_err(|error| error.to_string())?;
    let temp = PathBuf::from(format!("{}.tmp-{}", path.display(), std::process::id()));
    std::fs::write(&temp, text).map_err(|error| error.to_string())?;
    if let Err(error) = std::fs::rename(&temp, path) {
        let _ = std::fs::remove_file(&temp);
        return Err(error.to_string());
    }
    Ok(())
}

pub fn save_tracker_settings(settings: &TrackerSettings) -> Result<(), String> {
    let settings = validate_tracker_settings(settings.clone());
    let value = serde_json::to_value(settings).map_err(|error| error.to_string())?;
    write_v2_json(&tracker_settings_store_path(), &value)
}

/// `qw_motrix_tracker_settings_set` 的持久化 + 运行中管理器热更新入口。
pub fn apply_tracker_settings_patch(patch: &Value) -> Result<TrackerSettings, String> {
    let current = load_tracker_settings();
    let settings = merge_tracker_settings_patch(&current, patch)?;
    save_tracker_settings(&settings)?;
    if let Some(host) = current_host() {
        host.manager.set_settings(settings.clone());
        host.apply_settings.store(true, Ordering::SeqCst);
        if let Ok(mut retry) = host.failure_retry_at.lock() {
            *retry = 0.0;
        }
        host.manual_wake.store(true, Ordering::SeqCst);
    }
    Ok(settings)
}

fn current_host() -> Option<Arc<TrackerHost>> {
    HOST.get_or_init(|| Mutex::new(None))
        .lock()
        .ok()
        .and_then(|guard| guard.clone())
}

/// 宿主提供的 `aria2.changeGlobalOption` 推送器。
pub fn make_engine_push() -> EnginePush {
    Arc::new(|state: TrackerState| {
        Box::pin(async move {
            let settings = load_motrix_settings();
            let adapter = connect_motrix_adapter(settings.rpc_port, &settings.rpc_secret).await?;
            let mut options = BTreeMap::new();
            options.insert("bt-tracker".to_string(), state.effective.join(","));
            options.insert("bt-exclude-tracker".to_string(), String::new());
            let result = adapter.change_global_option(&options).await;
            let _ = adapter.dispose();
            result
        })
    })
}

fn ensure_schema(engine: &Arc<Engine>) {
    if let Ok(db) = engine.db.lock() {
        let repository = TaskTrackerRepository::new(&db);
        let _ = repository.ensure_schema();
    }
}

fn build_host(engine: Arc<Engine>) -> Arc<TrackerHost> {
    let settings_path = tracker_settings_store_path();
    let state_path = tracker_state_store_path();
    let store = Arc::new(TrackerStore::new(&state_path));
    let manager = Arc::new(TrackerManager::new(store, load_tracker_settings()));
    ensure_schema(&engine);
    Arc::new(TrackerHost {
        manager,
        engine,
        ready: AtomicBool::new(false),
        manual_sync: AtomicBool::new(false),
        manual_wake: AtomicBool::new(false),
        apply_settings: AtomicBool::new(false),
        push_on_ready: AtomicBool::new(false),
        recover_requested: AtomicBool::new(false),
        stop: AtomicBool::new(false),
        started_at: now_ms(),
        failure_retry_at: Mutex::new(0.0),
        push: make_engine_push(),
        last_sync_error: Mutex::new(None),
        last_sync_result: Mutex::new(None),
        settings_path,
        state_path,
    })
}

struct TrackerHost {
    settings_path: PathBuf,
    state_path: PathBuf,
    manager: Arc<TrackerManager>,
    engine: Arc<Engine>,
    ready: AtomicBool,
    manual_sync: AtomicBool,
    manual_wake: AtomicBool,
    apply_settings: AtomicBool,
    push_on_ready: AtomicBool,
    recover_requested: AtomicBool,
    stop: AtomicBool,
    started_at: f64,
    failure_retry_at: Mutex<f64>,
    push: EnginePush,
    last_sync_error: Mutex<Option<String>>,
    last_sync_result: Mutex<Option<SyncAndCurateResult>>,
}

async fn perform_sync(host: &TrackerHost, trigger: &str, with_push: bool) {
    let push = if with_push { Some(&host.push) } else { None };
    match host.manager.sync_and_curate(trigger, None, push).await {
        Ok(result) => {
            if let Ok(mut slot) = host.last_sync_result.lock() {
                *slot = Some(result);
            }
            if let Ok(mut slot) = host.last_sync_error.lock() {
                *slot = None;
            }
            if let Ok(mut retry) = host.failure_retry_at.lock() {
                *retry = 0.0;
            }
        }
        Err(error) => {
            if let Ok(mut slot) = host.last_sync_error.lock() {
                *slot = Some(error);
            }
            if let Ok(mut retry) = host.failure_retry_at.lock() {
                *retry = now_ms() + FAILURE_RETRY_DELAY_MS;
            }
        }
    }
}

#[cfg(not(test))]
fn spawn_host_thread(host: Arc<TrackerHost>) {
    let _ = std::thread::Builder::new()
        .name("qw-motrix-tracker".into())
        .spawn(move || {
            let Ok(runtime) = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
            else {
                return;
            };
            runtime.block_on(async move {
                loop {
                    if host.stop.load(Ordering::SeqCst) {
                        break;
                    }
                    let manual = host.manual_sync.swap(false, Ordering::SeqCst);
                    if manual {
                        perform_sync(&host, "manual", host.ready.load(Ordering::SeqCst)).await;
                    }
                    if host.ready.load(Ordering::SeqCst) {
                        if host.apply_settings.swap(false, Ordering::SeqCst) {
                            let _ = host
                                .manager
                                .apply_selection_change(Some(&host.push))
                                .await;
                        }
                        if host.push_on_ready.swap(false, Ordering::SeqCst)
                            || host.manager.state().pending_engine_apply
                        {
                            let _ = host.manager.push_cached_state(&host.push).await;
                        }
                        if host.recover_requested.swap(false, Ordering::SeqCst) {
                            let settings = load_motrix_settings();
                            if let Ok(adapter) = connect_motrix_adapter(
                                settings.rpc_port,
                                &settings.rpc_secret,
                            )
                            .await
                            {
                                let service = TaskTrackerService::new(
                                    host.engine.clone(),
                                    adapter.clone(),
                                    Arc::new(selected_trackers),
                                );
                                let _ = service.recover().await;
                                let _ = adapter.dispose();
                            }
                        }
                        let now = now_ms();
                        let settings = host.manager.settings();
                        let retry_at = host
                            .failure_retry_at
                            .lock()
                            .map(|guard| *guard)
                            .unwrap_or(0.0);
                        let earliest = host.started_at + STARTUP_SYNC_DELAY_MS;
                        let due = host.manager.next_sync_due_at(now).map(|at| at.max(earliest));
                        let scheduled = settings.auto_sync
                            && due.map(|at| now >= at && now >= retry_at).unwrap_or(false);
                        if scheduled {
                            perform_sync(&host, "scheduled", true).await;
                        }
                    }
                    tokio::time::sleep(std::time::Duration::from_millis(TICK_MS)).await;
                }
            });
        });
}

#[cfg(test)]
fn spawn_host_thread(_host: Arc<TrackerHost>) {
    // 单元测试不启动常驻网络同步线程，避免测试进程残留线程/外网请求；
    // 测试通过同步入口直接验证管理器与宿主设置逻辑。
}

/// 获取或按当前存储路径重建 Motrix tracker 运行时。
pub fn ensure_started(engine: Arc<Engine>) -> Arc<TrackerManager> {
    let settings_path = tracker_settings_store_path();
    let state_path = tracker_state_store_path();
    let mut guard = HOST
        .get_or_init(|| Mutex::new(None))
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    if let Some(existing) = guard.as_ref() {
        if existing.settings_path == settings_path
            && existing.state_path == state_path
            && Arc::ptr_eq(&existing.engine, &engine)
        {
            return existing.manager.clone();
        }
        existing.stop.store(true, Ordering::SeqCst);
    }
    let host = build_host(engine);
    let manager = host.manager.clone();
    *guard = Some(host.clone());
    drop(guard);
    spawn_host_thread(host);
    manager
}

/// 引擎连接成功后通知 tracker 运行时：推送缓存全局项、恢复任务归属并重新调度同步。
pub fn notify_engine_ready(engine: Arc<Engine>) {
    let _ = ensure_started(engine);
    if let Some(host) = current_host() {
        host.ready.store(true, Ordering::SeqCst);
        host.push_on_ready.store(true, Ordering::SeqCst);
        host.recover_requested.store(true, Ordering::SeqCst);
        host.manual_wake.store(true, Ordering::SeqCst);
    }
}

/// 引擎断开（停止 aria2）时暂停推送与恢复。
pub fn notify_engine_disconnected() {
    if let Some(host) = current_host() {
        host.ready.store(false, Ordering::SeqCst);
    }
}

/// 当前已选中的有效 tracker 列表（供任务创建策略使用）。
pub fn selected_trackers() -> Vec<String> {
    current_host()
        .map(|host| host.manager.get_curated_list().effective)
        .unwrap_or_default()
}

pub fn request_sync_now() {
    if let Some(host) = current_host() {
        host.manual_sync.store(true, Ordering::SeqCst);
        host.manual_wake.store(true, Ordering::SeqCst);
    }
}

pub fn request_recovery() {
    if let Some(host) = current_host() {
        host.recover_requested.store(true, Ordering::SeqCst);
    }
}

pub fn tracker_status_json() -> Value {
    let Some(host) = current_host() else {
        return serde_json::json!({
            "success": true,
            "managerReady": false,
            "syncStatus": "idle",
            "state": TrackerState::default(),
        });
    };
    let state = host.manager.get_curated_list();
    let last_result = host
        .last_sync_result
        .lock()
        .ok()
        .and_then(|guard| guard.clone());
    let last_error = host
        .last_sync_error
        .lock()
        .ok()
        .and_then(|guard| guard.clone());
    serde_json::json!({
        "success": true,
        "managerReady": true,
        "engineReady": host.ready.load(Ordering::SeqCst),
        "syncStatus": host.manager.sync_status(),
        "lastError": last_error,
        "lastResult": last_result,
        "state": state,
    })
}

/// 单次 async 同步入口（供定向测试与 CLI 调用）。
pub async fn sync_now_blocking() -> Result<SyncAndCurateResult, String> {
    let host = current_host().ok_or_else(|| "Motrix tracker manager 未初始化".to_string())?;
    host.manager
        .sync_and_curate("manual", None, Some(&host.push))
        .await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn patch_merges_and_clamps_tracker_settings() {
        let current = TrackerSettings::default();
        let patched = merge_tracker_settings_patch(
            &current,
            &serde_json::json!({
                "autoSync": false,
                "syncIntervalHours": 999,
                "probeEnabled": false,
                "maxTrackerCount": 1,
                "minSuccessRate": 9.0,
            }),
        )
        .unwrap();
        assert!(!patched.auto_sync);
        assert_eq!(patched.sync_interval_hours, 168);
        assert!(!patched.probe_enabled);
        assert_eq!(patched.max_tracker_count, 5);
        assert_eq!(patched.min_success_rate, 1.0);
        assert!(merge_tracker_settings_patch(&current, &serde_json::json!({"autoSync": "yes"})).is_err());
    }

    #[test]
    fn settings_roundtrip_at_explicit_path() {
        let dir = std::env::temp_dir().join(format!(
            "qw-motrix-tracker-host-{}-{}",
            std::process::id(),
            now_ms() as u64
        ));
        set_motrix_tracker_store_paths(
            dir.join("tracker_settings.json"),
            dir.join("tracker_state.json"),
        );
        let mut settings = TrackerSettings::default();
        settings.auto_sync = false;
        settings.max_tracker_count = 77;
        save_tracker_settings(&settings).unwrap();
        let loaded = load_tracker_settings();
        assert!(!loaded.auto_sync);
        assert_eq!(loaded.max_tracker_count, 77);
        let _ = std::fs::remove_dir_all(&dir);
        // 恢复默认派生路径，避免影响同进程其他测试。
        if let Ok(mut guard) = explicit_path_cell(&EXPLICIT_SETTINGS_PATH).lock() {
            *guard = None;
        }
        if let Ok(mut guard) = explicit_path_cell(&EXPLICIT_STATE_PATH).lock() {
            *guard = None;
        }
    }
}
