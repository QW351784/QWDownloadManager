//! Motrix（<https://github.com/agalwood/Motrix>，v2.7.3，MIT License）aria2 引擎数据模型。
//!
//! 逐行对应上游 `src/core/engine/aria2/types.ts`、`src/shared/types/task.ts`、
//! `src/shared/types/peer.ts`、`src/shared/types/stats.ts` 与 `src/shared/errors.ts`
//! 中与引擎适配层相关的类型；上游 Copyright (c) 2018-present Dr_rOot，MIT License。

use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::BTreeMap;

// ─── aria2 RPC raw response types ──────────────────────────────

/// aria2 `tellStatus` 原始响应；aria2 JSON-RPC 的数值字段均为字符串。
#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct Aria2RawStatus {
    #[serde(default)]
    pub gid: String,
    /// `active` / `waiting` / `paused` / `error` / `complete` / `removed`。
    #[serde(default)]
    pub status: String,
    #[serde(default)]
    pub total_length: String,
    #[serde(default)]
    pub completed_length: String,
    #[serde(default)]
    pub upload_length: String,
    #[serde(default)]
    pub download_speed: String,
    #[serde(default)]
    pub upload_speed: String,
    #[serde(default)]
    pub connections: String,
    #[serde(default)]
    pub num_seeders: String,
    #[serde(default)]
    pub seeder: String,
    #[serde(default)]
    pub piece_length: String,
    #[serde(default)]
    pub num_pieces: String,
    #[serde(default)]
    pub dir: String,
    #[serde(default)]
    pub files: Option<Vec<Aria2RawFile>>,
    #[serde(default)]
    pub bittorrent: Option<Aria2RawBtInfo>,
    #[serde(default)]
    pub info_hash: Option<String>,
    #[serde(default)]
    pub error_code: Option<String>,
    #[serde(default)]
    pub error_message: Option<String>,
    #[serde(default)]
    pub followed_by: Option<Vec<String>>,
    #[serde(default)]
    pub following: Option<String>,
    #[serde(default)]
    pub belongs_to: Option<String>,
}

/// `files[i]` 条目；`index` 为 aria2 的 1 基序号，`selected` 为 `"true"` / `"false"`。
#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct Aria2RawFile {
    #[serde(default)]
    pub index: String,
    #[serde(default)]
    pub path: String,
    #[serde(default)]
    pub length: String,
    #[serde(default)]
    pub completed_length: String,
    #[serde(default)]
    pub selected: String,
    #[serde(default)]
    pub uris: Vec<Aria2RawUri>,
}

/// 文件派生身份与选择状态；不包含逐文件进度。
#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct Aria2FileMetadata {
    #[serde(default)]
    pub first_file: Option<Aria2FileFirst>,
    #[serde(default)]
    pub file_count: usize,
    #[serde(default)]
    pub uris: Vec<String>,
    #[serde(default)]
    pub selected_files: Vec<usize>,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct Aria2FileFirst {
    #[serde(default)]
    pub path: String,
    #[serde(default)]
    pub uris: Vec<Aria2RawUri>,
}

/// 列表轮询响应：携带缓存的 `fileMetadata`，不伪造空的 `files` 数组。
#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct Aria2PolledStatus {
    #[serde(flatten)]
    pub base: Aria2RawStatus,
    pub file_metadata: Aria2FileMetadata,
}

/// `Aria2RawStatus | Aria2PolledStatus` 的统一宿主形态。
#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct Aria2TaskStatus {
    #[serde(flatten)]
    pub base: Aria2RawStatus,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub file_metadata: Option<Aria2FileMetadata>,
}

impl Aria2TaskStatus {
    pub fn raw(base: Aria2RawStatus) -> Self {
        Self {
            base,
            file_metadata: None,
        }
    }

    pub fn polled(polled: Aria2PolledStatus) -> Self {
        Self {
            base: polled.base,
            file_metadata: Some(polled.file_metadata),
        }
    }

