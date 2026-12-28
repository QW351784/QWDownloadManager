//! 逐行移植自 Motrix `src/core/engine/aria2/aria2-startup.ts`（MIT License，
//! Copyright (c) 2018-present Dr_rOot）。

use std::fs;
use std::io::Write;
use std::path::Path;

pub const BASE_RPC_STARTUP_MS: u64 = 30_000;
pub const MAX_RPC_STARTUP_MS: u64 = 300_000;
/// 挂载存储上一次元数据查询的保守预算，仅限制失败握手的总预算。
const PER_ENTRY_MS: u64 = 20;
pub const MAX_ENTRIES: u64 = (MAX_RPC_STARTUP_MS - BASE_RPC_STARTUP_MS) / PER_ENTRY_MS;

/// 依据需要恢复的条目数与上次启动耗时计算本次 RPC 启动超时。
pub fn startup_timeout_ms(entries: u64, previous_ms: u64) -> u64 {
    (BASE_RPC_STARTUP_MS + entries.saturating_mul(PER_ENTRY_MS))
        .max(previous_ms.saturating_mul(3))
        .min(MAX_RPC_STARTUP_MS)
}

/// 读取单个 profile 的非敏感启动耗时缓存；缺失或非法时返回 0。
pub fn read_startup_duration(file: &Path) -> u64 {
    let Ok(text) = fs::read_to_string(file) else {
        return 0;
    };
    match text.trim().parse::<u64>() {
        Ok(ms) if ms > 0 && ms <= MAX_RPC_STARTUP_MS => ms,
        _ => 0,
    }
}

/// 写入启动耗时缓存；快速路径（最大耗时 * 3 <= 基础预算）不落盘。
pub fn save_startup_duration(file: &Path, previous: u64, ms: u64) {
    if previous.max(ms).saturating_mul(3) <= BASE_RPC_STARTUP_MS {
        return;
    }
    let _ = write_atomic(file, ms.to_string().as_bytes());
}

fn write_atomic(path: &Path, data: &[u8]) -> std::io::Result<()> {
    let parent = path.parent().unwrap_or_else(|| Path::new("."));
    fs::create_dir_all(parent)?;
    let tmp = parent.join(format!(
        ".{}.tmp-{}",
        path.file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("startup"),
        std::process::id()
    ));
    {
        let mut f = fs::File::create(&tmp)?;
        f.write_all(data)?;
        f.sync_all().ok();
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = fs::set_permissions(&tmp, fs::Permissions::from_mode(0o600));
    }
    fs::rename(&tmp, path).inspect_err(|_| {
        let _ = fs::remove_file(&tmp);
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn timeout_scales_with_entries_and_previous() {
        assert_eq!(startup_timeout_ms(0, 0), BASE_RPC_STARTUP_MS);
        assert_eq!(startup_timeout_ms(100, 0), BASE_RPC_STARTUP_MS + 2000);
        assert_eq!(startup_timeout_ms(0, 20_000), 60_000);
        assert_eq!(
            startup_timeout_ms(MAX_ENTRIES * 2, 1_000_000),
            MAX_RPC_STARTUP_MS
        );
    }

    #[test]
    fn startup_duration_roundtrip_and_skip_fast_path() {
        let tmp = tempfile::tempdir().unwrap();
        let file = tmp.path().join("aria2-startup-ms");
        save_startup_duration(&file, 1000, 1000);
        assert!(!file.exists());
        save_startup_duration(&file, 20_000, 25_000);
        assert_eq!(read_startup_duration(&file), 25_000);
        fs::write(&file, "9999999").unwrap();
        assert_eq!(read_startup_duration(&file), 0);
    }
}
