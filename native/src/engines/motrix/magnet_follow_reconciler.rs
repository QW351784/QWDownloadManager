//! 逐行移植自 Motrix `src/core/torrent/magnet-follow-reconciler.ts`（2.7.3，MIT License，
//! Copyright (c) 2018-present Dr_rOot）。
//!
//! 直连磁力下载时 aria2 会先完成元数据 GID，并在 `followedBy` 中给出真实 BT 子任务 GID；
//! 必须在常规轮询合并前接力该 GID，否则旧哈希命名任务会错误完成，新 GID 会被重复认领。

use crate::engines::motrix::direct_magnet_identity::{
    build_direct_magnet_identity_patch, extract_resolved_bt_name_from_raw,
    is_magnet_placeholder_name, needs_direct_magnet_identity_resolution,
};
use crate::engines::motrix::types::{
    Aria2RawStatus, Aria2TaskStatus, DownloadTask, TaskStatus,
};
use std::collections::{BTreeMap, BTreeSet};

/// 上游 `isFollowedMagnetMetadata`。
pub fn is_followed_magnet_metadata(raw: &Aria2TaskStatus) -> bool {
    raw.base.status == "complete"
        && raw
            .base
            .followed_by
            .as_ref()
            .is_some_and(|gids| gids.iter().any(|gid| gid != &raw.base.gid))
}

/// 上游 `getFollowedBtGid`。
pub fn get_followed_bt_gid(raw: &Aria2TaskStatus) -> Option<String> {
    if !is_followed_magnet_metadata(raw) {
        return None;
    }
    raw.base
        .followed_by
        .as_ref()?
        .iter()
        .find(|gid| *gid != &raw.base.gid)
        .cloned()
}

/// 便捷重载：直接读取原始 `tellStatus` 结果。
pub fn get_followed_bt_gid_from_raw(raw: &Aria2RawStatus) -> Option<String> {
    get_followed_bt_gid(&Aria2TaskStatus::raw(raw.clone()))
}

