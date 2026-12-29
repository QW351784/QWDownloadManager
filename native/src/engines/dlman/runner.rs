//! 把 QWDownloadManager 的 `Task` 接到 DLMan `DlmanCore`。
//!
//! 上游 `DlmanCore` 使用 Tokio 运行时、SQLite 状态库、分段 worker 与队列调度器。
//! 这里在进程级多线程 Tokio 运行时中按数据目录复用单例，逐任务映射 cookies、
//! 目标文件名与源 URL，并轮询 `Download` 记录回写 QW 的进度/速度/错误状态；
//! 暂停/停止调用上游 `pause_download`/`cancel_download`，再次启动时按 URL/目录
//! 找回暂停记录并调用 `resume_download` 续传。

use crate::{Engine, Task};
use dlman_core::DlmanCore;
use dlman_types::{CoreEvent, Download, DownloadStatus};
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::atomic::Ordering;
use std::sync::{Arc, OnceLock};
use std::time::Duration;
use tokio::sync::Mutex as AsyncMutex;
use uuid::Uuid;

fn runtime() -> &'static tokio::runtime::Runtime {
    static RT: OnceLock<tokio::runtime::Runtime> = OnceLock::new();
    RT.get_or_init(|| {
        tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .thread_name("qw-dlman")
            .enable_all()
            .build()
            .expect("DLMan runtime init failed")
    })
}

fn cores() -> &'static AsyncMutex<HashMap<PathBuf, DlmanCore>> {
    static CORES: OnceLock<AsyncMutex<HashMap<PathBuf, DlmanCore>>> = OnceLock::new();
    CORES.get_or_init(|| AsyncMutex::new(HashMap::new()))
}

/// 每个 QW 数据库目录对应独立的 DLMan 数据目录（downloads.db / queues.json），
/// 避免不同资料库/测试实例共用状态。
fn data_dir_for(eng: &Engine, t: &Task) -> PathBuf {
    if let Ok(conn) = eng.db.lock() {
        if let Ok(path) = conn.query_row("PRAGMA database_list", [], |row| row.get::<_, String>(2))
        {
            if !path.is_empty() {
                let p = PathBuf::from(path);
                if let Some(parent) = p.parent() {
                    return parent.join("dlman");
                }
            }
        }
    }
    PathBuf::from(&t.dir).join(".qw-dlman")
}

async fn core_for(dir: PathBuf) -> Result<DlmanCore, String> {
    let mut guard = cores().lock().await;
    if let Some(core) = guard.get(&dir) {
        return Ok(core.clone());
    }
    let core = DlmanCore::new(dir.clone())
        .await
        .map_err(|e| format!("DLMan core init failed: {e}"))?;
    guard.insert(dir, core.clone());
    Ok(core)
}

fn status_from_upstream(status: DownloadStatus) -> u8 {
    match status {
        DownloadStatus::Pending | DownloadStatus::Queued | DownloadStatus::Downloading => 1,
        DownloadStatus::Paused => 2,
        DownloadStatus::Completed => 3,
        DownloadStatus::Failed => 4,
        DownloadStatus::Cancelled | DownloadStatus::Deleted => 5,
    }
}

fn is_terminal(status: DownloadStatus) -> bool {
    matches!(
        status,
        DownloadStatus::Completed
            | DownloadStatus::Failed
            | DownloadStatus::Cancelled
            | DownloadStatus::Deleted
    )
}

/// 查找可续传的同一下载：同一 URL、同一目标目录，优先返回同名 / 未完成记录。
async fn find_existing(core: &DlmanCore, t: &Task, destination: &PathBuf) -> Option<Download> {
    let all = core.get_all_downloads().await.ok()?;
    let mut candidates: Vec<Download> = all
        .into_iter()
        .filter(|d| {
            d.url == t.url
                && d.destination == *destination
                && matches!(
                    d.status,
                    DownloadStatus::Paused
                        | DownloadStatus::Downloading
                        | DownloadStatus::Failed
                        | DownloadStatus::Queued
                        | DownloadStatus::Pending
                        | DownloadStatus::Cancelled
                )
        })
        .collect();
    candidates.sort_by_key(|d| d.status != DownloadStatus::Paused);
    if let Some(pos) = candidates
        .iter()
        .position(|d| d.filename == t.name.as_str())
    {
        return candidates.into_iter().nth(pos);
    }
    candidates.into_iter().next()
}

