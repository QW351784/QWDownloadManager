//! 逐行移植自 Motrix `src/core/tracker/tracker-manager.ts`（v2.7.3）的
//! 核心同步/编排/持久化逻辑；事件总线与定时唤醒由宿主壳层驱动。
//!
//! 上游：<https://github.com/agalwood/Motrix>，MIT License，
//! Copyright (c) 2018-present Dr_rOot。保留上游版权与模块对应关系。

use crate::engines::motrix::tracker_prober::{ProbeOptions, TrackerProber};
use crate::engines::motrix::tracker_selector::{
    select_trackers, source_key, validate_tracker_settings, ProxyConfig, SelectTrackersInput,
    SourceFetchStatus, SyncResult, TrackerHealth, TrackerSettings, TrackerState, TrackerSyncRun,
    TRACKER_HISTORY_MAX_AGE_MS, TRACKER_PROBE_FRESH_MS,
};
use crate::engines::motrix::tracker_store::{merge_source_snapshots, prune_tracker_health, TrackerStore};
use crate::engines::motrix::tracker_syncer::TrackerSyncer;
use futures_util::future::BoxFuture;
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, HashSet};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{SystemTime, UNIX_EPOCH};

/// 宿主提供的引擎全局选项推送器（对应上游 RPC `aria2.changeGlobalOption`）。
pub type EnginePush = Arc<
    dyn Fn(TrackerState) -> BoxFuture<'static, Result<(), String>> + Send + Sync,
>;

#[derive(Clone, Debug, Default, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SyncAndCurateResult {
    pub total_fetched: usize,
    pub total_healthy: usize,
    pub total_curated: usize,
    pub sync_result: SyncResult,
}

fn now_ms() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as f64)
        .unwrap_or(0.0)
}

fn random_jitter_ms() -> f64 {
    let mut bytes = [0u8; 4];
    if getrandom::getrandom(&mut bytes).is_ok() {
        (u32::from_le_bytes(bytes) % 30_000) as f64
    } else {
        0.0
    }
}

fn route_key_for(proxy: Option<&ProxyConfig>) -> String {
    let mut hasher = Sha256::new();
    hasher.update(proxy.map(|value| value.server.as_str()).unwrap_or("direct").as_bytes());
    let digest = hasher.finalize();
    digest[..8].iter().map(|byte| format!("{byte:02x}")).collect()
}

pub struct TrackerManager {
    store: Arc<TrackerStore>,
    settings: Mutex<TrackerSettings>,
    state: Mutex<TrackerState>,
    route_key: Mutex<Option<String>>,
    startup_check: AtomicBool,
    sync_status: Mutex<String>,
    sync_gate: tokio::sync::Mutex<()>,
    periodic_jitter_ms: f64,
}

impl TrackerManager {
    pub fn new(store: Arc<TrackerStore>, settings: TrackerSettings) -> Self {
        let settings = validate_tracker_settings(settings);
        let mut state = store.load();
        // 上游 `TrackerManager.init()`：v1 状态用 sourceMap/lastSyncAt 回填快照缓存。
        if state.version != Some(2) {
            if let Some(last_sync_at) = state.last_sync_at {
                for (kind, sources) in [
                    ("tracker", settings.sources.clone()),
                    ("blacklist", settings.blacklist_sources.clone()),
                ] {
                    for source in sources {
                        let urls: Vec<String> = state
                            .source_map
                            .iter()
                            .filter(|(_, ids)| ids.iter().any(|id| id == &source.id))
                            .map(|(url, _)| url.clone())
                            .collect();
                        if urls.is_empty() {
                            continue;
                        }
                        state.snapshots.insert(
                            source_key(kind, &source.id),
                            crate::engines::motrix::tracker_selector::TrackerSourceSnapshot {
                                id: source.id.clone(),
                                url: source.url.clone(),
                                kind: kind.to_string(),
                                urls,
                                last_attempt_at: Some(last_sync_at),
                                last_success_at: Some(last_sync_at),
                                content_changed_at: Some(last_sync_at),
                                error: None,
                                failures: 0,
                                ..Default::default()
                            },
                        );
                    }
                }
            }
        }
        let manager = Self {
            store,
            settings: Mutex::new(settings),
            state: Mutex::new(state),
            route_key: Mutex::new(None),
            startup_check: AtomicBool::new(true),
            sync_status: Mutex::new("idle".into()),
            sync_gate: tokio::sync::Mutex::new(()),
            periodic_jitter_ms: random_jitter_ms(),
        };
        manager.reselect();
        manager
    }

