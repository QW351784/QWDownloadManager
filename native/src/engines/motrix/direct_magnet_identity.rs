//! 逐行移植自 Motrix `src/core/task/direct-magnet-identity.ts`（2.7.3，MIT License，
//! Copyright (c) 2018-present Dr_rOot）及其依赖 `src/core/fs/finalize-path.ts` 的
//! `sanitizeFinalizeFilename` 文件名约束。
//!
//! 直连磁力在创建阶段不知道真实种子名与落盘路径，以占位名与 saveDir 建任务；
//! aria2 解析出元数据并通过 `followedBy` 跟随真实 BT 子任务后，必须用本模块回填真实
//! 名称与路径，否则任务名会停留在 infoHash 且原地收尾逻辑无法命中。

use crate::engines::motrix::types::{
    Aria2RawStatus, Aria2TaskStatus, DownloadTask, TaskInstance, TaskKind, TaskStatus, TaskType,
};
use std::path::Path;

pub const MAX_COMPONENT_BYTES: usize = 254;
pub const MAX_EXTENSION_BYTES: usize = 24;
pub const FALLBACK_NAME: &str = "download";
pub const REPLACEMENT: char = '_';

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct DirectMagnetIdentityPatch {
    pub name: String,
    pub filename: String,
    pub final_name: String,
    pub final_path: String,
    pub disk_path: String,
}

fn is_forbidden_filename_character(character: char) -> bool {
    let code = character as u32;
    code <= 0x1f
        || code == 0x7f
        || matches!(character, '<' | '>' | '"' | ':' | '|' | '?' | '*' | '/' | '\\')
}

fn is_reserved_filename_stem(stem: &str) -> bool {
    let upper = stem.to_uppercase();
    if matches!(
        upper.as_str(),
        "CON" | "PRN" | "AUX" | "NUL" | "CONIN$" | "CONOUT$"
    ) {
        return true;
    }
    let Some(rest) = upper.strip_prefix("COM").or_else(|| upper.strip_prefix("LPT")) else {
        return false;
    };
    matches!(rest, "1" | "2" | "3" | "4" | "5" | "6" | "7" | "8" | "9" | "¹" | "²" | "³")
}

fn dereserve_filename(name: &str) -> String {
    let stem_end = name.find('.').unwrap_or(name.len());
    let stem = &name[..stem_end];
    if !is_reserved_filename_stem(stem) {
        return name.to_string();
    }
    let rest = &name[stem_end..];
    format!("{stem}_{rest}")
}

fn truncate_utf8(value: &str, max_bytes: usize) -> String {
    if value.len() <= max_bytes {
        return value.to_string();
    }
    let mut end = max_bytes;
    while end > 0 && !value.is_char_boundary(end) {
        end -= 1;
    }
    value[..end].to_string()
}

fn trim_trailing_dots_spaces(value: &str) -> String {
    value.trim_end_matches(['.', ' ']).to_string()
}

fn clamp_filename_component(name: &str) -> String {
    if name.len() <= MAX_COMPONENT_BYTES {
        return name.to_string();
    }
    if let Some(dot) = name.rfind('.') {
        if dot > 0 {
            let extension = &name[dot + 1..];
            if !extension.is_empty() && extension.len() <= MAX_EXTENSION_BYTES {
                let stem_budget = MAX_COMPONENT_BYTES - extension.len() - 1;
                let stem = trim_trailing_dots_spaces(&truncate_utf8(&name[..dot], stem_budget));
                return format!("{stem}.{extension}");
            }
        }
    }
    trim_trailing_dots_spaces(&truncate_utf8(name, MAX_COMPONENT_BYTES))
}

/// 上游 `sanitizeFinalizeFilename`：幂等、跨平台、只处理最后一段路径组件。
pub fn sanitize_finalize_filename(component: &str) -> String {
    let replaced: String = component
        .chars()
        .map(|character| {
            if is_forbidden_filename_character(character) {
                REPLACEMENT
            } else {
                character
            }
        })
        .collect();
    let trimmed = trim_trailing_dots_spaces(&replaced);
    let dereserved = dereserve_filename(&trimmed);
    let clamped = clamp_filename_component(&dereserved);
    if clamped.is_empty() {
        FALLBACK_NAME.to_string()
    } else {
        clamped
    }
}

