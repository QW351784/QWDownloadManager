//! 逐行移植自 Motrix `src/core/engine/aria2/translate.ts`、
//! `src/core/task/path-length.ts`、`src/core/task/paths.ts`、
//! `src/shared/utils/share-ratio.ts` 与 `src/core/task/apply-terminal-transition.ts`
//! （MIT License，Copyright (c) 2018-present Dr_rOot）。

use crate::engines::motrix::dns_fallback::is_unreachable_route_failure;
use crate::engines::motrix::types::*;
use regex::Regex;
use std::path::Path;
use std::sync::LazyLock;
use std::time::{SystemTime, UNIX_EPOCH};

pub const INCOMPLETE_SUFFIX: &str = ".motrix";

/// 引擎为扩展长度命名空间添加的最长前缀。
const ENGINE_LONG_PATH_PREFIX: &str = r"\\?\UNC\";
/// 引擎可打开 Windows 路径可用的 UTF-16 单元数（32767-8）。
pub const WINDOWS_MAX_PATH: usize = 32_767 - 8;
/// 已带该前缀的路径绕过 MAX_PATH 解析。
const LONG_PATH_PREFIX: &str = r"\\?\";

static FILE_OPEN_MESSAGE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?s)^Failed to open the file (.+), cause: ").unwrap());

pub fn to_temp_path(path: &str) -> String {
    if path.ends_with(INCOMPLETE_SUFFIX) {
        path.to_string()
    } else {
        format!("{path}{INCOMPLETE_SUFFIX}")
    }
}

pub fn to_final_path(path: &str) -> String {
    path.strip_suffix(INCOMPLETE_SUFFIX)
        .unwrap_or(path)
        .to_string()
}

pub fn is_temp_path(path: &str) -> bool {
    path.ends_with(INCOMPLETE_SUFFIX)
}

/// 对应上游 `shareRatio`。
pub fn share_ratio(uploaded_bytes: f64, total_bytes: f64) -> f64 {
    if total_bytes > 0.0 && total_bytes.is_finite() && uploaded_bytes.is_finite() {
        uploaded_bytes.max(0.0) / total_bytes
    } else {
        0.0
    }
}

// ─── Path length ──────────────────────────────────────────────

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PathLengthOverrun {
    pub length: usize,
    pub limit: usize,
}

/// 报告平台无法打开的路径，可容纳时返回 None。仅 win32 有整路径上限。
pub fn exceeds_path_limit(file_path: &str, platform: &str) -> Option<PathLengthOverrun> {
    if platform != "win32" {
        return None;
    }
    if file_path.starts_with(LONG_PATH_PREFIX) {
        return None;
    }
    let length = file_path.encode_utf16().count();
    if length <= WINDOWS_MAX_PATH {
        return None;
    }
    Some(PathLengthOverrun {
        length,
        limit: WINDOWS_MAX_PATH,
    })
}

