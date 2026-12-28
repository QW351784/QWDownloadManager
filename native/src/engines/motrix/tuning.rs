//! 逐行移植自 Motrix `src/core/engine/aria2/aria2-tuning.ts`（MIT License，
//! Copyright (c) 2018-present Dr_rOot）。

use crate::engines::motrix::types::{
    DiskPlatform, DiskProbeResult, DiskType, FileAllocation, ProbeConfidence, TuningAlternative,
    TuningContext, TuningReason, TuningRecommendation,
};
use std::collections::BTreeMap;

pub const MB: u64 = 1024 * 1024;
pub const GB: u64 = 1024 * MB;

const SIZE_THRESHOLD_SMALL: u64 = 256 * MB;
const SIZE_THRESHOLD_LARGE: u64 = 4 * GB;
const SIZE_THRESHOLD_HUGE: u64 = 20 * GB;

fn modern_linux_fs(fs: &str) -> bool {
    matches!(fs, "ext4" | "xfs" | "btrfs")
}

fn legacy_fs(fs: &str) -> bool {
    matches!(fs, "ext3" | "fat32" | "vfat" | "exfat")
}

fn supports_falloc(probe: &DiskProbeResult) -> bool {
    match probe.platform {
        DiskPlatform::Darwin | DiskPlatform::Unknown => false,
        DiskPlatform::Linux => probe
            .fs_type
            .as_deref()
            .map(modern_linux_fs)
            .unwrap_or(false),
        DiskPlatform::Win32 => probe.fs_type.as_deref() == Some("ntfs"),
    }
}

fn downgrade_confidence(confidence: ProbeConfidence) -> ProbeConfidence {
    match confidence {
        ProbeConfidence::High => ProbeConfidence::Medium,
        _ => ProbeConfidence::Low,
    }
}

fn size_tier(bytes: Option<u64>) -> Option<&'static str> {
    let bytes = bytes?;
    Some(if bytes < SIZE_THRESHOLD_SMALL {
        "small"
    } else if bytes < SIZE_THRESHOLD_LARGE {
        "medium"
    } else if bytes < SIZE_THRESHOLD_HUGE {
        "large"
    } else {
        "huge"
    })
}

fn reason(code: &str) -> TuningReason {
    TuningReason {
        code: code.to_string(),
    }
}

fn alt(
    file_allocation: FileAllocation,
    condition: &str,
    key: &str,
    value: f64,
) -> TuningAlternative {
    let mut params = BTreeMap::new();
    params.insert(key.to_string(), value);
    TuningAlternative {
        file_allocation,
        condition: condition.to_string(),
        params,
    }
}

fn recommend_file_allocation(
    probe: &DiskProbeResult,
    tier: Option<&str>,
    context: Option<&TuningContext>,
) -> (FileAllocation, Vec<TuningReason>, Vec<TuningAlternative>) {
    let mut reasons = Vec::new();
    let mut alternatives = Vec::new();

    if probe.is_network_fs {
        reasons.push(reason("network_fs_no_alloc"));
        return (FileAllocation::None, reasons, alternatives);
    }

    match probe.platform {
        DiskPlatform::Darwin => {
            if probe.fs_type.as_deref().map(legacy_fs).unwrap_or(false)
                && probe.is_internal == Some(false)
            {
                reasons.push(reason("removable_exfat_prealloc"));
                return (FileAllocation::Prealloc, reasons, alternatives);
            }
            if tier == Some("huge")
                && context.map(|c| c.protocol == "bt").unwrap_or(false)
                && context.map(|c| c.is_multi_file).unwrap_or(false)
            {
                reasons.push(reason("huge_bt_prealloc_fragmentation"));
                alternatives.push(alt(
                    FileAllocation::None,
                    "small_single_file",
                    "sizeMB",
                    256.0,
                ));
                return (FileAllocation::Prealloc, reasons, alternatives);
            }
            if matches!(tier, Some("large") | Some("huge")) {
                reasons.push(reason("apfs_ssd_large_cow"));
            } else {
                reasons.push(reason("apfs_ssd_fast_start"));
            }
            alternatives.push(alt(
                FileAllocation::Prealloc,
                "huge_bt_multi_file",
                "sizeGB",
                20.0,
            ));
            (FileAllocation::None, reasons, alternatives)
        }
        DiskPlatform::Linux => {
            if probe.fs_type.as_deref().map(legacy_fs).unwrap_or(false) {
                reasons.push(reason("legacy_fs_prealloc"));
                return (FileAllocation::Prealloc, reasons, alternatives);
            }
            if tier == Some("small") {
                reasons.push(reason("small_file_skip_alloc"));
                return (FileAllocation::None, reasons, alternatives);
            }
            if supports_falloc(probe) {
                reasons.push(reason("linux_modern_fs_falloc"));
                alternatives.push(alt(
                    FileAllocation::None,
                    "small_single_file",
                    "sizeMB",
                    256.0,
                ));
                return (FileAllocation::Falloc, reasons, alternatives);
            }
            reasons.push(reason("falloc_unsupported_fallback"));
            (FileAllocation::Prealloc, reasons, alternatives)
        }
        DiskPlatform::Win32 => {
            if probe.fs_type.as_deref().map(legacy_fs).unwrap_or(false) {
                reasons.push(reason("removable_exfat_prealloc"));
                return (FileAllocation::Prealloc, reasons, alternatives);
            }
            if tier == Some("small") {
                reasons.push(reason("small_file_skip_alloc"));
                return (FileAllocation::None, reasons, alternatives);
            }
            if tier == Some("huge") && supports_falloc(probe) {
                reasons.push(reason("ntfs_huge_falloc"));
                alternatives.push(alt(
                    FileAllocation::Prealloc,
                    "external_drive",
                    "sizeMB",
                    0.0,
                ));
                return (FileAllocation::Falloc, reasons, alternatives);
            }
            reasons.push(reason("ntfs_prealloc_default"));
            (FileAllocation::Prealloc, reasons, alternatives)
        }
        DiskPlatform::Unknown => {
            reasons.push(reason("size_unknown_conservative"));
            (FileAllocation::None, reasons, alternatives)
        }
    }
}

