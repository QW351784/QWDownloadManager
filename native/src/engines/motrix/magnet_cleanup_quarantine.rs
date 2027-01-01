//! 逐行移植自 Motrix `src/core/torrent/magnet-cleanup-quarantine.ts`
//! （MIT License，Copyright (c) 2018-present Dr_rOot）。
//!
//! 目标：在 SQLite 任务行 `payload` 中记录磁力元数据清理隔离、隐藏墓碑、
//! 清理产物路径与崩溃恢复图；并严格校验恢复图结构，避免把损坏数据当成恢复依据。
//! Rust 侧以 `serde_json::Value` 适配上游 TaskWithInstancesAndFiles 行结构。

use crate::engines::motrix::types::TaskInstancePhase;
use serde_json::{Map, Value};
use std::collections::BTreeMap;

pub const MAGNET_CLEANUP_QUARANTINED_PAYLOAD_KEY: &str = "cleanupQuarantined";
pub const MAGNET_CLEANUP_TOMBSTONE_HIDDEN_PAYLOAD_KEY: &str = "cleanupTombstoneHidden";
pub const MAGNET_CLEANUP_ARTIFACT_PATHS_PAYLOAD_KEY: &str = "cleanupArtifactPaths";
pub const MAGNET_CLEANUP_RESTORE_GRAPH_PAYLOAD_KEY: &str = "cleanupRestoreGraph";

/// 上游 `isMagnetCleanupQuarantined`：仅对 `magnet_metadata_resolution` 实例生效。
pub fn is_magnet_cleanup_quarantined(
    phase: TaskInstancePhase,
    payload: &BTreeMap<String, Value>,
) -> bool {
    phase == TaskInstancePhase::MagnetMetadataResolution
        && payload
            .get(MAGNET_CLEANUP_QUARANTINED_PAYLOAD_KEY)
            .and_then(Value::as_bool)
            == Some(true)
}

/// 上游 `isMagnetCleanupTombstoneHidden`：与清理隔离相互独立，表示用户删除隐藏墓碑。
pub fn is_magnet_cleanup_tombstone_hidden(
    phase: TaskInstancePhase,
    payload: &BTreeMap<String, Value>,
) -> bool {
    phase == TaskInstancePhase::MagnetMetadataResolution
        && payload
            .get(MAGNET_CLEANUP_TOMBSTONE_HIDDEN_PAYLOAD_KEY)
            .and_then(Value::as_bool)
            == Some(true)
}

pub fn with_magnet_cleanup_quarantined(
    payload: &BTreeMap<String, Value>,
    quarantined: bool,
) -> BTreeMap<String, Value> {
    let mut next = payload.clone();
    next.insert(
        MAGNET_CLEANUP_QUARANTINED_PAYLOAD_KEY.to_string(),
        Value::Bool(quarantined),
    );
    next
}

pub fn with_magnet_cleanup_tombstone_hidden(
    payload: &BTreeMap<String, Value>,
    hidden: bool,
) -> BTreeMap<String, Value> {
    let mut next = payload.clone();
    next.insert(
        MAGNET_CLEANUP_TOMBSTONE_HIDDEN_PAYLOAD_KEY.to_string(),
        Value::Bool(hidden),
    );
    next
}

pub fn with_magnet_cleanup_artifact_paths(
    payload: &BTreeMap<String, Value>,
    artifact_paths: &[String],
) -> BTreeMap<String, Value> {
    let mut next = payload.clone();
    next.insert(
        MAGNET_CLEANUP_ARTIFACT_PATHS_PAYLOAD_KEY.to_string(),
        Value::Array(
            artifact_paths
                .iter()
                .map(|path| Value::String(path.clone()))
                .collect(),
        ),
    );
    next
}

pub fn get_magnet_cleanup_artifact_paths(
    phase: TaskInstancePhase,
    payload: &BTreeMap<String, Value>,
) -> Vec<String> {
    if phase != TaskInstancePhase::MagnetMetadataResolution {
        return Vec::new();
    }
    payload
        .get(MAGNET_CLEANUP_ARTIFACT_PATHS_PAYLOAD_KEY)
        .and_then(Value::as_array)
        .map(|items| {
            items
                .iter()
                .filter_map(|item| item.as_str().map(str::to_string))
                .collect()
        })
        .unwrap_or_default()
}

/// 上游 `withMagnetCleanupRestoreGraph`：把崩溃恢复图写入已持久化实例 payload。
pub fn with_magnet_cleanup_restore_graph(
    payload: &BTreeMap<String, Value>,
    graph: &Value,
) -> BTreeMap<String, Value> {
    let mut next = payload.clone();
    next.insert(
        MAGNET_CLEANUP_RESTORE_GRAPH_PAYLOAD_KEY.to_string(),
        graph.clone(),
    );
    next
}