fn has_bt_storage_layout(task: &DownloadTask) -> bool {
    task.source_meta
        .as_ref()
        .map(|meta| {
            meta.get("storageLayout").is_some_and(|value| !value.is_null())
                || meta
                    .get("btStorageLayout")
                    .is_some_and(|value| !value.is_null())
        })
        .unwrap_or(false)
}

fn direct_storage_torrent_root_name(task: &DownloadTask) -> Option<String> {
    let meta = task.source_meta.as_ref()?;
    let direct = meta
        .get("directStorageLayout")
        .or_else(|| meta.get("btDirectStorageLayout"))?;
    direct
        .get("torrentRootName")
        .and_then(|value| value.as_str())
        .map(str::trim)
        .filter(|name| !name.is_empty())
        .map(str::to_string)
}

/// 上游 `needsDirectMagnetIdentityResolution`。
pub fn needs_direct_magnet_identity_resolution(task: &DownloadTask) -> bool {
    if task.kind != TaskKind::Bt && task.task_type != TaskType::Magnet {
        return false;
    }
    if task.save_dir.is_empty() {
        return false;
    }
    if has_bt_storage_layout(task) {
        return false;
    }
    if direct_storage_torrent_root_name(task).is_some() {
        return false;
    }
    task.final_name.is_empty()
        || task.disk_path.is_empty()
        || task.final_path == task.save_dir
}

/// 上游 `isMagnetPlaceholderName`。
pub fn is_magnet_placeholder_name(
    name: &str,
    info_hash: Option<&str>,
    engine_task_id: Option<&str>,
) -> bool {
    let trimmed = name.trim();
    if trimmed.is_empty() {
        return true;
    }
    if engine_task_id.is_some_and(|gid| !gid.is_empty() && trimmed == gid) {
        return true;
    }
    let lower = trimmed.to_ascii_lowercase();
    if lower.starts_with("[metadata]") || lower.starts_with("magnet:") {
        return true;
    }
    info_hash
        .map(str::trim)
        .filter(|hash| !hash.is_empty())
        .is_some_and(|hash| trimmed.eq_ignore_ascii_case(hash))
}

fn normalize_separators(value: &str) -> String {
    value.replace('\\', "/")
}

fn is_absolute_like(value: &str) -> bool {
    let normalized = normalize_separators(value);
    normalized.starts_with('/')
        || (normalized.len() >= 3
            && normalized.as_bytes()[1] == b':'
            && normalized.as_bytes()[2] == b'/')
}

/// 从 raw.dir 与首个文件路径推导相对顶层组件；不存在合法后代关系时返回 None。
fn root_component_under_dir(dir: &str, file_path: &str) -> Option<String> {
    if dir.trim().is_empty() || file_path.trim().is_empty() {
        return None;
    }
    let normalized_dir = normalize_separators(dir);
    let normalized_file = normalize_separators(file_path);
    let trimmed_dir = normalized_dir.trim_end_matches('/');
    let prefix = if trimmed_dir.is_empty() {
        "/".to_string()
    } else {
        format!("{trimmed_dir}/")
    };
    let relative = normalized_file.strip_prefix(&prefix)?;
    if relative.is_empty() || relative.starts_with("..") || is_absolute_like(relative) {
        return None;
    }
    let root = relative.split('/').next()?.trim();
    if root.is_empty() || root == "." || root == ".." || root.to_ascii_lowercase().starts_with("[metadata]") {
        return None;
    }
    Some(root.to_string())
}

