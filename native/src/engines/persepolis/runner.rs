//! 把 QWDownloadManager 的 `Task` 接到 Persepolis `Download` 引擎。
//!
//! 上游 `persepolis_lib_prime.py` 在一个 `QThread` 里执行 `start()`，由主窗口
//! 调用 `downloadPause/downloadUnpause/downloadStop/limitSpeed` 控制。本桥接保持
//! 同样的控制面：后台线程执行 `Download::start()`，宿主线程轮询 QW 任务的
//! 暂停/停止标志并调用对应方法，将 `file_size/downloaded/file_name/status/error`
//! 镜像回任务表。暂停时先让 `.persepolis` 控制文件落盘，再停止线程并返回
//! 暂停状态；下次启动重新建立 `Download`，按上游 ETag/大小规则从控制文件续传。

use super::download::{AddLinkOptions, Download, DownloadConfig, DownloadStatus};
use crate::{task_request_options, Engine, Task};
use std::path::PathBuf;
use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

fn map_status(status: &DownloadStatus) -> u8 {
    match status {
        DownloadStatus::Complete => 3,
        DownloadStatus::Error => 4,
        DownloadStatus::Stopped => 5,
        DownloadStatus::Paused => 2,
        _ => 1,
    }
}

/// 在统一任务线程中同步执行 Persepolis 下载任务。
pub fn run_persepolis_task(eng: Arc<Engine>, t: Arc<Task>) {
    let opts = task_request_options(&t);
    let mut link = AddLinkOptions::new(t.url.clone(), PathBuf::from(&t.dir));
    link.name = Some(t.name.clone()).filter(|n| !n.is_empty());
    if let Some(headers) = opts.headers {
        link.headers = headers.into_iter().collect();
    }
    link.cookie_header = opts.cookie.clone();
    link.download_user = opts.username.clone();
    link.download_passwd = opts.password.clone();
    let config = DownloadConfig {
        connections: t.conns.max(1) as u32,
        ..Default::default()
    };
    let download = Arc::new(Download::new(t.id.to_string(), link, config));

    let worker = download.clone();
    let handle = thread::Builder::new()
        .name("qw-persepolis-task".into())
        .spawn(move || {
            let _ = worker.start();
        })
        .ok();

    let mut last_sample = Instant::now();
    let mut last_bytes = download.downloaded();
    let mut requested_pause = false;
    let mut requested_stop = false;
    while handle.as_ref().map(|h| !h.is_finished()).unwrap_or(false) {
        let size = download.file_size();
        if size > 0 {
            t.total.store(size, Ordering::Relaxed);
        }
        let done = download.downloaded();
        t.done.fetch_max(done, Ordering::Relaxed);
        let name = download.file_name();
        if !name.is_empty() && name != t.output_name() {
            t.set_output_name(name);
        }
        let upstream_status = download.status();
        t.status
            .store(map_status(&upstream_status), Ordering::Relaxed);
        if last_sample.elapsed() >= Duration::from_millis(500) {
            let elapsed = last_sample.elapsed().as_secs_f64();
            if upstream_status == DownloadStatus::Downloading && elapsed > 0.0 {
                let delta = done.saturating_sub(last_bytes);
                t.speed
                    .store((delta as f64 / elapsed) as u64, Ordering::Relaxed);
            } else {
                t.speed.store(0, Ordering::Relaxed);
            }
            last_sample = Instant::now();
            last_bytes = done;
        }

        if t.stop.load(Ordering::Relaxed) && !requested_stop {
            requested_stop = true;
            download.stop();
            break;
        }
        if t.pause.load(Ordering::Relaxed) && !requested_pause {
            requested_pause = true;
            // 先标记暂停，让 saveInfo 周期线程有机会写控制文件；随后停止线程。
            download.pause();
            thread::sleep(Duration::from_millis(1200));
            download.stop();
            break;
        }
        thread::sleep(Duration::from_millis(100));
    }
    if let Some(handle) = handle {
        let _ = handle.join();
    }
    t.speed.store(0, Ordering::Relaxed);
    let done = download.downloaded();
    t.done.fetch_max(done, Ordering::Relaxed);
    let size = download.file_size();
    if size > 0 {
        t.total.store(size, Ordering::Relaxed);
    }
    let name = download.file_name();
    if !name.is_empty() {
        t.set_output_name(name);
    }
    let final_status = download.status();
    if requested_pause {
        t.status.store(2, Ordering::Relaxed);
        eng.save(&t);
    } else if requested_stop || final_status == DownloadStatus::Stopped {
        t.status.store(5, Ordering::Relaxed);
        eng.save(&t);
    } else if final_status == DownloadStatus::Complete {
        t.status.store(3, Ordering::Relaxed);
        eng.save(&t);
    } else {
        let message = download.error_message();
        *t.error.lock().unwrap() = if message.is_empty() {
            "Persepolis download failed".to_string()
        } else {
            message
        };
        t.status.store(4, Ordering::Relaxed);
        eng.save(&t);
    }
}