fn recommend_tuning_params(probe: &DiskProbeResult, tier: Option<&str>) -> (u64, u32, u64) {
    let tier = tier.unwrap_or("medium");
    if matches!(probe.disk_type, DiskType::Network) || probe.is_network_fs {
        return (16 * MB, 2, 20 * MB);
    }
    if probe.disk_type == DiskType::Hdd {
        return (64 * MB, 8, 20 * MB);
    }
    match tier {
        "small" => (32 * MB, 8, 1 * MB),
        "medium" => (32 * MB, 16, 4 * MB),
        "large" => (64 * MB, 32, 10 * MB),
        _ => (64 * MB, 64, 20 * MB),
    }
}

/// 上游 `recommend(probe, context)`：根据磁盘环境与任务上下文给出
/// `fileAllocation` / `diskCache` / `split` / `minSplitSize` 建议。
pub fn recommend(probe: &DiskProbeResult, context: Option<&TuningContext>) -> TuningRecommendation {
    let total_size = context.and_then(|c| c.total_size_bytes);
    let tier = size_tier(total_size);
    let (file_allocation, mut reasons, alternatives) =
        recommend_file_allocation(probe, tier, context);
    let (disk_cache, split, min_split_size) = recommend_tuning_params(probe, tier);

    let mut confidence = probe.confidence;
    if total_size.is_none() && context.is_some() {
        confidence = downgrade_confidence(confidence);
        reasons.push(reason("size_unknown_conservative"));
    }

    TuningRecommendation {
        file_allocation,
        disk_cache,
        split,
        min_split_size,
        reasons,
        confidence,
        alternatives,
        detected_env: probe.clone(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn probe(overrides: impl FnOnce(&mut DiskProbeResult)) -> DiskProbeResult {
        let mut p = DiskProbeResult {
            platform: DiskPlatform::Darwin,
            mount_point: "/".into(),
            fs_type: Some("apfs".into()),
            disk_type: DiskType::Ssd,
            is_internal: Some(true),
            is_network_fs: false,
            free_bytes: Some(250 * GB),
            confidence: ProbeConfidence::High,
        };
        overrides(&mut p);
        p
    }

    fn context(overrides: impl FnOnce(&mut TuningContext)) -> TuningContext {
        let mut c = TuningContext {
            download_path: "/Users/x/Downloads".into(),
            total_size_bytes: Some(1 * GB),
            protocol: "http".into(),
            is_multi_file: false,
        };
        overrides(&mut c);
        c
    }

    fn has_reason(r: &TuningRecommendation, code: &str) -> bool {
        r.reasons.iter().any(|x| x.code == code)
    }

    #[test]
    fn macos_recommendations_match_upstream() {
        let p = probe(|_| {});
        let r = recommend(&p, Some(&context(|c| c.total_size_bytes = Some(100 * MB))));
        assert_eq!(r.file_allocation, FileAllocation::None);
        assert!(has_reason(&r, "apfs_ssd_fast_start"));

        let r = recommend(&p, Some(&context(|c| c.total_size_bytes = Some(10 * GB))));
        assert_eq!(r.file_allocation, FileAllocation::None);
        assert!(has_reason(&r, "apfs_ssd_large_cow"));

        let r = recommend(
            &p,
            Some(&context(|c| {
                c.total_size_bytes = Some(80 * GB);
                c.protocol = "bt".into();
                c.is_multi_file = true;
            })),
        );
        assert_eq!(r.file_allocation, FileAllocation::Prealloc);
        assert!(has_reason(&r, "huge_bt_prealloc_fragmentation"));

        let p_exfat = probe(|p| {
            p.fs_type = Some("exfat".into());
            p.disk_type = DiskType::Removable;
            p.is_internal = Some(false);
        });
        let r = recommend(&p_exfat, Some(&context(|_| {})));
        assert_eq!(r.file_allocation, FileAllocation::Prealloc);
        assert!(has_reason(&r, "removable_exfat_prealloc"));

        let p_net = probe(|p| {
            p.fs_type = Some("nfs".into());
            p.disk_type = DiskType::Network;
            p.is_network_fs = true;
        });
        let r = recommend(&p_net, Some(&context(|_| {})));
        assert_eq!(r.file_allocation, FileAllocation::None);
        assert!(has_reason(&r, "network_fs_no_alloc"));
    }

    #[test]
    fn linux_recommendations_match_upstream() {
        let linux = |fs: &str| {
            probe(|p| {
                p.platform = DiskPlatform::Linux;
                p.fs_type = Some(fs.into());
            })
        };
        let r = recommend(
            &linux("ext4"),
            Some(&context(|c| c.total_size_bytes = Some(1 * GB))),
        );
        assert_eq!(r.file_allocation, FileAllocation::Falloc);
        assert!(has_reason(&r, "linux_modern_fs_falloc"));

        let r = recommend(
            &linux("ext4"),
            Some(&context(|c| c.total_size_bytes = Some(100 * MB))),
        );
        assert_eq!(r.file_allocation, FileAllocation::None);
        assert!(has_reason(&r, "small_file_skip_alloc"));

        assert_eq!(
            recommend(
                &linux("xfs"),
                Some(&context(|c| c.total_size_bytes = Some(10 * GB)))
            )
            .file_allocation,
            FileAllocation::Falloc
        );
        assert_eq!(
            recommend(
                &linux("btrfs"),
                Some(&context(|c| c.total_size_bytes = Some(30 * GB)))
            )
            .file_allocation,
            FileAllocation::Falloc
        );

        let r = recommend(
            &linux("ext3"),
            Some(&context(|c| c.total_size_bytes = Some(1 * GB))),
        );
        assert_eq!(r.file_allocation, FileAllocation::Prealloc);
        assert!(has_reason(&r, "legacy_fs_prealloc"));
    }

    #[test]
    fn windows_recommendations_match_upstream() {
        let win = |fs: &str| {
            probe(|p| {
                p.platform = DiskPlatform::Win32;
                p.fs_type = Some(fs.into());
            })
        };
        assert_eq!(
            recommend(
                &win("ntfs"),
                Some(&context(|c| c.total_size_bytes = Some(100 * MB)))
            )
            .file_allocation,
            FileAllocation::None
        );
        assert_eq!(
            recommend(
                &win("ntfs"),
                Some(&context(|c| c.total_size_bytes = Some(1 * GB)))
            )
            .file_allocation,
            FileAllocation::Prealloc
        );
        assert_eq!(
            recommend(
                &win("ntfs"),
                Some(&context(|c| c.total_size_bytes = Some(30 * GB)))
            )
            .file_allocation,
            FileAllocation::Falloc
        );
        assert_eq!(
            recommend(&win("exfat"), Some(&context(|_| {}))).file_allocation,
            FileAllocation::Prealloc
        );
    }

    #[test]
    fn tunings_by_size_and_disk_type() {
        let ssd = probe(|_| {});
        let r = recommend(
            &ssd,
            Some(&context(|c| c.total_size_bytes = Some(100 * MB))),
        );
        assert_eq!(
            (r.disk_cache, r.split, r.min_split_size),
            (32 * MB, 8, 1 * MB)
        );
        let r = recommend(&ssd, Some(&context(|c| c.total_size_bytes = Some(10 * GB))));
        assert_eq!(
            (r.disk_cache, r.split, r.min_split_size),
            (64 * MB, 32, 10 * MB)
        );
        let r = recommend(&ssd, Some(&context(|c| c.total_size_bytes = Some(30 * GB))));
        assert_eq!(
            (r.disk_cache, r.split, r.min_split_size),
            (64 * MB, 64, 20 * MB)
        );

        let hdd = probe(|p| p.disk_type = DiskType::Hdd);
        let r = recommend(&hdd, Some(&context(|_| {})));
        assert_eq!(
            (r.disk_cache, r.split, r.min_split_size),
            (64 * MB, 8, 20 * MB)
        );

        let net = probe(|p| p.disk_type = DiskType::Network);
        let r = recommend(&net, Some(&context(|_| {})));
        assert_eq!(
            (r.disk_cache, r.split, r.min_split_size),
            (16 * MB, 2, 20 * MB)
        );
    }

    #[test]
    fn unknown_size_downgrades_confidence_and_null_context_is_global() {
        let p = probe(|_| {});
        let r = recommend(&p, Some(&context(|c| c.total_size_bytes = None)));
        assert_eq!(r.confidence, ProbeConfidence::Medium);
        assert!(has_reason(&r, "size_unknown_conservative"));

        let r = recommend(&p, None);
        assert_eq!(r.confidence, ProbeConfidence::High);
    }
}
