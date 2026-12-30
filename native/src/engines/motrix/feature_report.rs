//! 逐行移植自 Motrix `src/core/engine/aria2/feature-report.ts`（MIT License，
//! Copyright (c) 2018-present Dr_rOot）。
//!
//! 将 `aria2.getVersion` / `aria2c --version` 的 `(version, enabled-features)`
//! 转成统一的能力报告，并判定 Motrix fork 与持久化删除语义。

use regex::Regex;
use serde::{Deserialize, Serialize};
use std::sync::LazyLock;

/// aria2 1.37.0 起提供 `--bt-seed-unverified` / `--bt-save-metadata`。
pub const BT_FEATURES_MIN_VERSION: &str = "1.37.0";
/// 官方 aria2 每服务器连接上限。
pub const STANDARD_ARIA2_CONNECTION_LIMIT: usize = 16;
/// Motrix fork 私有持久化能力标记。
pub const FEATURE_SQLITE3_PERSISTENCE: &str = "SQLite3-Persistence";

static MOTRIX_VERSION: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)^(\d+\.\d+\.\d+)-motrix\.(\d+)(?:-dev(?:\.[a-z0-9-]+)*)?$").unwrap()
});

/// 对应上游 `EngineFeatureReport`（`@shared/types/engine`）。
#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct EngineFeatureReport {
    pub version: String,
    pub features: Vec<String>,
    pub has_sqlite_persistence: bool,
    pub has_bt_seed_unverified: bool,
    pub has_bt_save_metadata: bool,
    pub has_move_storage: bool,
}

/// 宽松的点分版本比较：任意一段无法解析时返回 false。
pub fn semver_gte(a: &str, b: &str) -> bool {
    let pa: Vec<Option<i64>> = a
        .split('.')
        .map(|part| part.trim().parse::<i64>().ok())
        .collect();
    let pb: Vec<Option<i64>> = b
        .split('.')
        .map(|part| part.trim().parse::<i64>().ok())
        .collect();
    for i in 0..3 {
        let ai = match pa.get(i).copied().flatten() {
            Some(v) => v,
            None => 0,
        };
        let bi = match pb.get(i).copied().flatten() {
            Some(v) => v,
            None => 0,
        };
        // JavaScript 实现里缺失段按 0，NaN 段直接 fail closed；此处的
        // `parse::<i64>().ok()` 对空段返回 None 与缺失段一致，仅显式非法
        // 文本（如 `x`）应判 false。
        let raw_a = a.split('.').nth(i).unwrap_or("0");
        let raw_b = b.split('.').nth(i).unwrap_or("0");
        if raw_a.trim().parse::<i64>().is_err() || raw_b.trim().parse::<i64>().is_err() {
            return false;
        }
        if ai > bi {
            return true;
        }
        if ai < bi {
            return false;
        }
    }
    true
}

/// 由 `(version, enabled-features)` 生成能力报告。
pub fn build_feature_report(version: &str, features: Vec<String>) -> EngineFeatureReport {
    let bt_supported = semver_gte(version, BT_FEATURES_MIN_VERSION);
    let has_sqlite_persistence = features.iter().any(|f| f == FEATURE_SQLITE3_PERSISTENCE);
    EngineFeatureReport {
        version: version.to_string(),
        features,
        has_sqlite_persistence,
        has_bt_seed_unverified: bt_supported,
        has_bt_save_metadata: bt_supported,
        // aria2 尚不支持 move-storage，后续自定义引擎能力落地前保持 false。
        has_move_storage: false,
    }
}

/// 识别 Motrix fork：版本后缀与 fork 私有持久化能力标记缺一不可。
pub fn is_motrix_fork(report: &EngineFeatureReport) -> bool {
    MOTRIX_VERSION.is_match(&report.version) && report.has_sqlite_persistence
}

/// 该版本引擎的 `removeDownloadResult` 语义是否足以把 not-found 视为“持久化缺席”。
/// 仅 `1.37.0-motrix.3` 及之后（含 `-dev` 候选构建）可信。
pub fn has_durable_remove_semantics(version: &str) -> bool {
    has_motrix_revision(version, 3)
}

/// 上游 2.7.3：只有 `1.37.0-motrix.30` 及以上才识别
/// `retryHttpDownloadV1` 第四参数 `current-global-proxy`；
/// 旧版虽暴露同名方法但会静默忽略，因此不能发送刷新请求。
pub fn has_http_retry_proxy_refresh(version: &str) -> bool {
    has_motrix_revision(version, 30)
}

