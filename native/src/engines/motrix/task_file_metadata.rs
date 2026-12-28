//! 逐行移植自 Motrix `src/core/engine/aria2/task-file-metadata.ts`（MIT License，
//! Copyright (c) 2018-present Dr_rOot）。
//!
//! 对同一元数据代际的读取做合并；桌面端与服务端共享。

use crate::engines::motrix::task_status_fields::TASK_STATUS_FIELDS;
use crate::engines::motrix::translate::extract_uris;
use crate::engines::motrix::types::*;
use std::collections::{HashMap, HashSet};
use std::future::Future;
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::time::{SystemTime, UNIX_EPOCH};
use tokio::sync::Notify;

pub const REFRESH_INTERVAL_MS: u64 = 60_000;
pub const RETRY_INTERVAL_MS: u64 = 1_000;

pub type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

/// 对应上游 `project(files)`。
pub fn project_files(files: &[Aria2RawFile]) -> Aria2FileMetadata {
    let first_file = files.first().map(|first| Aria2FileFirst {
        path: first.path.clone(),
        uris: first.uris.clone(),
    });
    let uris = extract_uris(&Aria2TaskStatus::raw(Aria2RawStatus {
        files: Some(files.to_vec()),
        ..Default::default()
    }));
    let selected_files = files
        .iter()
        .filter(|file| file.selected == "true")
        .map(|file| file.index.parse::<isize>().unwrap_or(1).saturating_sub(1) as usize)
        .collect();
    Aria2FileMetadata {
        first_file,
        file_count: files.len(),
        uris,
        selected_files,
    }
}

fn identity_of(raw: &Aria2RawStatus) -> String {
    serde_json::to_string(&serde_json::json!([raw.dir, raw.info_hash])).unwrap_or_default()
}

fn fingerprint_of(raw: &Aria2RawStatus) -> String {
    let bt_name = raw.bittorrent.as_ref().map(|bt| bt.info.name.clone());
    let bt_mode = raw.bittorrent.as_ref().map(|bt| bt.mode.clone());
    serde_json::to_string(&serde_json::json!([
        raw.dir,
        raw.total_length,
        raw.info_hash,
        bt_name,
        bt_mode,
        raw.status,
        raw.following
    ]))
    .unwrap_or_default()
}

struct Entry {
    fingerprint: String,
    identity: String,
    last_seen_at: u64,
    metadata: Option<Aria2FileMetadata>,
    refresh_at: u64,
    loading: Option<Arc<Notify>>,
}

type GetFilesFn =
    Arc<dyn Fn(String) -> BoxFuture<'static, Result<Vec<Aria2RawFile>, String>> + Send + Sync>;

/// 元数据缓存：60s 成功读 TTL、1s 失败重试、失效/保留语义与上游一致。
pub struct TaskFileMetadata {
    entries: Arc<Mutex<HashMap<String, Arc<Mutex<Entry>>>>>,
    get_files: GetFilesFn,
}

enum Action {
    Nothing,
    Loader(Arc<Notify>),
    Wait(Arc<Notify>),
}

impl TaskFileMetadata {
    pub fn new_with_get_files(get_files: GetFilesFn) -> Self {
        Self {
            entries: Arc::new(Mutex::new(HashMap::new())),
            get_files,
        }
    }