    pub fn state(&self) -> TrackerState {
        self.state
            .lock()
            .map(|guard| guard.clone())
            .unwrap_or_default()
    }

    pub fn settings(&self) -> TrackerSettings {
        self.settings
            .lock()
            .map(|guard| guard.clone())
            .unwrap_or_default()
    }

    pub fn set_settings(&self, settings: TrackerSettings) {
        if let Ok(mut guard) = self.settings.lock() {
            *guard = validate_tracker_settings(settings);
        }
    }

    pub fn sync_status(&self) -> String {
        self.sync_status
            .lock()
            .map(|guard| guard.clone())
            .unwrap_or_else(|_| "idle".into())
    }

    fn set_sync_status(&self, status: &str) {
        if let Ok(mut guard) = self.sync_status.lock() {
            *guard = status.to_string();
        }
    }

    fn reselect(&self) {
        let settings = self.settings();
        let route_key = self.route_key.lock().ok().and_then(|guard| guard.clone());
        let now = now_ms();
        if let Ok(mut state) = self.state.lock() {
            reselect_state(&mut state, &settings, route_key.as_deref(), now);
        }
    }

    fn prune_snapshots(state: &mut TrackerState, settings: &TrackerSettings) {
        let keys: HashSet<String> = settings
            .sources
            .iter()
            .map(|source| source_key("tracker", &source.id))
            .chain(
                settings
                    .blacklist_sources
                    .iter()
                    .map(|source| source_key("blacklist", &source.id)),
            )
            .collect();
        state.snapshots.retain(|key, _| keys.contains(key));
        let referenced: HashSet<String> = state
            .health_map
            .keys()
            .cloned()
            .chain(state.candidates.iter().map(|candidate| candidate.url.clone()))
            .collect();
        state.first_seen.retain(|url, _| referenced.contains(url));
    }

    fn source_due_at(
        state: &TrackerState,
        settings: &TrackerSettings,
        jitter_ms: f64,
        kind: &str,
        id: &str,
        url: &str,
        now: f64,
    ) -> f64 {
        let Some(snapshot) = state.snapshots.get(&source_key(kind, id)) else {
            return 0.0;
        };
        if snapshot.url != url {
            return 0.0;
        }
        if snapshot.last_attempt_at.unwrap_or(0.0) > now {
            return 0.0;
        }
        snapshot.next_retry_at.unwrap_or_else(|| {
            snapshot.last_success_at.unwrap_or(0.0)
                + settings.sync_interval_hours as f64 * 3_600_000.0
                + jitter_ms
        })
    }

