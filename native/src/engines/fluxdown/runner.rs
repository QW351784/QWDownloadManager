//! 把 QWDownloadManager 的 `Task` 接到 FluxDown 内嵌 `Engine`。
//!
//! 每个 QW 任务使用独立数据目录（保存在下载目录的 `.qwget-fluxdown/task-<id>`），
//! 因此自带 SQLite 任务库与写入者租约，暂停后重新启动同一任务时由 FluxDown
//! 通过 `create_task_with_receipt` 去重命中旧记录并 `resume_task` 续传。
//! 引擎事件循环在独立 tokio 线程驱动；`EventSink` 将 `TaskProgress` / `TaskMetaProbed`
//! 镜像回 QW 任务表。上游 `LoopOptions::ONE_SHOT` 与 CLI `--local` 一致：首次失败即终态。

use fluxdown_engine::bt_config::BtConfig;
use fluxdown_engine::download_manager::NewTaskSpec;
use fluxdown_engine::events::{EngineEvent, EventSink};
use fluxdown_engine::proxy_config::ProxyConfig;
use fluxdown_engine::{Engine, EngineConfig, LoopOptions, NoopSelection, WORKER_STACK_SIZE};
use std::path::PathBuf;
use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::thread;
use std::time::Duration;

use crate::{task_request_options, Engine as QwEngine, Task};

struct QwFluxSink {
    task: Arc<Task>,
}

