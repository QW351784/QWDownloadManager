//! 把 QWDownloadManager 的 `Task` 接到 MDM `mdm_engine::Download`。
//!
//! 上游 `Download` 要求运行在 Tokio 运行时中；这里为每个任务创建
//! current-thread 运行时，轮询 `Snapshot` 镜像到 QW 的进度/速度/状态字段，
//! 并保留 MDM 的动态分段、断点续传与状态文件能力。

use crate::engines::mdm::download::State;
use crate::engines::mdm::{Destination, Download, Options, Request};
use crate::{Engine, Task};
use reqwest::header::{HeaderMap, HeaderName, HeaderValue};
use std::path::PathBuf;
use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::time::Duration;
use url::Url;

pub struct MdmRunConfig {
    pub max_connections: u32,
    pub user_agent: Option<String>,
    pub headers: Vec<(String, String)>,
}

/// 在独立线程里执行一个 MDM 下载任务，直到完成、失败或用户暂停/停止。
pub fn run_mdm_task(eng: Arc<Engine>, t: Arc<Task>, config: MdmRunConfig) {
    let _ = std::thread::Builder::new()
        .name("qw-mdm-task".into())
        .spawn(move || {
            let rt = match tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
            {
                Ok(rt) => rt,
                Err(e) => {
                    *t.error.lock().unwrap() = format!("MDM runtime init failed: {e}");
                    t.status.store(4, Ordering::Relaxed);
                    eng.save(&t);
                    return;
                }
            };
            rt.block_on(async move {
                let url = match Url::parse(&t.url) {
                    Ok(url) => url,
                    Err(e) => {
                        *t.error.lock().unwrap() = format!("MDM invalid URL: {e}");
                        t.status.store(4, Ordering::Relaxed);
                        eng.save(&t);
                        return;
                    }
                };
                let mut headers = HeaderMap::new();
                for (name, value) in &config.headers {
                    if let (Ok(name), Ok(value)) = (
                        HeaderName::from_bytes(name.as_bytes()),
                        HeaderValue::from_str(value),
                    ) {
                        headers.insert(name, value);
                    }
                }
                let dest_dir = PathBuf::from(&t.dir);
                if let Err(e) = std::fs::create_dir_all(&dest_dir) {
                    *t.error.lock().unwrap() = format!("MDM destination unavailable: {e}");
                    t.status.store(4, Ordering::Relaxed);
                    eng.save(&t);
                    return;
                }
                let request = Request {
                    url,
                    headers,
                    dest: Destination::Dir(dest_dir),
                };
                let mut options = Options::default();
                options.max_connections = config.max_connections.max(1);
                if let Some(agent) = config.user_agent {
                    options.speak_as(agent);
                }
                let download = Download::start(request, options);
                loop {
                    if t.stop.load(Ordering::Relaxed) || t.pause.load(Ordering::Relaxed) {
                        download.cancel();
                        t.speed.store(0, Ordering::Relaxed);
                        t.status.store(2, Ordering::Relaxed);
                        break;
                    }
                    let snapshot = download.snapshot();
                    if let Some(total) = snapshot.size {
                        t.total.store(total, Ordering::Relaxed);
                    }
                    t.done.store(snapshot.downloaded, Ordering::Relaxed);
                    if let Some(path) = snapshot.file.as_ref() {
                        if let Some(name) = path.file_name().and_then(|n| n.to_str()) {
                            if t.name.is_empty() {
                                t.set_output_name(name.to_string());
                            }
                        }
                    }
                    match snapshot.state {
                        State::Done => {
                            t.speed.store(0, Ordering::Relaxed);
                            if let Some(total) = snapshot.size {
                                t.done.store(total, Ordering::Relaxed);
                                t.total.store(total, Ordering::Relaxed);
                            }
                            t.status.store(3, Ordering::Relaxed);
                            break;
                        }
                        State::Failed => {
                            t.speed.store(0, Ordering::Relaxed);
                            if let Some(error) = snapshot.error {
                                *t.error.lock().unwrap() = error;
                            }
                            t.status.store(4, Ordering::Relaxed);
                            break;
                        }
                        State::Cancelled | State::Stopping => {
                            t.speed.store(0, Ordering::Relaxed);
                            if t.stop.load(Ordering::Relaxed) || t.pause.load(Ordering::Relaxed) {
                                t.status.store(2, Ordering::Relaxed);
                            }
                            break;
                        }
                        State::Probing | State::Downloading | State::Verifying
                        | State::Completing | State::Merging => {
                            t.status.store(1, Ordering::Relaxed);
                        }
                    }
                    // 速度镜像：MDM Snapshot 不直接暴露瞬时速度，按两次采样差值估算。
                    let before = snapshot.downloaded;
                    tokio::time::sleep(Duration::from_millis(250)).await;
                    let next = download.snapshot();
                    let delta = next.downloaded.saturating_sub(before);
                    t.speed.store(delta.saturating_mul(4), Ordering::Relaxed);
                    eng.save(&t);
                }
                eng.save(&t);
            });
        });
}