    /// 对应上游 `syncAndCurate(trigger)`：同步 tracker/黑名单源 → 选择 → 探活 →
    /// 重新选择 → 持久化 → 推送引擎全局选项。由 `sync_gate` 串行化单飞。
    pub async fn sync_and_curate(
        &self,
        trigger: &str,
        proxy: Option<ProxyConfig>,
        engine_push: Option<&EnginePush>,
    ) -> Result<SyncAndCurateResult, String> {
        if !matches!(trigger, "manual" | "scheduled" | "retry") {
            return Err("invalid tracker sync trigger".into());
        }
        let _gate = self.sync_gate.lock().await;
        let started_at = now_ms();
        self.set_sync_status("fetching");
        let settings = self.settings();
        let route_key = route_key_for(proxy.as_ref());
        if let Ok(mut guard) = self.route_key.lock() {
            *guard = Some(route_key.clone());
        }
        let mut curated = self.state();
        Self::prune_snapshots(&mut curated, &settings);
        let startup_check = self.startup_check.load(Ordering::SeqCst);
        let now = now_ms();
        let (tracker_result, snapshots) = fetch_kind(
            "tracker",
            &settings,
            &curated,
            trigger,
            startup_check,
            now,
            self.periodic_jitter_ms,
            proxy.as_ref(),
        )
        .await;
        curated.snapshots = snapshots;
        let (blacklist_result, snapshots) = fetch_kind(
            "blacklist",
            &settings,
            &curated,
            trigger,
            startup_check,
            now,
            self.periodic_jitter_ms,
            proxy.as_ref(),
        )
        .await;
        curated.snapshots = snapshots;
        self.startup_check.store(false, Ordering::SeqCst);
        let now = now_ms();
        let mut selection = select_trackers(SelectTrackersInput {
            settings: &settings,
            snapshots: &curated.snapshots,
            health: &curated.health_map,
            previous: &curated.effective,
            first_seen: &curated.first_seen,
            now,
            route_key: Some(&route_key),
        });
        let mut health_map = curated.health_map.clone();
        let probe_urls: Vec<String> = if settings.probe_enabled {
            let mut candidates: Vec<&crate::engines::motrix::tracker_selector::TrackerCandidate> =
                selection
                    .candidates
                    .iter()
                    .filter(|candidate| {
                        candidate.reason != "blacklisted" && candidate.reason != "unsupported"
                    })
                    .collect();
            candidates.sort_by(|left, right| {
                let left_at = health_map
                    .get(&left.url)
                    .and_then(|health| health.last_probe_at)
                    .unwrap_or(0.0);
                let right_at = health_map
                    .get(&right.url)
                    .and_then(|health| health.last_probe_at)
                    .unwrap_or(0.0);
                left_at.total_cmp(&right_at).then_with(|| left.url.cmp(&right.url))
            });
            candidates
                .into_iter()
                .filter(|candidate| {
                    let Some(health) = health_map.get(&candidate.url) else {
                        return true;
                    };
                    health.route_key.as_deref() != Some(route_key.as_str())
                        || health.last_probe_at.map(|at| now - at >= TRACKER_PROBE_FRESH_MS).unwrap_or(true)
                })
                .take(100)
                .map(|candidate| candidate.url.clone())
                .collect()
        } else {
            Vec::new()
        };
        if !probe_urls.is_empty() {
            self.set_sync_status("probing");
            let results = TrackerProber
                .probe(
                    &probe_urls,
                    &ProbeOptions {
                        timeout_ms: settings.probe_timeout_ms,
                        proxy: proxy.clone(),
                        healthy_threshold_ms: Some(settings.healthy_threshold_ms),
                        route_key: Some(route_key.clone()),
                    },
                )
                .await?;
            health_map = self.store.merge_health(&health_map, &results);
        }
        // 重新读取设置：晚到的结果不能恢复已禁用的源。
        let current = self.settings();
        selection = select_trackers(SelectTrackersInput {
            settings: &current,
            snapshots: &curated.snapshots,
            health: &health_map,
            previous: &curated.effective,
            first_seen: &selection.first_seen,
            now: now_ms(),
            route_key: Some(&route_key),
        });
        let mut statuses: Vec<&SourceFetchStatus> = tracker_result
            .source_status
            .values()
            .chain(blacklist_result.source_status.values())
            .collect();
        statuses.sort_by_key(|status| (!status.ok, status.elapsed_ms as u64));
        let failed = statuses.iter().filter(|status| !status.ok).count();
        let successful = statuses.len() - failed;
        let mut enabled_snapshot_count = 0usize;
        let mut all_sources_succeeded = true;
        let mut min_last_success = f64::INFINITY;
        for (kind, sources, enabled) in [
            ("tracker", &current.sources, current.sources_enabled),
            ("blacklist", &current.blacklist_sources, current.blacklist_enabled),
        ] {
            if !enabled {
                continue;
            }
            for source in sources.iter().filter(|source| source.enabled) {
                enabled_snapshot_count += 1;
                match curated.snapshots.get(&source_key(kind, &source.id)) {
                    Some(snapshot) if snapshot.url == source.url => {
                        if snapshot.error.is_some() || snapshot.last_success_at.is_none() {
                            all_sources_succeeded = false;
                        }
                        if let Some(last_success_at) = snapshot.last_success_at {
                            min_last_success = min_last_success.min(last_success_at);
                        }
                    }
                    _ => all_sources_succeeded = false,
                }
            }
        }
        let all_sources_succeeded = all_sources_succeeded && enabled_snapshot_count > 0;
        let previous: HashSet<String> = curated.effective.iter().cloned().collect();
        let next: HashSet<String> = selection.effective.iter().cloned().collect();
        let finished_at = now_ms();
        let run = TrackerSyncRun {
            id: uuid::Uuid::new_v4().to_string(),
            trigger: trigger.to_string(),
            started_at,
            finished_at,
            outcome: if failed == 0 {
                "success".into()
            } else if successful > 0 {
                "partial".into()
            } else {
                "failed".into()
            },
            successful_sources: successful as u32,
            failed_sources: failed as u32,
            added: next.difference(&previous).count() as u32,
            removed: previous.difference(&next).count() as u32,
            selected: next.len() as u32,
        };
        self.set_sync_status("applying");
        let referenced: HashSet<String> = selection
            .candidates
            .iter()
            .map(|candidate| candidate.url.clone())
            .collect();
        let pruned_health = prune_tracker_health(&health_map, &referenced, finished_at);
        let mut history = vec![run];
        history.extend(
            curated
                .history
                .into_iter()
                .filter(|run| finished_at - run.finished_at <= TRACKER_HISTORY_MAX_AGE_MS),
        );
        history.truncate(100);
        let last_sync_at = if all_sources_succeeded && !statuses.is_empty() && min_last_success.is_finite() {
            Some(min_last_success)
        } else {
            curated.last_sync_at
        };
        let last_probe_at = if probe_urls.is_empty() {
            curated.last_probe_at
        } else {
            Some(finished_at)
        };
        let updated = TrackerState {
            version: Some(2),
            effective: selection.effective.clone(),
            blacklist: selection.blacklist.clone(),
            health_map: pruned_health,
            source_map: selection.source_map.clone(),
            last_sync_at,
            last_probe_at,
            snapshots: curated.snapshots,
            candidates: selection.candidates.clone(),
            first_seen: selection.first_seen.clone(),
            history,
            last_attempt_at: Some(finished_at),
            next_check_at: curated.next_check_at,
            revision: curated.revision + 1,
            pending_engine_apply: true,
        };
        let mut saved = updated.clone();
        Self::prune_snapshots(&mut saved, &current);
        self.store.save(&saved)?;
        if let Some(push) = engine_push {
            if push(saved.clone()).await.is_ok() {
                saved.pending_engine_apply = false;
                self.store.save(&saved)?;
            }
        }
        if let Ok(mut state) = self.state.lock() {
            *state = saved;
        }
        self.set_sync_status(if failed > 0 { "failed" } else { "idle" });
        Ok(SyncAndCurateResult {
            total_fetched: tracker_result.trackers.len(),
            total_healthy: selection.effective.len(),
            total_curated: selection.effective.len(),
            sync_result: tracker_result,
        })
    }