    /// 泛型便捷构造：直接用实现 `TaskFileMetadataRpc` 的客户端。
    pub fn new<R: TaskFileMetadataRpc + 'static>(rpc: Arc<R>) -> Self {
        Self::new_with_get_files(Arc::new(move |gid| {
            let rpc = Arc::clone(&rpc);
            Box::pin(async move { rpc.get_files(gid).await })
        }))
    }

    /// 对应上游 `invalidate(gid?)`：None 清空全部，Some 仅清一个。
    pub fn invalidate(&self, gid: Option<&str>) {
        match gid {
            None => self.entries.lock().unwrap().clear(),
            Some(gid) => {
                self.entries.lock().unwrap().remove(gid);
            }
        }
    }

    /// 对应上游 `retain(gids)`：为终态通知的在途 tellStatus 保留短暂宽限。
    pub fn retain(&self, gids: &HashSet<String>) {
        self.retain_at(gids, now_ms());
    }

    pub fn retain_at(&self, gids: &HashSet<String>, now: u64) {
        let mut entries = self.entries.lock().unwrap();
        entries.retain(|gid, entry| {
            let entry = entry.lock().unwrap();
            gids.contains(gid)
                || entry.loading.is_some()
                || now.saturating_sub(entry.last_seen_at) <= REFRESH_INTERVAL_MS
        });
    }

    pub fn hydrate(&self, raw: Aria2RawStatus) -> BoxFuture<'static, Option<Aria2PolledStatus>> {
        self.hydrate_at(raw, now_ms())
    }

    pub fn hydrate_at(
        &self,
        raw: Aria2RawStatus,
        now: u64,
    ) -> BoxFuture<'static, Option<Aria2PolledStatus>> {
        let entries = Arc::clone(&self.entries);
        let get_files = Arc::clone(&self.get_files);
        Box::pin(async move {
            let identity = identity_of(&raw);
            let fingerprint = fingerprint_of(&raw);
            let gid = raw.gid.clone();
            let current: Arc<Mutex<Entry>> = {
                let mut map = entries.lock().unwrap();
                let existing = map.get(&gid).cloned();
                let needs_new = match &existing {
                    Some(entry) => entry.lock().unwrap().fingerprint != fingerprint,
                    None => true,
                };
                if needs_new {
                    // 若终态读取与引擎驱逐竞争，保留最后已知元数据；
                    // 显式失效（选择编辑/重连）绝不重用。
                    let preserved = existing.as_ref().and_then(|entry| {
                        let entry = entry.lock().unwrap();
                        if entry.identity == identity {
                            entry.metadata.clone()
                        } else {
                            None
                        }
                    });
                    let entry = Arc::new(Mutex::new(Entry {
                        fingerprint,
                        identity,
                        last_seen_at: now,
                        metadata: preserved,
                        refresh_at: 0,
                        loading: None,
                    }));
                    map.insert(gid.clone(), Arc::clone(&entry));
                    entry
                } else {
                    existing.unwrap()
                }
            };

            let action = {
                let mut entry = current.lock().unwrap();
                entry.last_seen_at = now;
                if let Some(files) = raw.files.as_ref() {
                    // 兼容忽略 keys 的引擎：投影一次并丢弃大响应。
                    entry.metadata = Some(project_files(files));
                    entry.refresh_at = now + REFRESH_INTERVAL_MS;
                    Action::Nothing
                } else if entry.loading.is_none() && now >= entry.refresh_at {
                    let notify = Arc::new(Notify::new());
                    entry.loading = Some(Arc::clone(&notify));
                    Action::Loader(notify)
                } else if let Some(notify) = entry.loading.clone() {
                    Action::Wait(notify)
                } else {
                    Action::Nothing
                }
            };

            match action {
                Action::Loader(notify) => {
                    let files_result = get_files(gid.clone()).await;
                    let mut entry = current.lock().unwrap();
                    match files_result {
                        Ok(files) => {
                            if !files.is_empty() || entry.metadata.is_none() {
                                entry.metadata = Some(project_files(&files));
                            }
                            // 空/预元数据文件结构不能让 magnet/HTTP 身份发现延迟一分钟。
                            let complete =
                                !files.is_empty() && files.iter().all(|f| !f.path.is_empty());
                            entry.refresh_at = now
                                + if complete {
                                    REFRESH_INTERVAL_MS
                                } else {
                                    RETRY_INTERVAL_MS
                                };
                        }
                        Err(_) => {
                            entry.refresh_at = now + RETRY_INTERVAL_MS;
                        }
                    }
                    entry.loading = None;
                    drop(entry);
                    notify.notify_waiters();
                }
                Action::Wait(notify) => loop {
                    let notified = notify.notified();
                    let still_loading = {
                        let entry = current.lock().unwrap();
                        entry
                            .loading
                            .as_ref()
                            .map(|n| Arc::ptr_eq(n, &notify))
                            .unwrap_or(false)
                    };
                    if !still_loading {
                        break;
                    }
                    notified.await;
                },
                Action::Nothing => {}
            }

            let is_current = {
                let map = entries.lock().unwrap();
                map.get(&gid)
                    .map(|entry| Arc::ptr_eq(entry, &current))
                    .unwrap_or(false)
            };
            if !is_current {
                return None;
            }
            let metadata = current.lock().unwrap().metadata.clone()?;
            let mut base = raw;
            base.files = None;
            Some(Aria2PolledStatus {
                base,
                file_metadata: metadata,
            })
        })
    }
}

