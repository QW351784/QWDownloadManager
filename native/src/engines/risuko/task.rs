//! 上游 Risuko 任务模型 1:1 移植。
//!
//! 来源：`YueMiyuki/Risuko` `crates/risuko-engine/src/engine/task.rs`
//! （commit 5e2c66c，MIT）。字段名、serde 重命名、JSON 输出键、
//! 状态/类型枚举取值与上游逐项一致；本文件只把 `risuko_bt` 的
//! torrent 内部类型换成本项目自带的等价结构，其余逻辑保持原样。

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum TaskStatus {
    Active,
    #[default]
    Waiting,
    Paused,
    Scheduled,
    Complete,
    Error,
    Removed,
}

impl TaskStatus {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Active => "active",
            Self::Waiting => "waiting",
            Self::Paused => "paused",
            Self::Scheduled => "scheduled",
            Self::Complete => "complete",
            Self::Error => "error",
            Self::Removed => "removed",
        }
    }

    pub fn is_stopped(&self) -> bool {
        matches!(self, Self::Complete | Self::Error | Self::Removed)
    }
}

impl std::fmt::Display for TaskStatus {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum TaskKind {
    #[default]
    Http,
    #[serde(alias = "youtube")]
    Media,
    Torrent,
    Ed2k,
    M3u8,
    Ftp,
    Metalink,
    Usenet,
    Adc,
    Gnutella,
    G2,
}

impl TaskKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Http => "http",
            Self::Media => "media",
            Self::Torrent => "torrent",
            Self::Ed2k => "ed2k",
            Self::M3u8 => "m3u8",
            Self::Ftp => "ftp",
            Self::Metalink => "metalink",
            Self::Usenet => "usenet",
            Self::Adc => "adc",
            Self::Gnutella => "gnutella",
            Self::G2 => "g2",
        }
    }
}

/// 上游 `RpcKeyMask`：把 aria2 风格的 `keys` 名单折成位图，
/// 让 `tellStatus` 只序列化被点名的字段。空名单 = 全字段。
#[derive(Clone, Copy)]
pub struct RpcKeyMask(u64);

impl RpcKeyMask {
    const GID: u64 = 1 << 0;
    const STATUS: u64 = 1 << 1;
    const KIND: u64 = 1 << 2;
    const TOTAL_LENGTH: u64 = 1 << 3;
    const COMPLETED_LENGTH: u64 = 1 << 4;
    const DOWNLOAD_SPEED: u64 = 1 << 5;
    const UPLOAD_SPEED: u64 = 1 << 6;
    const UPLOAD_LENGTH: u64 = 1 << 7;
    const CONNECTIONS: u64 = 1 << 8;
    const DIR: u64 = 1 << 9;
    const TAG: u64 = 1 << 10;
    const FILES: u64 = 1 << 11;
    const ERROR_CODE: u64 = 1 << 12;
    const ERROR_MESSAGE: u64 = 1 << 13;
    const CREATED_AT: u64 = 1 << 14;
    const START_AT: u64 = 1 << 15;
    const SCHEDULE_MISSED: u64 = 1 << 16;
    const SEEDER: u64 = 1 << 17;
    const SEEDING_TIME: u64 = 1 << 18;
    const INFO_HASH: u64 = 1 << 19;
    const INFO_HASH_V2: u64 = 1 << 20;
    const META_VERSION: u64 = 1 << 21;
    const BITTORRENT: u64 = 1 << 22;
    const NUM_SEEDERS: u64 = 1 << 23;
    const SWARM_SEEDERS: u64 = 1 << 24;
    const SWARM_LEECHERS: u64 = 1 << 25;
    const PIECE_LENGTH: u64 = 1 << 26;
    const NUM_PIECES: u64 = 1 << 27;
    const ED2K_LINK: u64 = 1 << 28;
    const NUM_PEERS: u64 = 1 << 29;
    const ED2K_KAD: u64 = 1 << 30;
    const M3U8_LINK: u64 = 1 << 31;
    const USENET: u64 = 1 << 32;
    const USENET_STAGE: u64 = 1 << 33;
    const USENET_WARNING: u64 = 1 << 34;
    const USENET_REPAIR_FAILURE: u64 = 1 << 35;
    const CHUNK_PROGRESS: u64 = 1 << 36;
    const MIRRORS: u64 = 1 << 37;