    /// 重新选择并持久化（设置源/黑名单开关变化时调用）；对应上游 `applySelectionChange`。
    pub async fn apply_selection_change(
        &self,
        engine_push: Option<&EnginePush>,
    ) -> Result<(), String> {
        let settings = self.settings();
        let route_key = self.route_key.lock().ok().and_then(|guard| guard.clone());
        let now = now_ms();
        let mut state = self.state();
        reselect_state(&mut state, &settings, route_key.as_deref(), now);
        state.revision += 1;
        state.pending_engine_apply = true;
        self.store.save(&state)?;
        if let Some(push) = engine_push {
            if push(state.clone()).await.is_ok() {
                state.pending_engine_apply = false;
            }
            self.store.save(&state)?;
        }
        if let Ok(mut guard) = self.state.lock() {
            *guard = state;
        }
        Ok(())
    }

    /// 推送已缓存的选择结果；对应上游 `pushCachedState`。
    pub async fn push_cached_state(&self, engine_push: &EnginePush) -> Result<(), String> {
        self.reselect();
        let mut state = self.state();
        let revision = state.revision;
        let outcome = engine_push(state.clone()).await;
        if outcome.is_ok() {
            if let Ok(mut guard) = self.state.lock() {
                if guard.revision == revision {
                    guard.pending_engine_apply = false;
                    state.pending_engine_apply = false;
                }
            }
        }
        self.store.save(&state)?;
        outcome
    }

