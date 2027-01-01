//! 逐行移植自 Motrix `src/core/tracker/tracker-store.ts`（v2.7.3）
//! 与 `src/shared/schemas/tracker-state.ts` 的状态校验/健康合并/清理逻辑。
//!
//! 上游：<https://github.com/agalwood/Motrix>，MIT License，
//! Copyright (c) 2018-present Dr_rOot。保留上游版权与模块对应关系。

use crate::engines::motrix::tracker_selector::{
    TrackerHealth, TrackerSample, TrackerState, TrackerSyncRun, TRACKER_HEALTH_MAX_AGE_MS,
    TRACKER_HISTORY_MAX_AGE_MS, TRACKER_MAX_CANDIDATES, TRACKER_MAX_SOURCE_URLS,
};
use std::collections::{BTreeMap, HashSet};
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::{SystemTime, UNIX_EPOCH};

const VALID_PROTOCOLS: &[&str] = &["http", "https", "udp", "ws", "wss"];
const VALID_STATUSES: &[&str] = &["healthy", "slow", "unreachable", "unknown"];
const VALID_EVIDENCE: &[&str] = &["http", "udp", "none"];
const VALID_SNAPSHOT_ERRORS: &[&str] = &["network", "http", "invalid", "limit", "missing-cache"];
const VALID_REASONS: &[&str] = &["selected", "capacity", "blacklisted", "unsupported", "cooldown"];
const VALID_TRIGGERS: &[&str] = &["manual", "scheduled", "retry"];
const VALID_OUTCOMES: &[&str] = &["success", "partial", "failed"];
const VALID_KINDS: &[&str] = &["tracker", "blacklist"];

fn now_ms() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as f64)
        .unwrap_or(0.0)
}

fn valid_time(value: f64) -> bool {
    value.is_finite() && value >= 0.0
}

/// 对应上游 `trackerStateSchema.parse` 的结构约束；失败时由调用方保留 `.invalid.bak` 并回退默认值。
pub fn validate_tracker_state(state: &TrackerState) -> Result<(), String> {
    if let Some(version) = state.version {
        if version != 2 {
            // 上游 `version: z.literal(2).optional()`：非 2 将导致解析失败。
            return Err(format!("unsupported tracker state version: {version}"));
        }
    }
    if state.history.len() > 100 {
        return Err("tracker history exceeds 100".into());
    }
    if state.candidates.len() > TRACKER_MAX_CANDIDATES {
        return Err("tracker candidates exceed limit".into());
    }
    for (url, health) in &state.health_map {
        if url != &health.url
            || !VALID_PROTOCOLS.contains(&health.protocol.as_str())
            || !VALID_STATUSES.contains(&health.status.as_str())
            || !health.success_rate.is_finite()
            || !(0.0..=1.0).contains(&health.success_rate)
        {
            return Err(format!("invalid tracker health entry: {url}"));
        }
        if let Some(ms) = health.last_probe_ms {
            if !valid_time(ms) {
                return Err(format!("invalid probe latency: {url}"));
            }
        }
        if let Some(at) = health.last_probe_at {
            if !valid_time(at) {
                return Err(format!("invalid probe time: {url}"));
            }
        }
        if let Some(evidence) = &health.evidence {
            if !VALID_EVIDENCE.contains(&evidence.as_str()) {
                return Err(format!("invalid probe evidence: {url}"));
            }
        }
        if let Some(samples) = &health.samples {
            if samples.len() > 20 || samples.iter().any(|sample| !valid_time(sample.at)) {
                return Err(format!("invalid health samples: {url}"));
            }
        }
    }
    for (key, snapshot) in &state.snapshots {
        if snapshot.urls.len() > TRACKER_MAX_SOURCE_URLS {
            return Err(format!("snapshot urls exceed limit: {key}"));
        }
        if !snapshot.kind.is_empty() && !VALID_KINDS.contains(&snapshot.kind.as_str()) {
            return Err(format!("invalid snapshot kind: {key}"));
        }
        if let Some(error) = &snapshot.error {
            if !VALID_SNAPSHOT_ERRORS.contains(&error.as_str()) {
                return Err(format!("invalid snapshot error: {key}"));
            }
        }
        for time in [
            snapshot.last_attempt_at,
            snapshot.last_success_at,
            snapshot.content_changed_at,
            snapshot.next_retry_at,
        ]
        .into_iter()
        .flatten()
        {
            if !valid_time(time) {
                return Err(format!("invalid snapshot time: {key}"));
            }
        }
    }
    for candidate in &state.candidates {
        if !VALID_REASONS.contains(&candidate.reason.as_str()) || !valid_time(candidate.first_seen_at) {
            return Err(format!("invalid tracker candidate: {}", candidate.url));
        }
    }
    for (url, first_seen) in &state.first_seen {
        if !valid_time(*first_seen) {
            return Err(format!("invalid firstSeen time: {url}"));
        }
    }
    for run in &state.history {
        if !VALID_TRIGGERS.contains(&run.trigger.as_str())
            || !VALID_OUTCOMES.contains(&run.outcome.as_str())
            || !valid_time(run.started_at)
            || !valid_time(run.finished_at)
        {
            return Err(format!("invalid tracker sync run: {}", run.id));
        }
    }
    for time in [
        state.last_sync_at,
        state.last_probe_at,
        state.last_attempt_at,
        state.next_check_at,
    ]
    .into_iter()
    .flatten()
    {
        if !valid_time(time) {
            return Err("invalid tracker state timestamp".into());
        }
    }
    Ok(())
}

