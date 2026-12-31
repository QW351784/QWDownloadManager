//! Gopeed 跨进程续传快照，对应上游 `internal/protocol/http/fetcher_manager.go`
//! 的 `Store` / `Restore`（`fetcherData`）在本地下载任务中的落盘形式。
//!
//! 上游把 `fetcherData`（连接分片进度、If-Range 校验器、Range 模式等）交给
//! 存储层保存，恢复时由 `Restore` 还原连接并按剩余区间继续下载。这里把同一
//! 份状态写成目标文件旁的 `<target>.gopeed` JSON 快照：`ranges` 记录尚未
//! 下载的区间（闭区间），`validator` 保存强 ETag / Last-Modified 组合，恢复
//! 时要求与本次 Resolve 得到的 `If-Range` 一致，避免资源变化后续传坏文件。
//!
//! 上游：https://github.com/GopeedLab/gopeed（GPL-3.0），保留上游版权。

use std::fs;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

pub const SNAPSHOT_VERSION: u32 = 1;

/// 尚未下载的字节区间（`begin` / `end` 均为闭区间端点）。
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct RangeSpan {
    pub begin: i64,
    pub end: i64,
}

impl RangeSpan {
    pub fn len(&self) -> i64 {
        self.end - self.begin + 1
    }
}

/// 上游 `fetcherData` 的本地精简形态：总大小、校验器与剩余区间。
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ResumeSnapshot {
    pub version: u32,
    pub size: i64,
    pub validator: String,
    pub ranges: Vec<RangeSpan>,
    /// 上游 `fetcherData.RedirectURL`：缓存的重定向最终 URL（旧快照缺省为空）。
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub redirect_url: String,
    /// 上游 `fetcherData.RedirectNoReferer`：重定向链抑制了 Referer。
    #[serde(default, skip_serializing_if = "is_false")]
    pub redirect_no_referer: bool,
}

fn is_false(value: &bool) -> bool {
    !*value
}

impl ResumeSnapshot {
    /// 已写入目标文件的字节数（总大小减去剩余区间）。
    pub fn downloaded(&self) -> i64 {
        let remaining: i64 = self.ranges.iter().map(RangeSpan::len).sum();
        (self.size - remaining).max(0)
    }

    /// 区间必须落在文件范围内、按起点有序且互不重叠。
    pub fn is_valid(&self) -> bool {
        if self.version != SNAPSHOT_VERSION || self.size < 0 {
            return false;
        }
        let mut last_end = -1i64;
        for span in &self.ranges {
            if span.begin < 0 || span.end < span.begin || span.end >= self.size {
                return false;
            }
            if span.begin <= last_end {
                return false;
            }
            last_end = span.end;
        }
        true
    }
}

/// 目标文件对应的续传快照路径：`<target>.gopeed`。
pub fn snapshot_path(target: &Path) -> PathBuf {
    let mut name = target.as_os_str().to_os_string();
    name.push(".gopeed");
    PathBuf::from(name)
}

/// 原子写出快照：先写同目录临时文件再 rename，避免中断时留下半个 JSON。
pub fn save_snapshot(target: &Path, snapshot: &ResumeSnapshot) -> Result<(), String> {
    let path = snapshot_path(target);
    if let Some(parent) = path.parent() {
        if !parent.as_os_str().is_empty() {
            fs::create_dir_all(parent).map_err(|error| format!("create snapshot dir: {error}"))?;
        }
    }
    let data = serde_json::to_vec(snapshot).map_err(|error| error.to_string())?;
    let mut tmp_name = path.as_os_str().to_os_string();
    tmp_name.push(".tmp");
    let tmp = PathBuf::from(tmp_name);
    fs::write(&tmp, &data).map_err(|error| format!("write snapshot: {error}"))?;
    fs::rename(&tmp, &path).map_err(|error| {
        let _ = fs::remove_file(&tmp);
        format!("rename snapshot: {error}")
    })
}