/// 上游 `buildReboundMagnetTask`：原地把元数据 GID 任务改绑到真实 BT GID。
pub fn build_rebound_magnet_task(
    existing: &DownloadTask,
    old_gid: &str,
    next_gid: &str,
    followed_raw: Option<&Aria2TaskStatus>,
    now: i64,
) -> DownloadTask {
    let resolved_name = extract_resolved_bt_name_from_raw(followed_raw);
    let should_adopt_identity = resolved_name.as_ref().is_some_and(|name| {
        needs_direct_magnet_identity_resolution(existing)
            || is_magnet_placeholder_name(
                &existing.name,
                existing.info_hash.as_deref(),
                Some(&existing.engine_task_id),
            )
    });
    let identity_patch = if should_adopt_identity {
        resolved_name
            .as_deref()
            .and_then(|name| {
                build_direct_magnet_identity_patch(
                    existing,
                    name,
                    followed_raw.map(|raw| raw.base.dir.as_str()),
                )
            })
    } else {
        None
    };
    let next_disk_path = identity_patch
        .as_ref()
        .map(|patch| patch.disk_path.clone())
        .unwrap_or_else(|| existing.disk_path.clone());

    let instances = existing
        .instances
        .iter()
        .map(|instance| {
            let mut next = instance.clone();
            if next.gid.as_deref() == Some(old_gid) {
                next.gid = Some(next_gid.to_string());
                next.disk_path = next_disk_path.clone();
                if next.status == TaskStatus::Completed {
                    next.status = TaskStatus::Downloading;
                }
                next.updated_at = now;
            }
            next
        })
        .collect();

    let mut rebound = existing.clone();
    rebound.engine_task_id = next_gid.to_string();
    if let Some(patch) = identity_patch {
        rebound.name = patch.name;
        rebound.filename = patch.filename;
        rebound.final_name = patch.final_name;
        rebound.final_path = patch.final_path;
        rebound.disk_path = patch.disk_path;
    } else {
        rebound.disk_path = next_disk_path;
    }
    if let Some(info_hash) = followed_raw
        .map(|raw| raw.base.info_hash.as_deref().unwrap_or(""))
        .filter(|hash| !hash.is_empty())
    {
        rebound.info_hash = Some(info_hash.to_string());
    }
    if existing.status == TaskStatus::Completed {
        rebound.status = TaskStatus::Downloading;
        rebound.finished_at = None;
    }
    rebound.instances = instances;
    rebound.updated_at = now;
    rebound
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct MagnetFollowReconcileResult {
    pub skipped_gids: BTreeSet<String>,
    pub dirty: bool,
    /// 需由宿主持久化并写回任务管理器的改绑任务。
    pub rebound_tasks: Vec<DownloadTask>,
    /// 已处理完毕、应移出轮询并清理引擎历史的旧元数据 GID。
    pub retired_gids: Vec<String>,
}

/// 上游 `reconcileFollowedMagnetTasks` 的纯逻辑形态：把宿主 persist/taskManager 写回
/// 抽象为返回值，由调用方按序持久化 `rebound_tasks` 并执行 `retired_gids` 清理。
pub fn reconcile_followed_magnet_tasks(
    raw_tasks: &[Aria2TaskStatus],
    existing_tasks: &[DownloadTask],
    retired_gids: &BTreeSet<String>,
    lookup_followed: impl Fn(&str) -> Option<Aria2TaskStatus>,
    now: i64,
) -> MagnetFollowReconcileResult {
    let mut result = MagnetFollowReconcileResult::default();
    let raw_by_gid: BTreeMap<&str, &Aria2TaskStatus> = raw_tasks
        .iter()
        .map(|raw| (raw.base.gid.as_str(), raw))
        .collect();

    for raw in raw_tasks {
        let Some(next_gid) = get_followed_bt_gid(raw) else {
            continue;
        };
        if retired_gids.contains(&raw.base.gid) {
            result.skipped_gids.insert(raw.base.gid.clone());
            continue;
        }

        result.skipped_gids.insert(raw.base.gid.clone());
        let existing = existing_tasks
            .iter()
            .find(|task| task.engine_task_id == raw.base.gid);
        if let Some(existing) = existing {
            let next_owner = existing_tasks
                .iter()
                .find(|task| task.engine_task_id == next_gid && task.id != existing.id);
            if next_owner.is_none() {
                let followed_raw = raw_by_gid
                    .get(next_gid.as_str())
                    .map(|raw| (*raw).clone())
                    .or_else(|| lookup_followed(&next_gid));
                let rebound = build_rebound_magnet_task(
                    existing,
                    &raw.base.gid,
                    &next_gid,
                    followed_raw.as_ref(),
                    now,
                );
                result.dirty = true;
                result.rebound_tasks.push(rebound);
            }
        }
        result.retired_gids.push(raw.base.gid.clone());
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engines::motrix::types::{
        Aria2BtInfoName, Aria2RawBtInfo, TaskInstance, TaskInstancePhase, TaskKind, TaskType,
        TransitionPhase,
    };

    fn raw_complete_with_follow(gid: &str, next: Option<&str>) -> Aria2TaskStatus {
        Aria2TaskStatus::raw(Aria2RawStatus {
            gid: gid.into(),
            status: "complete".into(),
            followed_by: next.map(|gid| vec![gid.to_string()]),
            ..Default::default()
        })
    }

    fn magnet_task(id: &str, gid: &str) -> DownloadTask {
        DownloadTask {
            id: id.into(),
            engine_task_id: gid.into(),
            name: "a".repeat(40),
            kind: TaskKind::Bt,
            task_type: TaskType::Magnet,
            status: TaskStatus::Completed,
            save_dir: "/downloads".into(),
            final_path: "/downloads".into(),
            finished_at: Some(100),
            info_hash: Some("a".repeat(40)),
            instances: vec![TaskInstance {
                instance_id: "metadata-1".into(),
                motrix_id: id.into(),
                gid: Some(gid.into()),
                phase: TaskInstancePhase::MagnetMetadataResolution,
                status: TaskStatus::Completed,
                transition_phase: TransitionPhase::Idle,
                ..Default::default()
            }],
            ..Default::default()
        }
    }

    #[test]
    fn detects_followed_metadata_and_ignores_self_gid() {
        assert!(is_followed_magnet_metadata(&raw_complete_with_follow(
            "old",
            Some("new")
        )));
        assert!(!is_followed_magnet_metadata(&raw_complete_with_follow(
            "old",
            Some("old")
        )));
        assert!(!is_followed_magnet_metadata(&raw_complete_with_follow(
            "old", None
        )));
        let mut raw = raw_complete_with_follow("old", None);
        raw.base.status = "active".into();
        raw.base.followed_by = Some(vec!["new".into()]);
        assert_eq!(get_followed_bt_gid(&raw), None);
        assert_eq!(
            get_followed_bt_gid(&raw_complete_with_follow("old", Some("new"))),
            Some("new".into())
        );
    }

    #[test]
    fn rebind_adopts_identity_and_resets_completed_state() {
        let existing = magnet_task("task-1", "old");
        let mut followed = Aria2TaskStatus::raw(Aria2RawStatus {
            gid: "new".into(),
            status: "active".into(),
            dir: "/downloads".into(),
            info_hash: Some("b".repeat(40)),
            bittorrent: Some(Aria2RawBtInfo {
                mode: "multi".into(),
                info: Aria2BtInfoName { name: "ubuntu.iso".into() },
                ..Default::default()
            }),
            ..Default::default()
        });
        followed.file_metadata = None;
        let rebound = build_rebound_magnet_task(
            &existing,
            "old",
            "new",
            Some(&followed),
            500,
        );
        assert_eq!(rebound.engine_task_id, "new");
        assert_eq!(rebound.name, "ubuntu.iso");
        assert_eq!(
            rebound.final_path,
            std::path::Path::new("/downloads")
                .join("ubuntu.iso")
                .to_string_lossy()
        );
        assert_eq!(rebound.status, TaskStatus::Downloading);
        assert_eq!(rebound.finished_at, None);
        assert_eq!(rebound.instances[0].gid.as_deref(), Some("new"));
        assert_eq!(rebound.instances[0].status, TaskStatus::Downloading);
        assert_eq!(rebound.updated_at, 500);
    }

    #[test]
    fn reconcile_skips_retired_and_preserves_other_owner() {
        let raw = vec![raw_complete_with_follow("old", Some("new"))];
        let existing = vec![magnet_task("task-1", "old")];
        let mut retired = BTreeSet::new();
        retired.insert("old".to_string());
        let skipped = reconcile_followed_magnet_tasks(
            &raw,
            &existing,
            &retired,
            |_| None,
            1,
        );
        assert!(skipped.skipped_gids.contains("old"));
        assert!(skipped.rebound_tasks.is_empty());
        assert!(skipped.retired_gids.is_empty());

        let mut other_owner = magnet_task("task-2", "new");
        other_owner.id = "task-2".into();
        let result = reconcile_followed_magnet_tasks(
            &raw,
            &[magnet_task("task-1", "old"), other_owner],
            &BTreeSet::new(),
            |_| None,
            1,
        );
        assert!(result.skipped_gids.contains("old"));
        assert!(result.rebound_tasks.is_empty());
        assert_eq!(result.retired_gids, vec!["old".to_string()]);
    }
}
