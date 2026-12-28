//! 逐行移植自 Motrix `src/core/engine/aria2/error-utils.ts`（MIT License，
//! Copyright (c) 2018-present Dr_rOot）。

use regex::Regex;
use std::sync::LazyLock;

static NOT_FOUND: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)\bGID\b[^\r\n]*\b(?:is\s+)?not\s+found\b").unwrap());
static EXPECTED_RANGE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)must\s+be\s+between\s+1\s+and\s+16\b").unwrap());
static CONNECTION_OPTION: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)max-connection-per-server|(?:^|\W)split(?:\W|$)").unwrap());
static ARIA2_OPTION_ERROR: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)errorCode\s*=\s*28\b").unwrap());

/// aria2 对已淘汰 gid 返回 `GID <gid> is not found`；调用方常视为无操作。
pub fn is_not_found_error(message: &str) -> bool {
    NOT_FOUND.is_match(message)
}

/// 官方 aria2 选项校验失败返回 errorCode=28；限定为连接上限相关错误，
/// 避免误吞无关选项错误后静默重试。
pub fn is_connection_limit_range_error(message: &str) -> bool {
    let is_expected_range = EXPECTED_RANGE.is_match(message);
    let identifies_connection_option = CONNECTION_OPTION.is_match(message);
    let identifies_aria2_option_error = ARIA2_OPTION_ERROR.is_match(message);
    is_expected_range && (identifies_connection_option || identifies_aria2_option_error)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn detects_gid_not_found_variants() {
        assert!(is_not_found_error("GID abc is not found"));
        assert!(is_not_found_error("GID#abc not found"));
        assert!(!is_not_found_error("some other error"));
    }

    #[test]
    fn recognizes_narrow_connection_limit_range_errors() {
        assert!(is_connection_limit_range_error(
            "max-connection-per-server must be between 1 and 16"
        ));
        assert!(is_connection_limit_range_error(
            "errorCode=28 split option must be between 1 and 16"
        ));
        assert!(!is_connection_limit_range_error(
            "timeout must be between 1 and 16"
        ));
    }
}