/// 从 aria2 的 `Failed to open the file %s, cause: %s` 恢复目标路径。
pub fn extract_aria2_file_path(error_message: Option<&str>) -> Option<String> {
    let message = error_message?;
    FILE_OPEN_MESSAGE
        .captures(message)
        .and_then(|caps| caps.get(1))
        .map(|m| m.as_str().to_string())
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PathOverrun {
    pub length: usize,
    pub limit: usize,
    pub path: String,
}

/// 最严重的超长路径（而非第一条），让错误指向用户真正需要缩短的路径。
pub fn find_path_overrun(candidates: &[String], platform: &str) -> Option<PathOverrun> {
    let mut worst: Option<PathOverrun> = None;
    for candidate in candidates {
        if candidate.is_empty() {
            continue;
        }
        let Some(overrun) = exceeds_path_limit(candidate, platform) else {
            continue;
        };
        if worst
            .as_ref()
            .map(|w| overrun.length > w.length)
            .unwrap_or(true)
        {
            worst = Some(PathOverrun {
                length: overrun.length,
                limit: overrun.limit,
                path: candidate.clone(),
            });
        }
    }
    worst
}

// ─── Status Translation ───────────────────────────────────────

pub fn translate_status(raw: &Aria2TaskStatus) -> TaskStatus {
    if raw.base.status == "active" && raw.base.seeder == "true" && raw.base.bittorrent.is_some() {
        return TaskStatus::Seeding;
    }
    if raw.base.status == "active" && raw.base.total_length == "0" && raw.base.bittorrent.is_some()
    {
        return TaskStatus::FetchingMetadata;
    }
    match raw.base.status.as_str() {
        "active" => TaskStatus::Downloading,
        "waiting" => TaskStatus::Queued,
        "paused" => TaskStatus::Paused,
        "complete" => TaskStatus::Completed,
        "error" => TaskStatus::Error,
        "removed" => TaskStatus::Removed,
        _ => TaskStatus::Error,
    }
}

pub fn translate_error_code(raw: Option<&str>) -> Option<DownloadErrorCode> {
    let normalized = raw.map(str::trim).unwrap_or("");
    if normalized.is_empty() || normalized == "0" {
        return None;
    }
    if !normalized.chars().all(|c| c.is_ascii_digit()) {
        return Some(DownloadErrorCode::Unknown);
    }
    let code = normalized.parse::<i64>().unwrap_or(i64::MAX);
    Some(match code {
        2 | 5 => DownloadErrorCode::Timeout,
        3 | 4 => DownloadErrorCode::NotFound,
        6 | 19 => DownloadErrorCode::NetworkError,
        9 => DownloadErrorCode::DiskFull,
        11 | 13 | 14 | 15 | 16 | 17 | 18 => DownloadErrorCode::FileWriteError,
        23 => DownloadErrorCode::TooManyRedirects,
        24 => DownloadErrorCode::Unauthorized,
        8 | 21 | 22 | 29 => DownloadErrorCode::ServerError,
        25 | 26 | 27 => DownloadErrorCode::BtMetadataFailed,
        10 | 32 => DownloadErrorCode::ChecksumMismatch,
        _ => DownloadErrorCode::Unknown,
    })
}

fn is_file_access_error_code(code: i64) -> bool {
    matches!(code, 13 | 14 | 15 | 16 | 17 | 18)
}

/// 用 aria2 消息细化 `translate_error_code`。
pub fn classify_terminal_error(
    raw_error_code: Option<&str>,
    raw_error_message: Option<&str>,
    platform: &str,
) -> TerminalErrorClassification {
    let error_code = translate_error_code(raw_error_code);
    let none = TerminalErrorClassification {
        error_code,
        error_detail_key: None,
        error_detail_params: None,
    };
    let Some(code) = error_code else {
        return none;
    };
    let trimmed_code = raw_error_code.map(str::trim).unwrap_or("");
    let trimmed_message = raw_error_message.map(str::trim);
    if trimmed_code == "1" && trimmed_message == Some("Errors occurred while binding port.") {
        return TerminalErrorClassification {
            error_code: Some(DownloadErrorCode::BtPortBindFailed),
            error_detail_key: None,
            error_detail_params: None,
        };
    }
    if trimmed_code == "1"
        && (is_unreachable_route_failure(raw_error_message)
            || raw_error_message
                .map(|m| m.starts_with("SSL/TLS handshake failure:"))
                .unwrap_or(false))
    {
        return TerminalErrorClassification {
            error_code: Some(DownloadErrorCode::NetworkError),
            error_detail_key: None,
            error_detail_params: None,
        };
    }
    let numeric = trimmed_code.parse::<i64>().unwrap_or(i64::MAX);
    if !is_file_access_error_code(numeric) {
        return none;
    }
    let Some(file_path) = extract_aria2_file_path(raw_error_message) else {
        return none;
    };
    let Some(overrun) = exceeds_path_limit(&file_path, platform) else {
        return none;
    };
    let mut params = std::collections::BTreeMap::new();
    params.insert("length".into(), overrun.length.to_string());
    params.insert("limit".into(), overrun.limit.to_string());
    params.insert("path".into(), file_path);
    TerminalErrorClassification {
        error_code: Some(DownloadErrorCode::PathTooLong),
        error_detail_key: Some("task.error.detail.pathTooLong".into()),
        error_detail_params: Some(params),
    }
}

fn first_file(raw: &Aria2TaskStatus) -> Option<Aria2FileFirst> {
    raw.first_file()
}

// ─── Task Type Detection ──────────────────────────────────────

pub fn detect_task_type(raw: &Aria2TaskStatus) -> TaskType {
    let first_uri = first_file(raw)
        .and_then(|file| file.uris.first().cloned())
        .map(|uri| uri.uri)
        .unwrap_or_default();
    if first_uri.starts_with("magnet:") {
        return TaskType::Magnet;
    }
    if first_uri.starts_with("ftp://") {
        return TaskType::Ftp;
    }
    if raw.base.bittorrent.is_some() {
        return TaskType::Bt;
    }
    TaskType::Http
}

// ─── Progress & ETA ───────────────────────────────────────────

fn js_number(raw: &str) -> f64 {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return 0.0;
    }
    trimmed.parse::<f64>().unwrap_or(0.0)
}

fn js_u64(raw: &str) -> u64 {
    let value = js_number(raw);
    if value.is_finite() && value > 0.0 {
        value as u64
    } else {
        0
    }
}

pub fn compute_progress(total_length: &str, completed_length: &str) -> f64 {
    let total = js_number(total_length);
    let completed = js_number(completed_length);
    if total == 0.0 {
        0.0
    } else {
        completed / total
    }
}

pub fn compute_eta(total_length: &str, completed_length: &str, download_speed: &str) -> u64 {
    let remaining = js_number(total_length) - js_number(completed_length);
    let speed = js_number(download_speed);
    if speed == 0.0 || remaining <= 0.0 {
        return 0;
    }
    (remaining / speed).round().max(0.0) as u64
}

