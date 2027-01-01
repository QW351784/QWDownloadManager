//! 逐行移植自 Motrix `src/core/torrent/magnet-selection-timeout.ts`（2.7.3，MIT License，
//! Copyright (c) 2018-present Dr_rOot）。
//!
//! 宿主侧倒计时：开启磁力文件选择与自动下载时，若用户在超时前没有选择文件，
//! 到期后自动按全部文件索引启动 BT 下载。Rust 侧把 EventBus/SelectionTimer/Notify
//! 抽象为可测试的调度策略与计划输出，由宿主（QW 现有任务执行器/Flutter 设置）驱动。

use crate::engines::motrix::types::{
    DownloadTask, TaskInstancePhase, TaskKind, TaskStatus,
};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MagnetSelectionSettings {
    pub magnet_file_selection: bool,
    pub magnet_file_selection_auto_download: bool,
    pub magnet_file_selection_timeout_seconds: i64,
}

impl Default for MagnetSelectionSettings {
    fn default() -> Self {
        Self {
            magnet_file_selection: false,
            magnet_file_selection_auto_download: false,
            magnet_file_selection_timeout_seconds: 60,
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MagnetSelectionFile {
    #[serde(default)]
    pub index: usize,
    #[serde(default)]
    pub path: String,
    #[serde(default)]
    pub size: u64,
    #[serde(default)]
    pub extension: String,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MagnetSelectionMeta {
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub info_hash: String,
    #[serde(default)]
    pub total_size: u64,
    #[serde(default)]
    pub files: Vec<MagnetSelectionFile>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MagnetFileSelectionPayload {
    #[serde(default)]
    pub task_id: String,
    #[serde(default)]
    pub magnet_uri: String,
    #[serde(default)]
    pub torrent_base64: String,
    #[serde(default)]
    pub save_dir: String,
    #[serde(default)]
    pub meta: MagnetSelectionMeta,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MagnetSelectionCreateRequest {
    #[serde(rename = "type")]
    pub task_type: String,
    pub torrent_base64: String,
    pub selected_files: Vec<usize>,
    pub save_dir: String,
    pub display_name: Option<String>,
    pub existing_task_id: String,
}

/// 上游 `readyAt`：优先取磁力元数据实例持久化的 `fileSelectionReadyAt`，兼容旧任务 updatedAt。
pub fn selection_ready_at(task: &DownloadTask) -> i64 {
    task.instances
        .iter()
        .find(|instance| instance.phase == TaskInstancePhase::MagnetMetadataResolution)
        .and_then(|instance| instance.payload.get("fileSelectionReadyAt"))
        .and_then(|value| {
            value
                .as_i64()
                .or_else(|| value.as_f64().map(|v| v as i64))
        })
        .unwrap_or(task.updated_at)
}

fn media_selection_phase(task: &DownloadTask) -> bool {
    matches!(task.kind, TaskKind::Hls | TaskKind::Mux)
        || task.instances.iter().any(|instance| {
            instance
                .payload
                .get("mediaSelectionPhase")
                .is_some_and(|value| !value.is_null())
        })
}

/// 上游 `delay`：不满足条件返回 None，否则返回相对 now 的毫秒延迟（可能为负数）。
pub fn selection_delay_ms(
    task: &DownloadTask,
    settings: &MagnetSelectionSettings,
    engine_ready: bool,
    now_ms: i64,
) -> Option<i64> {
    if !settings.magnet_file_selection
        || !settings.magnet_file_selection_auto_download
        || !engine_ready
        || media_selection_phase(task)
        || task.status != TaskStatus::MetadataReady
    {
        return None;
    }
    Some(
        selection_ready_at(task)
            + settings.magnet_file_selection_timeout_seconds * 1000
            - now_ms,
    )
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MagnetSelectionTimeoutPlan {
    pub task_id: String,
    pub ready_at: i64,
    pub due_at: i64,
    pub delay_ms: i64,
}

/// 上游 `MagnetSelectionTimeout` 的状态机部分：attempted/running/stopped 与刷新计算。
#[derive(Clone, Debug, Default)]
pub struct MagnetSelectionTimeoutScheduler {
    attempted: BTreeMap<String, i64>,
    running: BTreeSet<String>,
    stopped: bool,
}

impl MagnetSelectionTimeoutScheduler {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn stop(&mut self) {
        self.stopped = true;
    }

    pub fn is_stopped(&self) -> bool {
        self.stopped
    }

    /// 上游 `refresh`：清理失效 attempted，找出最早到期的候选任务。
    pub fn next_plan(
        &mut self,
        tasks: &[DownloadTask],
        settings: &MagnetSelectionSettings,
        engine_ready: bool,
        now_ms: i64,
    ) -> Option<MagnetSelectionTimeoutPlan> {
        if self.stopped {
            return None;
        }
        if !settings.magnet_file_selection
            || !settings.magnet_file_selection_auto_download
            || !engine_ready
        {
            return None;
        }

        self.attempted.retain(|id, timestamp| {
            tasks.iter().any(|task| {
                task.id == *id
                    && task.status == TaskStatus::MetadataReady
                    && selection_ready_at(task) == *timestamp
            })
        });

        let mut next: Option<(String, i64, i64)> = None;
        for task in tasks {
            if self.running.contains(&task.id) {
                continue;
            }
            let ready = selection_ready_at(task);
            if self.attempted.get(&task.id) == Some(&ready) {
                continue;
            }
            if let Some(delay) =
                selection_delay_ms(task, settings, engine_ready, now_ms)
            {
                if next.as_ref().is_none_or(|(_, _, best)| delay < *best) {
                    next = Some((task.id.clone(), ready, delay));
                }
            }
        }

        next.map(|(task_id, ready_at, delay_ms)| MagnetSelectionTimeoutPlan {
            task_id,
            ready_at,
            due_at: now_ms + delay_ms,
            delay_ms,
        })
    }

    /// 上游 `eligibleTask` 的等价检查：到点且任务仍未改变状态/截止时间。
    pub fn is_eligible(
        &self,
        task_id: &str,
        ready_at: i64,
        tasks: &[DownloadTask],
        settings: &MagnetSelectionSettings,
        engine_ready: bool,
        now_ms: i64,
    ) -> bool {
        if self.stopped {
            return false;
        }
        let Some(task) = tasks.iter().find(|task| task.id == task_id) else {
            return false;
        };
        if selection_ready_at(task) != ready_at {
            return false;
        }
        selection_delay_ms(task, settings, engine_ready, now_ms)
            .is_some_and(|delay| delay <= 0)
    }

    pub fn begin_attempt(&mut self, task_id: &str) {
        self.running.insert(task_id.to_string());
    }

    pub fn finish_attempt(&mut self, task_id: &str) {
        self.running.remove(task_id);
    }

    pub fn mark_attempted(&mut self, task_id: &str, ready_at: i64) {
        self.attempted.insert(task_id.to_string(), ready_at);
    }

    pub fn attempted_at(&self, task_id: &str) -> Option<i64> {
        self.attempted.get(task_id).copied()
    }

    pub fn is_running(&self, task_id: &str) -> bool {
        self.running.contains(task_id)
    }
}

/// 上游 `advance` 中的创建请求：全部文件索引，复用原任务 ID。
pub fn build_selection_create_request(
    selection: &MagnetFileSelectionPayload,
) -> MagnetSelectionCreateRequest {
    MagnetSelectionCreateRequest {
        task_type: "bt".into(),
        torrent_base64: selection.torrent_base64.clone(),
        selected_files: selection.meta.files.iter().map(|file| file.index).collect(),
        save_dir: selection.save_dir.clone(),
        display_name: if selection.meta.name.is_empty() {
            None
        } else {
            Some(selection.meta.name.clone())
        },
        existing_task_id: selection.task_id.clone(),
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum MagnetSelectionOutcome {
    Started { task_id: String, download_task_id: String },
    Failed { task_id: String },
}

impl MagnetSelectionOutcome {
    pub fn severity(&self) -> &'static str {
        match self {
            Self::Started { .. } => "info",
            Self::Failed { .. } => "warning",
        }
    }

    pub fn title_key(&self) -> &'static str {
        match self {
            Self::Started { .. } => "task.add.selectionTimeout.started",
            Self::Failed { .. } => "task.add.selectionTimeout.failed",
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engines::motrix::types::{TaskInstance, TaskType, TransitionPhase};
    use serde_json::json;

    fn selection() -> MagnetFileSelectionPayload {
        MagnetFileSelectionPayload {
            task_id: "magnet-1".into(),
            magnet_uri: format!("magnet:?xt=urn:btih:{}", "a".repeat(40)),
            torrent_base64: "dG9ycmVudA==".into(),
            save_dir: "/downloads".into(),
            meta: MagnetSelectionMeta {
                name: "demo".into(),
                info_hash: "a".repeat(40),
                total_size: 30,
                files: vec![
                    MagnetSelectionFile { index: 0, path: "demo/a".into(), size: 10, extension: String::new() },
                    MagnetSelectionFile { index: 2, path: "demo/b".into(), size: 20, extension: String::new() },
                ],
            },
        }
    }

    fn ready_task(now: i64) -> DownloadTask {
        DownloadTask {
            id: "magnet-1".into(),
            name: "demo".into(),
            task_type: TaskType::Magnet,
            status: TaskStatus::MetadataReady,
            updated_at: now,
            ..Default::default()
        }
    }

    fn settings() -> MagnetSelectionSettings {
        MagnetSelectionSettings {
            magnet_file_selection: true,
            magnet_file_selection_auto_download: true,
            magnet_file_selection_timeout_seconds: 60,
        }
    }

    #[test]
    fn starts_all_files_once_at_deadline_without_renderer() {
        let mut scheduler = MagnetSelectionTimeoutScheduler::new();
        let tasks = vec![ready_task(1_000_000)];
        let plan = scheduler
            .next_plan(&tasks, &settings(), true, 1_000_000)
            .unwrap();
        assert_eq!(plan.delay_ms, 60_000);
        assert!(scheduler.next_plan(&tasks, &settings(), true, 1_059_999).is_some());
        // 到期后 mark attempted，后续不再重复创建。
        scheduler.mark_attempted("magnet-1", 1_000_000);
        assert!(scheduler.next_plan(&tasks, &settings(), true, 1_060_000).is_none());
        let request = build_selection_create_request(&selection());
        assert_eq!(request.task_type, "bt");
        assert_eq!(request.selected_files, vec![0, 2]);
        assert_eq!(request.existing_task_id, "magnet-1");
        assert_eq!(request.display_name.as_deref(), Some("demo"));
    }

    #[test]
    fn does_nothing_with_settings_disabled() {
        let mut scheduler = MagnetSelectionTimeoutScheduler::new();
        let tasks = vec![ready_task(1_000_000)];
        let mut s = settings();
        s.magnet_file_selection = false;
        assert!(scheduler.next_plan(&tasks, &s, true, 1_000_000).is_none());
        let mut s = settings();
        s.magnet_file_selection_auto_download = false;
        assert!(scheduler.next_plan(&tasks, &s, true, 1_000_000).is_none());
        assert!(scheduler.next_plan(&tasks, &settings(), false, 1_000_000).is_none());
    }

    #[test]
    fn countdown_starts_when_metadata_becomes_ready() {
        let mut scheduler = MagnetSelectionTimeoutScheduler::new();
        let mut task = ready_task(500_000);
        task.status = TaskStatus::FetchingMetadata;
        assert!(scheduler.next_plan(&[task.clone()], &settings(), true, 600_000).is_none());
        task.status = TaskStatus::MetadataReady;
        task.updated_at = 600_000;
        let plan = scheduler
            .next_plan(&[task], &settings(), true, 600_000)
            .unwrap();
        assert_eq!(plan.due_at, 660_000);
    }

    #[test]
    fn preserves_elapsed_wait_on_restore_even_if_task_timestamp_changes() {
        let mut task = ready_task(950_000);
        task.instances = vec![TaskInstance {
            instance_id: "metadata-1".into(),
            motrix_id: "magnet-1".into(),
            phase: TaskInstancePhase::MagnetMetadataResolution,
            payload: [("fileSelectionReadyAt".to_string(), json!(950_000))]
                .into_iter()
                .collect(),
            transition_phase: TransitionPhase::Idle,
            ..Default::default()
        }];
        let mut scheduler = MagnetSelectionTimeoutScheduler::new();
        let plan = scheduler
            .next_plan(&[task], &settings(), true, 1_000_000)
            .unwrap();
        assert_eq!(plan.delay_ms, 10_000);
    }

    #[test]
    fn rechecks_ineligibility_after_settings_change() {
        let mut scheduler = MagnetSelectionTimeoutScheduler::new();
        let tasks = vec![ready_task(1_000_000)];
        let mut s = settings();
        s.magnet_file_selection_auto_download = false;
        assert!(!scheduler.is_eligible(
            "magnet-1",
            1_000_000,
            &tasks,
            &s,
            true,
            1_060_000
        ));
        assert!(scheduler.is_eligible(
            "magnet-1",
            1_000_000,
            &tasks,
            &settings(),
            true,
            1_060_000
        ));
        let mut changed = tasks.clone();
        changed[0].updated_at = 1_000_001;
        assert!(!scheduler.is_eligible(
            "magnet-1",
            1_000_000,
            &changed,
            &settings(),
            true,
            1_060_000
        ));
    }

    #[test]
    fn outcome_metadata_matches_notification_contract() {
        let started = MagnetSelectionOutcome::Started {
            task_id: "magnet-1".into(),
            download_task_id: "magnet-1".into(),
        };
        assert_eq!(started.severity(), "info");
        assert!(started.title_key().ends_with(".started"));
        assert_eq!(MagnetSelectionOutcome::Failed { task_id: "x".into() }.severity(), "warning");
    }
}