async fn run_inner(eng: Arc<Engine>, t: Arc<Task>) -> Result<u8, String> {
    let data_dir = data_dir_for(&eng, &t);
    let core = core_for(data_dir).await?;
    let destination = PathBuf::from(&t.dir);
    if let Err(e) = std::fs::create_dir_all(&destination) {
        return Err(format!("DLMan destination unavailable: {e}"));
    }
    let opts = crate::task_request_options(&t);
    let cookies = opts.cookie;
    // 在创建/恢复前订阅：上游进度通过 CoreEvent::DownloadProgress 推送，
    // SQLite 中的 Download.downloaded 只由后台任务周期落库，不能单靠轮询。
    let mut events = core.subscribe();

    let download = if let Some(existing) = find_existing(&core, &t, &destination).await {
        // Paused/Failed/Queued/Pending/Cancelled 均按上游 resume_download 语义从
        // SQLite 记录恢复分段与断点；resume 内部会按数据库当前状态重建任务。
        core.resume_download(existing.id)
            .await
            .map_err(|e| format!("DLMan resume failed: {e}"))?;
        core.get_download(existing.id).await.unwrap_or(existing)
    } else {
        let mut created = core
            .add_download(
                &t.url,
                destination.clone(),
                Uuid::nil(),
                None,
                cookies,
                false,
            )
            .await
            .map_err(|e| format!("DLMan add_download failed: {e}"))?;
        // 与上游桌面端 add_download 命令一致：先按用户/任务文件名净化并做重名唯一化，
        // 再写入 SQLite，最后启动，避免自动启动抢在改名之前。
        if let Some(clean) = dlman_core::filename::sanitize_filename(&t.name) {
            let unique = core
                .unique_filename(&destination, &clean, Some(created.id))
                .await;
            if unique != created.filename {
                created.filename = unique;
                core.download_manager
                    .db()
                    .upsert_download(&created)
                    .await
                    .map_err(|e| format!("DLMan rename persist failed: {e}"))?;
                core.emit(dlman_types::CoreEvent::DownloadUpdated {
                    download: created.clone(),
                });
            }
        }
        let id = created.id;
        core.resume_download(id)
            .await
            .map_err(|e| format!("DLMan start failed: {e}"))?;
        created
    };

    let id = download.id;
    t.set_output_name(download.filename.clone());
    if let Some(size) = download.size {
        t.total.store(size, Ordering::Relaxed);
    }
    t.done.store(download.downloaded, Ordering::Relaxed);

    loop {
        // 消费上游广播事件，实时更新进度/速度与总大小。
        loop {
            match events.try_recv() {
                Ok(CoreEvent::DownloadProgress {
                    id: event_id,
                    downloaded,
                    total,
                    speed,
                    ..
                }) if event_id == id => {
                    if let Some(total) = total {
                        t.total.store(total, Ordering::Relaxed);
                    }
                    t.done.fetch_max(downloaded, Ordering::Relaxed);
                    t.speed.store(speed, Ordering::Relaxed);
                }
                Ok(_) => {}
                Err(tokio::sync::broadcast::error::TryRecvError::Lagged(_)) => continue,
                Err(_) => break,
            }
        }
        if t.stop.load(Ordering::Relaxed) || t.pause.load(Ordering::Relaxed) {
            let paused = t.pause.load(Ordering::Relaxed) && !t.stop.load(Ordering::Relaxed);
            if paused {
                let _ = core.pause_download(id).await;
                // 上游 pause 的 SQLite 状态更新由后台 tokio::spawn 执行；这里同步等它落库，
                // 防止紧接着 resume 时读到旧的 Downloading 状态而重复建单。
                for _ in 0..40 {
                    if let Ok(d) = core.get_download(id).await {
                        if d.status == DownloadStatus::Paused {
                            break;
                        }
                    }
                    tokio::time::sleep(Duration::from_millis(25)).await;
                }
                // 上游 pause 只置原子标志并立即返回；等旧任务真正退出 active_tasks，
                // 避免紧接着 resume 时出现“看到旧 handle 于是只解除 paused，而旧任务
                // 恰在此刻退出”导致没有任何任务在跑的竞态。
                for _ in 0..80 {
                    if !core.download_manager.is_active(id).await {
                        break;
                    }
                    tokio::time::sleep(Duration::from_millis(25)).await;
                }
                let _ = core
                    .download_manager
                    .db()
                    .update_download_status(id, DownloadStatus::Paused, None)
                    .await;
            } else {
                let _ = core.cancel_download(id).await;
            }
            t.speed.store(0, Ordering::Relaxed);
            return Ok(if paused { 2 } else { 5 });
        }

        let snapshot = match core.get_download(id).await {
            Ok(d) => d,
            Err(e) => return Err(format!("DLMan lookup failed: {e}")),
        };
        if let Some(size) = snapshot.size {
            t.total.store(size, Ordering::Relaxed);
        }
        t.done.fetch_max(snapshot.downloaded, Ordering::Relaxed);
        if !snapshot.filename.is_empty() && snapshot.filename != t.output_name() {
            t.set_output_name(snapshot.filename.clone());
        }
        // 防御上游 resume 竞态：暂停后旧任务刚退出时，resume 可能误以为旧 handle
        // 仍在而只清 paused 标志；此时 active_tasks 为空且状态仍为 Paused，重新
        // 调 resume_download 会按数据库断点启动新任务。
        if snapshot.status == DownloadStatus::Paused
            && !t.pause.load(Ordering::Relaxed)
            && !core.download_manager.is_active(id).await
        {
            let _ = core.resume_download(id).await;
        }
        if snapshot.status != DownloadStatus::Downloading {
            t.speed.store(0, Ordering::Relaxed);
        }
        if is_terminal(snapshot.status) {
            t.speed.store(0, Ordering::Relaxed);
            if snapshot.status == DownloadStatus::Completed {
                if let Some(size) = snapshot.size {
                    t.done.store(size, Ordering::Relaxed);
                }
                return Ok(3);
            }
            if snapshot.status == DownloadStatus::Failed {
                return Err(snapshot
                    .error
                    .unwrap_or_else(|| "DLMan download failed".to_string()));
            }
            return Ok(5);
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

/// 在统一任务线程中同步执行 DLMan 下载任务。
pub fn run_dlman_task(eng: Arc<Engine>, t: Arc<Task>) {
    let result = runtime().block_on(run_inner(eng.clone(), t.clone()));
    t.speed.store(0, Ordering::Relaxed);
    match result {
        Ok(status) if status == 3 => {
            t.status.store(3, Ordering::Relaxed);
            eng.save(&t);
        }
        Ok(status) if status == 2 => {
            t.status.store(2, Ordering::Relaxed);
            eng.save(&t);
        }
        Ok(_) => {
            t.status.store(5, Ordering::Relaxed);
            eng.save(&t);
        }
        Err(message) => {
            if t.pause.load(Ordering::Relaxed) {
                t.status.store(2, Ordering::Relaxed);
            } else if t.stop.load(Ordering::Relaxed) {
                t.status.store(5, Ordering::Relaxed);
            } else {
                *t.error.lock().unwrap() = message;
                t.status.store(4, Ordering::Relaxed);
            }
            eng.save(&t);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn maps_all_upstream_download_statuses() {
        assert_eq!(status_from_upstream(DownloadStatus::Pending), 1);
        assert_eq!(status_from_upstream(DownloadStatus::Queued), 1);
        assert_eq!(status_from_upstream(DownloadStatus::Downloading), 1);
        assert_eq!(status_from_upstream(DownloadStatus::Paused), 2);
        assert_eq!(status_from_upstream(DownloadStatus::Completed), 3);
        assert_eq!(status_from_upstream(DownloadStatus::Failed), 4);
        assert_eq!(status_from_upstream(DownloadStatus::Cancelled), 5);
        assert_eq!(status_from_upstream(DownloadStatus::Deleted), 5);
        assert!(is_terminal(DownloadStatus::Completed));
        assert!(is_terminal(DownloadStatus::Failed));
        assert!(is_terminal(DownloadStatus::Cancelled));
        assert!(!is_terminal(DownloadStatus::Paused));
    }
}