// ─── Name & URI Extraction ────────────────────────────────────

pub fn extract_name(raw: &Aria2TaskStatus) -> String {
    if let Some(bt) = &raw.base.bittorrent {
        if !bt.info.name.is_empty() {
            return bt.info.name.clone();
        }
    }
    if let Some(file) = first_file(raw) {
        if !file.path.is_empty() {
            let last = file.path.rsplit('/').next().unwrap_or("");
            return if last.is_empty() {
                file.path.clone()
            } else {
                last.to_string()
            };
        }
    }
    if let Some(first_uri) = first_file(raw).and_then(|file| file.uris.first().cloned()) {
        if !first_uri.uri.is_empty() {
            if let Ok(url) = url::Url::parse(&first_uri.uri) {
                let path = url.path();
                let last = path.rsplit('/').next().unwrap_or("");
                return if last.is_empty() {
                    raw.base.gid.clone()
                } else {
                    last.to_string()
                };
            }
            return raw.base.gid.clone();
        }
    }
    raw.base.gid.clone()
}

pub fn extract_uris(raw: &Aria2TaskStatus) -> Vec<String> {
    if let Some(meta) = &raw.file_metadata {
        return meta.uris.clone();
    }
    let mut seen = std::collections::HashSet::new();
    let mut uris = Vec::new();
    if let Some(files) = &raw.base.files {
        for file in files {
            for u in &file.uris {
                if seen.insert(u.uri.clone()) {
                    uris.push(u.uri.clone());
                }
            }
        }
    }
    uris
}

// ─── BT Extension ────────────────────────────────────────────

pub fn translate_bt_extension(raw: &Aria2TaskStatus) -> Option<BtExtension> {
    let bt = raw.base.bittorrent.as_ref()?;
    let selected_files = match &raw.file_metadata {
        Some(meta) => meta.selected_files.clone(),
        None => raw
            .base
            .files
            .as_deref()
            .unwrap_or(&[])
            .iter()
            .filter(|file| file.selected == "true")
            .map(|file| file.index.parse::<isize>().unwrap_or(1).saturating_sub(1) as usize)
            .collect(),
    };
    Some(BtExtension {
        peers: js_u64(&raw.base.connections) as usize,
        seeds: js_u64(&raw.base.num_seeders) as usize,
        ratio: share_ratio(
            js_number(&raw.base.upload_length),
            js_number(&raw.base.total_length),
        ),
        trackers: bt.announce_list.iter().flatten().cloned().collect(),
        selected_files,
        peers_in_swarm: 0,
        seeds_in_swarm: 0,
        announce_list: bt.announce_list.clone(),
        comment: bt.comment.clone(),
        is_private: false,
        magnet_uri: None,
        sequential_download: false,
    })
}

// ─── Path Derivation ─────────────────────────────────────────

fn path_basename(path: &str) -> String {
    #[cfg(windows)]
    {
        path.rsplit(['/', '\\']).next().unwrap_or("").to_string()
    }
    #[cfg(not(windows))]
    {
        path.rsplit('/').next().unwrap_or("").to_string()
    }
}

fn path_join(dir: &str, name: &str) -> String {
    Path::new(dir).join(name).to_string_lossy().into_owned()
}

pub fn derive_paths_from_raw(raw: &Aria2TaskStatus) -> DerivedPaths {
    let task_type = detect_task_type(raw);
    let is_bt = matches!(task_type, TaskType::Bt | TaskType::Magnet);
    if is_bt {
        let disk_path = raw.base.dir.clone();
        let final_path = to_final_path(&disk_path);
        let final_name = if final_path.is_empty() {
            String::new()
        } else {
            path_basename(&final_path)
        };
        return DerivedPaths {
            disk_path,
            final_path,
            final_name,
        };
    }
    let file_path = first_file(raw).map(|file| file.path).unwrap_or_default();
    let disk_path = if !file_path.is_empty() {
        file_path
    } else if !raw.base.dir.is_empty() {
        path_join(&raw.base.dir, &extract_name(raw))
    } else {
        String::new()
    };
    if disk_path.is_empty() {
        return DerivedPaths::default();
    }
    let final_path = to_final_path(&disk_path);
    DerivedPaths {
        disk_path,
        final_path: final_path.clone(),
        final_name: path_basename(&final_path),
    }
}

// ─── Full Task Translation ────────────────────────────────────

fn system_time_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

pub fn translate_raw_to_task(raw: &Aria2TaskStatus) -> DownloadTask {
    translate_raw_to_task_at(raw, system_time_ms())
}