    /// 上游 `firstFile(raw)`：`fileMetadata` 优先，否则取 `files[0]`。
    pub fn first_file(&self) -> Option<Aria2FileFirst> {
        if let Some(meta) = &self.file_metadata {
            return meta.first_file.clone();
        }
        self.base.files.as_ref().and_then(|files| {
            files.first().map(|file| Aria2FileFirst {
                path: file.path.clone(),
                uris: file.uris.clone(),
            })
        })
    }
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct Aria2RawUri {
    #[serde(default)]
    pub uri: String,
    #[serde(default)]
    pub status: String,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct Aria2RawBtInfo {
    #[serde(default)]
    pub announce_list: Vec<Vec<String>>,
    #[serde(default)]
    pub comment: Option<String>,
    #[serde(default)]
    pub creation_date: Option<String>,
    /// `single` / `multi`。
    #[serde(default)]
    pub mode: String,
    #[serde(default)]
    pub info: Aria2BtInfoName,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct Aria2BtInfoName {
    #[serde(default)]
    pub name: String,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct Aria2RawPeer {
    #[serde(default)]
    pub ip: String,
    #[serde(default)]
    pub port: String,
    #[serde(default)]
    pub peer_id: String,
    #[serde(default)]
    pub bitfield: String,
    #[serde(default)]
    pub am_choking: String,
    #[serde(default)]
    pub peer_choking: String,
    #[serde(default)]
    pub seeder: String,
    #[serde(default)]
    pub download_speed: String,
    #[serde(default)]
    pub upload_speed: String,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct Aria2RawGlobalStat {
    #[serde(default)]
    pub download_speed: String,
    #[serde(default)]
    pub upload_speed: String,
    #[serde(default)]
    pub num_active: String,
    #[serde(default)]
    pub num_waiting: String,
    #[serde(default)]
    pub num_stopped: String,
    #[serde(default)]
    pub num_stopped_total: String,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct Aria2Version {
    #[serde(default)]
    pub version: String,
    #[serde(default)]
    pub enabled_features: Vec<String>,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct Aria2MethodCall {
    pub method: String,
    #[serde(default)]
    pub params: Vec<Value>,
}

// ─── aria2_motrix fork: SQLite3-Persistence RPC types ──────────

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct Aria2HistoryFilter {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub status: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub since: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub until: Option<i64>,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct Aria2HistoryCount {
    #[serde(default)]
    pub count: String,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct Aria2SearchQuery {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub status: Option<Vec<String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub since: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub until: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub info_hash: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub path_like: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub gid_prefix: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub min_size: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_size: Option<i64>,
}

/// `bt-save-metadata-file` / `local-metadata-file` / `source-uri` /
/// `serialized-text` / `synthesized-magnet`。
#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "kebab-case")]
pub enum Aria2RequeueStrategy {
    BtSaveMetadataFile,
    LocalMetadataFile,
    SourceUri,
    SerializedText,
    SynthesizedMagnet,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct Aria2CheckpointStatus {
    #[serde(default)]
    pub exists: String,
    #[serde(default)]
    pub store: String,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct Aria2RequeueResult {
    #[serde(default)]
    pub gid: String,
    #[serde(default)]
    pub strategy: Option<Aria2RequeueStrategy>,
}

// ─── Engine-neutral task domain types (Motrix shared types) ───

#[derive(Clone, Copy, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum TaskStatus {
    Queued,
    FetchingMetadata,
    MetadataReady,
    Downloading,
    Finalizing,
    Seeding,
    Paused,
    Completed,
    Error,
    #[default]
    Removed,
}

impl TaskStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Queued => "queued",
            Self::FetchingMetadata => "fetching_metadata",
            Self::MetadataReady => "metadata_ready",
            Self::Downloading => "downloading",
            Self::Finalizing => "finalizing",
            Self::Seeding => "seeding",
            Self::Paused => "paused",
            Self::Completed => "completed",
            Self::Error => "error",
            Self::Removed => "removed",
        }
    }
}

#[derive(Clone, Copy, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum TaskType {
    #[default]
    Http,
    Ftp,
    Bt,
    Magnet,
    Metalink,
}

#[derive(Clone, Copy, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum TransitionPhase {
    #[default]
    Idle,
    Renaming,
    Reseeding,
}

#[derive(Clone, Copy, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum TaskKind {
    #[default]
    Direct,
    Bt,
    Hls,
    Mux,
}

#[derive(Clone, Copy, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum TaskInstancePhase {
    #[default]
    HttpDownload,
    BtDownload,
    MagnetMetadataResolution,
    HlsSegment,
    HlsSubtitle,
    HlsAudio,
    FfmpegMux,
}

/// 上游 `DownloadErrorCode` 的完整枚举（`src/shared/errors.ts`）。
#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub enum DownloadErrorCode {
    #[serde(rename = "DL_UNKNOWN")]
    Unknown,
    #[serde(rename = "DL_NOT_FOUND")]
    NotFound,
    #[serde(rename = "DL_UNAUTHORIZED")]
    Unauthorized,
    #[serde(rename = "DL_NETWORK_ERROR")]
    NetworkError,
    #[serde(rename = "DL_TIMEOUT")]
    Timeout,
    #[serde(rename = "DL_DISK_FULL")]
    DiskFull,
    #[serde(rename = "DL_FILE_WRITE_ERROR")]
    FileWriteError,
    #[serde(rename = "DL_PATH_TOO_LONG")]
    PathTooLong,
    #[serde(rename = "DL_CHECKSUM_MISMATCH")]
    ChecksumMismatch,
    #[serde(rename = "DL_TOO_MANY_REDIRECTS")]
    TooManyRedirects,
    #[serde(rename = "DL_SERVER_ERROR")]
    ServerError,
    #[serde(rename = "DL_BT_METADATA_FAILED")]
    BtMetadataFailed,
    #[serde(rename = "DL_BT_PORT_BIND_FAILED")]
    BtPortBindFailed,
    #[serde(rename = "DL_BT_TRACKER_ERROR")]
    BtTrackerError,
}

impl DownloadErrorCode {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Unknown => "DL_UNKNOWN",
            Self::NotFound => "DL_NOT_FOUND",
            Self::Unauthorized => "DL_UNAUTHORIZED",
            Self::NetworkError => "DL_NETWORK_ERROR",
            Self::Timeout => "DL_TIMEOUT",
            Self::DiskFull => "DL_DISK_FULL",
            Self::FileWriteError => "DL_FILE_WRITE_ERROR",
            Self::PathTooLong => "DL_PATH_TOO_LONG",
            Self::ChecksumMismatch => "DL_CHECKSUM_MISMATCH",
            Self::TooManyRedirects => "DL_TOO_MANY_REDIRECTS",
            Self::ServerError => "DL_SERVER_ERROR",
            Self::BtMetadataFailed => "DL_BT_METADATA_FAILED",
            Self::BtPortBindFailed => "DL_BT_PORT_BIND_FAILED",
            Self::BtTrackerError => "DL_BT_TRACKER_ERROR",
        }
    }
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct BtExtension {
    pub peers: usize,
    pub seeds: usize,
    pub ratio: f64,
    pub trackers: Vec<String>,
    pub selected_files: Vec<usize>,
    pub peers_in_swarm: usize,
    pub seeds_in_swarm: usize,
    pub announce_list: Vec<Vec<String>>,
    pub comment: Option<String>,
    pub is_private: bool,
    pub magnet_uri: Option<String>,
    pub sequential_download: bool,
}

/// 引擎中立的任务文件模型（0 基索引）。
#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct TaskFile {
    pub index: usize,
    pub path: String,
    pub size: u64,
    pub completed_bytes: u64,
    pub selected: bool,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct TaskPeer {
    pub id: String,
    pub ip: String,
    pub port: u16,
    pub client: Option<String>,
    pub client_version: Option<String>,
    pub progress: f64,
    pub down_speed: u64,
    pub up_speed: u64,
    pub seeder: bool,
    pub am_choking: bool,
    pub peer_choking: bool,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct GlobalStats {
    pub total_download_speed: u64,
    pub total_upload_speed: u64,
    pub active_tasks: u64,
    pub waiting_tasks: u64,
    pub stopped_tasks: u64,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct TaskInstance {
    pub instance_id: String,
    pub motrix_id: String,
    pub gid: Option<String>,
    pub phase: TaskInstancePhase,
    pub status: TaskStatus,
    pub progress: u64,
    pub total_bytes: u64,
    pub downloaded_bytes: u64,
    pub uploaded_bytes: u64,
    pub disk_path: String,
    pub transition_phase: TransitionPhase,
    pub uris: Vec<String>,
    pub uri_hash: Option<String>,
    pub payload: BTreeMap<String, Value>,
    pub created_at: i64,
    pub updated_at: i64,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct TerminalErrorClassification {
    pub error_code: Option<DownloadErrorCode>,
    pub error_detail_key: Option<String>,
    pub error_detail_params: Option<BTreeMap<String, String>>,
}

/// 上游 `DownloadTask` 的引擎适配层形态（保留完整字段语义）。
#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct DownloadTask {
    pub id: String,
    pub engine_task_id: String,
    pub name: String,
    pub kind: TaskKind,
    #[serde(rename = "type")]
    pub task_type: TaskType,
    pub status: TaskStatus,
    pub progress: f64,
    pub total_bytes: u64,
    pub downloaded_bytes: u64,
    pub download_speed: u64,
    pub upload_speed: u64,
    pub eta_seconds: u64,
    pub save_dir: String,
    pub created_at: i64,
    pub updated_at: i64,
    pub finished_at: Option<i64>,
    pub error_message: Option<String>,
    pub uris: Vec<String>,
    pub uploaded_bytes: u64,
    pub uploaded_bytes_baseline: u64,
    pub file_count: usize,
    pub connections: u64,
    pub piece_length: u64,
    pub info_hash: Option<String>,
    pub error_code: Option<DownloadErrorCode>,
    pub error_detail_key: Option<String>,
    pub error_detail_params: Option<BTreeMap<String, String>>,
    pub metadata_progress: u64,
    pub priority: i64,
    pub category: Option<String>,
    pub dl_limit: u64,
    pub ul_limit: u64,
    pub filename: String,
    pub size_when_done: u64,
    pub bt: Option<BtExtension>,
    pub disk_path: String,
    pub final_path: String,
    pub final_name: String,
    pub transition_phase: TransitionPhase,
    pub torrent_meta_path: Option<String>,
    pub source: String,
    #[serde(default)]
    pub source_meta: Option<Value>,
    pub instances: Vec<TaskInstance>,
}

/// 上游 `derivePathsFromRaw` 结果。
#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct DerivedPaths {
    pub disk_path: String,
    pub final_path: String,
    pub final_name: String,
}

// ─── Disk tuning types (src/shared/types/probe.ts / tuning.ts) ─

#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum DiskPlatform {
    Darwin,
    Linux,
    Win32,
    Unknown,
}

#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum DiskType {
    Ssd,
    Hdd,
    Network,
    Removable,
    Unknown,
}