/// 读取快照；文件不存在、JSON 损坏或区间非法都返回 `None`。
pub fn read_snapshot(target: &Path) -> Option<ResumeSnapshot> {
    let data = fs::read(snapshot_path(target)).ok()?;
    let snapshot: ResumeSnapshot = serde_json::from_slice(&data).ok()?;
    if snapshot.is_valid() {
        Some(snapshot)
    } else {
        None
    }
}

/// 仅在总大小与校验器都匹配时返回可恢复快照，对应上游 `Restore` 对
/// `RangeValidatorPinned` 的约束：资源变化或没有校验器时退回全新下载。
pub fn load_resumable(target: &Path, size: i64, validator: &str) -> Option<ResumeSnapshot> {
    if size <= 0 || validator.is_empty() {
        return None;
    }
    let snapshot = read_snapshot(target)?;
    if snapshot.size != size || snapshot.validator != validator {
        return None;
    }
    Some(snapshot)
}

pub fn remove_snapshot(target: &Path) {
    let _ = fs::remove_file(snapshot_path(target));
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_target(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "qwget-gopeed-resume-{}-{}",
            name,
            std::process::id()
        ));
        let _ = fs::create_dir_all(&dir);
        dir.join("file.bin")
    }

    #[test]
    fn snapshot_roundtrip_and_downloaded() {
        let target = temp_target("roundtrip");
        remove_snapshot(&target);
        let snapshot = ResumeSnapshot {
            version: SNAPSHOT_VERSION,
            redirect_url: String::new(),
            redirect_no_referer: false,
            size: 1000,
            validator: "\"v1\"".to_string(),
            ranges: vec![
                RangeSpan { begin: 0, end: 199 },
                RangeSpan {
                    begin: 600,
                    end: 999,
                },
            ],
        };
        assert_eq!(snapshot.downloaded(), 400);
        save_snapshot(&target, &snapshot).unwrap();
        assert_eq!(read_snapshot(&target), Some(snapshot.clone()));
        assert_eq!(
            load_resumable(&target, 1000, "\"v1\""),
            Some(snapshot.clone())
        );
        assert!(load_resumable(&target, 1001, "\"v1\"").is_none());
        assert!(load_resumable(&target, 1000, "\"v2\"").is_none());
        assert!(load_resumable(&target, 1000, "").is_none());
        remove_snapshot(&target);
        assert!(read_snapshot(&target).is_none());
        let _ = fs::remove_dir_all(target.parent().unwrap());
    }

    #[test]
    fn invalid_snapshots_are_rejected() {
        let target = temp_target("invalid");
        let bad = ResumeSnapshot {
            version: SNAPSHOT_VERSION,
            redirect_url: String::new(),
            redirect_no_referer: false,
            size: 100,
            validator: "\"v1\"".to_string(),
            ranges: vec![
                RangeSpan { begin: 0, end: 60 },
                RangeSpan { begin: 50, end: 90 },
            ],
        };
        assert!(!bad.is_valid());
        fs::write(snapshot_path(&target), serde_json::to_vec(&bad).unwrap()).unwrap();
        assert!(read_snapshot(&target).is_none());
        let out_of_range = ResumeSnapshot {
            version: SNAPSHOT_VERSION,
            redirect_url: String::new(),
            redirect_no_referer: false,
            size: 100,
            validator: "\"v1\"".to_string(),
            ranges: vec![RangeSpan {
                begin: 90,
                end: 120,
            }],
        };
        assert!(!out_of_range.is_valid());
        let wrong_version = ResumeSnapshot {
            version: 2,
            redirect_url: String::new(),
            redirect_no_referer: false,
            size: 100,
            validator: "\"v1\"".to_string(),
            ranges: vec![],
        };
        assert!(!wrong_version.is_valid());
        let _ = fs::remove_dir_all(target.parent().unwrap());
    }
}