/// 上游 `getMagnetCleanupRestoreGraph`：只有结构完整且 taskId 匹配的恢复图才会被采用。
pub fn get_magnet_cleanup_restore_graph(
    phase: TaskInstancePhase,
    payload: &BTreeMap<String, Value>,
    task_id: &str,
) -> Option<Value> {
    if phase != TaskInstancePhase::MagnetMetadataResolution {
        return None;
    }
    let value = payload.get(MAGNET_CLEANUP_RESTORE_GRAPH_PAYLOAD_KEY)?;
    if is_task_graph(value, task_id) {
        Some(value.clone())
    } else {
        None
    }
}

fn is_record(value: &Value) -> bool {
    value.is_object()
}

fn is_nullable_string(value: Option<&Value>) -> bool {
    match value {
        Some(Value::Null) => true,
        Some(Value::String(_)) => true,
        _ => false,
    }
}

fn string_tag<'a>(value: &'a Value, key: &str) -> Option<&'a str> {
    value.get(key).and_then(Value::as_str)
}

fn number_present(value: &Value, key: &str) -> bool {
    value.get(key).map(Value::is_number).unwrap_or(false)
}

/// 上游 `isTaskGraph` + `isTaskRow` + `isTaskInstanceRow` + `isTaskFileRow`。
pub fn is_task_graph(value: &Value, task_id: &str) -> bool {
    if !is_record(value) {
        return false;
    }
    let Some(task) = value.get("task") else {
        return false;
    };
    if !is_task_row(task, task_id) {
        return false;
    }
    let Some(instances) = value.get("instances").and_then(Value::as_array) else {
        return false;
    };
    if !instances
        .iter()
        .all(|instance| is_task_instance_row(instance, task_id))
    {
        return false;
    }
    let Some(files) = value.get("files").and_then(Value::as_array) else {
        return false;
    };
    files.iter().all(is_task_file_row)
}

fn is_task_row(value: &Value, task_id: &str) -> bool {
    if !is_record(value) || string_tag(value, "motrixId") != Some(task_id) {
        return false;
    }
    for key in [
        "name",
        "kind",
        "taskType",
        "finalPath",
        "finalName",
        "aggStatus",
        "source",
    ] {
        if string_tag(value, key).is_none() {
            return false;
        }
    }
    for key in [
        "priority",
        "createdAt",
        "updatedAt",
        "totalBytes",
        "downloadedBytes",
        "sizeWhenDone",
        "fileCount",
        "pieceLength",
        "uploadedBytesBaseline",
    ] {
        if !number_present(value, key) {
            return false;
        }
    }
    if !value.get("isPrivate").map(Value::is_boolean).unwrap_or(false) {
        return false;
    }
    for key in [
        "category",
        "tags",
        "torrentMetaPath",
        "infoHash",
        "errorMessage",
        "errorCode",
    ] {
        if !is_nullable_string(value.get(key)) {
            return false;
        }
    }
    if let Some(finished_at) = value.get("finishedAt") {
        if !(finished_at.is_null() || finished_at.is_number()) {
            return false;
        }
    } else {
        return false;
    }
    let Some(trackers) = value.get("trackers").and_then(Value::as_array) else {
        return false;
    };
    if !trackers.iter().all(|tier| {
        tier.as_array()
            .map(|items| items.iter().all(Value::is_string))
            .unwrap_or(false)
    }) {
        return false;
    }
    match value.get("sourceMeta") {
        Some(source_meta) => source_meta.is_null() || is_record(source_meta),
        None => false,
    }
}

fn is_task_instance_row(value: &Value, task_id: &str) -> bool {
    if !is_record(value)
        || string_tag(value, "motrixId") != Some(task_id)
        || string_tag(value, "instanceId").is_none()
    {
        return false;
    }
    match value.get("gid") {
        Some(Value::Null) | Some(Value::String(_)) => {}
        _ => return false,
    }
    for key in ["phase", "status", "diskPath", "transitionPhase"] {
        if string_tag(value, key).is_none() {
            return false;
        }
    }
    for key in [
        "progress",
        "totalBytes",
        "downloadedBytes",
        "uploadedBytes",
        "createdAt",
        "updatedAt",
    ] {
        if !number_present(value, key) {
            return false;
        }
    }
    let Some(uris) = value.get("uris").and_then(Value::as_array) else {
        return false;
    };
    if !uris.iter().all(Value::is_string) {
        return false;
    }
    is_nullable_string(value.get("uriHash"))
        && value.get("payload").map(is_record).unwrap_or(false)
}

fn is_task_file_row(value: &Value) -> bool {
    value.is_object()
        && number_present(value, "fileIndex")
        && value.get("path").map(Value::is_string).unwrap_or(false)
        && number_present(value, "size")
        && value.get("selected").map(Value::is_boolean).unwrap_or(false)
}