    pub fn from_keys(keys: &[String]) -> Self {
        if keys.is_empty() {
            return Self(u64::MAX);
        }
        let mut bits = 0u64;
        for key in keys {
            bits |= match key.as_str() {
                "gid" => Self::GID,
                "status" => Self::STATUS,
                "kind" => Self::KIND,
                "totalLength" => Self::TOTAL_LENGTH,
                "completedLength" => Self::COMPLETED_LENGTH,
                "downloadSpeed" => Self::DOWNLOAD_SPEED,
                "uploadSpeed" => Self::UPLOAD_SPEED,
                "uploadLength" => Self::UPLOAD_LENGTH,
                "connections" => Self::CONNECTIONS,
                "dir" => Self::DIR,
                "tag" => Self::TAG,
                "files" => Self::FILES,
                "errorCode" => Self::ERROR_CODE,
                "errorMessage" => Self::ERROR_MESSAGE,
                "createdAt" => Self::CREATED_AT,
                "startAt" => Self::START_AT,
                "scheduleMissed" => Self::SCHEDULE_MISSED,
                "seeder" => Self::SEEDER,
                "seedingTime" => Self::SEEDING_TIME,
                "infoHash" => Self::INFO_HASH,
                "infoHashV2" => Self::INFO_HASH_V2,
                "metaVersion" => Self::META_VERSION,
                "bittorrent" => Self::BITTORRENT,
                "numSeeders" => Self::NUM_SEEDERS,
                "swarmSeeders" => Self::SWARM_SEEDERS,
                "swarmLeechers" => Self::SWARM_LEECHERS,
                "pieceLength" => Self::PIECE_LENGTH,
                "numPieces" => Self::NUM_PIECES,
                "ed2kLink" => Self::ED2K_LINK,
                "numPeers" => Self::NUM_PEERS,
                "ed2kKad" => Self::ED2K_KAD,
                "m3u8Link" => Self::M3U8_LINK,
                "usenet" => Self::USENET,
                "usenetStage" => Self::USENET_STAGE,
                "usenetWarning" => Self::USENET_WARNING,
                "usenetRepairFailure" => Self::USENET_REPAIR_FAILURE,
                "chunkProgress" => Self::CHUNK_PROGRESS,
                "mirrors" => Self::MIRRORS,
                _ => 0,
            };
        }
        Self(bits)
    }

