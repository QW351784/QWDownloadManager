//! 上游 `features/m3u8_pack/cards.py` 中与 Qt 控件解耦的纯展示逻辑：
//! 裁剪时间文案、字幕摘要、任务卡大小/直播 ETA/状态文案。

use super::m3u8_task::{to_readable_size, M3U8Task};
use super::task::TaskStatus;

/// 对应 `cards.py::toTrimTimeText`。
pub fn to_trim_time_text(seconds: i64) -> String {
    let total = seconds.max(0);
    let hours = total / 3600;
    let minutes = (total % 3600) / 60;
    let secs = total % 60;
    if hours > 0 {
        format!("{hours}:{minutes:02}:{secs:02}")
    } else {
        format!("{minutes}:{secs:02}")
    }
}

/// 对应 `SubtitleCard._refreshSummary`：已选语言有标签就显示标签，否则显示语言码；空选显示“不下载”。
pub fn subtitle_summary(task: &M3U8Task, selected: &[String]) -> String {
    let labels: std::collections::HashMap<String, String> =
        task.subtitle_choices().into_iter().collect();
    let names: Vec<String> = selected
        .iter()
        .map(|language| {
            labels
                .get(language)
                .cloned()
                .unwrap_or_else(|| language.clone())
        })
        .collect();
    if names.is_empty() {
        "不下载".to_string()
    } else {
        names.join(", ")
    }
}

/// 对应 `cards.py::toM3u8SizeText`。
pub fn to_m3u8_size_text(task: &M3U8Task, speed: u64, received: u64) -> Option<String> {
    let _ = speed;
    if task.status == TaskStatus::Completed {
        return if task.file_size > 0 {
            Some(to_readable_size(task.file_size as i64))
        } else {
            None
        };
    }
    if task.file_size > 1 {
        return Some(format!(
            "{}/{}",
            to_readable_size(received as i64),
            to_readable_size(task.file_size as i64)
        ));
    }
    if task.status == TaskStatus::Running {
        return Some(format!(
            "{} / {:.1}%",
            to_readable_size(task.main_step.received_bytes as i64),
            task.main_step.progress
        ));
    }
    Some(format!("{}/--", to_readable_size(received as i64)))
}

/// 对应 `cards.py::toLiveEtaText`。
pub fn to_live_eta_text(task: &M3U8Task) -> String {
    let step = &task.main_step;
    let elapsed = if step.live_elapsed.is_empty() {
        "00m00s".to_string()
    } else {
        step.live_elapsed.clone()
    };
    if step.record_limit.is_empty() {
        elapsed
    } else {
        format!("{elapsed} / {}", step.record_limit)
    }
}

/// 对应 `cards.py::toLiveSizeText`。
pub fn to_live_size_text(task: &M3U8Task) -> String {
    if task.main_step.live_status == "Waiting" {
        "等待中".to_string()
    } else {
        "录制中".to_string()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engines::ghost::m3u8_manifest::DrmInfo;
    use std::path::PathBuf;

    fn task() -> M3U8Task {
        M3U8Task::new(
            "video.mp4".to_string(),
            "https://example/a.m3u8".to_string(),
            PathBuf::from("/tmp/out"),
            false,
            10,
            vec![],
            vec![],
            DrmInfo::default(),
        )
    }

    #[test]
    fn trim_time_and_subtitle_summary_match_upstream() {
        assert_eq!(to_trim_time_text(-3), "0:00");
        assert_eq!(to_trim_time_text(65), "1:05");
        assert_eq!(to_trim_time_text(3661), "1:01:01");
        let task = task();
        assert_eq!(subtitle_summary(&task, &[]), "不下载");
        assert_eq!(subtitle_summary(&task, &["zh".to_string()]), "zh");
    }

    #[test]
    fn size_and_live_text_helpers_match_upstream() {
        let mut task = task();
        task.status = TaskStatus::Waiting;
        assert_eq!(to_m3u8_size_text(&task, 0, 2048).unwrap(), "2.00 KB/--");
        task.file_size = 4096;
        assert_eq!(
            to_m3u8_size_text(&task, 0, 1024).unwrap(),
            "1.00 KB/4.00 KB"
        );
        task.status = TaskStatus::Running;
        task.file_size = 0;
        task.main_step.received_bytes = 2048;
        task.main_step.progress = 50.0;
        assert_eq!(to_m3u8_size_text(&task, 0, 0).unwrap(), "2.00 KB / 50.0%");
        task.status = TaskStatus::Completed;
        assert_eq!(to_m3u8_size_text(&task, 0, 0), None);
        task.file_size = 1024;
        assert_eq!(to_m3u8_size_text(&task, 0, 0), Some("1.00 KB".to_string()));

        task.main_step.live_elapsed.clear();
        task.main_step.record_limit.clear();
        assert_eq!(to_live_eta_text(&task), "00m00s");
        task.main_step.live_elapsed = "00m12s".to_string();
        task.main_step.record_limit = "01:00:00".to_string();
        assert_eq!(to_live_eta_text(&task), "00m12s / 01:00:00");
        task.main_step.live_status = "Waiting".to_string();
        assert_eq!(to_live_size_text(&task), "等待中");
        task.main_step.live_status = String::new();
        assert_eq!(to_live_size_text(&task), "录制中");
    }
}