/// 上游 `extractResolvedBtNameFromRaw`。
pub fn extract_resolved_bt_name_from_raw(raw: Option<&Aria2TaskStatus>) -> Option<String> {
    let raw = raw?;
    if let Some(info_name) = raw
        .base
        .bittorrent
        .as_ref()
        .map(|bt| bt.info.name.trim())
        .filter(|name| !name.is_empty())
    {
        let lower = info_name.to_ascii_lowercase();
        if info_name != raw.base.gid
            && !lower.starts_with("[metadata]")
            && !lower.starts_with("magnet:")
        {
            return Some(info_name.to_string());
        }
    }
    let first_file_path = raw
        .first_file()
        .map(|file| file.path)
        .unwrap_or_default();
    if !first_file_path.is_empty()
        && !raw.base.dir.is_empty()
        && raw.base.total_length.parse::<f64>().unwrap_or(0.0) > 0.0
    {
        return root_component_under_dir(&raw.base.dir, &first_file_path);
    }
    None
}

/// 便捷重载：直接接收原始状态行。
pub fn extract_resolved_bt_name_from_raw_status(raw: &Aria2RawStatus) -> Option<String> {
    extract_resolved_bt_name_from_raw(Some(&Aria2TaskStatus::raw(raw.clone())))
}

/// 上游 `extractResolvedBtNameFromTask`。
pub fn extract_resolved_bt_name_from_task(
    engine_task: &DownloadTask,
    existing_info_hash: Option<&str>,
) -> Option<String> {
    if engine_task.status == TaskStatus::FetchingMetadata {
        return None;
    }
    if engine_task.bt.is_none()
        && engine_task.total_bytes == 0
        && engine_task.file_count == 0
    {
        return None;
    }
    let candidate = engine_task.name.trim();
    if candidate.is_empty() {
        return None;
    }
    if candidate == engine_task.engine_task_id {
        return None;
    }
    let lower = candidate.to_ascii_lowercase();
    if lower.starts_with("[metadata]") || lower.starts_with("magnet:") {
        return None;
    }
    if engine_task.total_bytes == 0
        && engine_task.file_count == 0
        && is_magnet_placeholder_name(
            candidate,
            existing_info_hash.or(engine_task.info_hash.as_deref()),
            Some(&engine_task.engine_task_id),
        )
    {
        return None;
    }
    Some(candidate.to_string())
}

/// 上游 `buildDirectMagnetIdentityPatch`。
pub fn build_direct_magnet_identity_patch(
    existing: &DownloadTask,
    raw_name: &str,
    override_save_dir: Option<&str>,
) -> Option<DirectMagnetIdentityPatch> {
    let save_dir = if !existing.save_dir.is_empty() {
        existing.save_dir.as_str()
    } else {
        override_save_dir.unwrap_or("")
    };
    let trimmed = raw_name.trim();
    if save_dir.is_empty() || trimmed.is_empty() {
        return None;
    }
    let safe_name = sanitize_finalize_filename(trimmed);
    let resolved_path = Path::new(save_dir).join(&safe_name);
    let resolved_path = resolved_path.to_string_lossy().to_string();
    Some(DirectMagnetIdentityPatch {
        name: safe_name.clone(),
        filename: safe_name.clone(),
        final_name: safe_name,
        final_path: resolved_path.clone(),
        disk_path: resolved_path,
    })
}

