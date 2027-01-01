//! 逐行移植自 Motrix `src/core/torrent/magnet-tracker.ts`（2.7.3，MIT License，
//! Copyright (c) 2018-present Dr_rOot）的核心磁力元数据生命周期：
//! - 元数据 GID 缓存、失败交换清理隔离/预留/释放、隐藏墓碑与清理产物安全校验；
//! - 元数据超时倍数（首次 1x、重试 2x）、清理退避与 6 次上限隔离；
//! - aria2 not-found 判定、infoHash 解析（hex / Base32）、元数据提交选项；
//! - 持久化行恢复（`primeFromDatabase` 等价入口）与已保存 .torrent 读取。
//!
//! 上游宿主的 SQLite 行写入、TaskManager、EventBus 由现有 Rust `TaskTrackerService`
//! 与 `run_motrix_task` 承担；本模块保留可独立测试的状态机与安全不变量。

use crate::engines::motrix::magnet_cleanup_quarantine::{
    get_magnet_cleanup_artifact_paths, get_magnet_cleanup_restore_graph,
    is_magnet_cleanup_quarantined, is_magnet_cleanup_tombstone_hidden,
    with_magnet_cleanup_quarantined, with_magnet_cleanup_tombstone_hidden,
};
use crate::engines::motrix::magnet_follow_reconciler::get_followed_bt_gid;
use crate::engines::motrix::types::{
    Aria2RawStatus, Aria2TaskStatus, TaskInstancePhase, TaskStatus,
};
use base64::Engine as _;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::fs;
use std::path::Path;