fn has_motrix_revision(version: &str, minimum: u32) -> bool {
    let Some(caps) = MOTRIX_VERSION.captures(version) else {
        return false;
    };
    let base = caps.get(1).map(|m| m.as_str()).unwrap_or("");
    let patch = caps
        .get(2)
        .and_then(|m| m.as_str().parse::<u32>().ok())
        .unwrap_or(0);
    if !semver_gte(base, BT_FEATURES_MIN_VERSION) {
        return false;
    }
    if base == BT_FEATURES_MIN_VERSION {
        return patch >= minimum;
    }
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn derives_bt_flags_at_1_37_threshold() {
        let r = build_feature_report("1.37.0", vec!["BitTorrent".into()]);
        assert!(r.has_bt_seed_unverified);
        assert!(r.has_bt_save_metadata);
        let r = build_feature_report("1.36.0", vec!["BitTorrent".into()]);
        assert!(!r.has_bt_seed_unverified);
        assert!(!r.has_bt_save_metadata);
    }

    #[test]
    fn reads_sqlite_persistence_feature() {
        assert!(
            build_feature_report("1.37.0", vec![FEATURE_SQLITE3_PERSISTENCE.into()])
                .has_sqlite_persistence
        );
        assert!(!build_feature_report("1.37.0", vec![]).has_sqlite_persistence);
    }

    #[test]
    fn passes_through_version_and_features_and_move_storage_false() {
        let r = build_feature_report(
            "1.37.0",
            vec!["BitTorrent".into(), FEATURE_SQLITE3_PERSISTENCE.into()],
        );
        assert_eq!(r.version, "1.37.0");
        assert_eq!(r.features, vec!["BitTorrent", FEATURE_SQLITE3_PERSISTENCE]);
        assert!(!r.has_move_storage);
    }

    #[test]
    fn compares_dotted_versions() {
        assert!(semver_gte("1.37.0", "1.37.0"));
        assert!(semver_gte("1.37.1", "1.37.0"));
        assert!(semver_gte("2.0.0", "1.37.0"));
        assert!(!semver_gte("1.36.0", "1.37.0"));
        assert!(!semver_gte("1.x.0", "1.37.0"));
    }

    #[test]
    fn requires_motrix_suffix_and_persistence_feature() {
        assert!(is_motrix_fork(&build_feature_report(
            "1.37.0-motrix.10",
            vec![FEATURE_SQLITE3_PERSISTENCE.into()]
        )));
        assert!(!is_motrix_fork(&build_feature_report(
            "1.37.0",
            vec![FEATURE_SQLITE3_PERSISTENCE.into()]
        )));
        assert!(!is_motrix_fork(&build_feature_report(
            "1.37.0-motrix.10",
            vec![]
        )));
    }

    #[test]
    fn durable_remove_semantics_follows_development_builds() {
        for v in ["1.37.0-motrix.16-dev", "1.37.0-motrix.16-dev.legacy-import"] {
            assert!(is_motrix_fork(&build_feature_report(
                v,
                vec![FEATURE_SQLITE3_PERSISTENCE.into()]
            )));
            assert!(!is_motrix_fork(&build_feature_report(v, vec![])));
            assert!(has_durable_remove_semantics(v));
        }
        assert!(!has_durable_remove_semantics("1.37.0-motrix.2-dev"));
        assert!(!has_durable_remove_semantics("1.36.0-motrix.16-dev"));
        for v in [
            "1.37.0-dev",
            "1.37.0-motrix.16-unknown",
            "1.37.0-motrix.16-dev.",
            "1.37.0-motrix.16-dev/other",
        ] {
            assert!(!has_durable_remove_semantics(v), "{v}");
        }
    }

    #[test]
    fn durable_remove_trusts_motrix_3_and_later_only() {
        for v in ["1.37.0-motrix.3", "1.37.0-motrix.4", "1.38.0-motrix.1"] {
            assert!(has_durable_remove_semantics(v), "{v}");
        }
        for v in [
            "1.37.0-motrix.1",
            "1.37.0-motrix.2",
            "1.36.0-motrix.9",
            "1.37.0",
            "unknown",
        ] {
            assert!(!has_durable_remove_semantics(v), "{v}");
        }
    }
}