    pub fn get_curated_list(&self) -> TrackerState {
        self.reselect();
        self.state()
    }

    /// 对应上游 `applySyncScheduleChange` / `sourceDueAt` 的截止时间计算：
    /// 返回最早到期源的毫秒时间戳；全部源关闭时返回 `None`。
    pub fn next_sync_due_at(&self, now: f64) -> Option<f64> {
        let settings = self.settings();
        let state = self.state();
        let startup = self.startup_check.load(Ordering::SeqCst);
        let mut due: Vec<f64> = Vec::new();
        for (kind, enabled, sources) in [
            ("tracker", settings.sources_enabled, &settings.sources),
            ("blacklist", settings.blacklist_enabled, &settings.blacklist_sources),
        ] {
            if !enabled {
                continue;
            }
            for source in sources.iter().filter(|source| source.enabled) {
                let snapshot = state.snapshots.get(&source_key(kind, &source.id));
                let at = Self::source_due_at(
                    &state,
                    &settings,
                    self.periodic_jitter_ms,
                    kind,
                    &source.id,
                    &source.url,
                    now,
                );
                if startup
                    && !snapshot.map(|snapshot| snapshot.error.is_some()).unwrap_or(false)
                    && now - snapshot.and_then(|snapshot| snapshot.last_success_at).unwrap_or(0.0)
                        >= 30.0 * 60_000.0
                {
                    due.push(now);
                } else {
                    due.push(at);
                }
            }
        }
        if due.is_empty() {
            return None;
        }
        Some(due.into_iter().fold(f64::INFINITY, f64::min))
    }

    /// 供宿主在引擎重启或网络恢复后触发一次高优先级到期检查。
    pub fn mark_startup_check(&self) {
        self.startup_check.store(true, Ordering::SeqCst);
    }
}

fn reselect_state(
    state: &mut TrackerState,
    settings: &TrackerSettings,
    route_key: Option<&str>,
    now: f64,
) {
    let result = select_trackers(SelectTrackersInput {
        settings,
        snapshots: &state.snapshots,
        health: &state.health_map,
        previous: &state.effective,
        first_seen: &state.first_seen,
        now,
        route_key,
    });
    state.effective = result.effective;
    state.blacklist = result.blacklist;
    state.source_map = result.source_map;
    state.candidates = result.candidates;
    state.first_seen = result.first_seen;
}