pub fn translate_raw_to_task_at(raw: &Aria2TaskStatus, now: i64) -> DownloadTask {
    let status = translate_status(raw);
    let derived_paths = derive_paths_from_raw(raw);
    let display_name = to_final_path(&extract_name(raw));
    let task_type = detect_task_type(raw);
    let kind = if matches!(task_type, TaskType::Bt | TaskType::Magnet) {
        TaskKind::Bt
    } else {
        TaskKind::Direct
    };
    let phase = if kind == TaskKind::Bt {
        TaskInstancePhase::BtDownload
    } else {
        TaskInstancePhase::HttpDownload
    };
    let total_bytes = js_u64(&raw.base.total_length);
    let downloaded_bytes = js_u64(&raw.base.completed_length);
    let synth_instance = TaskInstance {
        instance_id: format!("adopted:{}", raw.base.gid),
        motrix_id: String::new(),
        gid: if raw.base.gid.is_empty() {
            None
        } else {
            Some(raw.base.gid.clone())
        },
        phase,
        status,
        progress: if total_bytes > 0 {
            ((downloaded_bytes as f64 * 100.0) / total_bytes as f64)
                .round()
                .min(100.0) as u64
        } else {
            0
        },
        total_bytes,
        downloaded_bytes,
        uploaded_bytes: js_u64(&raw.base.upload_length),
        disk_path: derived_paths.disk_path.clone(),
        transition_phase: TransitionPhase::Idle,
        uris: extract_uris(raw),
        uri_hash: None,
        payload: std::collections::BTreeMap::new(),
        created_at: now,
        updated_at: now,
    };

    let classification = classify_terminal_error(
        raw.base.error_code.as_deref(),
        raw.base.error_message.as_deref(),
        std::env::consts::OS,
    );
    let (finished_at, error_message, error_code, error_detail_key, error_detail_params) =
        if matches!(status, TaskStatus::Completed | TaskStatus::Error) {
            (
                Some(now),
                if status == TaskStatus::Error {
                    raw.base.error_message.clone()
                } else {
                    None
                },
                classification.error_code,
                classification.error_detail_key.clone(),
                classification.error_detail_params.clone(),
            )
        } else {
            (None, None, None, None, None)
        };

    DownloadTask {
        id: raw.base.gid.clone(),
        engine_task_id: raw.base.gid.clone(),
        name: display_name.clone(),
        kind,
        task_type,
        status,
        progress: compute_progress(&raw.base.total_length, &raw.base.completed_length),
        total_bytes,
        downloaded_bytes,
        download_speed: js_u64(&raw.base.download_speed),
        upload_speed: js_u64(&raw.base.upload_speed),
        eta_seconds: compute_eta(
            &raw.base.total_length,
            &raw.base.completed_length,
            &raw.base.download_speed,
        ),
        save_dir: raw.base.dir.clone(),
        created_at: now,
        updated_at: now,
        finished_at,
        error_message,
        uris: extract_uris(raw),
        uploaded_bytes: js_u64(&raw.base.upload_length),
        uploaded_bytes_baseline: 0,
        file_count: match &raw.file_metadata {
            Some(meta) => meta.file_count,
            None => raw.base.files.as_ref().map(|f| f.len()).unwrap_or(0),
        },
        connections: js_u64(&raw.base.connections),
        piece_length: js_u64(&raw.base.piece_length),
        info_hash: raw.base.info_hash.clone(),
        error_code,
        error_detail_key,
        error_detail_params,
        metadata_progress: 0,
        priority: 0,
        category: None,
        dl_limit: 0,
        ul_limit: 0,
        filename: display_name,
        size_when_done: total_bytes,
        bt: translate_bt_extension(raw),
        disk_path: derived_paths.disk_path,
        final_path: derived_paths.final_path,
        final_name: derived_paths.final_name,
        transition_phase: TransitionPhase::Idle,
        torrent_meta_path: None,
        source: "user".into(),
        source_meta: None,
        instances: vec![synth_instance],
    }
}

// ─── File Translation ─────────────────────────────────────────

pub fn translate_raw_file(raw: &Aria2RawFile) -> TaskFile {
    TaskFile {
        index: raw.index.parse::<isize>().unwrap_or(1).saturating_sub(1) as usize,
        path: raw.path.clone(),
        size: js_u64(&raw.length),
        completed_bytes: js_u64(&raw.completed_length),
        selected: raw.selected == "true",
    }
}

// ─── Peer Translation ─────────────────────────────────────────

/// 手工解码 `%XX` 字节，保留 0xff 等非 UTF-8 原始字节。
pub fn decode_aria2_peer_id(encoded: &str) -> Vec<u8> {
    let bytes = encoded.as_bytes();
    let mut out = Vec::new();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            let hex = std::str::from_utf8(&bytes[i + 1..i + 3]).ok();
            if let Some(byte) = hex.and_then(|h| u8::from_str_radix(h, 16).ok()) {
                out.push(byte);
                i += 3;
                continue;
            }
        }
        // charCodeAt(i) & 0xff；按 UTF-16 单元低字节处理。
        let ch = encoded[i..].chars().next().unwrap();
        let mut units = [0u16; 2];
        for unit in ch.encode_utf16(&mut units) {
            out.push((*unit & 0xff) as u8);
        }
        i += ch.len_utf8();
    }
    out
}