impl EventSink for QwFluxSink {
    fn emit(&self, event: EngineEvent) {
        match event {
            EngineEvent::TaskProgress {
                status,
                downloaded_bytes,
                total_bytes,
                speed,
                file_name,
                error_message,
                ..
            } => {
                let t = &self.task;
                t.status.store(status as u8, Ordering::Relaxed);
                if downloaded_bytes > 0 {
                    t.done.fetch_max(downloaded_bytes as u64, Ordering::Relaxed);
                }
                if total_bytes > 0 {
                    t.total.store(total_bytes as u64, Ordering::Relaxed);
                }
                t.speed.store(speed.max(0) as u64, Ordering::Relaxed);
                if !file_name.is_empty() && file_name != t.output_name() {
                    t.set_output_name(file_name);
                }
                if !error_message.is_empty() {
                    *t.error.lock().unwrap() = error_message;
                }
            }
            EngineEvent::TaskMetaProbed {
                file_name,
                total_bytes,
                ..
            } => {
                let t = &self.task;
                if total_bytes > 0 {
                    t.total.store(total_bytes as u64, Ordering::Relaxed);
                }
                if !file_name.is_empty() && file_name != t.output_name() {
                    t.set_output_name(file_name);
                }
            }
            EngineEvent::TaskChanged(info) => {
                let t = &self.task;
                t.status.store(info.status as u8, Ordering::Relaxed);
                if info.downloaded_bytes > 0 {
                    t.done.fetch_max(info.downloaded_bytes as u64, Ordering::Relaxed);
                }
                if info.total_bytes > 0 {
                    t.total.store(info.total_bytes as u64, Ordering::Relaxed);
                }
                if !info.file_name.is_empty() && info.file_name != t.output_name() {
                    t.set_output_name(info.file_name);
                }
                if !info.error_message.is_empty() {
                    *t.error.lock().unwrap() = info.error_message;
                }
            }
            _ => {}
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Ending {
    Finished,
    Paused,
    Stopped,
    Failed,
}

fn data_dir_for(t: &Task) -> PathBuf {
    PathBuf::from(&t.dir)
        .join(".qwget-fluxdown")
        .join(format!("task-{}", t.id))
}

async fn run_engine(task: Arc<Task>, data_dir: PathBuf) -> Ending {
    let opts = task_request_options(&task);
    let mut extra_headers = opts.headers.unwrap_or_default();
    // Cookie 由专用字段传入上游请求构造器，避免与手工 Cookie 头重复。
    if opts.cookie.is_some() {
        extra_headers.remove("Cookie");
        extra_headers.remove("cookie");
    }
    let cookies = opts.cookie.unwrap_or_default();
    let sink: Arc<dyn EventSink> = Arc::new(QwFluxSink { task: task.clone() });
    let cfg = EngineConfig {
        max_concurrent: 4,
        speed_limit_bps: 0,
        upload_limit_bps: 0,
        default_save_dir: task.dir.clone(),
        app_data_dir: data_dir.to_string_lossy().into_owned(),
        bt_config: BtConfig::default(),
        proxy_config: ProxyConfig::default(),
        user_agent: String::new(),
        data_dir_override: Some(data_dir.clone()),
        database_url: None,
    };
    let mut engine = match Engine::new(cfg, sink, Arc::new(NoopSelection)).await {
        Ok(engine) => engine,
        Err(e) => {
            *task.error.lock().unwrap() = format!("FluxDown engine init failed: {e}");
            return Ending::Failed;
        }
    };
    engine.start(LoopOptions::ONE_SHOT).await;
    let created = engine
        .manager
        .create_task_with_receipt(NewTaskSpec {
            url: task.url.clone(),
            save_dir: task.dir.clone(),
            file_name: task.name.clone(),
            segments: task.conns.max(1) as i32,
            cookies,
            extra_headers,
            http_user: opts.username.unwrap_or_default(),
            http_password: opts.password.unwrap_or_default(),
            ..Default::default()
        })
        .await;
    let Some((task_id, is_new)) = created else {
        *task.error.lock().unwrap() = "FluxDown failed to create task".to_string();
        let _ = engine.stop().await;
        return Ending::Failed;
    };
    if !is_new {
        engine.manager.resume_task(&task_id).await;
    }
    let mut ending = Ending::Finished;
    let mut tick = tokio::time::interval(Duration::from_millis(100));
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    loop {
        tokio::select! {
            wake = engine.next() => {
                let handled = engine.handle(wake).await;
                if let Some(run) = handled.finished {
                    if run.task_id == task_id {
                        break;
                    }
                }
            }
            _ = tick.tick() => {
                if task.stop.load(Ordering::Relaxed) {
                    ending = Ending::Stopped;
                    engine.manager.pause_task(&task_id).await;
                    break;
                }
                if task.pause.load(Ordering::Relaxed) {
                    ending = Ending::Paused;
                    engine.manager.pause_task(&task_id).await;
                    break;
                }
            }
        }
    }
    let _ = engine.stop().await;
    // 以落库终态为准；事件通道尚未排空的进度帧可能滞后。
    if ending == Ending::Finished {
        if let Ok(Some(info)) = engine.db.load_task_by_id(&task_id).await {
            task.status.store(info.status as u8, Ordering::Relaxed);
            if info.downloaded_bytes > 0 {
                task.done.fetch_max(info.downloaded_bytes as u64, Ordering::Relaxed);
            }
            if info.total_bytes > 0 {
                task.total.store(info.total_bytes as u64, Ordering::Relaxed);
            }
            if !info.file_name.is_empty() && info.file_name != task.output_name() {
                task.set_output_name(info.file_name);
            }
            if !info.error_message.is_empty() {
                *task.error.lock().unwrap() = info.error_message;
            }
            if info.status == 4 {
                ending = Ending::Failed;
            } else if info.status != 3 {
                ending = Ending::Failed;
            }
        }
    }
    ending
}

/// 在 QW 任务线程中执行 FluxDown 任务。
pub fn run_fluxdown_task(eng: Arc<QwEngine>, t: Arc<Task>) {
    let data_dir = data_dir_for(&t);
    let task = t.clone();
    let handle = thread::Builder::new()
        .name("qw-fluxdown-task".into())
        .spawn(move || {
            let rt = match tokio::runtime::Builder::new_multi_thread()
                .worker_threads(2)
                .thread_stack_size(fluxdown_engine::WORKER_STACK_SIZE)
                .thread_name("qw-fluxdown-rt")
                .enable_all()
                .build()
            {
                Ok(rt) => rt,
                Err(e) => {
                    *task.error.lock().unwrap() = format!("FluxDown runtime init failed: {e}");
                    return Ending::Failed;
                }
            };
            rt.block_on(run_engine(task, data_dir))
        })
        .ok();
    let Some(handle) = handle else {
        *t.error.lock().unwrap() = "FluxDown worker thread spawn failed".to_string();
        t.status.store(4, Ordering::Relaxed);
        eng.save(&t);
        return;
    };
    while !handle.is_finished() {
        if t.stop.load(Ordering::Relaxed) || t.pause.load(Ordering::Relaxed) {
            // worker 的 100ms 控制节拍会感知标志并完成暂停/停止落盘。
        }
        thread::sleep(Duration::from_millis(50));
    }
    let ending = handle.join().unwrap_or(Ending::Failed);
    t.speed.store(0, Ordering::Relaxed);
    match ending {
        Ending::Finished => {
            let status = t.status.load(Ordering::Relaxed);
            if status != 3 && status != 4 {
                t.status.store(3, Ordering::Relaxed);
            }
            if t.status.load(Ordering::Relaxed) == 4 && t.error.lock().unwrap().is_empty() {
                *t.error.lock().unwrap() = "FluxDown download failed".to_string();
            }
        }
        Ending::Paused => t.status.store(2, Ordering::Relaxed),
        Ending::Stopped => t.status.store(5, Ordering::Relaxed),
        Ending::Failed => {
            if t.error.lock().unwrap().is_empty() {
                *t.error.lock().unwrap() = "FluxDown download failed".to_string();
            }
            t.status.store(4, Ordering::Relaxed);
        }
    }
    eng.save(&t);
}