#[allow(clippy::too_many_arguments)]
async fn fetch_kind(
    kind: &str,
    settings: &TrackerSettings,
    curated: &TrackerState,
    trigger: &str,
    startup_check: bool,
    now: f64,
    jitter_ms: f64,
    proxy: Option<&ProxyConfig>,
) -> (SyncResult, BTreeMap<String, crate::engines::motrix::tracker_selector::TrackerSourceSnapshot>) {
    let enabled = if kind == "tracker" {
        settings.sources_enabled
    } else {
        settings.blacklist_enabled
    };
    let all_sources = if kind == "tracker" {
        &settings.sources
    } else {
        &settings.blacklist_sources
    };
    let sources: Vec<_> = all_sources
        .iter()
        .filter(|source| {
            if !(enabled && source.enabled) {
                return false;
            }
            let key = source_key(kind, &source.id);
            let snapshot = curated.snapshots.get(&key);
            match trigger {
                "retry" => snapshot.and_then(|snapshot| snapshot.error.as_ref()).is_some(),
                "scheduled" => {
                    let error_none = snapshot.map(|snapshot| snapshot.error.is_none()).unwrap_or(true);
                    let fresh_30m = now - snapshot.and_then(|snapshot| snapshot.last_success_at).unwrap_or(0.0)
                        >= 30.0 * 60_000.0;
                    (startup_check && error_none && fresh_30m)
                        || TrackerManager::source_due_at(
                            curated,
                            settings,
                            jitter_ms,
                            kind,
                            &source.id,
                            &source.url,
                            now,
                        ) <= now
                }
                _ => true,
            }
        })
        .cloned()
        .collect();
    if sources.is_empty() {
        return (SyncResult::default(), curated.snapshots.clone());
    }
    let cache: BTreeMap<String, crate::engines::motrix::tracker_selector::TrackerSourceSnapshot> = sources
        .iter()
        .filter_map(|source| {
            curated
                .snapshots
                .get(&source_key(kind, &source.id))
                .map(|snapshot| (source.id.clone(), snapshot.clone()))
        })
        .collect();
    let mut result = TrackerSyncer::fetch(&sources, proxy, &cache).await;
    let snapshots = merge_source_snapshots(
        &curated.snapshots,
        &sources,
        &result.source_status,
        kind,
        now,
        all_sources,
    );
    for source in &sources {
        let key = source_key(kind, &source.id);
        if let Some(snapshot) = snapshots.get(&key) {
            if snapshot.error.is_some() {
                if let Some(status) = result.source_status.get_mut(&source.id) {
                    if status.ok {
                        *status = SourceFetchStatus {
                            ok: false,
                            count: 0,
                            elapsed_ms: 0.0,
                            failure: snapshot.error.clone(),
                            error: snapshot.error.clone(),
                            ..Default::default()
                        };
                    }
                }
            }
        }
    }
    (result, snapshots)
}