/// 按十六进制半字节统计置位比例；无效字符跳过。
pub fn bitfield_progress(hex: &str) -> f64 {
    if hex.is_empty() {
        return 0.0;
    }
    let mut total = 0u32;
    let mut set = 0u32;
    for ch in hex.chars() {
        let Some(nibble) = ch.to_digit(16) else {
            continue;
        };
        total += 4;
        set += nibble.count_ones();
    }
    if total == 0 {
        0.0
    } else {
        set as f64 / total as f64
    }
}

fn identify_peer_client(peer_id: &[u8]) -> Option<(String, Option<String>)> {
    if peer_id.len() != 20 {
        return None;
    }
    let text = String::from_utf8_lossy(peer_id);
    if text.starts_with("-") {
        // Azureus / BEP 3 风格：-XX0000-
        if let Some(rest) = text.strip_prefix('-') {
            if rest.len() >= 7 {
                // 通用 Azureus 风格：-XXvvvv-
                let code = &rest[0..2];
                let version = &rest[2..6];
                if rest.as_bytes().get(6) == Some(&b'-') {
                    let client = match code {
                        "qB" => Some("qBittorrent"),
                        "UT" => Some("µTorrent"),
                        "TR" => Some("Transmission"),
                        "DE" => Some("Deluge"),
                        "AZ" => Some("Azureus"),
                        "LT" => Some("libtorrent"),
                        "BT" => Some("BitTorrent"),
                        "BC" => Some("BitComet"),
                        "KT" => Some("KTorrent"),
                        "PI" => Some("PicoTorrent"),
                        "FD" => Some("Free Download Manager"),
                        _ => None,
                    };
                    if let Some(client) = client {
                        let version = if version.chars().all(|c| c.is_ascii_digit()) {
                            Some(
                                version
                                    .chars()
                                    .map(|c| c.to_string())
                                    .collect::<Vec<_>>()
                                    .join("."),
                            )
                        } else {
                            None
                        };
                        return Some((client.to_string(), version));
                    }
                }
            }
        }
        // Shadow 风格：-XX... 忽略未知
        return None;
    }
    if text.starts_with("M") && text.len() >= 8 && text.as_bytes()[1].is_ascii_uppercase() {
        return match &text[1..3] {
            "4T" => Some(("Tixati".into(), None)),
            _ => None,
        };
    }
    if text.starts_with("T03") {
        return Some(("Transmission".into(), None));
    }
    if text.starts_with("XBT") {
        return Some(("XBT Client".into(), None));
    }
    None
}

pub fn translate_peer(raw: &Aria2RawPeer) -> TaskPeer {
    let port = raw
        .port
        .trim()
        .parse::<u32>()
        .unwrap_or(0)
        .min(u16::MAX as u32) as u16;
    let buffer = decode_aria2_peer_id(&raw.peer_id);
    let (client, version) = identify_peer_client(&buffer)
        .map(|(c, v)| (Some(c), v))
        .unwrap_or((None, None));
    TaskPeer {
        id: format!("{}:{}", raw.ip, port),
        ip: raw.ip.clone(),
        port,
        client,
        client_version: version,
        progress: bitfield_progress(&raw.bitfield),
        down_speed: raw.download_speed.trim().parse::<i64>().unwrap_or(0).max(0) as u64,
        up_speed: raw.upload_speed.trim().parse::<i64>().unwrap_or(0).max(0) as u64,
        seeder: raw.seeder == "true",
        am_choking: raw.am_choking == "true",
        peer_choking: raw.peer_choking == "true",
    }
}

// ─── Global Stats Translation ─────────────────────────────────