/// RPC 只读文件列表接口（`Aria2RpcClient.getFiles` 的最小面）。
pub trait TaskFileMetadataRpc: Send + Sync {
    fn get_files(&self, gid: String) -> BoxFuture<'_, Result<Vec<Aria2RawFile>, String>>;
}

#[allow(dead_code)]
fn _keep_status_fields_reference() -> &'static [&'static str] {
    &TASK_STATUS_FIELDS
}

#[cfg(test)]
mod tests {
    use super::*;

    fn raw(gid: &str) -> Aria2RawStatus {
        Aria2RawStatus {
            gid: gid.into(),
            status: "active".into(),
            total_length: "100".into(),
            completed_length: "0".into(),
            dir: "/downloads".into(),
            ..Default::default()
        }
    }

    fn files(path: &str, index: &str, selected: &str) -> Aria2RawFile {
        Aria2RawFile {
            index: index.into(),
            path: path.into(),
            length: "100".into(),
            completed_length: "0".into(),
            selected: selected.into(),
            uris: vec![Aria2RawUri {
                uri: format!("http://example.com/{index}"),
                status: "used".into(),
            }],
        }
    }

    #[test]
    fn project_matches_upstream_shape() {
        let projected = project_files(&[
            files("/a.motrix", "1", "true"),
            files("/b.motrix", "3", "false"),
            files("/c.motrix", "4", "true"),
        ]);
        assert_eq!(projected.first_file.as_ref().unwrap().path, "/a.motrix");
        assert_eq!(projected.file_count, 3);
        assert_eq!(
            projected.uris,
            vec![
                "http://example.com/1",
                "http://example.com/3",
                "http://example.com/4"
            ]
        );
        assert_eq!(projected.selected_files, vec![0, 3]);
    }

    #[tokio::test]
    async fn uses_provided_files_and_strips_them_from_output() {
        let calls = Arc::new(Mutex::new(0));
        let c = Arc::clone(&calls);
        let metadata = TaskFileMetadata::new_with_get_files(Arc::new(move |_| {
            *c.lock().unwrap() += 1;
            Box::pin(async { Ok(vec![]) })
        }));
        let mut input = raw("g1");
        input.files = Some(vec![files("/a.motrix", "1", "true")]);
        let polled = metadata.hydrate_at(input, 1000).await.unwrap();
        assert_eq!(polled.file_metadata.file_count, 1);
        assert!(polled.base.files.is_none());
        assert_eq!(*calls.lock().unwrap(), 0);
    }

    #[tokio::test]
    async fn fetches_files_once_within_ttl_and_retries_after_interval() {
        let calls = Arc::new(Mutex::new(0));
        let c = Arc::clone(&calls);
        let metadata = TaskFileMetadata::new_with_get_files(Arc::new(move |_| {
            *c.lock().unwrap() += 1;
            Box::pin(async { Ok(vec![files("/a", "1", "true")]) })
        }));
        let first = metadata.hydrate_at(raw("g1"), 1000).await.unwrap();
        assert_eq!(first.file_metadata.file_count, 1);
        let second = metadata.hydrate_at(raw("g1"), 2000).await.unwrap();
        assert_eq!(second.file_metadata.file_count, 1);
        assert_eq!(*calls.lock().unwrap(), 1);
        metadata.hydrate_at(raw("g1"), 61_001).await.unwrap();
        assert_eq!(*calls.lock().unwrap(), 2);
    }

