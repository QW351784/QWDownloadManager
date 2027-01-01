//! 逐行移植自 Motrix `src/core/tracker/task-tracker-service.ts`、
//! `task-tracker-repository.ts` 与 `src/shared/schemas/task-tracker.ts`（v2.7.3）
//! 的持久化、归属模型、创建策略、计划/编辑与恢复判定核心。
//!
//! 上游：<https://github.com/agalwood/Motrix>，MIT License，
//! Copyright (c) 2018-present Dr_rOot。保留上游版权与模块对应关系。

use crate::engines::motrix::aria2_adapter::BtTrackerPolicyOutput;
use rusqlite::{params, Connection, OptionalExtension};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::HashSet;

pub const TASK_TRACKER_URL_MAX_LENGTH: usize = 8192;
pub const TASK_TRACKER_URL_MAX_COUNT: usize = 10_000;

fn default_pending() -> Option<TaskTrackerPending> {
    None
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct TaskTrackerOwnership {
    pub engine_gid: String,
    pub revision: u64,
    #[serde(default)]
    pub original: Vec<String>,
    #[serde(default)]
    pub manual: Vec<String>,
    #[serde(default)]
    pub managed: Vec<String>,
    #[serde(default)]
    pub excluded: Vec<String>,
    #[serde(default)]
    pub is_private: Option<bool>,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct TaskTrackerLastError {
    pub phase: String,
    pub at: f64,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct TaskTrackerPending {
    #[serde(default)]
    pub before: Vec<String>,
    #[serde(default)]
    pub after: Vec<String>,
    pub next: TaskTrackerOwnership,
    #[serde(default)]
    pub resume_required: bool,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct TaskTrackerState {
    pub engine_gid: String,
    pub revision: u64,
    #[serde(default)]
    pub original: Vec<String>,
    #[serde(default)]
    pub manual: Vec<String>,
    #[serde(default)]
    pub managed: Vec<String>,
    #[serde(default)]
    pub excluded: Vec<String>,
    #[serde(default)]
    pub is_private: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_error: Option<TaskTrackerLastError>,
    #[serde(default = "default_pending")]
    pub pending: Option<TaskTrackerPending>,
}

impl TaskTrackerState {
    pub fn ownership(&self) -> TaskTrackerOwnership {
        TaskTrackerOwnership {
            engine_gid: self.engine_gid.clone(),
            revision: self.revision,
            original: self.original.clone(),
            manual: self.manual.clone(),
            managed: self.managed.clone(),
            excluded: self.excluded.clone(),
            is_private: self.is_private,
        }
    }

    pub fn with_ownership(&self, ownership: TaskTrackerOwnership) -> Self {
        Self {
            engine_gid: ownership.engine_gid,
            revision: ownership.revision,
            original: ownership.original,
            manual: ownership.manual,
            managed: ownership.managed,
            excluded: ownership.excluded,
            is_private: ownership.is_private,
            last_error: self.last_error.clone(),
            pending: self.pending.clone(),
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct TaskTrackerPlan {
    pub task_id: String,
    pub engine_gid: String,
    pub fingerprint: String,
    pub added: Vec<String>,
    pub removed: Vec<String>,
    pub retained: Vec<String>,
    pub original: Vec<String>,
    pub excluded: Vec<String>,
    pub requires_pause: bool,
    pub protected: bool,
}

fn valid_urls(urls: &[String]) -> bool {
    urls.len() <= TASK_TRACKER_URL_MAX_COUNT
        && urls
            .iter()
            .all(|url| !url.is_empty() && url.chars().count() <= TASK_TRACKER_URL_MAX_LENGTH)
}

fn valid_ownership(ownership: &TaskTrackerOwnership) -> bool {
    !ownership.engine_gid.is_empty()
        && valid_urls(&ownership.original)
        && valid_urls(&ownership.manual)
        && valid_urls(&ownership.managed)
        && valid_urls(&ownership.excluded)
}

/// 对应上游 `taskTrackerStateSchema.parse` 的约束。
pub fn validate_task_tracker_state(state: &TaskTrackerState) -> Result<(), String> {
    if !valid_ownership(&state.ownership()) {
        return Err("invalid task tracker state".into());
    }
    if let Some(last_error) = &state.last_error {
        if !matches!(last_error.phase.as_str(), "pause" | "write" | "resume" | "recovery")
            || !last_error.at.is_finite()
            || last_error.at < 0.0
        {
            return Err("invalid task tracker lastError".into());
        }
    }
    if let Some(pending) = &state.pending {
        if !valid_urls(&pending.before)
            || !valid_urls(&pending.after)
            || !valid_ownership(&pending.next)
        {
            return Err("invalid task tracker pending state".into());
        }
    }
    Ok(())
}

/// 对应上游 `TaskTrackerRepository`：SQLite `task_tracker_state(motrix_id, state)`。
pub struct TaskTrackerRepository<'a> {
    db: &'a Connection,
}

impl<'a> TaskTrackerRepository<'a> {
    pub fn new(db: &'a Connection) -> Self {
        Self { db }
    }

    /// 等价上游建表迁移：任务删除时状态随任务级联清理。
    pub fn ensure_schema(&self) -> Result<(), String> {
        self.db
            .execute_batch(
                "CREATE TABLE IF NOT EXISTS task_tracker_state (
                    motrix_id TEXT PRIMARY KEY,
                    state TEXT NOT NULL
                );
                CREATE INDEX IF NOT EXISTS idx_task_tracker_state_pending
                    ON task_tracker_state(motrix_id)
                    WHERE json_type(state, '$.pending') = 'object';",
            )
            .map_err(|error| error.to_string())
    }

    pub fn get(&self, task_id: &str) -> Result<Option<TaskTrackerState>, String> {
        let text: Option<String> = self
            .db
            .query_row(
                "SELECT state FROM task_tracker_state WHERE motrix_id = ?",
                params![task_id],
                |row| row.get(0),
            )
            .optional()
            .map_err(|error| error.to_string())?;
        match text {
            Some(text) => {
                let state: TaskTrackerState =
                    serde_json::from_str(&text).map_err(|error| error.to_string())?;
                validate_task_tracker_state(&state)?;
                Ok(Some(state))
            }
            None => Ok(None),
        }
    }

    pub fn save(&self, task_id: &str, state: &TaskTrackerState) -> Result<(), String> {
        validate_task_tracker_state(state)?;
        let value = serde_json::to_string(state).map_err(|error| error.to_string())?;
        self.db
            .execute(
                "INSERT INTO task_tracker_state (motrix_id, state) VALUES (?, ?)
                 ON CONFLICT(motrix_id) DO UPDATE SET state = excluded.state",
                params![task_id, value],
            )
            .map(|_| ())
            .map_err(|error| error.to_string())
    }

    pub fn pending_task_ids(&self) -> Result<Vec<String>, String> {
        let mut statement = self
            .db
            .prepare("SELECT motrix_id FROM task_tracker_state WHERE json_type(state, '$.pending') = 'object'")
            .map_err(|error| error.to_string())?;
        let rows = statement
            .query_map([], |row| row.get::<_, String>(0))
            .map_err(|error| error.to_string())?;
        rows.collect::<Result<Vec<_>, _>>()
            .map_err(|error| error.to_string())
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TrackerTaskStatus {
    Queued,
    Downloading,
    Paused,
    Completed,
    Error,
    Removed,
    FetchingMetadata,
    MetadataReady,
    Finalizing,
    Seeding,
}

impl TrackerTaskStatus {
    pub fn active(self) -> bool {
        matches!(
            self,
            Self::Downloading | Self::Seeding | Self::FetchingMetadata
        )
    }

    pub fn terminal(self) -> bool {
        matches!(
            self,
            Self::Completed
                | Self::Error
                | Self::Removed
                | Self::Finalizing
                | Self::MetadataReady
        )
    }
}

#[derive(Clone, Debug)]
pub struct TrackerTaskView {
    pub id: String,
    pub engine_task_id: String,
    pub status: TrackerTaskStatus,
    pub legacy_import: bool,
    pub is_private: Option<bool>,
    pub torrent_meta_path: Option<String>,
    pub magnet_trackers: Vec<String>,
    pub announce_list: Vec<String>,
}

/// 上游 `parseEngineTorrent` 结果中与 tracker 归属相关的字段。
#[derive(Clone, Debug, Default, PartialEq)]
pub struct ParsedTrackerTorrent {
    pub private: bool,
    pub announce: Vec<String>,
}

/// 上游 `prepareCreation` 的输入（`BtTrackerPolicyInput` 的 Rust 简化）。
#[derive(Clone, Debug, Default)]
pub struct PrepareCreationInput {
    pub engine_gid: Option<String>,
    pub metadata_present: bool,
    pub manual: Vec<String>,
    pub is_private: Option<bool>,
    /// `Some(Ok(...))` 解析成功，`Some(Err(...))` 解析失败（忽略），`None` 无 metadata。
    pub parsed_torrent: Option<Result<ParsedTrackerTorrent, String>>,
}

#[derive(Clone, Debug)]
pub struct PrepareCreationResult {
    pub output: BtTrackerPolicyOutput,
    /// 需要在引擎 add 之前事务写入 repository 的状态（若任务已匹配）。
    pub saved_state: Option<TaskTrackerState>,
}

pub fn unique_urls(urls: &[String]) -> Vec<String> {
    let mut seen = HashSet::new();
    let mut out = Vec::new();
    for url in urls {
        if seen.insert(url.clone()) {
            out.push(url.clone());
        }
    }
    out
}

pub fn same_urls(left: &[String], right: &[String]) -> bool {
    left.len() == right.len() && left.iter().all(|url| right.contains(url))
}

/// 对应上游 `TaskTrackerService.prepareCreation`（纯计算部分；调用方负责持久化
/// `saved_state` 并在 add/re-add 之前写入）。
pub fn prepare_creation(
    task: Option<&TrackerTaskView>,
    saved: Option<&TaskTrackerState>,
    selected: &[String],
    input: &PrepareCreationInput,
) -> Result<PrepareCreationResult, String> {
    let mut privacy: Option<bool> = if input.is_private == Some(true) {
        Some(true)
    } else {
        None
    };
    let mut original: Vec<String> = Vec::new();
    if input.metadata_present {
        if let Some(Ok(parsed)) = &input.parsed_torrent {
            privacy = Some(input.is_private == Some(true) || parsed.private);
            original = unique_urls(&parsed.announce);
        }
    }
    let matching_task = task.filter(|task| {
        input
            .engine_gid
            .as_deref()
            .map(|gid| task.engine_task_id == gid)
            .unwrap_or(false)
    });
    let Some(task) = matching_task else {
        return Ok(PrepareCreationResult {
            output: BtTrackerPolicyOutput {
                trackers: input.manual.clone(),
                is_private: privacy == Some(true),
            },
            saved_state: None,
        });
    };
    if task.legacy_import {
        return Err("legacyImport.trackersReadOnly".into());
    }
    let retained_manual = if privacy == Some(true) {
        if saved.map(|state| state.is_private == Some(true)).unwrap_or(false) {
            saved.map(|state| state.manual.clone()).unwrap_or_default()
        } else {
            Vec::new()
        }
    } else {
        unique_urls(
            &saved
                .map(|state| state.manual.clone())
                .unwrap_or_default()
                .into_iter()
                .chain(input.manual.iter().cloned())
                .collect::<Vec<_>>(),
        )
    };
    let excluded = saved.map(|state| state.excluded.clone()).unwrap_or_default();
    let managed = if privacy == Some(false) {
        selected
            .iter()
            .filter(|url| !excluded.contains(url) && !original.contains(url))
            .cloned()
            .collect::<Vec<_>>()
    } else {
        Vec::new()
    };
    let trackers = unique_urls(
        &retained_manual
            .iter()
            .cloned()
            .chain(managed.iter().cloned())
            .collect::<Vec<_>>(),
    );
    let ownership = TaskTrackerOwnership {
        engine_gid: input.engine_gid.clone().unwrap_or_default(),
        revision: saved.map(|state| state.revision).unwrap_or(0) + 1,
        original,
        manual: retained_manual,
        managed,
        excluded,
        is_private: privacy,
    };
    let state = TaskTrackerState {
        engine_gid: ownership.engine_gid.clone(),
        revision: ownership.revision,
        original: ownership.original.clone(),
        manual: ownership.manual.clone(),
        managed: ownership.managed.clone(),
        excluded: ownership.excluded.clone(),
        is_private: ownership.is_private,
        last_error: None,
        pending: Some(TaskTrackerPending {
            before: Vec::new(),
            after: trackers.clone(),
            next: ownership,
            resume_required: false,
        }),
    };
    Ok(PrepareCreationResult {
        output: BtTrackerPolicyOutput {
            trackers,
            is_private: privacy == Some(true),
        },
        saved_state: Some(state),
    })
}

/// 上游 `TaskTrackerService.build`：从当前引擎实际 tracker 与持久化状态计算计划。
pub fn build_plan(
    task_id: &str,
    task: &TrackerTaskView,
    gid: &str,
    state: &TaskTrackerState,
    effective: &[String],
    selected: &[String],
) -> Result<(TaskTrackerPlan, TaskTrackerOwnership, Vec<String>), String> {
    if state.pending.is_some() {
        return Err("Tracker update awaits recovery; retry shortly".into());
    }
    let effective = unique_urls(effective);
    let selected = if state.is_private == Some(false) {
        unique_urls(selected)
            .into_iter()
            .filter(|url| !state.excluded.contains(url) && !state.original.contains(url))
            .collect::<Vec<_>>()
    } else {
        Vec::new()
    };
    let manual = unique_urls(&state.manual);
    let after = unique_urls(
        &manual
            .iter()
            .cloned()
            .chain(
                effective
                    .iter()
                    .filter(|url| state.original.contains(url))
                    .cloned(),
            )
            .chain(selected.iter().cloned())
            .collect::<Vec<_>>(),
    );
    let next = TaskTrackerOwnership {
        engine_gid: gid.to_string(),
        revision: state.revision + 1,
        original: state.original.clone(),
        manual: state.manual.clone(),
        managed: selected,
        excluded: state.excluded.clone(),
        is_private: state.is_private,
    };
    let added: Vec<String> = after
        .iter()
        .filter(|url| !effective.contains(url))
        .cloned()
        .collect();
    let removed: Vec<String> = effective
        .iter()
        .filter(|url| !after.contains(url))
        .cloned()
        .collect();
    let retained: Vec<String> = effective
        .iter()
        .filter(|url| after.contains(url))
        .cloned()
        .collect();
    let mut sorted_effective = effective.clone();
    sorted_effective.sort();
    let fingerprint_payload = serde_json::json!({
        "taskId": task_id,
        "gid": gid,
        "effective": sorted_effective,
        "state": state,
        "after": after,
        "active": task.status.active(),
    });
    let digest = Sha256::digest(
        serde_json::to_string(&fingerprint_payload)
            .map_err(|error| error.to_string())?
            .as_bytes(),
    );
    let fingerprint: String = digest.iter().map(|byte| format!("{byte:02x}")).collect();
    let requires_pause = task.status.active() && !(added.is_empty() && removed.is_empty());
    let plan = TaskTrackerPlan {
        task_id: task_id.to_string(),
        engine_gid: gid.to_string(),
        fingerprint,
        added,
        removed,
        retained,
        original: state.original.clone(),
        excluded: state.excluded.clone(),
        requires_pause,
        protected: state.is_private != Some(false),
    };
    Ok((plan, next, after))
}

/// 上游 `TaskTrackerService.edit`（纯计算部分）：编辑不能改动原始 announce 层。
pub fn edit_task_trackers(
    state: &TaskTrackerState,
    effective: &[String],
    requested_urls: &[String],
) -> Result<(TaskTrackerOwnership, Vec<String>), String> {
    let requested = unique_urls(requested_urls);
    if requested.iter().any(|url| !valid_tracker_url(url)) {
        return Err("Invalid tracker URL".into());
    }
    let effective = unique_urls(effective);
    let removed: Vec<String> = state
        .managed
        .iter()
        .filter(|url| !requested.contains(url))
        .cloned()
        .collect();
    let excluded = unique_urls(
        &state
            .excluded
            .iter()
            .cloned()
            .chain(removed.iter().cloned())
            .collect::<Vec<_>>(),
    )
    .into_iter()
    .filter(|url| !requested.contains(url))
    .collect::<Vec<_>>();
    let managed: Vec<String> = state
        .managed
        .iter()
        .filter(|url| requested.contains(url))
        .cloned()
        .collect();
    let manual: Vec<String> = requested
        .iter()
        .filter(|url| !managed.contains(url) || state.manual.contains(url))
        .cloned()
        .collect();
    let after = unique_urls(
        &requested
            .iter()
            .cloned()
            .chain(
                effective
                    .iter()
                    .filter(|url| state.original.contains(url))
                    .cloned(),
            )
            .collect::<Vec<_>>(),
    );
    let next = TaskTrackerOwnership {
        engine_gid: state.engine_gid.clone(),
        revision: state.revision + 1,
        original: state.original.clone(),
        manual,
        managed,
        excluded,
        is_private: state.is_private,
    };
    Ok((next, after))
}

fn valid_tracker_url(url: &str) -> bool {
    let lower = url.to_ascii_lowercase();
    let rest = if let Some(rest) = lower.strip_prefix("http://") {
        rest
    } else if let Some(rest) = lower.strip_prefix("https://") {
        rest
    } else if let Some(rest) = lower.strip_prefix("udp://") {
        rest
    } else {
        return false;
    };
    !rest.is_empty() && !url.contains(char::is_whitespace) && !url.contains(',')
}

/// 上游 `reconcilePending` 的纯恢复判定。
#[derive(Clone, Debug, PartialEq)]
pub struct ReconcileOutcome {
    pub state: TaskTrackerState,
    pub resume: bool,
}

pub fn reconcile_pending(
    state: &TaskTrackerState,
    task: Option<&TrackerTaskView>,
    engine_status: Option<TrackerTaskStatus>,
    actual: Option<&[String]>,
    control_intent_paused: Option<bool>,
) -> Result<Option<ReconcileOutcome>, String> {
    let Some(pending) = &state.pending else {
        return Ok(None);
    };
    let Some(task) = task else {
        return Ok(None);
    };
    if task.legacy_import || task.engine_task_id != state.engine_gid || task.status.terminal() {
        return Ok(None);
    }
    let Some(engine_status) = engine_status else {
        return Err("Tracker engine task unavailable; recovery pending".into());
    };
    let actual = unique_urls(actual.unwrap_or(&[]));
    if task.engine_task_id != state.engine_gid || task.status.terminal() {
        return Err("Tracker task changed; refresh and try again".into());
    }
    let mut recovered = state.clone();
    if same_urls(&actual, &pending.after) {
        recovered = state.with_ownership(pending.next.clone());
    } else if !same_urls(&actual, &pending.before) {
        recovered.manual = actual;
        recovered.managed.clear();
        recovered.revision = state.revision + 1;
    }
    let resume = state.pending.as_ref().map(|pending| pending.resume_required).unwrap_or(false)
        && control_intent_paused != Some(true)
        && (task.status == TrackerTaskStatus::Paused
            || engine_status == TrackerTaskStatus::Paused);
    recovered.pending = None;
    Ok(Some(ReconcileOutcome {
        state: recovered,
        resume,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn task(id: &str, gid: &str, status: TrackerTaskStatus) -> TrackerTaskView {
        TrackerTaskView {
            id: id.into(),
            engine_task_id: gid.into(),
            status,
            legacy_import: false,
            is_private: None,
            torrent_meta_path: None,
            magnet_trackers: Vec::new(),
            announce_list: Vec::new(),
        }
    }

    fn ownership(gid: &str) -> TaskTrackerState {
        TaskTrackerState {
            engine_gid: gid.into(),
            revision: 1,
            original: vec!["udp://native.example:6969/announce".into()],
            manual: vec!["udp://manual.example:6969/announce".into()],
            managed: vec!["udp://managed.example:6969/announce".into()],
            excluded: Vec::new(),
            is_private: Some(false),
            last_error: None,
            pending: None,
        }
    }

    #[test]
    fn repository_roundtrip_and_pending_json_query() {
        let connection = Connection::open_in_memory().unwrap();
        let repo = TaskTrackerRepository::new(&connection);
        repo.ensure_schema().unwrap();
        assert!(repo.get("1").unwrap().is_none());
        let state = ownership("g1");
        repo.save("1", &state).unwrap();
        assert_eq!(repo.get("1").unwrap(), Some(state.clone()));
        assert!(repo.pending_task_ids().unwrap().is_empty());
        let mut pending = state.clone();
        pending.pending = Some(TaskTrackerPending {
            before: vec!["udp://manual.example:6969/announce".into()],
            after: vec!["udp://after.example:6969/announce".into()],
            next: ownership("g1").ownership(),
            resume_required: true,
        });
        repo.save("1", &pending).unwrap();
        assert_eq!(repo.pending_task_ids().unwrap(), vec!["1".to_string()]);
        pending.pending = None;
        repo.save("1", &pending).unwrap();
        assert!(repo.pending_task_ids().unwrap().is_empty());
        assert!(repo.get("1").unwrap().unwrap().pending.is_none());
    }

    #[test]
    fn repository_rejects_invalid_state() {
        let connection = Connection::open_in_memory().unwrap();
        let repo = TaskTrackerRepository::new(&connection);
        repo.ensure_schema().unwrap();
        let mut state = ownership("g1");
        state.engine_gid.clear();
        assert!(repo.save("1", &state).is_err());
        let mut state = ownership("g1");
        state.manual = vec!["".into()];
        assert!(repo.save("1", &state).is_err());
        let mut state = ownership("g1");
        state.last_error = Some(TaskTrackerLastError {
            phase: "bogus".into(),
            at: 1.0,
        });
        assert!(repo.save("1", &state).is_err());
    }

    #[test]
    fn prepare_creation_public_torrent_merges_selected_and_excludes_original() {
        let task = task("1", "g1", TrackerTaskStatus::Queued);
        let saved = TaskTrackerState {
            revision: 2,
            manual: vec!["udp://saved.example:6969/announce".into()],
            excluded: vec!["udp://excluded.example:6969/announce".into()],
            ..ownership("g1")
        };
        let input = PrepareCreationInput {
            engine_gid: Some("g1".into()),
            metadata_present: true,
            manual: vec![
                "udp://input.example:6969/announce".into(),
                "udp://saved.example:6969/announce".into(),
            ],
            is_private: Some(false),
            parsed_torrent: Some(Ok(ParsedTrackerTorrent {
                private: false,
                announce: vec!["udp://native.example:6969/announce".into()],
            })),
        };
        let result = prepare_creation(
            Some(&task),
            Some(&saved),
            &[
                "udp://selected.example:6969/announce".into(),
                "udp://native.example:6969/announce".into(),
                "udp://excluded.example:6969/announce".into(),
            ],
            &input,
        )
        .unwrap();
        assert!(!result.output.is_private);
        assert_eq!(
            result.output.trackers,
            vec![
                "udp://saved.example:6969/announce",
                "udp://input.example:6969/announce",
                "udp://selected.example:6969/announce"
            ]
        );
        let state = result.saved_state.unwrap();
        assert_eq!(state.revision, 3);
        assert_eq!(state.original, vec!["udp://native.example:6969/announce"]);
        assert_eq!(state.managed, vec!["udp://selected.example:6969/announce"]);
        assert!(state.pending.is_some());
    }

    #[test]
    fn prepare_creation_private_never_gains_global_trackers() {
        let task = task("1", "g1", TrackerTaskStatus::Queued);
        let input = PrepareCreationInput {
            engine_gid: Some("g1".into()),
            metadata_present: true,
            manual: vec!["udp://manual.example:6969/announce".into()],
            is_private: None,
            parsed_torrent: Some(Ok(ParsedTrackerTorrent {
                private: true,
                announce: vec!["udp://private-native.example:6969/announce".into()],
            })),
        };
        let result = prepare_creation(
            Some(&task),
            None,
            &["udp://selected.example:6969/announce".into()],
            &input,
        )
        .unwrap();
        assert!(result.output.is_private);
        assert!(result.output.trackers.is_empty());
        let state = result.saved_state.unwrap();
        assert_eq!(state.is_private, Some(true));
        assert!(state.managed.is_empty());
    }

    #[test]
    fn prepare_creation_unknown_magnet_keeps_manual_only() {
        let input = PrepareCreationInput {
            engine_gid: None,
            metadata_present: false,
            manual: vec!["udp://manual.example:6969/announce".into()],
            is_private: None,
            parsed_torrent: None,
        };
        let result = prepare_creation(
            None,
            None,
            &["udp://selected.example:6969/announce".into()],
            &input,
        )
        .unwrap();
        assert_eq!(result.output.trackers, vec!["udp://manual.example:6969/announce"]);
        assert!(!result.output.is_private);
        assert!(result.saved_state.is_none());
    }

    #[test]
    fn build_plan_protects_private_and_computes_fingerprint() {
        let task = task("1", "g1", TrackerTaskStatus::Downloading);
        let mut state = ownership("g1");
        state.manual = Vec::new();
        state.managed = Vec::new();
        let effective = vec![
            "udp://native.example:6969/announce".to_string(),
            "udp://stale.example:6969/announce".to_string(),
        ];
        let (plan, next, after) = build_plan(
            "1",
            &task,
            "g1",
            &state,
            &effective,
            &[
                "udp://selected.example:6969/announce".into(),
                "udp://native.example:6969/announce".into(),
            ],
        )
        .unwrap();
        assert_eq!(plan.fingerprint.len(), 64);
        assert_eq!(plan.added, vec!["udp://selected.example:6969/announce"]);
        assert_eq!(plan.removed, vec!["udp://stale.example:6969/announce"]);
        assert!(plan.requires_pause);
        assert!(!plan.protected);
        assert_eq!(next.revision, 2);
        assert_eq!(
            after,
            vec![
                "udp://native.example:6969/announce",
                "udp://selected.example:6969/announce"
            ]
        );
        let mut private_state = state.clone();
        private_state.is_private = Some(true);
        let (private_plan, private_next, private_after) =
            build_plan("1", &task, "g1", &private_state, &effective, &["udp://selected.example:6969/announce".into()]).unwrap();
        assert!(private_plan.protected);
        assert!(private_next.managed.is_empty());
        assert!(private_after.iter().all(|url| url == "udp://native.example:6969/announce"));
        let mut pending_state = state.clone();
        pending_state.pending = Some(TaskTrackerPending {
            before: Vec::new(),
            after: Vec::new(),
            next: ownership("g1").ownership(),
            resume_required: false,
        });
        assert!(build_plan("1", &task, "g1", &pending_state, &effective, &[]).is_err());
    }

    #[test]
    fn edit_retires_removed_managed_to_excluded_and_rejects_bad_urls() {
        let state = ownership("g1");
        let effective = vec![
            "udp://native.example:6969/announce".to_string(),
            "udp://manual.example:6969/announce".to_string(),
            "udp://managed.example:6969/announce".to_string(),
        ];
        let (next, after) = edit_task_trackers(
            &state,
            &effective,
            &[
                "udp://manual.example:6969/announce".into(),
                "udp://excluded.example:6969/announce".into(),
            ],
        )
        .unwrap();
        assert_eq!(next.excluded, vec!["udp://managed.example:6969/announce"]);
        assert_eq!(next.managed, Vec::<String>::new());
        assert_eq!(
            next.manual,
            vec![
                "udp://manual.example:6969/announce",
                "udp://excluded.example:6969/announce"
            ]
        );
        assert_eq!(
            after,
            vec![
                "udp://manual.example:6969/announce",
                "udp://excluded.example:6969/announce",
                "udp://native.example:6969/announce"
            ]
        );
        assert!(edit_task_trackers(&state, &effective, &["ftp://x".into()]).is_err());
        assert!(edit_task_trackers(&state, &effective, &["udp://a, b".into()]).is_err());
        // 重新加入被排除项会成为 manual。
        let mut excluded_state = state.clone();
        excluded_state.excluded = vec!["udp://re.example:6969/announce".into()];
        let (re_next, _) = edit_task_trackers(
            &excluded_state,
            &effective,
            &["udp://re.example:6969/announce".into()],
        )
        .unwrap();
        assert_eq!(re_next.manual, vec!["udp://re.example:6969/announce"]);
        assert_eq!(re_next.excluded, vec!["udp://managed.example:6969/announce"]);
    }

    #[test]
    fn reconcile_pending_handles_matching_external_change_and_resume() {
        let task_view = TrackerTaskView {
            status: TrackerTaskStatus::Paused,
            ..task("1", "g1", TrackerTaskStatus::Paused)
        };
        let mut state = ownership("g1");
        state.pending = Some(TaskTrackerPending {
            before: vec!["udp://manual.example:6969/announce".into()],
            after: vec!["udp://managed.example:6969/announce".into()],
            next: TaskTrackerOwnership {
                revision: 5,
                managed: vec!["udp://managed.example:6969/announce".into()],
                manual: Vec::new(),
                ..ownership("g1").ownership()
            },
            resume_required: true,
        });
        let outcome = reconcile_pending(
            &state,
            Some(&task_view),
            Some(TrackerTaskStatus::Paused),
            Some(&["udp://managed.example:6969/announce".to_string()]),
            None,
        )
        .unwrap()
        .unwrap();
        assert!(outcome.resume);
        assert_eq!(outcome.state.revision, 5);
        assert!(outcome.state.pending.is_none());
        assert!(outcome.state.manual.is_empty());
        // 外部客户端改了 tracker：保留观测值并放弃托管归属。
        let outcome = reconcile_pending(
            &state,
            Some(&task_view),
            Some(TrackerTaskStatus::Paused),
            Some(&["udp://external.example:6969/announce".to_string()]),
            Some(true),
        )
        .unwrap()
        .unwrap();
        assert!(!outcome.resume);
        assert_eq!(outcome.state.manual, vec!["udp://external.example:6969/announce"]);
        assert!(outcome.state.managed.is_empty());
        assert_eq!(outcome.state.revision, 2);
        // 终止任务不恢复 pending。
        let removed = TrackerTaskView {
            status: TrackerTaskStatus::Removed,
            ..task("1", "g1", TrackerTaskStatus::Removed)
        };
        assert!(reconcile_pending(&state, Some(&removed), Some(TrackerTaskStatus::Removed), Some(&[]), None)
            .unwrap()
            .is_none());
    }
}