/// 上游 `applyDirectMagnetDiskPathToInstances`：不可变更新目标 GID 对应实例的 diskPath。
pub fn apply_direct_magnet_disk_path_to_instances(
    instances: &[TaskInstance],
    target_gid: &str,
    disk_path: &str,
) -> Vec<TaskInstance> {
    let mut matched = false;
    let mut updated: Vec<TaskInstance> = instances
        .iter()
        .map(|instance| {
            let mut next = instance.clone();
            if next.gid.as_deref() == Some(target_gid) {
                matched = true;
                next.disk_path = disk_path.to_string();
            }
            next
        })
        .collect();
    if !matched {
        if let Some(first) = updated.first_mut() {
            first.disk_path = disk_path.to_string();
        }
    }
    updated
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engines::motrix::types::{TaskInstancePhase, TransitionPhase};

    fn sample_raw() -> Aria2TaskStatus {
        Aria2TaskStatus::raw(Aria2RawStatus {
            gid: "0123456789abcdef".into(),
            status: "active".into(),
            total_length: "30".into(),
            dir: "/downloads".into(),
            ..Default::default()
        })
    }

    #[test]
    fn sanitize_matches_cross_platform_rules() {
        assert_eq!(sanitize_finalize_filename("a/b\\c:d"), "a_b_c_d");
        assert_eq!(sanitize_finalize_filename("CON.txt"), "CON_.txt");
        assert_eq!(sanitize_finalize_filename("com1"), "com1_");
        assert_eq!(sanitize_finalize_filename(".."), FALLBACK_NAME);
        assert_eq!(sanitize_finalize_filename("demo. "), "demo");
        let long = format!("{}.mkv", "a".repeat(300));
        let sanitized = sanitize_finalize_filename(&long);
        assert!(sanitized.len() <= MAX_COMPONENT_BYTES);
        assert!(sanitized.ends_with(".mkv"));
    }

    #[test]
    fn placeholder_detection_matches_upstream_cases() {
        assert!(is_magnet_placeholder_name("", None, None));
        assert!(is_magnet_placeholder_name("[METADATA] abc", None, None));
        assert!(is_magnet_placeholder_name("magnet:?xt=urn:btih:x", None, None));
        assert!(is_magnet_placeholder_name("deadbeef", Some("DEADBEEF"), None));
        assert!(!is_magnet_placeholder_name("ubuntu.iso", Some("deadbeef"), None));
    }

    #[test]
    fn resolves_bt_name_from_info_first_then_file_root() {
        let mut raw = sample_raw();
        raw.base.bittorrent = Some(crate::engines::motrix::types::Aria2RawBtInfo {
            mode: "multi".into(),
            info: crate::engines::motrix::types::Aria2BtInfoName {
                name: "ubuntu".into(),
            },
            ..Default::default()
        });
        assert_eq!(
            extract_resolved_bt_name_from_raw(Some(&raw)),
            Some("ubuntu".to_string())
        );

        let mut raw = sample_raw();
        raw.base.files = Some(vec![crate::engines::motrix::types::Aria2RawFile {
            index: "1".into(),
            path: "/downloads/demo/a.iso".into(),
            length: "10".into(),
            selected: "true".into(),
            ..Default::default()
        }]);
        assert_eq!(
            extract_resolved_bt_name_from_raw(Some(&raw)),
            Some("demo".to_string())
        );
    }

    #[test]
    fn raw_name_rejects_placeholder_and_non_descendant_paths() {
        let mut raw = sample_raw();
        raw.base.bittorrent = Some(crate::engines::motrix::types::Aria2RawBtInfo {
            info: crate::engines::motrix::types::Aria2BtInfoName {
                name: "[METADATA] x".into(),
            },
            ..Default::default()
        });
        assert_eq!(extract_resolved_bt_name_from_raw(Some(&raw)), None);
        assert_eq!(root_component_under_dir("/downloads", "/other/demo/a"), None);
        assert_eq!(root_component_under_dir("/downloads", "/downloads/../x"), None);
    }

    #[test]
    fn identity_patch_and_disk_path_update() {
        let existing = DownloadTask {
            save_dir: "/downloads".into(),
            kind: TaskKind::Direct,
            task_type: TaskType::Magnet,
            ..Default::default()
        };
        let patch = build_direct_magnet_identity_patch(&existing, "demo", None).unwrap();
        let expected_path = Path::new("/downloads").join("demo").to_string_lossy().to_string();
        assert_eq!(patch.name, "demo");
        assert_eq!(patch.disk_path, expected_path);
        assert!(needs_direct_magnet_identity_resolution(&existing));
        let instances = vec![TaskInstance {
            gid: Some("old".into()),
            phase: TaskInstancePhase::BtDownload,
            transition_phase: TransitionPhase::Idle,
            ..Default::default()
        }];
        let updated = apply_direct_magnet_disk_path_to_instances(&instances, "old", &expected_path);
        assert_eq!(updated[0].disk_path, expected_path);
    }
}