/// 仅做 JSON 对象合并辅助，保证 payload 序列化时不会丢失既有键。
pub fn merge_payload(
    base: &BTreeMap<String, Value>,
    patch: Map<String, Value>,
) -> BTreeMap<String, Value> {
    let mut next = base.clone();
    for (key, value) in patch {
        next.insert(key, value);
    }
    next
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn valid_graph(task_id: &str) -> Value {
        json!({
            "task": {
                "motrixId": task_id,
                "name": "demo",
                "kind": "bt",
                "taskType": "magnet",
                "finalPath": "/downloads/demo",
                "finalName": "demo",
                "aggStatus": "fetching_metadata",
                "source": "user",
                "priority": 0,
                "createdAt": 1,
                "updatedAt": 2,
                "totalBytes": 0,
                "downloadedBytes": 0,
                "sizeWhenDone": 0,
                "fileCount": 0,
                "pieceLength": 0,
                "uploadedBytesBaseline": 0,
                "isPrivate": false,
                "category": null,
                "tags": null,
                "torrentMetaPath": null,
                "infoHash": "a".repeat(40),
                "errorMessage": null,
                "errorCode": null,
                "finishedAt": null,
                "trackers": [],
                "sourceMeta": null
            },
            "instances": [{
                "motrixId": task_id,
                "instanceId": "metadata-1",
                "gid": "0123456789abcdef",
                "phase": "magnet_metadata_resolution",
                "status": "fetching_metadata",
                "diskPath": "",
                "transitionPhase": "idle",
                "progress": 0,
                "totalBytes": 0,
                "downloadedBytes": 0,
                "uploadedBytes": 0,
                "createdAt": 1,
                "updatedAt": 2,
                "uris": [],
                "uriHash": null,
                "payload": {}
            }],
            "files": []
        })
    }

    #[test]
    fn quarantine_flags_only_apply_to_metadata_phase() {
        let mut payload = BTreeMap::new();
        payload = with_magnet_cleanup_quarantined(&payload, true);
        assert!(is_magnet_cleanup_quarantined(
            TaskInstancePhase::MagnetMetadataResolution,
            &payload
        ));
        assert!(!is_magnet_cleanup_quarantined(
            TaskInstancePhase::BtDownload,
            &payload
        ));
    }

    #[test]
    fn tombstone_hidden_is_independent_from_quarantine() {
        let payload = with_magnet_cleanup_tombstone_hidden(&BTreeMap::new(), true);
        assert!(is_magnet_cleanup_tombstone_hidden(
            TaskInstancePhase::MagnetMetadataResolution,
            &payload
        ));
        assert!(!is_magnet_cleanup_quarantined(
            TaskInstancePhase::MagnetMetadataResolution,
            &payload
        ));
    }

    #[test]
    fn artifact_paths_filter_non_strings_and_other_phases() {
        let mut payload = BTreeMap::new();
        payload.insert(
            MAGNET_CLEANUP_ARTIFACT_PATHS_PAYLOAD_KEY.into(),
            json!(["/tmp/a", 7, "/tmp/b"]),
        );
        assert_eq!(
            get_magnet_cleanup_artifact_paths(
                TaskInstancePhase::MagnetMetadataResolution,
                &payload
            ),
            vec!["/tmp/a".to_string(), "/tmp/b".to_string()]
        );
        assert!(get_magnet_cleanup_artifact_paths(TaskInstancePhase::BtDownload, &payload).is_empty());
    }

    #[test]
    fn restore_graph_roundtrips_only_when_valid_and_matching() {
        let graph = valid_graph("task-1");
        assert!(is_task_graph(&graph, "task-1"));
        assert!(!is_task_graph(&graph, "task-2"));

        let payload = with_magnet_cleanup_restore_graph(&BTreeMap::new(), &graph);
        assert!(get_magnet_cleanup_restore_graph(
            TaskInstancePhase::MagnetMetadataResolution,
            &payload,
            "task-1"
        )
        .is_some());
        assert!(get_magnet_cleanup_restore_graph(
            TaskInstancePhase::BtDownload,
            &payload,
            "task-1"
        )
        .is_none());
    }

    #[test]
    fn malformed_graph_is_rejected() {
        let mut graph = valid_graph("task-1");
        graph["task"]["isPrivate"] = json!("false");
        assert!(!is_task_graph(&graph, "task-1"));
        let mut graph = valid_graph("task-1");
        graph["instances"][0]["gid"] = json!(12);
        assert!(!is_task_graph(&graph, "task-1"));
        let mut graph = valid_graph("task-1");
        graph["files"] = json!([{ "fileIndex": 0, "path": "x", "size": 1 }]);
        assert!(!is_task_graph(&graph, "task-1"));
    }
}