/// 对应上游 `TrackerStore`：JSON 状态文件、v1/invalid 备份、串行写与健康合并。
pub struct TrackerStore {
    file_path: PathBuf,
    backup_suffix: Mutex<Option<String>>,
    writes: Mutex<()>,
}

impl TrackerStore {
    pub fn new(file_path: impl AsRef<Path>) -> Self {
        Self {
            file_path: file_path.as_ref().to_path_buf(),
            backup_suffix: Mutex::new(None),
            writes: Mutex::new(()),
        }
    }

    pub fn file_path(&self) -> &Path {
        &self.file_path
    }

    pub fn load(&self) -> TrackerState {
        let (parsed, set_suffix) = match fs::read_to_string(&self.file_path) {
            Ok(text) => match serde_json::from_str::<TrackerState>(&text)
                .map_err(|error| error.to_string())
                .and_then(|state| {
                    validate_tracker_state(&state)?;
                    Ok(state)
                }) {
                Ok(state) => {
                    let suffix = if state.version != Some(2) {
                        Some("v1.bak".to_string())
                    } else {
                        None
                    };
                    (state, suffix)
                }
                Err(_) => (TrackerState::default(), Some("invalid.bak".to_string())),
            },
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                (TrackerState::default(), None)
            }
            Err(_) => (TrackerState::default(), Some("invalid.bak".to_string())),
        };
        if let Ok(mut guard) = self.backup_suffix.lock() {
            *guard = set_suffix;
        }
        parsed
    }

    pub fn save(&self, list: &TrackerState) -> Result<(), String> {
        let _write_guard = self
            .writes
            .lock()
            .map_err(|_| "tracker store lock poisoned".to_string())?;
        let mut value = serde_json::to_value(list).map_err(|error| error.to_string())?;
        if let Some(object) = value.as_object_mut() {
            object.insert("version".into(), serde_json::json!(2));
        }
        let snapshot =
            serde_json::to_string_pretty(&value).map_err(|error| error.to_string())?;
        if let Some(parent) = self.file_path.parent() {
            if !parent.as_os_str().is_empty() {
                fs::create_dir_all(parent).map_err(|error| error.to_string())?;
            }
        }
        let suffix = self
            .backup_suffix
            .lock()
            .map_err(|_| "tracker store lock poisoned".to_string())?
            .clone();
        if let Some(suffix) = suffix {
            let backup = PathBuf::from(format!(
                "{}.{}",
                self.file_path.to_string_lossy(),
                suffix
            ));
            match copy_exclusive(&self.file_path, &backup) {
                Ok(()) => {}
                Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {
                    if suffix == "invalid.bak" {
                        let uuid = uuid::Uuid::new_v4();
                        let unique = PathBuf::from(format!(
                            "{}.{}.invalid.bak",
                            self.file_path.to_string_lossy(),
                            uuid
                        ));
                        copy_exclusive(&self.file_path, &unique)
                            .map_err(|error| error.to_string())?;
                    }
                }
                Err(error) => return Err(error.to_string()),
            }
            if let Ok(mut guard) = self.backup_suffix.lock() {
                *guard = None;
            }
        }
        write_file_atomic(&self.file_path, snapshot.as_bytes())
    }

    pub fn flush(&self) {
        // 同步 IO 实现：写入在 save 返回前已完成，保留上游 API 形状。
    }

    pub fn merge_health(
        &self,
        existing: &BTreeMap<String, TrackerHealth>,
        fresh: &[TrackerHealth],
    ) -> BTreeMap<String, TrackerHealth> {
        merge_health(existing, fresh, now_ms())
    }
}