#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum ProbeConfidence {
    High,
    Medium,
    Low,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct DiskProbeResult {
    pub platform: DiskPlatform,
    pub mount_point: String,
    pub fs_type: Option<String>,
    pub disk_type: DiskType,
    pub is_internal: Option<bool>,
    pub is_network_fs: bool,
    pub free_bytes: Option<u64>,
    pub confidence: ProbeConfidence,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct TuningContext {
    pub download_path: String,
    pub total_size_bytes: Option<u64>,
    /// `http` / `bt`。
    pub protocol: String,
    pub is_multi_file: bool,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum FileAllocation {
    None,
    Prealloc,
    Trunc,
    Falloc,
}

impl FileAllocation {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::None => "none",
            Self::Prealloc => "prealloc",
            Self::Trunc => "trunc",
            Self::Falloc => "falloc",
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct TuningReason {
    pub code: String,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct TuningAlternative {
    pub file_allocation: FileAllocation,
    pub condition: String,
    pub params: BTreeMap<String, f64>,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct TuningRecommendation {
    pub file_allocation: FileAllocation,
    pub disk_cache: u64,
    pub split: u32,
    pub min_split_size: u64,
    pub reasons: Vec<TuningReason>,
    pub confidence: ProbeConfidence,
    pub alternatives: Vec<TuningAlternative>,
    pub detected_env: DiskProbeResult,
}