// 只用于在编译期确认 TrackerHealth 的公开类型仍被本模块引用（签名对齐上游类型）。
#[allow(dead_code)]
fn _tracker_health_type_check(_: &TrackerHealth) {}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engines::motrix::tracker_selector::TrackerSource;
    use std::io::{Read, Write};
    use std::net::TcpListener;

    fn local_settings(url: &str) -> TrackerSettings {
        TrackerSettings {
            auto_sync: true,
            sync_interval_hours: 12,
            sources_enabled: true,
            probe_enabled: false,
            probe_timeout_ms: 1000,
            healthy_threshold_ms: 3000,
            min_success_rate: 0.5,
            max_tracker_count: 10,
            blacklist_enabled: false,
            sources: vec![TrackerSource {
                id: "local".into(),
                label: "local".into(),
                url: url.into(),
                builtin: false,
                enabled: true,
                cdn: false,
            }],
            blacklist_sources: Vec::new(),
        }
    }

    #[tokio::test]
    async fn sync_curates_persists_and_pushes_engine_options() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let handle = std::thread::spawn(move || {
            for index in 0..2 {
                let (mut stream, _) = listener.accept().unwrap();
                let mut buffer = [0u8; 4096];
                let size = stream.read(&mut buffer).unwrap_or(0);
                let request = String::from_utf8_lossy(&buffer[..size]).to_lowercase();
                let response = if index == 0 {
                    let body = "udp://tracker.example:6969/announce\nudp://tracker2.example:6969/announce\n";
                    format!(
                        "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nETag: \"v1\"\r\nConnection: close\r\n\r\n{}",
                        body.len(),
                        body
                    )
                } else {
                    assert!(request.contains("if-none-match: \"v1\""));
                    "HTTP/1.1 304 Not Modified\r\nETag: \"v1\"\r\nConnection: close\r\n\r\n".to_string()
                };
                let _ = stream.write_all(response.as_bytes());
            }
        });
        let temp = tempfile::tempdir().unwrap();
        let store = Arc::new(TrackerStore::new(temp.path().join("tracker.json")));
        let manager = TrackerManager::new(store.clone(), local_settings(&format!("http://{address}/trackers.txt")));
        let pushed: Arc<Mutex<Vec<TrackerState>>> = Arc::new(Mutex::new(Vec::new()));
        let pushed_for_engine = pushed.clone();
        let push: EnginePush = Arc::new(move |state| {
            pushed_for_engine.lock().unwrap().push(state);
            Box::pin(async { Ok(()) })
        });
        let result = manager.sync_and_curate("manual", None, Some(&push)).await.unwrap();
        assert_eq!(result.total_fetched, 2);
        assert_eq!(result.total_healthy, 2);
        assert_eq!(result.total_curated, 2);
        let state = manager.state();
        assert_eq!(state.effective.len(), 2);
        assert_eq!(state.version, Some(2));
        assert_eq!(state.revision, 1);
        assert!(!state.pending_engine_apply);
        let pushed = pushed.lock().unwrap();
        assert_eq!(pushed.len(), 1);
        assert_eq!(pushed[0].effective.len(), 2);
        drop(pushed);
        let persisted = store.load();
        assert_eq!(persisted.effective, state.effective);
        assert_eq!(persisted.snapshots["tracker:local"].etag.as_deref(), Some("\"v1\""));

        let second = manager.sync_and_curate("manual", None, Some(&push)).await.unwrap();
        assert_eq!(second.total_healthy, 2);
        let state2 = manager.state();
        assert_eq!(state2.revision, 2);
        assert_eq!(state2.snapshots["tracker:local"].content_changed_at, state.snapshots["tracker:local"].content_changed_at);
        handle.join().unwrap();
    }

    #[tokio::test]
    async fn engine_push_failure_keeps_pending_until_retry() {
        let temp = tempfile::tempdir().unwrap();
        let store = Arc::new(TrackerStore::new(temp.path().join("tracker.json")));
        let mut settings = local_settings("http://127.0.0.1:1/never");
        settings.sources_enabled = false;
        let manager = TrackerManager::new(store.clone(), settings);
        let failures: Arc<Mutex<usize>> = Arc::new(Mutex::new(0));
        let failures_inner = failures.clone();
        let failing: EnginePush = Arc::new(move |_state| {
            *failures_inner.lock().unwrap() += 1;
            Box::pin(async { Err("engine busy".into()) })
        });
        let result = manager.sync_and_curate("manual", None, Some(&failing)).await.unwrap();
        assert_eq!(result.total_fetched, 0);
        assert!(manager.state().pending_engine_apply);
        assert_eq!(store.load().pending_engine_apply, true);
        let succeeding: EnginePush = Arc::new(|_state| Box::pin(async { Ok(()) }));
        manager.push_cached_state(&succeeding).await.unwrap();
        assert!(!manager.state().pending_engine_apply);
        assert_eq!(store.load().pending_engine_apply, false);
        assert_eq!(*failures.lock().unwrap(), 1);
    }

    #[test]
    fn init_migrates_v1_snapshots_and_prunes_unreferenced_state() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("tracker.json");
        std::fs::write(
            &path,
            r#"{"effective":["udp://legacy.example:6969/announce"],"sourceMap":{"udp://legacy.example:6969/announce":["ngosang-best"]},"lastSyncAt":1000}"#,
        )
        .unwrap();
        let store = Arc::new(TrackerStore::new(&path));
        let mut settings = TrackerSettings::default();
        settings.probe_enabled = false;
        let manager = TrackerManager::new(store, settings);
        let state = manager.state();
        let snapshot = &state.snapshots["tracker:ngosang-best"];
        assert_eq!(snapshot.kind, "tracker");
        assert_eq!(snapshot.urls, vec!["udp://legacy.example:6969/announce"]);
        assert_eq!(snapshot.last_success_at, Some(1000.0));
        // 1000ms 的时间戳早已超过 7 天保鲜期，不能进入有效列表。
        assert!(state.effective.is_empty());
    }
}