fn copy_exclusive(from: &Path, to: &Path) -> std::io::Result<()> {
    let mut source = fs::File::open(from)?;
    let mut destination = OpenOptions::new().write(true).create_new(true).open(to)?;
    std::io::copy(&mut source, &mut destination)?;
    Ok(())
}

fn write_file_atomic(path: &Path, bytes: &[u8]) -> Result<(), String> {
    let parent = path.parent().unwrap_or_else(|| Path::new("."));
    let name = path
        .file_name()
        .and_then(|value| value.to_str())
        .unwrap_or("tracker-state");
    let temp = parent.join(format!(
        ".{name}.{}.{}.tmp",
        std::process::id(),
        uuid::Uuid::new_v4()
    ));
    {
        let mut file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&temp)
            .map_err(|error| error.to_string())?;
        file.write_all(bytes).map_err(|error| error.to_string())?;
        file.sync_all().map_err(|error| error.to_string())?;
    }
    fs::rename(&temp, path).map_err(|error| {
        let _ = fs::remove_file(&temp);
        error.to_string()
    })
}

/// 对应上游 `TrackerStore.mergeHealth`：同 routeKey 的 7 天样本窗口，最多 20 条。
pub fn merge_health(
    existing: &BTreeMap<String, TrackerHealth>,
    fresh: &[TrackerHealth],
    fallback_now: f64,
) -> BTreeMap<String, TrackerHealth> {
    let mut result = existing.clone();
    for item in fresh {
        let prev = result.get(&item.url);
        let now = item.last_probe_at.unwrap_or(fallback_now);
        let compatible = prev.and_then(|record| record.route_key.as_deref())
            == item.route_key.as_deref();
        let mut samples: Vec<TrackerSample> = if compatible {
            prev.and_then(|record| record.samples.clone()).unwrap_or_default()
        } else {
            Vec::new()
        };
        samples.retain(|sample| now - sample.at <= TRACKER_HEALTH_MAX_AGE_MS);
        if item.status != "unknown" {
            samples.push(TrackerSample {
                at: now,
                ok: item.status != "unreachable",
            });
        }
        if samples.len() > 20 {
            samples = samples.split_off(samples.len() - 20);
        }
        let success_count = samples.iter().filter(|sample| sample.ok).count() as u32;
        let fail_count = samples.len() as u32 - success_count;
        let success_rate = if samples.is_empty() {
            0.0
        } else {
            success_count as f64 / samples.len() as f64
        };
        let mut next = item.clone();
        next.samples = Some(samples);
        next.success_count = success_count;
        next.fail_count = fail_count;
        next.success_rate = success_rate;
        result.insert(item.url.clone(), next);
    }
    result
}

/// 对应上游 `pruneTrackerHealth`：保留被引用项，另保留 30 天内最多 5000 条历史。
pub fn prune_tracker_health(
    health: &BTreeMap<String, TrackerHealth>,
    referenced: &HashSet<String>,
    now: f64,
) -> BTreeMap<String, TrackerHealth> {
    let mut archived: Vec<(&String, &TrackerHealth)> = health
        .iter()
        .filter(|(url, record)| {
            !referenced.contains(*url)
                && record
                    .last_probe_at
                    .map(|at| now - at <= TRACKER_HISTORY_MAX_AGE_MS)
                    .unwrap_or(false)
        })
        .collect();
    archived.sort_by(|left, right| {
        right
            .1
            .last_probe_at
            .unwrap_or(0.0)
            .total_cmp(&left.1.last_probe_at.unwrap_or(0.0))
    });
    archived.truncate(5_000);
    let mut result = BTreeMap::new();
    for (url, record) in archived {
        result.insert(url.clone(), record.clone());
    }
    for (url, record) in health {
        if referenced.contains(url) {
            result.insert(url.clone(), record.clone());
        }
    }
    result
}

