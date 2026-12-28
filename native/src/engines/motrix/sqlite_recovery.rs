//! 逐行移植自 Motrix `src/core/engine/aria2/aria2-sqlite-recovery.ts`（MIT License，
//! Copyright (c) 2018-present Dr_rOot）。

use regex::Regex;
use std::sync::LazyLock;

static SQLITE_CORRUPTION_PATTERNS: LazyLock<Vec<Regex>> = LazyLock::new(|| {
    [
        r"SQLITE_CORRUPT",
        r"SQLITE_NOTADB",
        r"database disk image is malformed",
        r"file is not a database",
        r"malformed database schema",
        r"database corruption",
    ]
    .iter()
    .map(|pattern| Regex::new(&format!("(?i){pattern}")).unwrap())
    .collect()
});

/// 证明持久化文件本身已损坏的 SQLite 诊断。回退范围刻意保持狭窄：
/// 权限、锁、磁盘满与普通 I/O 错误必须保持可见，不能被误报为损坏。
pub fn is_sqlite_corruption_diagnostic(diagnostic: &str) -> bool {
    SQLITE_CORRUPTION_PATTERNS
        .iter()
        .any(|pattern| pattern.is_match(diagnostic))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn matches_only_corruption_patterns_case_insensitively() {
        for text in [
            "Sqlite error: SQLITE_CORRUPT: database disk image is malformed",
            "SQLITE_NOTADB: file is not a database",
            "database disk image is malformed",
            "file is not a database",
            "malformed database schema (task)",
            "database corruption detected",
        ] {
            assert!(is_sqlite_corruption_diagnostic(text), "{text}");
        }
        for text in [
            "unable to open database file: permission denied",
            "database is locked",
            "SQLITE_FULL: database or disk is full",
            "disk I/O error",
        ] {
            assert!(!is_sqlite_corruption_diagnostic(text), "{text}");
        }
    }
}
