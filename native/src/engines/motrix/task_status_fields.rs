//! 逐行移植自 Motrix `src/core/engine/aria2/task-status-fields.ts`（MIT License，
//! Copyright (c) 2018-present Dr_rOot）。

/// 即使没有打开详情面板，也要保留生命周期、错误与 BT 分类字段。
/// `files` 单独同步；`bitfield` / peers 属于详情 API。
pub const TASK_STATUS_FIELDS: &[&str] = &[
    "gid",
    "status",
    "totalLength",
    "completedLength",
    "uploadLength",
    "downloadSpeed",
    "uploadSpeed",
    "connections",
    "numSeeders",
    "seeder",
    "pieceLength",
    "numPieces",
    "dir",
    "bittorrent",
    "infoHash",
    "errorCode",
    "errorMessage",
    "followedBy",
    "following",
    "belongsTo",
];

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn field_order_matches_upstream() {
        assert_eq!(TASK_STATUS_FIELDS.first(), Some(&"gid"));
        assert_eq!(TASK_STATUS_FIELDS.last(), Some(&"belongsTo"));
        assert_eq!(TASK_STATUS_FIELDS.len(), 20);
        assert!(!TASK_STATUS_FIELDS.contains(&"files"));
    }
}