/// 对应上游 `mergeSourceSnapshots`（`tracker-snapshots.ts`）。
pub fn merge_source_snapshots(
    snapshots: &BTreeMap<String, crate::engines::motrix::tracker_selector::TrackerSourceSnapshot>,
    sources: &[crate::engines::motrix::tracker_selector::TrackerSource],
    statuses: &BTreeMap<String, crate::engines::motrix::tracker_selector::SourceFetchStatus>,
    kind: &str,
    now: f64,
    eligible_sources: &[crate::engines::motrix::tracker_selector::TrackerSource],
) -> BTreeMap<String, crate::engines::motrix::tracker_selector::TrackerSourceSnapshot> {
    use crate::engines::motrix::tracker_selector::source_key;
    let mut result = snapshots.clone();
    for source in sources {
        let Some(status) = statuses.get(&source.id) else {
            continue;
        };
        let key = source_key(kind, &source.id);
        let old = result
            .get(&key)
            .filter(|snapshot| snapshot.url == source.url)
            .cloned();
        let urls = status.urls.clone().unwrap_or_default();
        let mut other_urls: HashSet<String> = HashSet::new();
        for (id, snapshot) in &result {
            if id == &key || snapshot.kind != kind {
                continue;
            }
            if eligible_sources.iter().any(|candidate| {
                candidate.enabled && candidate.id == snapshot.id && candidate.url == snapshot.url
            }) {
                other_urls.extend(snapshot.urls.iter().cloned());
            }
        }
        other_urls.extend(urls.iter().cloned());
        let ok = status.ok && other_urls.len() <= TRACKER_MAX_CANDIDATES;
        let failures = if ok {
            0
        } else {
            old.as_ref().map(|snapshot| snapshot.failures).unwrap_or(0) + 1
        };
        let delays = [5.0 * 60_000.0, 30.0 * 60_000.0, 2.0 * 3_600_000.0, 12.0 * 3_600_000.0];
        let delay: f64 = delays[(failures.saturating_sub(1) as usize).min(delays.len() - 1)];
        let error = if ok {
            None
        } else if status.ok {
            Some("limit".to_string())
        } else {
            Some(
                status
                    .failure
                    .clone()
                    .unwrap_or_else(|| "network".to_string()),
            )
        };
        let changed = ok
            && match &old {
                Some(previous) => previous.urls.join("\n") != urls.join("\n"),
                None => true,
            };
        result.insert(
            key,
            crate::engines::motrix::tracker_selector::TrackerSourceSnapshot {
                id: source.id.clone(),
                url: source.url.clone(),
                kind: kind.to_string(),
                urls: if ok {
                    urls
                } else {
                    old.as_ref().map(|snapshot| snapshot.urls.clone()).unwrap_or_default()
                },
                last_attempt_at: Some(now),
                last_success_at: if ok {
                    Some(now)
                } else {
                    old.as_ref().and_then(|snapshot| snapshot.last_success_at)
                },
                content_changed_at: if changed {
                    Some(now)
                } else {
                    old.as_ref().and_then(|snapshot| snapshot.content_changed_at)
                },
                etag: if ok {
                    status.etag.clone()
                } else {
                    old.as_ref().and_then(|snapshot| snapshot.etag.clone())
                },
                last_modified: if ok {
                    status.last_modified.clone()
                } else {
                    old.as_ref().and_then(|snapshot| snapshot.last_modified.clone())
                },
                error,
                failures,
                next_retry_at: if ok {
                    None
                } else {
                    Some(now + delay.max(status.retry_after_ms.unwrap_or(0.0)))
                },
            },
        );
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engines::motrix::tracker_selector::{
        SourceFetchStatus, TrackerSource, TrackerSourceSnapshot,
    };

    fn health(url: &str, status: &str, at: f64) -> TrackerHealth {
        TrackerHealth {
            url: url.into(),
            protocol: "udp".into(),
            status: status.into(),
            last_probe_ms: Some(12.0),
            last_probe_at: Some(at),
            route_key: Some("route".into()),
            evidence: Some("udp".into()),
            ..Default::default()
        }
    }

    #[test]
    fn store_defaults_on_missing_file() {
        let temp = tempfile::tempdir().unwrap();
        let store = TrackerStore::new(temp.path().join("tracker.json"));
        let state = store.load();
        assert!(state.effective.is_empty());
        assert_eq!(state.revision, 0);
    }

    #[test]
    fn store_writes_v2_and_backs_up_v1_once() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("nested").join("tracker.json");
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, r#"{"effective":["udp://a.example:6969/announce"]}"#).unwrap();
        let store = TrackerStore::new(&path);
        let mut state = store.load();
        assert_eq!(state.effective.len(), 1);
        state.effective.push("udp://b.example:6969/announce".into());
        store.save(&state).unwrap();
        assert!(PathBuf::from(format!("{}.v1.bak", path.to_string_lossy())).exists());
        let reloaded = store.load();
        assert_eq!(reloaded.version, Some(2));
        assert_eq!(reloaded.effective.len(), 2);
        // 备份已清除，二次写入不再覆盖 v1.bak。
        let mut updated = reloaded;
        updated.revision = 4;
        store.save(&updated).unwrap();
        let backup = std::fs::read_to_string(format!("{}.v1.bak", path.to_string_lossy())).unwrap();
        assert!(backup.contains("udp://a.example:6969/announce"));
        assert!(backup.contains(r#""effective"#));
    }

    #[test]
    fn store_backs_up_invalid_json_and_resets() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("tracker.json");
        std::fs::write(&path, "not-json").unwrap();
        let store = TrackerStore::new(&path);
        let state = store.load();
        assert!(state.effective.is_empty());
        store.save(&state).unwrap();
        assert!(PathBuf::from(format!("{}.invalid.bak", path.to_string_lossy())).exists());
    }

    #[test]
    fn merge_health_prunes_window_and_caps_twenty() {
        let mut existing = BTreeMap::new();
        let previous = TrackerHealth {
            url: "udp://a.example:6969/announce".into(),
            samples: Some(
                (0..20)
                    .map(|i| TrackerSample {
                        at: 1_000.0 - i as f64,
                        ok: true,
                    })
                    .collect(),
            ),
            route_key: Some("route".into()),
            ..Default::default()
        };
        existing.insert(previous.url.clone(), previous);
        let fresh = health("udp://a.example:6969/announce", "unreachable", 2_000.0);
        let merged = merge_health(&existing, &[fresh], 2_000.0);
        let record = &merged["udp://a.example:6969/announce"];
        assert_eq!(record.samples.as_ref().unwrap().len(), 20);
        assert_eq!(record.fail_count, 1);
        assert_eq!(record.success_count, 19);
        assert!((record.success_rate - 0.95).abs() < 1e-9);
    }

    #[test]
    fn merge_health_drops_samples_on_route_change_and_expired() {
        let mut existing = BTreeMap::new();
        existing.insert(
            "udp://x.example:6969/announce".into(),
            TrackerHealth {
                url: "udp://x.example:6969/announce".into(),
                samples: Some(vec![TrackerSample { at: 1.0, ok: true }]),
                route_key: Some("old".into()),
                ..Default::default()
            },
        );
        let fresh = health("udp://x.example:6969/announce", "healthy", 3_000.0);
        let merged = merge_health(&existing, &[fresh], 3_000.0);
        let record = &merged["udp://x.example:6969/announce"];
        assert_eq!(record.samples.as_ref().unwrap().len(), 1);
        assert_eq!(record.success_rate, 1.0);
        let unknown = TrackerHealth {
            status: "unknown".into(),
            last_probe_at: Some(4_000.0),
            ..record.clone()
        };
        let merged = merge_health(&merged, &[unknown], 4_000.0);
        assert_eq!(merged["udp://x.example:6969/announce"].samples.as_ref().unwrap().len(), 1);
    }

    #[test]
    fn prune_keeps_referenced_and_newest_archived() {
        let base = TRACKER_HISTORY_MAX_AGE_MS + 10_000.0;
        let mut health_map = BTreeMap::new();
        for i in 0..5 {
            let url = format!("udp://t{i}.example:6969/announce");
            health_map.insert(url.clone(), health(&url, "healthy", base + i as f64));
        }
        let stale_url = "udp://stale.example:6969/announce";
        health_map.insert(stale_url.into(), health(stale_url, "healthy", 0.0));
        let referenced: HashSet<String> = ["udp://t0.example:6969/announce".to_string()]
            .into_iter()
            .collect();
        let pruned = prune_tracker_health(&health_map, &referenced, base + 10.0);
        assert!(pruned.contains_key("udp://t0.example:6969/announce"));
        assert!(pruned.contains_key("udp://t4.example:6969/announce"));
        assert!(!pruned.contains_key(stale_url));
    }

    #[test]
    fn snapshots_merge_success_cache_and_failure_backoff() {
        let source = TrackerSource {
            id: "s".into(),
            label: "s".into(),
            url: "https://example.com/list.txt".into(),
            builtin: false,
            enabled: true,
            cdn: false,
        };
        let statuses = BTreeMap::from([(
            "s".to_string(),
            SourceFetchStatus {
                ok: true,
                count: 2,
                elapsed_ms: 4.0,
                urls: Some(vec![
                    "udp://a.example:6969/announce".into(),
                    "udp://b.example:6969/announce".into(),
                ]),
                etag: Some("tag".into()),
                ..Default::default()
            },
        )]);
        let merged = merge_source_snapshots(
            &BTreeMap::new(),
            &[source.clone()],
            &statuses,
            "tracker",
            10_000.0,
            &[source.clone()],
        );
        let snap = &merged["tracker:s"];
        assert_eq!(snap.kind, "tracker");
        assert_eq!(snap.urls.len(), 2);
        assert_eq!(snap.etag.as_deref(), Some("tag"));
        assert_eq!(snap.last_success_at, Some(10_000.0));
        assert_eq!(snap.content_changed_at, Some(10_000.0));
        assert!(snap.error.is_none());

        // 第二次 304：内容没变时保留 contentChangedAt。
        let statuses = BTreeMap::from([(
            "s".to_string(),
            SourceFetchStatus {
                ok: true,
                count: 2,
                elapsed_ms: 1.0,
                urls: Some(snap.urls.clone()),
                not_modified: Some(true),
                etag: Some("tag".into()),
                ..Default::default()
            },
        )]);
        let merged = merge_source_snapshots(
            &merged,
            &[source.clone()],
            &statuses,
            "tracker",
            20_000.0,
            &[source.clone()],
        );
        assert_eq!(merged["tracker:s"].content_changed_at, Some(10_000.0));
        assert_eq!(merged["tracker:s"].last_success_at, Some(20_000.0));

        // 第三次失败：保留旧 urls，累计 failures，按退避设置 nextRetryAt。
        let statuses = BTreeMap::from([(
            "s".to_string(),
            SourceFetchStatus {
                ok: false,
                count: 0,
                elapsed_ms: 1.0,
                error: Some("http".into()),
                failure: Some("http".into()),
                retry_after_ms: Some(600_000.0),
                ..Default::default()
            },
        )]);
        let merged = merge_source_snapshots(
            &merged,
            &[source.clone()],
            &statuses,
            "tracker",
            30_000.0,
            &[source],
        );
        let snap = &merged["tracker:s"];
        assert_eq!(snap.urls.len(), 2);
        assert_eq!(snap.failures, 1);
        assert_eq!(snap.error.as_deref(), Some("http"));
        assert_eq!(snap.next_retry_at, Some(30_000.0 + 600_000.0));
        assert_eq!(snap.last_success_at, Some(20_000.0));
    }

    #[test]
    fn invalid_state_version_is_rejected() {
        let state = TrackerState {
            version: Some(1),
            ..Default::default()
        };
        assert!(validate_tracker_state(&state).is_err());
    }
}