pub fn translate_global_stat(raw: &Aria2RawGlobalStat) -> GlobalStats {
    GlobalStats {
        total_download_speed: js_u64(&raw.download_speed),
        total_upload_speed: js_u64(&raw.upload_speed),
        active_tasks: js_u64(&raw.num_active),
        waiting_tasks: js_u64(&raw.num_waiting),
        stopped_tasks: js_u64(&raw.num_stopped),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn make_raw(overrides: impl FnOnce(&mut Aria2RawStatus)) -> Aria2TaskStatus {
        let mut base = Aria2RawStatus {
            gid: "gid-test".into(),
            status: "active".into(),
            total_length: "1000".into(),
            completed_length: "500".into(),
            upload_length: "0".into(),
            download_speed: "0".into(),
            upload_speed: "0".into(),
            connections: "0".into(),
            num_seeders: "0".into(),
            seeder: "false".into(),
            piece_length: "1000".into(),
            num_pieces: "1".into(),
            dir: "/downloads".into(),
            files: Some(vec![Aria2RawFile {
                index: "1".into(),
                path: "/downloads/sample.bin.motrix".into(),
                length: "1000".into(),
                completed_length: "500".into(),
                selected: "true".into(),
                uris: vec![Aria2RawUri {
                    uri: "http://example.com/sample.bin".into(),
                    status: "used".into(),
                }],
            }]),
            ..Default::default()
        };
        overrides(&mut base);
        Aria2TaskStatus::raw(base)
    }

    #[test]
    fn bt_port_bind_failure_classification() {
        let raw = make_raw(|b| {
            b.status = "error".into();
            b.error_code = Some("1".into());
            b.error_message = Some("Errors occurred while binding port.\n".into());
            b.bittorrent = Some(Aria2RawBtInfo {
                mode: "single".into(),
                info: Aria2BtInfoName {
                    name: "sample".into(),
                },
                ..Default::default()
            });
        });
        let task = translate_raw_to_task_at(&raw, 100);
        assert_eq!(task.status, TaskStatus::Error);
        assert_eq!(task.error_code, Some(DownloadErrorCode::BtPortBindFailed));
        assert_eq!(
            task.error_message.as_deref(),
            Some("Errors occurred while binding port.\n")
        );
    }

    #[test]
    fn terminal_error_classification_table() {
        let cases: Vec<(Option<&str>, Option<&str>, Option<DownloadErrorCode>)> = vec![
            (Some("1"), Some("Permission denied"), Some(DownloadErrorCode::Unknown)),
            (Some("1"), Some("SSL/TLS handshake failure: protocol error"), Some(DownloadErrorCode::NetworkError)),
            (Some("1"), Some("SSL/TLS handshake failure: hostname does not match"), Some(DownloadErrorCode::NetworkError)),
            (Some("1"), Some("Failed to bind a socket"), Some(DownloadErrorCode::Unknown)),
            (Some("1"), Some("Network problem has occurred. cause:A socket operation was attempted to an unreachable network"), Some(DownloadErrorCode::NetworkError)),
            (Some("1"), Some("Network problem has occurred. cause:Network is unreachable"), Some(DownloadErrorCode::NetworkError)),
            (Some("1"), Some("Could not open /tmp/Errors occurred while binding port."), Some(DownloadErrorCode::Unknown)),
            (Some("1"), None, Some(DownloadErrorCode::Unknown)),
            (Some("13"), Some("Errors occurred while binding port."), Some(DownloadErrorCode::FileWriteError)),
            (Some("0"), Some("Errors occurred while binding port."), None),
        ];
        for (code, msg, expected) in cases {
            assert_eq!(
                classify_terminal_error(code, msg, "linux").error_code,
                expected,
                "{code:?} {msg:?}"
            );
        }
    }

    #[test]
    fn derive_paths_and_display_name() {
        let derived = derive_paths_from_raw(&make_raw(|_| {}));
        assert_eq!(derived.disk_path, "/downloads/sample.bin.motrix");
        assert_eq!(derived.final_path, "/downloads/sample.bin");
        assert_eq!(derived.final_name, "sample.bin");

        let legacy = derive_paths_from_raw(&make_raw(|b| {
            b.files.as_mut().unwrap()[0].path = "/downloads/legacy.bin".into();
        }));
        assert_eq!(legacy.final_path, "/downloads/legacy.bin");
        assert_eq!(legacy.final_name, "legacy.bin");

        let bt = derive_paths_from_raw(&make_raw(|b| {
            b.dir = "/downloads/torrent-root.motrix".into();
            b.bittorrent = Some(Aria2RawBtInfo {
                mode: "multi".into(),
                info: Aria2BtInfoName {
                    name: "torrent-root".into(),
                },
                ..Default::default()
            });
        }));
        assert_eq!(bt.disk_path, "/downloads/torrent-root.motrix");
        assert_eq!(bt.final_path, "/downloads/torrent-root");
        assert_eq!(bt.final_name, "torrent-root");

        let empty = derive_paths_from_raw(&make_raw(|b| {
            b.dir = String::new();
            b.files = Some(vec![]);
        }));
        assert_eq!(empty, DerivedPaths::default());
    }

    #[test]
    fn task_path_fields_and_bt_selected_indices() {
        let task = translate_raw_to_task_at(&make_raw(|_| {}), 42);
        assert_eq!(task.task_type, TaskType::Http);
        assert_eq!(task.kind, TaskKind::Direct);
        assert_eq!(task.disk_path, "/downloads/sample.bin.motrix");
        assert_eq!(task.final_path, "/downloads/sample.bin");
        assert_eq!(task.final_name, "sample.bin");
        assert_eq!(task.name, "sample.bin");
        assert_eq!(task.filename, "sample.bin");
        assert_eq!(task.piece_length, 1000);
        assert_eq!(task.transition_phase, TransitionPhase::Idle);
        assert_eq!(task.torrent_meta_path, None);
        assert_eq!(task.instances.len(), 1);
        assert_eq!(task.instances[0].instance_id, "adopted:gid-test");
        assert_eq!(task.instances[0].progress, 50);
        assert_eq!(task.finished_at, None);
        assert_eq!(task.source, "user");

        let bt = translate_raw_to_task_at(
            &make_raw(|b| {
                b.bittorrent = Some(Aria2RawBtInfo {
                    mode: "multi".into(),
                    info: Aria2BtInfoName {
                        name: "my-torrent".into(),
                    },
                    ..Default::default()
                });
                b.files = Some(vec![
                    Aria2RawFile {
                        index: "1".into(),
                        path: "/downloads/my-torrent.motrix/a.bin".into(),
                        length: "400".into(),
                        selected: "true".into(),
                        ..Default::default()
                    },
                    Aria2RawFile {
                        index: "3".into(),
                        path: "/downloads/my-torrent.motrix/c.bin".into(),
                        length: "600".into(),
                        selected: "true".into(),
                        ..Default::default()
                    },
                ]);
            }),
            42,
        );
        assert_eq!(bt.task_type, TaskType::Bt);
        assert_eq!(bt.bt.as_ref().unwrap().selected_files, vec![0, 2]);
    }

    #[test]
    fn status_metadata_and_translation_rules() {
        let bt = make_raw(|b| {
            b.total_length = "0".into();
            b.bittorrent = Some(Aria2RawBtInfo::default());
        });
        assert_eq!(translate_status(&bt), TaskStatus::FetchingMetadata);
        let http = make_raw(|b| b.total_length = "0".into());
        assert_eq!(translate_status(&http), TaskStatus::Downloading);
        let seeding = make_raw(|b| {
            b.seeder = "true".into();
            b.bittorrent = Some(Aria2RawBtInfo::default());
        });
        assert_eq!(translate_status(&seeding), TaskStatus::Seeding);
        assert_eq!(
            translate_status(&make_raw(|b| b.status = "error".into())),
            TaskStatus::Error
        );
    }

    #[test]
    fn error_code_table() {
        let expected: &[(i32, Option<DownloadErrorCode>)] = &[
            (0, None),
            (1, Some(DownloadErrorCode::Unknown)),
            (2, Some(DownloadErrorCode::Timeout)),
            (3, Some(DownloadErrorCode::NotFound)),
            (4, Some(DownloadErrorCode::NotFound)),
            (5, Some(DownloadErrorCode::Timeout)),
            (6, Some(DownloadErrorCode::NetworkError)),
            (7, Some(DownloadErrorCode::Unknown)),
            (8, Some(DownloadErrorCode::ServerError)),
            (9, Some(DownloadErrorCode::DiskFull)),
            (10, Some(DownloadErrorCode::ChecksumMismatch)),
            (11, Some(DownloadErrorCode::FileWriteError)),
            (12, Some(DownloadErrorCode::Unknown)),
            (13, Some(DownloadErrorCode::FileWriteError)),
            (14, Some(DownloadErrorCode::FileWriteError)),
            (15, Some(DownloadErrorCode::FileWriteError)),
            (16, Some(DownloadErrorCode::FileWriteError)),
            (17, Some(DownloadErrorCode::FileWriteError)),
            (18, Some(DownloadErrorCode::FileWriteError)),
            (19, Some(DownloadErrorCode::NetworkError)),
            (20, Some(DownloadErrorCode::Unknown)),
            (21, Some(DownloadErrorCode::ServerError)),
            (22, Some(DownloadErrorCode::ServerError)),
            (23, Some(DownloadErrorCode::TooManyRedirects)),
            (24, Some(DownloadErrorCode::Unauthorized)),
            (25, Some(DownloadErrorCode::BtMetadataFailed)),
            (26, Some(DownloadErrorCode::BtMetadataFailed)),
            (27, Some(DownloadErrorCode::BtMetadataFailed)),
            (28, Some(DownloadErrorCode::Unknown)),
            (29, Some(DownloadErrorCode::ServerError)),
            (30, Some(DownloadErrorCode::Unknown)),
            (31, Some(DownloadErrorCode::Unknown)),
            (32, Some(DownloadErrorCode::ChecksumMismatch)),
        ];
        for (code, result) in expected {
            assert_eq!(
                translate_error_code(Some(&code.to_string())),
                *result,
                "{code}"
            );
        }
        assert_eq!(translate_error_code(None), None);
        assert_eq!(translate_error_code(Some("")), None);
        assert_eq!(translate_error_code(Some("   ")), None);
        assert_eq!(
            translate_error_code(Some("invalid")),
            Some(DownloadErrorCode::Unknown)
        );
        assert_eq!(
            translate_error_code(Some("33")),
            Some(DownloadErrorCode::Unknown)
        );
    }

    #[test]
    fn peer_decoding_and_progress() {
        assert_eq!(
            decode_aria2_peer_id("%2DqB4670%2DaBcDeFgHiJkL"),
            b"-qB4670-aBcDeFgHiJkL".to_vec()
        );
        assert_eq!(decode_aria2_peer_id("%FF%FE%FD"), vec![0xff, 0xfe, 0xfd]);
        assert_eq!(decode_aria2_peer_id("abc"), b"abc".to_vec());
        assert_eq!(bitfield_progress(""), 0.0);
        assert_eq!(bitfield_progress("ff"), 1.0);
        assert_eq!(bitfield_progress("f0"), 0.5);
        assert_eq!(bitfield_progress("ff??"), 1.0);
    }

    #[test]
    fn peer_translation_flags_and_client() {
        let raw = Aria2RawPeer {
            ip: "192.168.1.10".into(),
            port: "6881".into(),
            peer_id: "%2DqB4670%2DaBcDeFgHiJkL".into(),
            bitfield: "ffff".into(),
            am_choking: "false".into(),
            peer_choking: "true".into(),
            seeder: "false".into(),
            download_speed: "12345".into(),
            upload_speed: "0".into(),
        };
        let peer = translate_peer(&raw);
        assert_eq!(peer.id, "192.168.1.10:6881");
        assert_eq!(peer.client.as_deref(), Some("qBittorrent"));
        assert_eq!(peer.progress, 1.0);
        assert_eq!(peer.down_speed, 12345);
        assert!(!peer.seeder && peer.peer_choking && !peer.am_choking);

        let unknown = translate_peer(&Aria2RawPeer {
            peer_id: "x".repeat(20),
            ..raw.clone()
        });
        assert_eq!(unknown.client, None);
        assert_eq!(unknown.client_version, None);
        let empty = translate_peer(&Aria2RawPeer {
            peer_id: String::new(),
            ..raw
        });
        assert_eq!(empty.client, None);
    }

    #[test]
    fn path_limit_classification() {
        let over_limit = format!("F:\\\\{}", "a".repeat(WINDOWS_MAX_PATH));
        let result = classify_terminal_error(
            Some("16"),
            Some(&format!(
                "Failed to open the file {over_limit}, cause: The filename or extension is too long."
            )),
            "win32",
        );
        assert_eq!(result.error_code, Some(DownloadErrorCode::PathTooLong));
        assert_eq!(
            result.error_detail_key.as_deref(),
            Some("task.error.detail.pathTooLong")
        );
        let params = result.error_detail_params.unwrap();
        assert_eq!(
            params["length"],
            over_limit.encode_utf16().count().to_string()
        );
        assert_eq!(params["limit"], WINDOWS_MAX_PATH.to_string());
        assert_eq!(params["path"], over_limit);

        let issue_2183 = r"F:\Game\Dead Cells (2018).motrix\Dead Cells (2018)\Bonuses\Dead Cells - Demake Soundtrack\FLAC Yoann Laulan - Dead Cells - Soundtrack Part 2 (Demake) FLAC\Yoann Laulan - Dead Cells - Soundtrack Part 2 (Demake) - 21 The Time Keeper Formerly Known As Assassin.flac";
        assert_eq!(
            classify_terminal_error(
                Some("16"),
                Some(&format!(
                    "Failed to open the file {issue_2183}, cause: Access is denied."
                )),
                "win32"
            )
            .error_code,
            Some(DownloadErrorCode::FileWriteError)
        );
        assert_eq!(
            classify_terminal_error(
                Some("16"),
                Some("Failed to open the file C:/d/a.bin, cause: Access is denied."),
                "win32"
            ),
            TerminalErrorClassification {
                error_code: Some(DownloadErrorCode::FileWriteError),
                error_detail_key: None,
                error_detail_params: None,
            }
        );
        assert_eq!(
            classify_terminal_error(
                Some("16"),
                Some(&format!(
                    "Failed to open the file {over_limit}, cause: nope"
                )),
                "darwin"
            )
            .error_code,
            Some(DownloadErrorCode::FileWriteError)
        );
        assert_eq!(
            classify_terminal_error(
                Some("6"),
                Some(&format!(
                    "Failed to open the file {over_limit}, cause: nope"
                )),
                "win32"
            )
            .error_code,
            Some(DownloadErrorCode::NetworkError)
        );
        assert_eq!(
            classify_terminal_error(Some("0"), None, "win32"),
            TerminalErrorClassification::default()
        );
    }

    #[test]
    fn extract_name_uris_and_global_stat() {
        let raw = make_raw(|_| {});
        assert_eq!(extract_name(&raw), "sample.bin.motrix");
        assert_eq!(extract_uris(&raw), vec!["http://example.com/sample.bin"]);
        let stat = translate_global_stat(&Aria2RawGlobalStat {
            download_speed: "10".into(),
            upload_speed: "20".into(),
            num_active: "3".into(),
            num_waiting: "4".into(),
            num_stopped: "5".into(),
            num_stopped_total: "9".into(),
        });
        assert_eq!(stat.total_download_speed, 10);
        assert_eq!(stat.stopped_tasks, 5);
    }
}