    #[inline]
    fn has(self, bit: u64) -> bool {
        (self.0 & bit) != 0
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UsenetTaskOptions {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub profile_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cleanup_mode: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub archive_limits: Option<Value>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UsenetTaskFile {
    pub name: String,
    pub subject: String,
    #[serde(default)]
    pub groups: Vec<String>,
    #[serde(default)]
    pub segments: Vec<UsenetTaskSegment>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UsenetTaskSegment {
    pub number: u32,
    pub bytes: u64,
    pub message_id: String,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UsenetTaskData {
    pub options: UsenetTaskOptions,
    #[serde(default)]
    pub files: Vec<UsenetTaskFile>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UsenetRepairFailure {
    pub needed_blocks: u32,
    pub available_blocks: u32,
    pub partials_retained: bool,
}

/// 上游 `risuko_bt::create::FileStamp` 的等价物：BT 已完成文件的
/// 路径/长度/修改时间戳，用来在重启后免校验沿用已有文件。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileStamp {
    pub path: Vec<String>,
    pub length: u64,
    pub modified: std::time::SystemTime,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TaskFileStamp {
    pub path: Vec<String>,
    pub length: u64,
    pub modified_secs: u64,
    pub modified_nanos: u32,
}

impl TaskFileStamp {
    pub fn from_stamps(stamps: &[FileStamp]) -> Vec<Self> {
        stamps
            .iter()
            .map(Self::from_stamp)
            .collect::<Option<Vec<_>>>()
            .unwrap_or_default()
    }

    fn from_stamp(stamp: &FileStamp) -> Option<Self> {
        let since = stamp.modified.duration_since(std::time::UNIX_EPOCH).ok()?;
        Some(Self {
            path: stamp.path.clone(),
            length: stamp.length,
            modified_secs: since.as_secs(),
            modified_nanos: since.subsec_nanos(),
        })
    }

    fn to_stamp(&self) -> Option<FileStamp> {
        if self.modified_nanos >= 1_000_000_000 {
            return None;
        }
        let modified = std::time::UNIX_EPOCH.checked_add(std::time::Duration::new(
            self.modified_secs,
            self.modified_nanos,
        ))?;
        Some(FileStamp {
            path: self.path.clone(),
            length: self.length,
            modified,
        })
    }
}

#[derive(Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Ed2kKadTaskStatus {
    pub state: String,
    pub queried_nodes: u32,
    pub discovered_sources: u32,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DownloadFile {
    pub index: String,
    pub path: String,
    pub length: String,
    pub completed_length: String,
    pub selected: String,
    #[serde(skip_serializing_if = "Vec::is_empty", default)]
    pub uris: Vec<FileUri>,
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FileUri {
    pub uri: String,
    pub status: String,
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PeerInfo {
    pub ip: String,
    pub port: String,
    #[serde(default)]
    pub percent: u8,
    pub am_choking: String,
    pub peer_choking: String,
    pub seeder: String,
    #[serde(default)]
    pub peer_id: String,
    #[serde(default)]
    pub peer_client_name: String,
    #[serde(default)]
    pub am_interested: String,
    #[serde(default)]
    pub peer_interested: String,
    #[serde(default)]
    pub download_speed: u64,
    #[serde(default)]
    pub upload_speed: u64,
    #[serde(default)]
    pub downloaded: u64,
    #[serde(default)]
    pub uploaded: u64,
    #[serde(default)]
    pub progress: f64,
    #[serde(default)]
    pub incoming: bool,
    #[serde(default)]
    pub snubbed: bool,
    #[serde(default)]
    pub handshaking: bool,
    #[serde(default)]
    pub optimistic_unchoke: bool,
    #[serde(default)]
    pub bitfield: String,
    #[serde(skip)]
    pub raw_bitfield: std::sync::Arc<[u8]>,
}

#[derive(Clone, Default)]
pub struct ChunkProgress {
    pub completed: u64,
    pub total: u64,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum MirrorState {
    Active,
    #[default]
    Idle,
    Failing,
}

impl MirrorState {
    pub fn as_str(self) -> &'static str {
        match self {
            MirrorState::Active => "active",
            MirrorState::Idle => "idle",
            MirrorState::Failing => "failing",
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct MirrorStat {
    pub uri: String,
    pub completed: u64,
    pub speed: u64,
    pub connections: u32,
    pub state: MirrorState,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct M3u8StagingMigration {
    pub source_gid: String,
    #[serde(default)]
    pub shared_with_owner: bool,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub migrated_dirs: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub blocked_dirs: Vec<String>,
}

#[derive(Clone, Default, Serialize, Deserialize)]
pub struct DownloadTask {
    pub gid: String,
    pub status: TaskStatus,
    pub kind: TaskKind,
    pub uris: Vec<String>,
    pub dir: String,
    pub out: String,
    pub total_length: u64,
    pub completed_length: u64,
    pub download_speed: u64,
    pub upload_speed: u64,
    #[serde(default)]
    pub upload_length: u64,
    pub connections: u32,
    pub files: Vec<DownloadFile>,
    pub error_code: Option<String>,
    pub error_message: Option<String>,
    pub options: Map<String, Value>,
    #[serde(default)]
    pub tag: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub usenet: Option<UsenetTaskData>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub usenet_stage: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub usenet_warning: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub usenet_repair_failure: Option<UsenetRepairFailure>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ed2k_kad: Option<Ed2kKadTaskStatus>,
    pub info_hash: Option<String>,
    #[serde(default)]
    pub info_hash_v2: Option<String>,
    #[serde(default)]
    pub meta_version: Option<String>,
    pub bt_name: Option<String>,
    pub seeder: bool,
    pub num_seeders: u32,
    #[serde(skip)]
    pub swarm_seeders: Option<u32>,
    #[serde(skip)]
    pub swarm_leechers: Option<u32>,
    #[serde(skip)]
    pub peers: Vec<PeerInfo>,
    #[serde(default)]
    pub piece_length: u32,
    #[serde(default)]
    pub num_pieces: u32,
    #[serde(default)]
    pub bt_comment: Option<String>,
    #[serde(default)]
    pub bt_creation_date: Option<i64>,
    #[serde(default)]
    pub bt_announce_list: Vec<Vec<String>>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub bt_file_stamps: Vec<TaskFileStamp>,
    #[serde(default, skip_serializing_if = "is_false")]
    pub bt_files_initialized: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bt_flush_failed_boot: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub m3u8_staging_migration: Option<M3u8StagingMigration>,
    pub created_at: u64,
    #[serde(default)]
    pub seeding_since: u64,
    #[serde(default)]
    pub seeded_ms: u64,
    #[serde(default)]
    pub start_at: Option<u64>,
    #[serde(default)]
    pub schedule_missed: bool,
    #[serde(skip, default)]
    pub chunk_progress: Vec<ChunkProgress>,
    #[serde(skip, default)]
    pub mirror_progress: Vec<MirrorStat>,
    #[serde(skip, default)]
    pub bt_files_cache: Option<(u64, bool)>,
    #[serde(skip, default)]
    pub bt_peers_key: Option<(u64, u32)>,
}

fn is_false(value: &bool) -> bool {
    !*value
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TaskPatch {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub uris: Option<Vec<String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dir: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub out: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub trackers: Option<Vec<String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub options: Option<Map<String, Value>>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UpdateTaskOutcome {
    pub restarted: bool,
    pub trackers_added: usize,
    pub progress_preserved: bool,
}

impl DownloadTask {
    pub fn holds_download_slot(&self) -> bool {
        self.kind != TaskKind::Torrent && !self.seeder
    }

    pub fn seeding_total_ms(&self, now: u64) -> u64 {
        let running = if self.seeding_since > 0 {
            now.saturating_sub(self.seeding_since)
        } else {
            0
        };
        self.seeded_ms.saturating_add(running)
    }

    pub fn can_be_started(&self) -> bool {
        match self.kind {
            TaskKind::Http
            | TaskKind::Media
            | TaskKind::M3u8
            | TaskKind::Ed2k
            | TaskKind::Ftp
            | TaskKind::Adc
            | TaskKind::Gnutella
            | TaskKind::G2 => !self.uris.is_empty(),
            TaskKind::Metalink => !self.files.is_empty(),
            TaskKind::Usenet => self.usenet.is_some(),
            TaskKind::Torrent => true,
        }
    }

    pub fn verified_files(&self) -> Vec<FileStamp> {
        self.bt_file_stamps
            .iter()
            .map(TaskFileStamp::to_stamp)
            .collect::<Option<Vec<_>>>()
            .unwrap_or_default()
    }

    pub fn has_initialized_bt_files(&self) -> bool {
        self.bt_files_initialized || self.completed_length > 0 || !self.bt_file_stamps.is_empty()
    }

    pub fn new_http(
        gid: String,
        uris: Vec<String>,
        dir: String,
        tag: Option<String>,
        options: Map<String, Value>,
    ) -> Self {
        let out = options
            .get("out")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string();

        let initial_files = if !uris.is_empty() {
            let file_uris: Vec<FileUri> = uris
                .iter()
                .map(|u| FileUri {
                    uri: u.clone(),
                    status: "waiting".to_string(),
                })
                .collect();
            let display_out = out.strip_suffix(".part").unwrap_or(&out);
            let initial_path = if !display_out.is_empty() {
                format!("{}/{}", dir, display_out)
            } else {
                uris.first().cloned().unwrap_or_default()
            };
            vec![DownloadFile {
                index: "1".to_string(),
                path: initial_path,
                length: "0".to_string(),
                completed_length: "0".to_string(),
                selected: "true".to_string(),
                uris: file_uris,
            }]
        } else {
            Vec::new()
        };

        Self {
            gid,
            uris,
            dir,
            out,
            files: initial_files,
            options,
            tag,
            created_at: now_ms(),
            ..Default::default()
        }
    }

    pub fn new_media(
        gid: String,
        uri: String,
        dir: String,
        tag: Option<String>,
        options: Map<String, Value>,
    ) -> Self {
        let out = options
            .get("out")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string();

        let initial_path = if !out.is_empty() {
            format!("{}/{}", dir, out)
        } else {
            uri.clone()
        };

        let initial_files = vec![DownloadFile {
            index: "1".to_string(),
            path: initial_path,
            length: "0".to_string(),
            completed_length: "0".to_string(),
            selected: "true".to_string(),
            uris: vec![FileUri {
                uri: uri.clone(),
                status: "waiting".to_string(),
            }],
        }];

        Self {
            gid,
            kind: TaskKind::Media,
            uris: vec![uri],
            dir,
            out,
            files: initial_files,
            options,
            tag,
            created_at: now_ms(),
            ..Default::default()
        }
    }

    pub fn new_torrent(
        gid: String,
        dir: String,
        tag: Option<String>,
        options: Map<String, Value>,
    ) -> Self {
        let out = options
            .get("out")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string();

        Self {
            gid,
            kind: TaskKind::Torrent,
            dir,
            out,
            options,
            tag,
            created_at: now_ms(),
            ..Default::default()
        }
    }

    pub fn new_metalink(
        gid: String,
        dir: String,
        tag: Option<String>,
        options: Map<String, Value>,
        files: Vec<DownloadFile>,
    ) -> Self {
        Self {
            gid,
            kind: TaskKind::Metalink,
            dir,
            files,
            options,
            tag,
            created_at: now_ms(),
            ..Default::default()
        }
    }

    pub fn new_usenet(
        gid: String,
        dir: String,
        tag: Option<String>,
        title: Option<String>,
        options: Map<String, Value>,
        files: Vec<DownloadFile>,
    ) -> Self {
        let out = title.unwrap_or_default();
        Self {
            gid,
            kind: TaskKind::Usenet,
            dir,
            out,
            files,
            options,
            tag,
            created_at: now_ms(),
            ..Default::default()
        }
    }

    pub fn with_usenet_data(mut self, usenet: UsenetTaskData) -> Self {
        self.usenet = Some(usenet);
        self
    }

    pub fn drop_usenet_articles(&mut self) {
        if let Some(usenet) = self.usenet.as_mut() {
            for file in &mut usenet.files {
                file.segments = Vec::new();
            }
        }
    }

    pub fn usenet_articles_dropped(&self) -> bool {
        self.usenet.as_ref().is_some_and(|usenet| {
            !usenet.files.is_empty() && usenet.files.iter().all(|file| file.segments.is_empty())
        })
    }

    pub fn new_ftp(
        gid: String,
        uri: String,
        dir: String,
        tag: Option<String>,
        options: Map<String, Value>,
    ) -> Self {
        let out = options
            .get("out")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string();

        let display_out = out.strip_suffix(".part").unwrap_or(&out);
        let initial_path = if !display_out.is_empty() {
            format!("{}/{}", dir, display_out)
        } else {
            uri.clone()
        };

        let initial_files = vec![DownloadFile {
            index: "1".to_string(),
            path: initial_path,
            length: "0".to_string(),
            completed_length: "0".to_string(),
            selected: "true".to_string(),
            uris: vec![FileUri {
                uri: uri.clone(),
                status: "waiting".to_string(),
            }],
        }];

        Self {
            gid,
            kind: TaskKind::Ftp,
            uris: vec![uri],
            dir,
            out,
            files: initial_files,
            options,
            tag,
            created_at: now_ms(),
            ..Default::default()
        }
    }

    pub fn new_simple_protocol(
        gid: String,
        kind: TaskKind,
        uri: String,
        out_hint: String,
        size_hint: u64,
        dir: String,
        tag: Option<String>,
        options: Map<String, Value>,
    ) -> Self {
        let out = if !out_hint.is_empty() {
            out_hint
        } else {
            options
                .get("out")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string()
        };
        let file_path = if !out.is_empty() {
            format!("{}/{}", dir, out)
        } else {
            String::new()
        };
        let initial_files = vec![DownloadFile {
            index: "1".to_string(),
            path: file_path,
            length: size_hint.to_string(),
            completed_length: "0".to_string(),
            selected: "true".to_string(),
            uris: vec![FileUri {
                uri: uri.clone(),
                status: "waiting".to_string(),
            }],
        }];

        Self {
            gid,
            kind,
            uris: vec![uri],
            dir,
            out,
            total_length: size_hint,
            files: initial_files,
            options,
            tag,
            created_at: now_ms(),
            ..Default::default()
        }
    }

    pub fn to_rpc_status(&self, keys: &[String]) -> Value {
        self.to_rpc_status_masked(RpcKeyMask::from_keys(keys))
    }

    /// 上游 `to_rpc_status_masked`：按位图拼 aria2 风格状态对象。
    /// 数值字段一律以字符串下发（aria2 RPC 约定），布尔也算字符串。
    pub fn to_rpc_status_masked(&self, mask: RpcKeyMask) -> Value {
        let mut m = Map::new();
        if mask.has(RpcKeyMask::GID) {
            m.insert("gid".into(), Value::String(self.gid.clone()));
        }
        if mask.has(RpcKeyMask::STATUS) {
            m.insert(
                "status".into(),
                Value::String(self.status.as_str().to_string()),
            );
        }
        if mask.has(RpcKeyMask::KIND) {
            m.insert("kind".into(), Value::String(self.kind.as_str().to_string()));
        }
        if mask.has(RpcKeyMask::TOTAL_LENGTH) {
            m.insert(
                "totalLength".into(),
                Value::String(self.total_length.to_string()),
            );
        }
        if mask.has(RpcKeyMask::COMPLETED_LENGTH) {
            m.insert(
                "completedLength".into(),
                Value::String(self.completed_length.to_string()),
            );
        }
        if mask.has(RpcKeyMask::DOWNLOAD_SPEED) {
            m.insert(
                "downloadSpeed".into(),
                Value::String(self.download_speed.to_string()),
            );
        }
        if mask.has(RpcKeyMask::UPLOAD_SPEED) {
            m.insert(
                "uploadSpeed".into(),
                Value::String(self.upload_speed.to_string()),
            );
        }
        if mask.has(RpcKeyMask::UPLOAD_LENGTH) {
            m.insert(
                "uploadLength".into(),
                Value::String(self.upload_length.to_string()),
            );
        }
        if mask.has(RpcKeyMask::CONNECTIONS) {
            m.insert(
                "connections".into(),
                Value::String(self.connections.to_string()),
            );
        }
        if mask.has(RpcKeyMask::DIR) {
            m.insert("dir".into(), Value::String(self.dir.clone()));
        }
        if mask.has(RpcKeyMask::TAG) {
            if let Some(ref tag) = self.tag {
                m.insert("tag".into(), Value::String(tag.clone()));
            }
        }

        if mask.has(RpcKeyMask::FILES) {
            m.insert(
                "files".into(),
                serde_json::to_value(&self.files).unwrap_or_default(),
            );
        }

        if mask.has(RpcKeyMask::ERROR_CODE) {
            if let Some(ref code) = self.error_code {
                m.insert("errorCode".into(), Value::String(code.clone()));
            }
        }
        if mask.has(RpcKeyMask::ERROR_MESSAGE) {
            if let Some(ref msg) = self.error_message {
                m.insert("errorMessage".into(), Value::String(msg.clone()));
            }
        }

        if mask.has(RpcKeyMask::CREATED_AT) {
            m.insert(
                "createdAt".into(),
                Value::String(self.created_at.to_string()),
            );
        }

        if mask.has(RpcKeyMask::START_AT) {
            if let Some(ts) = self.start_at {
                m.insert("startAt".into(), Value::String(ts.to_string()));
            }
        }
        if mask.has(RpcKeyMask::SCHEDULE_MISSED) && self.schedule_missed {
            m.insert("scheduleMissed".into(), Value::Bool(true));
        }

        if matches!(self.kind, TaskKind::Torrent | TaskKind::Ed2k) {
            if mask.has(RpcKeyMask::SEEDER) {
                m.insert(
                    "seeder".into(),
                    Value::String(if self.seeder { "true" } else { "false" }.into()),
                );
            }
            if mask.has(RpcKeyMask::SEEDING_TIME) {
                m.insert(
                    "seedingTime".into(),
                    Value::String(self.seeding_total_ms(now_ms()).to_string()),
                );
            }
        }
        if self.kind == TaskKind::Torrent {
            if mask.has(RpcKeyMask::INFO_HASH) {
                if let Some(ref hash) = self.info_hash {
                    m.insert("infoHash".into(), Value::String(hash.clone()));
                }
            }
            if mask.has(RpcKeyMask::INFO_HASH_V2) {
                if let Some(ref hash) = self.info_hash_v2 {
                    m.insert("infoHashV2".into(), Value::String(hash.clone()));
                }
            }
            if mask.has(RpcKeyMask::META_VERSION) {
                if let Some(ref v) = self.meta_version {
                    m.insert("metaVersion".into(), Value::String(v.clone()));
                }
            }
            if mask.has(RpcKeyMask::BITTORRENT) {
                let mut bt = Map::new();
                if let Some(ref hash) = self.info_hash {
                    bt.insert("infoHash".into(), Value::String(hash.clone()));
                }
                if let Some(ref hash) = self.info_hash_v2 {
                    bt.insert("infoHashV2".into(), Value::String(hash.clone()));
                }
                if let Some(ref v) = self.meta_version {
                    bt.insert("metaVersion".into(), Value::String(v.clone()));
                }
                if let Some(ref name) = self.bt_name {
                    let mut info = Map::new();
                    info.insert("name".into(), Value::String(name.clone()));
                    let dir_name = disk_component(name);
                    if dir_name != *name {
                        info.insert("dirName".into(), Value::String(dir_name));
                    }
                    bt.insert("info".into(), Value::Object(info));
                }
                if let Some(ref c) = self.bt_comment {
                    bt.insert("comment".into(), Value::String(c.clone()));
                }
                if let Some(ts) = self.bt_creation_date {
                    bt.insert("creationDate".into(), Value::from(ts));
                }
                if !self.bt_announce_list.is_empty() {
                    let tiers: Vec<Value> = self
                        .bt_announce_list
                        .iter()
                        .map(|tier| {
                            Value::Array(tier.iter().map(|u| Value::String(u.clone())).collect())
                        })
                        .collect();
                    bt.insert("announceList".into(), Value::Array(tiers));
                }
                m.insert("bittorrent".into(), Value::Object(bt));
            }
            if mask.has(RpcKeyMask::NUM_SEEDERS) {
                m.insert(
                    "numSeeders".into(),
                    Value::String(self.num_seeders.to_string()),
                );
            }
            if self.status == TaskStatus::Active {
                if mask.has(RpcKeyMask::SWARM_SEEDERS) {
                    if let Some(n) = self.swarm_seeders {
                        m.insert("swarmSeeders".into(), Value::String(n.to_string()));
                    }
                }
                if mask.has(RpcKeyMask::SWARM_LEECHERS) {
                    if let Some(n) = self.swarm_leechers {
                        m.insert("swarmLeechers".into(), Value::String(n.to_string()));
                    }
                }
            }
            if mask.has(RpcKeyMask::PIECE_LENGTH) && self.piece_length > 0 {
                m.insert(
                    "pieceLength".into(),
                    Value::String(self.piece_length.to_string()),
                );
            }
            if mask.has(RpcKeyMask::NUM_PIECES) && self.num_pieces > 0 {
                m.insert(
                    "numPieces".into(),
                    Value::String(self.num_pieces.to_string()),
                );
            }
        }

        if self.kind == TaskKind::Ed2k {
            if mask.has(RpcKeyMask::ED2K_LINK) {
                if let Some(uri) = self.uris.first() {
                    m.insert("ed2kLink".into(), Value::String(uri.clone()));
                }
            }
            if mask.has(RpcKeyMask::NUM_PEERS) {
                m.insert(
                    "numPeers".into(),
                    Value::String(self.connections.to_string()),
                );
            }
            if mask.has(RpcKeyMask::ED2K_KAD) {
                if let Some(status) = &self.ed2k_kad {
                    m.insert(
                        "ed2kKad".into(),
                        serde_json::to_value(status).unwrap_or_default(),
                    );
                }
            }
        }

        if self.kind == TaskKind::M3u8 && mask.has(RpcKeyMask::M3U8_LINK) {
            if let Some(uri) = self.uris.first() {
                m.insert("m3u8Link".into(), Value::String(uri.clone()));
            }
        }

        if self.kind == TaskKind::Usenet {
            if mask.has(RpcKeyMask::USENET) {
                if let Some(ref usenet) = self.usenet {
                    m.insert(
                        "usenet".into(),
                        serde_json::to_value(usenet).unwrap_or_default(),
                    );
                }
            }
            if mask.has(RpcKeyMask::USENET_STAGE) {
                if let Some(ref stage) = self.usenet_stage {
                    m.insert("usenetStage".into(), Value::String(stage.clone()));
                }
            }
            if mask.has(RpcKeyMask::USENET_WARNING) {
                if let Some(ref warning) = self.usenet_warning {
                    m.insert("usenetWarning".into(), Value::String(warning.clone()));
                }
            }
            if mask.has(RpcKeyMask::USENET_REPAIR_FAILURE) {
                if let Some(ref repair_failure) = self.usenet_repair_failure {
                    m.insert(
                        "usenetRepairFailure".into(),
                        serde_json::to_value(repair_failure).unwrap_or_default(),
                    );
                }
            }
        }

        if mask.has(RpcKeyMask::CHUNK_PROGRESS) && !self.chunk_progress.is_empty() {
            let chunks: Vec<Value> = self
                .chunk_progress
                .iter()
                .map(|cp| {
                    let mut cm = Map::new();
                    cm.insert(
                        "completedLength".into(),
                        Value::String(cp.completed.to_string()),
                    );
                    cm.insert("totalLength".into(), Value::String(cp.total.to_string()));
                    Value::Object(cm)
                })
                .collect();
            m.insert("chunkProgress".into(), Value::Array(chunks));
        }

        if mask.has(RpcKeyMask::MIRRORS) && !self.mirror_progress.is_empty() {
            let mirrors: Vec<Value> = self
                .mirror_progress
                .iter()
                .map(|mirror| {
                    let mut mm = Map::new();
                    mm.insert("uri".into(), Value::String(mirror.uri.clone()));
                    mm.insert(
                        "completedLength".into(),
                        Value::String(mirror.completed.to_string()),
                    );
                    mm.insert(
                        "downloadSpeed".into(),
                        Value::String(mirror.speed.to_string()),
                    );
                    mm.insert(
                        "connections".into(),
                        Value::String(mirror.connections.to_string()),
                    );
                    mm.insert(
                        "status".into(),
                        Value::String(mirror.state.as_str().to_string()),
                    );
                    Value::Object(mm)
                })
                .collect();
            m.insert("mirrors".into(), Value::Array(mirrors));
        }

        Value::Object(m)
    }
}

pub fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

/// 上游 `risuko_bt::core::metainfo::fs_component` 的等价实现：
/// Windows 下清洗非法字符、去掉结尾空白与句点、规避设备名；
/// 其他平台只替换不可见格式字符。
pub fn disk_component(name: &str) -> String {
    fs_component(name).into_owned()
}

fn fs_component(s: &str) -> std::borrow::Cow<'_, str> {
    if cfg!(windows) {
        std::borrow::Cow::Owned(sanitize_windows_component(s))
    } else if s.chars().any(is_invisible_format_char) {
        std::borrow::Cow::Owned(
            s.chars()
                .map(|c| if is_invisible_format_char(c) { '_' } else { c })
                .collect(),
        )
    } else {
        std::borrow::Cow::Borrowed(s)
    }
}

fn sanitize_windows_component(s: &str) -> String {
    let mut out: String = s
        .chars()
        .map(|c| {
            if c.is_control()
                || is_invisible_format_char(c)
                || matches!(c, '<' | '>' | ':' | '"' | '|' | '?' | '*')
            {
                '_'
            } else {
                c
            }
        })
        .collect();
    out.truncate(out.trim_end_matches(['.', ' ']).len());
    if out.is_empty() {
        return "_".into();
    }
    let stem = out.split('.').next().unwrap_or("").to_ascii_uppercase();
    let reserved = matches!(
        stem.as_str(),
        "CON" | "PRN" | "AUX" | "NUL" | "CONIN$" | "CONOUT$"
    ) || stem
        .strip_prefix("COM")
        .or_else(|| stem.strip_prefix("LPT"))
        .is_some_and(|port| {
            let mut chars = port.chars();
            matches!(
                (chars.next(), chars.next()),
                (Some('1'..='9' | '¹' | '²' | '³'), None)
            )
        });
    if reserved {
        out.insert(0, '_');
    }
    out
}

pub fn is_invisible_format_char(c: char) -> bool {
    matches!(
        c,
        '\u{061C}'
            | '\u{200B}'
            | '\u{200E}'..='\u{200F}'
            | '\u{202A}'..='\u{202E}'
            | '\u{2060}'..='\u{206F}'
            | '\u{FEFF}'
    )
}

/// 上游 `generate_gid`：16 位十六进制随机串（rand u64 同分布）。
pub fn generate_gid() -> String {
    let mut buf = [0u8; 8];
    let _ = getrandom::getrandom(&mut buf);
    let value = u64::from_le_bytes(buf);
    format!("{value:016x}")
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn a_task_can_be_started_only_once_it_has_what_its_kind_downloads_from() {
        for kind in [
            TaskKind::Http,
            TaskKind::Media,
            TaskKind::M3u8,
            TaskKind::Ed2k,
            TaskKind::Ftp,
            TaskKind::Adc,
            TaskKind::Gnutella,
            TaskKind::G2,
        ] {
            let mut task = DownloadTask {
                kind,
                ..Default::default()
            };
            assert!(!task.can_be_started(), "{kind:?} without uri");
            task.uris.push("https://example.com/a.bin".into());
            assert!(task.can_be_started(), "{kind:?} with uri");
        }

        assert!(!DownloadTask {
            kind: TaskKind::Metalink,
            ..Default::default()
        }
        .can_be_started());
        assert!(!DownloadTask {
            kind: TaskKind::Usenet,
            ..Default::default()
        }
        .can_be_started());
        assert!(DownloadTask {
            kind: TaskKind::Torrent,
            ..Default::default()
        }
        .can_be_started());
    }

    #[test]
    fn new_http_strips_part_suffix_for_display_path_and_keeps_out_option() {
        let mut options = Map::new();
        options.insert("out".into(), json!("movie.mkv.part"));
        let task = DownloadTask::new_http(
            "aa".into(),
            vec!["https://example.com/movie.mkv".into()],
            "/tmp".into(),
            None,
            options,
        );
        assert_eq!(task.out, "movie.mkv.part");
        assert_eq!(task.files[0].path, "/tmp/movie.mkv");
        assert_eq!(task.kind, TaskKind::Http);
        assert_eq!(task.status, TaskStatus::Waiting);
        assert_eq!(task.files[0].uris[0].status, "waiting");
    }

    #[test]
    fn rpc_status_honours_keys_and_stringifies_numbers() {
        let mut task = DownloadTask::new_http(
            "0123456789abcdef".into(),
            vec!["https://example.com/f".into()],
            "/downloads".into(),
            Some("tag-1".into()),
            Map::new(),
        );
        task.total_length = 42;
        task.completed_length = 7;
        task.connections = 5;

        let keys = vec!["gid".to_string(), "totalLength".to_string()];
        let value = task.to_rpc_status(&keys);
        assert_eq!(value["gid"], json!("0123456789abcdef"));
        assert_eq!(value["totalLength"], json!("42"));
        assert!(value.get("completedLength").is_none());
    }

    #[test]
    fn empty_key_list_serializes_every_field() {
        let task = DownloadTask::new_http(
            "bb".into(),
            vec!["https://example.com/f".into()],
            "/downloads".into(),
            Some("x".into()),
            Map::new(),
        );
        let value = task.to_rpc_status(&[]);
        for key in [
            "gid",
            "status",
            "kind",
            "totalLength",
            "completedLength",
            "downloadSpeed",
            "uploadSpeed",
            "connections",
            "dir",
            "tag",
            "files",
            "createdAt",
        ] {
            assert!(value.get(key).is_some(), "missing {key}");
        }
    }

    #[test]
    fn seeding_time_adds_live_run_to_persisted_total() {
        let task = DownloadTask {
            seeded_ms: 1_000,
            seeding_since: 500,
            ..Default::default()
        };
        assert_eq!(task.seeding_total_ms(900), 1_400);
        let paused = DownloadTask {
            seeded_ms: 1_000,
            seeding_since: 0,
            ..Default::default()
        };
        assert_eq!(paused.seeding_total_ms(900), 1_000);
    }

    #[test]
    fn file_stamps_round_trip_through_unix_epoch_and_reject_bad_nanos() {
        let stamp = FileStamp {
            path: vec!["dir".into(), "f.bin".into()],
            length: 10,
            modified: std::time::UNIX_EPOCH + std::time::Duration::new(1_700_000_000, 42),
        };
        let encoded = TaskFileStamp::from_stamps(std::slice::from_ref(&stamp));
        assert_eq!(encoded.len(), 1);
        let decoded = encoded[0].to_stamp().expect("valid nanos");
        assert_eq!(decoded.path, stamp.path);
        assert_eq!(decoded.length, stamp.length);
        assert_eq!(decoded.modified, stamp.modified);

        let mut bad = encoded[0].clone();
        bad.modified_nanos = 1_000_000_000;
        assert!(bad.to_stamp().is_none());
    }

    #[test]
    fn gid_is_lowercase_hex_of_fixed_width() {
        let gid = generate_gid();
        assert_eq!(gid.len(), 16);
        assert!(gid
            .chars()
            .all(|c| c.is_ascii_hexdigit() && !c.is_ascii_uppercase()));
    }

    #[test]
    fn windows_component_sanitising_matches_risuko_rules() {
        assert_eq!(sanitize_windows_component("a:b?.txt"), "a_b_.txt");
        assert_eq!(sanitize_windows_component("trailing.  "), "trailing");
        assert_eq!(sanitize_windows_component("CON"), "_CON");
        assert_eq!(sanitize_windows_component("COM1"), "_COM1");
        assert_eq!(sanitize_windows_component("COM10"), "COM10");
        assert_eq!(sanitize_windows_component("   "), "_");
    }
}