pub const HEX_INFO_HASH_LEN: usize = 40;
pub const BASE32_INFO_HASH_LEN: usize = 32;
pub const UNKNOWN_INFO_HASH: &str = "0000000000000000000000000000000000000000";
pub const METADATA_TIMEOUT_MULTIPLIER_PAYLOAD_KEY: &str = "metadataTimeoutMultiplier";
pub const INITIAL_METADATA_TIMEOUT_MULTIPLIER: u32 = 1;
pub const RETRY_METADATA_TIMEOUT_MULTIPLIER: u32 = 2;
pub const RETRY_DELAY_MS: u64 = 5_000;
pub const MAX_CLEANUP_ATTEMPTS: u32 = 6;
pub const BACKOFF_MULTIPLIER: u64 = 2;
pub const STORAGE_ROOT: &str = ".motrix";

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum CleanupResult {
    Removed,
    Quarantined,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CleanupDeferDecision {
    Deferred { attempt: u32, delay_ms: u64 },
    Quarantined { attempt: u32 },
    Missing,
}

#[derive(Clone, Debug, PartialEq)]
pub struct MagnetCacheEntry {
    pub gid: String,
    pub task_id: String,
    pub instance_id: String,
    pub magnet_uri: String,
    pub save_dir: String,
    pub metadata_dir: String,
    pub torrent_meta_path: Option<String>,
    pub torrent_meta_dir: Option<String>,
    pub cleanup_artifact_paths: Vec<String>,
    pub failed_swap_cleanup: bool,
    pub hidden_tombstone: bool,
    pub restore_graph: Option<Value>,
    pub timeout_multiplier: u32,
    pub cleanup_attempts: u32,
    pub cleanup_first_failure_at: Option<i64>,
    pub quarantined: bool,
    pub pending_user_delete: bool,
    pub retire_engine_gid_reservation_on_cleanup: bool,
    pub cleanup_in_flight: bool,
}

impl Default for MagnetCacheEntry {
    fn default() -> Self {
        Self {
            gid: String::new(),
            task_id: String::new(),
            instance_id: String::new(),
            magnet_uri: String::new(),
            save_dir: String::new(),
            metadata_dir: String::new(),
            torrent_meta_path: None,
            torrent_meta_dir: None,
            cleanup_artifact_paths: Vec::new(),
            failed_swap_cleanup: false,
            hidden_tombstone: false,
            restore_graph: None,
            timeout_multiplier: INITIAL_METADATA_TIMEOUT_MULTIPLIER,
            cleanup_attempts: 0,
            cleanup_first_failure_at: None,
            quarantined: false,
            pending_user_delete: false,
            retire_engine_gid_reservation_on_cleanup: false,
            cleanup_in_flight: false,
        }
    }
}

impl MagnetCacheEntry {
    pub fn metadata_timeout_ms(&self, engine_timeout_seconds: u64) -> u64 {
        engine_timeout_seconds
            .saturating_mul(self.timeout_multiplier as u64)
            .saturating_mul(1000)
    }
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct FailedSwapCleanupRegistration {
    pub gid: String,
    pub task_id: String,
    pub instance_id: String,
    pub magnet_uri: String,
    pub save_dir: String,
    pub metadata_dir: String,
    pub torrent_meta_path: Option<String>,
    pub torrent_meta_dir: Option<String>,
    pub artifact_paths: Vec<String>,
    pub restore_graph: Option<Value>,
    pub delete_parent_on_success: bool,
    pub retire_engine_gid_reservation_on_cleanup: bool,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct PersistedMagnetInstance {
    pub gid: String,
    pub task_id: String,
    pub task_status: TaskStatus,
    pub task_final_path: String,
    pub task_torrent_meta_path: Option<String>,
    pub instance_id: String,
    pub phase: TaskInstancePhase,
    pub payload: BTreeMap<String, Value>,
    pub magnet_uri: String,
    pub torrent_meta_dir: Option<String>,
}

/// 上游 `metadataFetchPayload`。
pub fn metadata_fetch_payload(
    metadata_dir: &str,
    timeout_multiplier: u32,
) -> BTreeMap<String, Value> {
    let mut payload = BTreeMap::new();
    payload.insert(
        "metadataDir".to_string(),
        Value::String(metadata_dir.to_string()),
    );
    payload.insert(
        METADATA_TIMEOUT_MULTIPLIER_PAYLOAD_KEY.to_string(),
        json!(timeout_multiplier),
    );
    let payload = with_magnet_cleanup_quarantined(&payload, false);
    with_magnet_cleanup_tombstone_hidden(&payload, false)
}

/// 上游 `metadataTimeoutMultiplier`：只有明确持久化的重试值 2 才生效。
pub fn metadata_timeout_multiplier(payload: &BTreeMap<String, Value>) -> u32 {
    if payload
        .get(METADATA_TIMEOUT_MULTIPLIER_PAYLOAD_KEY)
        .and_then(Value::as_u64)
        == Some(RETRY_METADATA_TIMEOUT_MULTIPLIER as u64)
    {
        RETRY_METADATA_TIMEOUT_MULTIPLIER
    } else {
        INITIAL_METADATA_TIMEOUT_MULTIPLIER
    }
}

/// 上游 `truncateName`：超过 64 字符时截前 60 并追加省略号。
pub fn truncate_name(uri: &str) -> String {
    let count = uri.chars().count();
    if count <= 64 {
        return uri.to_string();
    }
    let prefix: String = uri.chars().take(60).collect();
    format!("{prefix}…")
}

/// 上游 `isAria2NotFoundError`：必须同时命中 not-found 短语与 GID/download 上下文，
/// 防止把 HTTP 404、JSON-RPC method-not-found、DNS no-such-host 误判为 GID 消失。
pub fn is_aria2_not_found_error(message: &str, gid: &str) -> bool {
    let msg = message.to_lowercase();
    let gid_lower = gid.to_lowercase();
    let has_not_found_phrase = msg.contains("not found")
        || msg.contains("cannot find")
        || msg.contains("no such");
    if !has_not_found_phrase {
        return false;
    }
    msg.contains(&gid_lower) || msg.contains("gid") || msg.contains("download")
}

/// 上游 `base32ToHex`：32 位 Base32 解码为 40 位小写 hex。
pub fn base32_to_hex(input: &str) -> String {
    const ALPHABET: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZ234567";
    let mut bits = String::with_capacity(input.len() * 5);
    for ch in input.to_ascii_uppercase().chars() {
        let Some(value) = ALPHABET
            .iter()
            .position(|candidate| *candidate == ch as u8)
        else {
            return String::new();
        };
        bits.push_str(&format!("{value:05b}"));
    }
    let chars: Vec<char> = bits.chars().collect();
    let mut hex = String::with_capacity(chars.len() / 4);
    for chunk in chars.chunks(4) {
        if chunk.len() != 4 {
            break;
        }
        let mut value = 0u8;
        for bit in chunk {
            value = (value << 1) | if *bit == '1' { 1 } else { 0 };
        }
        hex.push_str(&format!("{value:x}"));
    }
    hex
}

/// 上游 `normalizeBtih`。
pub fn normalize_btih(xt: &str) -> Option<String> {
    let prefix = "urn:btih:";
    if !xt.to_ascii_lowercase().starts_with(prefix) {
        return None;
    }
    let hash = xt[prefix.len()..].trim();
    if hash.len() == HEX_INFO_HASH_LEN && hash.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Some(hash.to_ascii_lowercase());
    }
    if hash.len() == BASE32_INFO_HASH_LEN
        && hash
            .bytes()
            .all(|b| b.is_ascii_uppercase() || (b'2'..=b'7').contains(&b))
    {
        let hex = base32_to_hex(hash);
        if hex.len() == HEX_INFO_HASH_LEN {
            return Some(hex);
        }
    }
    None
}

/// 上游 `extractInfoHash`：无法解析时回落到全零占位值。
pub fn extract_info_hash(magnet_uri: &str) -> String {
    if let Ok(url) = url::Url::parse(magnet_uri) {
        for (key, value) in url.query_pairs() {
            if key == "xt" {
                if let Some(normalized) = normalize_btih(&value) {
                    return normalized;
                }
            }
        }
    }
    UNKNOWN_INFO_HASH.to_string()
}

/// 上游 `btWorkspacePath`：`<saveDir>/.motrix/<sha256(taskId)[0..20]>`。
pub fn bt_workspace_path(task_id: &str, save_dir: &str) -> String {
    let mut hasher = Sha256::new();
    hasher.update(task_id.as_bytes());
    let digest = format!("{:x}", hasher.finalize());
    let workspace_id = &digest[..20];
    let base = save_dir.trim_end_matches(['/', '\\']);
    format!("{base}/{STORAGE_ROOT}/{workspace_id}")
}

fn normalize_absolute_path(path: &str) -> Option<String> {
    let replaced = path.replace('\\', "/");
    let (root, rest): (String, &str) = if replaced.starts_with('/') {
        ("/".to_string(), replaced.trim_start_matches('/'))
    } else {
        let bytes = replaced.as_bytes();
        if bytes.len() >= 3
            && bytes[0].is_ascii_alphabetic()
            && bytes[1] == b':'
            && bytes[2] == b'/'
        {
            (format!("{}/", replaced[..2].to_ascii_uppercase()), &replaced[3..])
        } else {
            return None;
        }
    };
    let mut segments: Vec<&str> = Vec::new();
    for segment in rest.split('/') {
        if segment.is_empty() || segment == "." {
            continue;
        }
        if segment == ".." {
            segments.pop();
            continue;
        }
        segments.push(segment);
    }
    if segments.is_empty() {
        return Some(root);
    }
    Some(format!("{root}{}", segments.join("/")))
}

fn path_dirname(normalized: &str) -> String {
    if normalized == "/" {
        return "/".to_string();
    }
    if normalized.len() == 3 && normalized.as_bytes()[1] == b':' && normalized.ends_with('/') {
        return normalized.to_string();
    }
    match normalized.rfind('/') {
        Some(0) => "/".to_string(),
        Some(index) => normalized[..index].to_string(),
        None => normalized.to_string(),
    }
}

fn path_basename(normalized: &str) -> String {
    if normalized == "/" {
        return String::new();
    }
    match normalized.rfind('/') {
        Some(index) => normalized[index + 1..].to_string(),
        None => normalized.to_string(),
    }
}

/// 上游 `isSafeSwapCleanupArtifactPath`：只允许受控 metadataDir、索引工作区与
/// `<torrentMetaDir>/<taskId>.torrent`，避免恢复 payload 授权删除任意路径。
pub fn is_safe_swap_cleanup_artifact_path(entry: &MagnetCacheEntry, artifact_path: &str) -> bool {
    let Some(normalized) = normalize_absolute_path(artifact_path) else {
        return false;
    };
    let Some(metadata_dir) = normalize_absolute_path(&entry.metadata_dir) else {
        return false;
    };
    let save_dir = normalize_absolute_path(&entry.save_dir).unwrap_or_default();

    if normalized == metadata_dir
        && !save_dir.is_empty()
        && path_dirname(&normalized) == save_dir
        && path_basename(&normalized).len() > STORAGE_ROOT.len()
        && normalized.to_ascii_lowercase().ends_with(STORAGE_ROOT)
    {
        return true;
    }

    if !save_dir.is_empty() {
        let indexed_workspace = normalize_absolute_path(&bt_workspace_path(&entry.task_id, &save_dir));
        let storage_root = normalize_absolute_path(&format!("{save_dir}/{STORAGE_ROOT}"));
        if normalized == metadata_dir
            && Some(&normalized) == indexed_workspace.as_ref()
            && Some(path_dirname(&normalized)) == storage_root
        {
            return true;
        }
    }

    let torrent_meta_path = entry
        .torrent_meta_path
        .as_deref()
        .and_then(normalize_absolute_path);
    let torrent_meta_dir = entry
        .torrent_meta_dir
        .as_deref()
        .and_then(normalize_absolute_path);
    if let (Some(torrent_meta_path), Some(torrent_meta_dir)) =
        (torrent_meta_path, torrent_meta_dir)
    {
        return normalized == torrent_meta_path
            && path_dirname(&normalized) == torrent_meta_dir
            && path_basename(&normalized) == format!("{}.torrent", entry.task_id);
    }
    false
}

/// 上游 `submit` 的 aria2 addUri metadata-only 选项集合。
pub fn metadata_submit_options(
    metadata_dir: &str,
    gid: Option<&str>,
) -> serde_json::Map<String, Value> {
    let mut options = serde_json::Map::new();
    options.insert("dir".into(), json!(metadata_dir));
    options.insert("bt-metadata-only".into(), json!("true"));
    options.insert("follow-torrent".into(), json!("false"));
    options.insert("bt-load-saved-metadata".into(), json!("false"));
    options.insert("max-file-not-found".into(), json!("0"));
    if let Some(gid) = gid {
        options.insert("gid".into(), json!(gid));
    }
    options
}

/// 上游 `deferCleanup` 的退避序列：`5s * 2^(attempt-1)`，达到 6 次即进入隔离。
pub fn cleanup_backoff_ms(attempt: u32) -> u64 {
    let exponent = attempt.saturating_sub(1).min(30);
    RETRY_DELAY_MS.saturating_mul(BACKOFF_MULTIPLIER.saturating_pow(exponent))
}

/// 上游 `readSavedTorrentBase64`：取目录中最新 mtime 的 `.torrent` 文件并转 Base64。
pub fn read_saved_torrent_base64(metadata_dir: &str) -> Result<String, String> {
    let entries = fs::read_dir(metadata_dir)
        .map_err(|error| format!("resolved magnet torrent metadata dir unreadable: {error}"))?;
    let mut newest: Option<(std::time::SystemTime, std::path::PathBuf)> = None;
    for entry in entries.flatten() {
        let path = entry.path();
        let is_torrent = path
            .file_name()
            .and_then(|name| name.to_str())
            .is_some_and(|name| name.to_ascii_lowercase().ends_with(".torrent"));
        if !is_torrent {
            continue;
        }
        let Ok(metadata) = fs::metadata(&path) else {
            continue;
        };
        if !metadata.is_file() {
            continue;
        }
        let modified = metadata.modified().unwrap_or(std::time::UNIX_EPOCH);
        if newest.as_ref().is_none_or(|(best, _)| modified > *best) {
            newest = Some((modified, path));
        }
    }
    let Some((_, path)) = newest else {
        return Err(format!(
            "resolved magnet torrent metadata file not found in {metadata_dir}"
        ));
    };
    let bytes = fs::read(&path).map_err(|error| format!("read saved torrent failed: {error}"))?;
    Ok(base64::engine::general_purpose::STANDARD.encode(bytes))
}

/// 由持久化磁力元数据实例重建缓存条目（`primeFromDatabase` 的核心分支）。
pub fn entry_from_persisted_instance(record: &PersistedMagnetInstance) -> Option<MagnetCacheEntry> {
    if record.phase != TaskInstancePhase::MagnetMetadataResolution || record.gid.is_empty() {
        return None;
    }
    let is_hidden = is_magnet_cleanup_tombstone_hidden(record.phase, &record.payload);
    // MetadataReady 行没有存活 aria2 GID，无需缓存盾与幽灵定时器。
    if record.task_status == TaskStatus::MetadataReady && !is_hidden {
        return None;
    }
    let metadata_dir = record
        .payload
        .get("metadataDir")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    let is_quarantined = is_magnet_cleanup_quarantined(record.phase, &record.payload);
    let cleanup_artifact_paths =
        get_magnet_cleanup_artifact_paths(record.phase, &record.payload);
    let restore_graph =
        get_magnet_cleanup_restore_graph(record.phase, &record.payload, &record.task_id);
    let cleanup_torrent_meta_path = cleanup_artifact_paths
        .iter()
        .find(|artifact| {
            Path::new(artifact)
                .file_name()
                .and_then(|name| name.to_str())
                .is_some_and(|name| name == format!("{}.torrent", record.task_id))
        })
        .cloned()
        .or_else(|| record.task_torrent_meta_path.clone());
    let failed_swap_cleanup = is_hidden
        && (!cleanup_artifact_paths.is_empty() || restore_graph.is_some());
    Some(MagnetCacheEntry {
        gid: record.gid.clone(),
        task_id: record.task_id.clone(),
        instance_id: record.instance_id.clone(),
        magnet_uri: record.magnet_uri.clone(),
        save_dir: record.task_final_path.clone(),
        metadata_dir,
        torrent_meta_path: cleanup_torrent_meta_path,
        torrent_meta_dir: record.torrent_meta_dir.clone(),
        cleanup_artifact_paths,
        failed_swap_cleanup,
        hidden_tombstone: is_hidden,
        restore_graph,
        timeout_multiplier: metadata_timeout_multiplier(&record.payload),
        cleanup_attempts: if is_quarantined && !is_hidden {
            MAX_CLEANUP_ATTEMPTS
        } else {
            0
        },
        cleanup_first_failure_at: None,
        quarantined: is_quarantined,
        pending_user_delete: is_hidden && record.payload.get("cleanupRestoreGraph").is_none(),
        retire_engine_gid_reservation_on_cleanup: is_hidden
            && record.payload.get("cleanupRestoreGraph").is_some(),
        cleanup_in_flight: false,
    })
}

/// 上游 `MagnetTracker` 缓存/隔离/清理状态机的纯 Rust 形态。
#[derive(Clone, Debug, Default)]
pub struct MagnetTrackerState {
    cache: BTreeMap<String, MagnetCacheEntry>,
    stopped: bool,
}

impl MagnetTrackerState {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn stop(&mut self) {
        self.stopped = true;
        self.cache.clear();
    }

    pub fn is_stopped(&self) -> bool {
        self.stopped
    }

    pub fn entry(&self, gid: &str) -> Option<&MagnetCacheEntry> {
        self.cache.get(gid)
    }

    pub fn entry_mut(&mut self, gid: &str) -> Option<&mut MagnetCacheEntry> {
        self.cache.get_mut(gid)
    }

    pub fn entries(&self) -> impl Iterator<Item = &MagnetCacheEntry> {
        self.cache.values()
    }

    pub fn insert_entry(&mut self, entry: MagnetCacheEntry) {
        if self.stopped {
            return;
        }
        self.cache.insert(entry.gid.clone(), entry);
    }

    pub fn find_entry_by_task_id(&self, task_id: &str) -> Option<&MagnetCacheEntry> {
        self.cache.values().find(|entry| entry.task_id == task_id)
    }

    pub fn find_entry_by_task_id_mut(
        &mut self,
        task_id: &str,
    ) -> Option<&mut MagnetCacheEntry> {
        self.cache
            .values_mut()
            .find(|entry| entry.task_id == task_id)
    }

    pub fn prime_from_database(
        &mut self,
        records: &[PersistedMagnetInstance],
    ) -> Vec<MagnetCacheEntry> {
        if self.stopped {
            return Vec::new();
        }
        let mut primed = Vec::new();
        for record in records {
            if let Some(entry) = entry_from_persisted_instance(record) {
                self.cache.insert(entry.gid.clone(), entry.clone());
                primed.push(entry);
            }
        }
        primed
    }

    /// 上游 `hasPendingSwapCleanup`。
    pub fn has_pending_swap_cleanup(&self, task_id: &str) -> bool {
        self.find_entry_by_task_id(task_id)
            .is_some_and(|entry| entry.failed_swap_cleanup)
    }

    fn replace_failed_swap_entry(
        &mut self,
        input: FailedSwapCleanupRegistration,
        schedule_cleanup: bool,
    ) {
        if self.stopped {
            return;
        }
        let stale_gids: Vec<String> = self
            .cache
            .values()
            .filter(|entry| entry.task_id == input.task_id)
            .map(|entry| entry.gid.clone())
            .collect();
        for gid in stale_gids {
            self.cache.remove(&gid);
        }
        let entry = MagnetCacheEntry {
            gid: input.gid.clone(),
            task_id: input.task_id,
            instance_id: input.instance_id,
            magnet_uri: input.magnet_uri,
            save_dir: input.save_dir,
            metadata_dir: input.metadata_dir,
            torrent_meta_path: input.torrent_meta_path,
            torrent_meta_dir: input.torrent_meta_dir,
            cleanup_artifact_paths: input.artifact_paths,
            failed_swap_cleanup: true,
            hidden_tombstone: schedule_cleanup,
            restore_graph: input.restore_graph,
            timeout_multiplier: INITIAL_METADATA_TIMEOUT_MULTIPLIER,
            cleanup_attempts: 0,
            cleanup_first_failure_at: None,
            quarantined: schedule_cleanup,
            pending_user_delete: input.delete_parent_on_success && schedule_cleanup,
            retire_engine_gid_reservation_on_cleanup: input
                .retire_engine_gid_reservation_on_cleanup,
            cleanup_in_flight: false,
        };
        self.cache.insert(input.gid, entry);
    }

    /// 上游 `registerFailedSwapCleanup`：交换图事务与补偿都失败后接管 GID 并启动清理。
    pub fn register_failed_swap_cleanup(&mut self, input: FailedSwapCleanupRegistration) {
        self.replace_failed_swap_entry(input, true);
    }

    /// 上游 `reserveFailedSwapCleanup`：在 await 补偿 RPC 前同步屏蔽新 BT GID。
    pub fn reserve_failed_swap_cleanup(&mut self, mut input: FailedSwapCleanupRegistration) {
        input.delete_parent_on_success = false;
        self.replace_failed_swap_entry(input, false);
    }

    /// 上游 `releaseFailedSwapCleanup`：仅当 taskId 与 GID 都匹配时才释放。
    pub fn release_failed_swap_cleanup(&mut self, task_id: &str, gid: &str) {
        let matches = self.cache.get(gid).is_some_and(|entry| {
            entry.task_id == task_id && entry.failed_swap_cleanup
        });
        if matches {
            self.cache.remove(gid);
        }
    }

    /// 上游 `observe`：缓存命中即屏蔽通用轮询；若失败交换的 BT 拥有者已正式安装则自愈清除。
    /// `owner` 为 `(owned task id, 该 GID 是否已属于 BtDownload 实例)`。
    pub fn observe(
        &mut self,
        raw: &Aria2TaskStatus,
        owner: Option<(&str, bool)>,
    ) -> bool {
        let Some(entry) = self.cache.get(&raw.base.gid) else {
            return false;
        };
        if entry.failed_swap_cleanup {
            if let Some((owner_task_id, owns_committed_bt_instance)) = owner {
                if owner_task_id == entry.task_id && owns_committed_bt_instance {
                    self.cache.remove(&raw.base.gid);
                    return false;
                }
            }
        }
        true
    }

    /// 上游 `cancel` 的前半段：重置重试预算并写入删除意图，返回待清理 GID。
    pub fn prepare_cancel(&mut self, task_id: &str, delete_task_row: bool) -> Option<String> {
        if self.stopped {
            return None;
        }
        let entry = self.find_entry_by_task_id_mut(task_id)?;
        entry.cleanup_attempts = 0;
        entry.quarantined = false;
        entry.cleanup_first_failure_at = None;
        entry.pending_user_delete = delete_task_row;
        entry.hidden_tombstone = delete_task_row;
        Some(entry.gid.clone())
    }

    /// 上游 `markPendingUserDelete`。
    pub fn mark_pending_user_delete(&mut self, task_id: &str) {
        if let Some(entry) = self.find_entry_by_task_id_mut(task_id) {
            entry.pending_user_delete = true;
            entry.hidden_tombstone = true;
        }
    }

    /// 上游 `deferCleanup`：累计失败次数，达到上限进入隔离并保留缓存盾。
    pub fn defer_cleanup(&mut self, gid: &str, now_ms: i64) -> CleanupDeferDecision {
        let Some(entry) = self.cache.get_mut(gid) else {
            return CleanupDeferDecision::Missing;
        };
        entry.cleanup_attempts = entry.cleanup_attempts.saturating_add(1);
        if entry.cleanup_first_failure_at.is_none() {
            entry.cleanup_first_failure_at = Some(now_ms);
        }
        if entry.cleanup_attempts >= MAX_CLEANUP_ATTEMPTS {
            entry.quarantined = true;
            entry.cleanup_in_flight = false;
            CleanupDeferDecision::Quarantined {
                attempt: entry.cleanup_attempts,
            }
        } else {
            let delay_ms = cleanup_backoff_ms(entry.cleanup_attempts);
            entry.cleanup_in_flight = false;
            CleanupDeferDecision::Deferred {
                attempt: entry.cleanup_attempts,
                delay_ms,
            }
        }
    }

    /// 上游 `cleanupCacheEntry` 成功路径：确认 aria2 与产物清理后移除缓存条目。
    pub fn cleanup_succeeded(&mut self, gid: &str) -> bool {
        self.cache.remove(gid).is_some()
    }

    /// 上游 `cancel` 成功路径返回值：缓存还在即为 quarantined，否则 removed。
    pub fn cleanup_result_for_gid(&self, gid: &str) -> CleanupResult {
        if self.cache.contains_key(gid) {
            CleanupResult::Quarantined
        } else {
            CleanupResult::Removed
        }
    }

    /// 上游 `retryMetadata` 的超时预算：重试实例固定 2 倍。
    pub fn arm_timeout_ms(&self, gid: &str, engine_timeout_seconds: u64) -> Option<u64> {
        self.cache
            .get(gid)
            .map(|entry| entry.metadata_timeout_ms(engine_timeout_seconds))
    }
}

/// 上游 `retryMetadata` 的 payload 更新：重试实例写回 2 倍超时标记。
pub fn retry_metadata_payload(
    metadata_dir: &str,
    base: &BTreeMap<String, Value>,
) -> BTreeMap<String, Value> {
    let mut next = base.clone();
    next.insert(
        "metadataDir".to_string(),
        Value::String(metadata_dir.to_string()),
    );
    next.insert(
        METADATA_TIMEOUT_MULTIPLIER_PAYLOAD_KEY.to_string(),
        json!(RETRY_METADATA_TIMEOUT_MULTIPLIER),
    );
    next
}

/// 上游 `isFollowedMagnetMetadata` 在原始行上的便捷入口，便于调用方确认接力 GID。
pub fn followed_gid_from_raw(raw: &Aria2RawStatus) -> Option<String> {
    get_followed_bt_gid(&Aria2TaskStatus::raw(raw.clone()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engines::motrix::magnet_cleanup_quarantine::with_magnet_cleanup_artifact_paths;

    fn sample_entry() -> MagnetCacheEntry {
        MagnetCacheEntry {
            gid: "0123456789abcdef".into(),
            task_id: "task-1".into(),
            save_dir: "/downloads".into(),
            metadata_dir: "/downloads/task-1.motrix".into(),
            ..Default::default()
        }
    }

    #[test]
    fn metadata_payload_and_multiplier_roundtrip() {
        let payload = metadata_fetch_payload("/tmp/meta", INITIAL_METADATA_TIMEOUT_MULTIPLIER);
        assert_eq!(metadata_timeout_multiplier(&payload), 1);
        assert_eq!(
            payload.get("metadataDir").and_then(Value::as_str),
            Some("/tmp/meta")
        );
        let retry = retry_metadata_payload("/tmp/meta2", &payload);
        assert_eq!(metadata_timeout_multiplier(&retry), 2);
        let mut bogus = payload.clone();
        bogus.insert("metadataTimeoutMultiplier".into(), json!(3));
        assert_eq!(metadata_timeout_multiplier(&bogus), 1);
    }

    #[test]
    fn truncate_name_matches_boundary() {
        let short = "a".repeat(64);
        assert_eq!(truncate_name(&short), short);
        let long = "a".repeat(65);
        let truncated = truncate_name(&long);
        assert_eq!(truncated.chars().count(), 61);
        assert!(truncated.ends_with('…'));
    }

    #[test]
    fn not_found_requires_gid_context() {
        assert!(is_aria2_not_found_error("GID#abc is not found", "abc"));
        assert!(is_aria2_not_found_error("download not found", "abc"));
        assert!(is_aria2_not_found_error("No such gid", "abc"));
        assert!(!is_aria2_not_found_error("404 Not Found", "abc"));
        assert!(!is_aria2_not_found_error("method not found", "abc"));
        assert!(!is_aria2_not_found_error("no such host", "abc"));
        assert!(!is_aria2_not_found_error("connection refused", "abc"));
    }

    #[test]
    fn info_hash_hex_base32_and_unknown() {
        let hex = "a".repeat(40);
        assert_eq!(extract_info_hash(&format!("magnet:?xt=urn:btih:{hex}")), hex);
        let base32 = "A".repeat(32); // decodes to all-zero 20 bytes
        assert_eq!(
            extract_info_hash(&format!("magnet:?xt=urn:btih:{base32}")),
            UNKNOWN_INFO_HASH
        );
        let known = "MFRGGZDFMZTWQ2LKNNWG23TPOBYXE43U"; // "abcdefghijklmnopqrst" RFC4648
        assert_eq!(
            base32_to_hex(known),
            "6162636465666768696a6b6c6d6e6f7071727374"
        );
        assert_eq!(
            extract_info_hash("magnet:?xt=urn:btmh:1220deadbeef"),
            UNKNOWN_INFO_HASH
        );
        assert_eq!(extract_info_hash("not a magnet"), UNKNOWN_INFO_HASH);
    }

    #[test]
    fn safe_artifact_paths_accept_only_trusted_roots() {
        let entry = sample_entry();
        assert!(is_safe_swap_cleanup_artifact_path(
            &entry,
            "/downloads/task-1.motrix"
        ));
        assert!(is_safe_swap_cleanup_artifact_path(
            &entry,
            "/downloads/task-1.motrix/../task-1.motrix"
        ));
        assert!(!is_safe_swap_cleanup_artifact_path(&entry, "/etc/passwd"));
        assert!(!is_safe_swap_cleanup_artifact_path(&entry, "relative/path"));
        assert!(!is_safe_swap_cleanup_artifact_path(&entry, "/"));
        assert!(!is_safe_swap_cleanup_artifact_path(&entry, "/downloads"));

        let workspace = bt_workspace_path("task-1", "/downloads");
        let mut workspace_entry = sample_entry();
        workspace_entry.metadata_dir = workspace.clone();
        assert!(is_safe_swap_cleanup_artifact_path(
            &workspace_entry,
            &workspace
        ));

        let mut torrent_entry = sample_entry();
        torrent_entry.torrent_meta_path = Some("/cache/task-1.torrent".into());
        torrent_entry.torrent_meta_dir = Some("/cache".into());
        assert!(is_safe_swap_cleanup_artifact_path(
            &torrent_entry,
            "/cache/task-1.torrent"
        ));
        assert!(!is_safe_swap_cleanup_artifact_path(
            &torrent_entry,
            "/cache/other.torrent"
        ));
        assert!(!is_safe_swap_cleanup_artifact_path(
            &torrent_entry,
            "/other/task-1.torrent"
        ));
    }

    #[test]
    fn cleanup_backoff_is_exponential_up_to_quarantine() {
        assert_eq!(cleanup_backoff_ms(1), 5_000);
        assert_eq!(cleanup_backoff_ms(2), 10_000);
        assert_eq!(cleanup_backoff_ms(5), 80_000);
        let mut state = MagnetTrackerState::new();
        state.insert_entry(sample_entry());
        for attempt in 1..MAX_CLEANUP_ATTEMPTS {
            match state.defer_cleanup("0123456789abcdef", 1_000) {
                CleanupDeferDecision::Deferred { attempt: got, delay_ms } => {
                    assert_eq!(got, attempt);
                    assert_eq!(delay_ms, cleanup_backoff_ms(attempt));
                }
                other => panic!("unexpected {other:?}"),
            }
        }
        assert_eq!(
            state.defer_cleanup("0123456789abcdef", 2_000),
            CleanupDeferDecision::Quarantined { attempt: 6 }
        );
        let entry = state.entry("0123456789abcdef").unwrap();
        assert!(entry.quarantined);
        assert_eq!(entry.cleanup_first_failure_at, Some(1_000));
        assert_eq!(state.cleanup_result_for_gid("0123456789abcdef"), CleanupResult::Quarantined);
    }

    #[test]
    fn failed_swap_reservation_register_and_release() {
        let mut state = MagnetTrackerState::new();
        let reg = FailedSwapCleanupRegistration {
            gid: "bt-gid".into(),
            task_id: "task-1".into(),
            instance_id: "bt-1".into(),
            save_dir: "/downloads".into(),
            metadata_dir: "/downloads/task-1.motrix".into(),
            artifact_paths: vec!["/downloads/task-1.motrix".into()],
            ..Default::default()
        };
        state.reserve_failed_swap_cleanup(reg.clone());
        assert!(state.has_pending_swap_cleanup("task-1"));
        let entry = state.entry("bt-gid").unwrap();
        assert!(!entry.hidden_tombstone);
        assert!(!entry.pending_user_delete);
        assert!(!entry.quarantined);

        let mut registered = reg.clone();
        registered.delete_parent_on_success = true;
        state.register_failed_swap_cleanup(registered);
        let entry = state.entry("bt-gid").unwrap();
        assert!(entry.hidden_tombstone);
        assert!(entry.pending_user_delete);
        assert!(entry.quarantined);

        state.release_failed_swap_cleanup("wrong-task", "bt-gid");
        assert!(state.has_pending_swap_cleanup("task-1"));
        state.release_failed_swap_cleanup("task-1", "bt-gid");
        assert!(!state.has_pending_swap_cleanup("task-1"));
    }

    #[test]
    fn observe_self_heals_stale_failed_swap_shield_after_bt_owner_installed() {
        let mut state = MagnetTrackerState::new();
        state.reserve_failed_swap_cleanup(FailedSwapCleanupRegistration {
            gid: "bt-gid".into(),
            task_id: "task-1".into(),
            ..Default::default()
        });
        let raw = Aria2TaskStatus::raw(Aria2RawStatus {
            gid: "bt-gid".into(),
            status: "active".into(),
            ..Default::default()
        });
        assert!(state.observe(&raw, None));
        assert!(state.observe(&raw, Some(("other-task", true))));
        assert!(!state.observe(&raw, Some(("task-1", false))));
        assert!(state.entry("bt-gid").is_some());
        assert!(!state.observe(&raw, Some(("task-1", true))));
        assert!(state.entry("bt-gid").is_none());
    }

    #[test]
    fn cancel_resets_budget_and_marks_pending_delete() {
        let mut state = MagnetTrackerState::new();
        let mut entry = sample_entry();
        entry.cleanup_attempts = MAX_CLEANUP_ATTEMPTS;
        entry.quarantined = true;
        state.insert_entry(entry);
        let gid = state.prepare_cancel("task-1", true).unwrap();
        assert_eq!(gid, "0123456789abcdef");
        let entry = state.entry(&gid).unwrap();
        assert_eq!(entry.cleanup_attempts, 0);
        assert!(!entry.quarantined);
        assert!(entry.pending_user_delete);
        assert!(entry.hidden_tombstone);
        assert!(state.cleanup_succeeded(&gid));
        assert_eq!(state.cleanup_result_for_gid(&gid), CleanupResult::Removed);
    }

    #[test]
    fn primitive_from_persisted_restores_timeouts_and_tombstones() {
        let mut payload = metadata_fetch_payload("/downloads/task-1.motrix", 2);
        payload = with_magnet_cleanup_artifact_paths(
            &payload,
            &["/downloads/task-1.motrix".into()],
        );
        let record = PersistedMagnetInstance {
            gid: "g1".into(),
            task_id: "task-1".into(),
            task_status: TaskStatus::FetchingMetadata,
            task_final_path: "/downloads".into(),
            task_torrent_meta_path: None,
            instance_id: "metadata-1".into(),
            phase: TaskInstancePhase::MagnetMetadataResolution,
            payload,
            magnet_uri: "magnet:?xt=urn:btih:aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa".into(),
            torrent_meta_dir: Some("/cache".into()),
        };
        let entry = entry_from_persisted_instance(&record).unwrap();
        assert_eq!(entry.timeout_multiplier, 2);
        assert_eq!(entry.metadata_timeout_ms(600), 1_200_000);
        assert_eq!(entry.cleanup_attempts, 0);
        assert!(!entry.failed_swap_cleanup);

        let mut ready = record.clone();
        ready.task_status = TaskStatus::MetadataReady;
        assert!(entry_from_persisted_instance(&ready).is_none());

        let mut hidden_payload = with_magnet_cleanup_tombstone_hidden(&record.payload, true);
        hidden_payload = super::with_magnet_cleanup_quarantined(&hidden_payload, true);
        let hidden_record = PersistedMagnetInstance {
            task_status: TaskStatus::Error,
            payload: hidden_payload,
            ..record
        };
        let entry = entry_from_persisted_instance(&hidden_record).unwrap();
        assert!(entry.hidden_tombstone);
        assert!(entry.failed_swap_cleanup);
        assert!(entry.pending_user_delete);
        assert_eq!(entry.cleanup_attempts, 0);
    }

    #[test]
    fn metadata_submit_options_match_upstream_contract() {
        let options = metadata_submit_options("/tmp/meta", Some("0123456789abcdef"));
        assert_eq!(options.get("bt-metadata-only"), Some(&json!("true")));
        assert_eq!(options.get("follow-torrent"), Some(&json!("false")));
        assert_eq!(options.get("bt-load-saved-metadata"), Some(&json!("false")));
        assert_eq!(options.get("max-file-not-found"), Some(&json!("0")));
        assert_eq!(options.get("dir"), Some(&json!("/tmp/meta")));
        assert_eq!(options.get("gid"), Some(&json!("0123456789abcdef")));
    }

    #[test]
    fn read_saved_torrent_base64_picks_newest_file() {
        let dir = std::env::temp_dir().join(format!(
            "qw-magnet-tracker-test-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("old.torrent"), b"old").unwrap();
        std::thread::sleep(std::time::Duration::from_millis(20));
        fs::write(dir.join("new.torrent"), b"new-bytes").unwrap();
        fs::write(dir.join("ignore.txt"), b"ignored").unwrap();
        let encoded = read_saved_torrent_base64(dir.to_str().unwrap()).unwrap();
        let decoded = base64::engine::general_purpose::STANDARD
            .decode(encoded)
            .unwrap();
        assert_eq!(decoded, b"new-bytes");
        let _ = fs::remove_dir_all(&dir);
    }
}