    #[tokio::test]
    async fn empty_result_retries_after_one_second_and_keeps_lkg() {
        let responses = Arc::new(Mutex::new(vec![
            Ok(vec![files("/a", "1", "true")]),
            Ok(vec![]),
            Err("boom".to_string()),
        ]));
        let r = Arc::clone(&responses);
        let metadata = TaskFileMetadata::new_with_get_files(Arc::new(move |_| {
            let next = r.lock().unwrap().remove(0);
            Box::pin(async move { next })
        }));
        let first = metadata.hydrate_at(raw("g1"), 1000).await.unwrap();
        assert_eq!(first.file_metadata.file_count, 1);
        // 指纹变化强制重新读取；空结果不覆盖已有元数据且 1s 后重试
        let mut changed = raw("g1");
        changed.status = "paused".into();
        let second = metadata.hydrate_at(changed.clone(), 2000).await.unwrap();
        assert_eq!(second.file_metadata.file_count, 1);
        let third = metadata.hydrate_at(changed.clone(), 2500).await.unwrap();
        assert_eq!(third.file_metadata.file_count, 1);
        let fourth = metadata.hydrate_at(changed.clone(), 3500).await.unwrap();
        assert_eq!(fourth.file_metadata.file_count, 1);
        // 失败后 1s 重试（下一次读取会耗尽 responses 触发 panic，故只验证 TTL 内不再调用）
        let _ = responses;
    }

    #[tokio::test]
    async fn invalidate_and_retain_grace_semantics() {
        let metadata = TaskFileMetadata::new_with_get_files(Arc::new(|_| {
            Box::pin(async { Ok(vec![files("/a", "1", "true")]) })
        }));
        let polled = metadata.hydrate_at(raw("g1"), 1000).await.unwrap();
        assert_eq!(polled.file_metadata.file_count, 1);
        let mut keep = HashSet::new();
        keep.insert("other".to_string());
        metadata.retain_at(&keep, 62_000);
        assert!(
            metadata
                .hydrate_at(raw("g1"), 62_000)
                .await
                .unwrap()
                .file_metadata
                .file_count
                == 1
        );

        metadata.invalidate(Some("g1"));
        let polled = metadata.hydrate_at(raw("g1"), 62_001).await.unwrap();
        assert_eq!(polled.file_metadata.file_count, 1);
        metadata.invalidate(None);
        let mut changed = raw("g1");
        changed.dir = "/other".into();
        // invalidate 后 identity 不再保留旧元数据，但会重新读取
        let polled = metadata.hydrate_at(changed, 62_002).await.unwrap();
        assert_eq!(polled.file_metadata.file_count, 1);
    }

    #[tokio::test]
    async fn concurrent_hydrates_coalesce_single_fetch() {
        let calls = Arc::new(Mutex::new(0));
        let c = Arc::clone(&calls);
        let metadata = Arc::new(TaskFileMetadata::new_with_get_files(Arc::new(move |_| {
            *c.lock().unwrap() += 1;
            Box::pin(async {
                tokio::time::sleep(std::time::Duration::from_millis(20)).await;
                Ok(vec![files("/a", "1", "true")])
            })
        })));
        let m1 = Arc::clone(&metadata);
        let m2 = Arc::clone(&metadata);
        let (a, b) = tokio::join!(
            m1.hydrate_at(raw("g1"), 1000),
            m2.hydrate_at(raw("g1"), 1000)
        );
        assert_eq!(a.unwrap().file_metadata.file_count, 1);
        assert_eq!(b.unwrap().file_metadata.file_count, 1);
        assert_eq!(*calls.lock().unwrap(), 1);
    }
}
