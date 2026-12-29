//! 上游 `persepolis/scripts/queue.py` 的队列调度规则（GPL-3.0，Persepolis 5.2.0）。
//!
//! Qt 的 `QThread` 与主窗口控件由 QWDownloadManager 的统一队列/引擎调度替代；
//! 这里逐行保留上游队列本身的可观察语义：最多 5 轮、每轮重新读取队列并支持失败
//! 重试、按 reverse 选项决定逆序、首个未完成项写入 `start_time`、项间等待时间
//! （`wait-queue` 的时/分，秒数超过 30 进位到分钟，跨日回绕）、每项写入
//! `end_time`、命中 `stopped` 立即中断外层轮次。

use std::time::{Duration, Instant};

/// 上游 `for counter in range(5)`。
pub const QUEUE_ROUNDS: usize = 5;

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum QueueItemStatus {
    Waiting,
    Scheduled,
    Downloading,
    Paused,
    Complete,
    Error,
    Stopped,
    Other(String),
}

impl QueueItemStatus {
    pub fn parse(raw: &str) -> Self {
        match raw {
            "waiting" => Self::Waiting,
            "scheduled" => Self::Scheduled,
            "downloading" => Self::Downloading,
            "paused" => Self::Paused,
            "complete" => Self::Complete,
            "error" => Self::Error,
            "stopped" => Self::Stopped,
            other => Self::Other(other.to_string()),
        }
    }

    /// 对应上游 `while status == 'downloading' or ...` 的活跃集合。
    pub fn is_active(&self) -> bool {
        matches!(
            self,
            Self::Waiting | Self::Scheduled | Self::Downloading | Self::Paused
        )
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct QueueItem {
    pub gid: String,
    pub status: QueueItemStatus,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct QueueStartUpdate {
    pub gid: String,
    pub start_time: Option<String>,
    pub end_time: Option<String>,
}

/// `gid_list` 来自分类表；上游在 reverse 未勾选时调用 `gid_list.reverse()`。
pub fn order_gids(gids: &[String], reverse_checkbox_checked: bool) -> Vec<String> {
    let mut out = gids.to_vec();
    if !reverse_checkbox_checked {
        out.reverse();
    }
    out
}

/// 第 0 轮：为队列中首个非 complete 项设置队列开始时间。
pub fn first_non_complete_gid(items: &[QueueItem], ordered_gids: &[String]) -> Option<String> {
    for gid in ordered_gids {
        if let Some(item) = items.iter().find(|item| &item.gid == gid) {
            if item.status != QueueItemStatus::Complete {
                return Some(gid.clone());
            }
        }
    }
    None
}

/// 解析 Preference 中 `settings/wait-queue` 的 `[hour, minute]` 字符串。
pub fn parse_wait_queue(hour: &str, minute: &str) -> (i64, i64) {
    (
        hour.trim().parse().unwrap_or(0),
        minute.trim().parse().unwrap_or(0),
    )
}

/// 上游等待时间计算：`now(h,m,s)` 加 `wait(h,m)`；秒 > 30 时分钟进位，
/// 分/时越界回绕，返回 `HH:MM`（上游不做补零，这里保持原样）。
pub fn next_start_time(
    now_hour: i64,
    now_minute: i64,
    now_second: i64,
    wait_hour: i64,
    wait_minute: i64,
) -> String {
    let mut now_time_hour = now_hour;
    let mut now_time_minute = now_minute;
    if now_second > 30 {
        now_time_minute += 1;
    }
    let mut sigma_minute = wait_minute + now_time_minute;
    let mut sigma_hour = wait_hour + now_time_hour;
    if sigma_minute > 59 {
        sigma_minute -= 60;
        sigma_hour += 1;
    }
    if sigma_hour > 23 {
        sigma_hour -= 24;
    }
    format!("{sigma_hour}:{sigma_minute}")
}

/// 单轮中一个项的处理计划：写入等待/结束/开始时间并按顺序执行。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PassEntry {
    pub gid: String,
    pub had_video_finder: bool,
    pub start_time: Option<String>,
    pub end_time: Option<String>,
}

/// 构造一轮队列计划。`now_seconds_of_day` 只在 `wait-queue` 非零且不是本轮第 1 个
/// 非完成项时使用；已完成的项直接跳过且不增加 `queue_counter`。
pub fn plan_pass(
    items: &[QueueItem],
    ordered_gids: &[String],
    end_time: Option<&str>,
    wait_queue: (i64, i64),
    now_seconds_of_day: i64,
    video_finder_gids: &[String],
) -> Vec<PassEntry> {
    let mut entries = Vec::new();
    let mut queue_counter = 0usize;
    for gid in ordered_gids {
        let Some(item) = items.iter().find(|item| &item.gid == gid) else {
            continue;
        };
        if item.status == QueueItemStatus::Complete {
            continue;
        }
        queue_counter += 1;
        let now_hour = (now_seconds_of_day / 3600).rem_euclid(24);
        let now_minute = (now_seconds_of_day / 60).rem_euclid(60);
        let now_second = now_seconds_of_day.rem_euclid(60);
        let start_time = if (wait_queue.0 != 0 || wait_queue.1 != 0) && queue_counter != 1 {
            Some(next_start_time(
                now_hour,
                now_minute,
                now_second,
                wait_queue.0,
                wait_queue.1,
            ))
        } else {
            None
        };
        entries.push(PassEntry {
            gid: gid.clone(),
            had_video_finder: video_finder_gids.iter().any(|v| v == gid),
            start_time,
            end_time: end_time.filter(|s| !s.is_empty()).map(str::to_string),
        });
    }
    entries
}

/// 队列执行宿主的阻塞接口；默认运行器按上游 `queue.py` 的 sleep 3s + 状态轮询
/// 1s 顺序执行，宿主可实现为非阻塞调度器。
pub trait QueueHost {
    fn status(&self, gid: &str) -> QueueItemStatus;
    fn update_add_link(&mut self, update: &QueueStartUpdate);
    fn start_download(&mut self, gid: &str);
    fn stop_download(&mut self, gid: &str);
    fn apply_limit_speed(&mut self, gid: &str, active: bool);
    fn log(&mut self, level: &str, message: &str);
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct QueueRunResult {
    pub rounds_run: usize,
    pub completed: Vec<String>,
    pub failed: Vec<String>,
    pub stopped: bool,
    pub queue_completed: bool,
}

/// 逐项顺序执行队列，最多 5 轮；队列停止时立即终止。
pub fn run_queue<H: QueueHost>(
    host: &mut H,
    items: &mut Vec<QueueItem>,
    gids: &[String],
    reverse_checkbox_checked: bool,
    category: &str,
    queue_start_time: Option<&str>,
    end_time: Option<&str>,
    wait_queue: (i64, i64),
    now_seconds_of_day: i64,
    video_finder_gids: &[String],
    should_stop: &dyn Fn() -> bool,
    limit_changed: &dyn Fn() -> bool,
    sleep: &dyn Fn(Duration),
) -> QueueRunResult {
    let mut result = QueueRunResult {
        queue_completed: true,
        ..Default::default()
    };
    let mut queue_counter = 0usize;
    let mut last_completed_at: Option<Instant> = None;
    for round in 0..QUEUE_ROUNDS {
        result.rounds_run = round + 1;
        let ordered = order_gids(gids, reverse_checkbox_checked);
        if round == 0 {
            if let Some(start) = queue_start_time.filter(|s| !s.is_empty()) {
                if let Some(gid) = first_non_complete_gid(items, &ordered) {
                    host.update_add_link(&QueueStartUpdate {
                        gid,
                        start_time: Some(start.to_string()),
                        end_time: None,
                    });
                }
            }
        }
        let plan = plan_pass(
            items,
            &ordered,
            end_time,
            wait_queue,
            now_seconds_of_day,
            video_finder_gids,
        );
        for entry in &plan {
            let Some(idx) = items.iter().position(|item| item.gid == entry.gid) else {
                continue;
            };
            if items[idx].status == QueueItemStatus::Complete {
                continue;
            }
            queue_counter += 1;
            items[idx].status = QueueItemStatus::Waiting;
            if let Some(item) = items.iter_mut().find(|item| item.gid == entry.gid) {
                item.status = QueueItemStatus::Waiting;
            }
            host.update_add_link(&QueueStartUpdate {
                gid: entry.gid.clone(),
                start_time: entry.start_time.clone(),
                end_time: entry.end_time.clone(),
            });
            // 上游在每项开始前也会应用已设置的 begin_time（start_time）：
            // 若本轮该项有等待时间，由宿主按 start_time 延迟；否则立即开始。
            host.start_download(&entry.gid);
            sleep(Duration::from_secs(3));
            let mut stopped = false;
            loop {
                sleep(Duration::from_secs(1));
                let status = host.status(&entry.gid);
                if let Some(item) = items.iter_mut().find(|item| item.gid == entry.gid) {
                    item.status = status.clone();
                }
                match &status {
                    QueueItemStatus::Error => {
                        host.log(
                            "DOWNLOAD ERROR",
                            &format!("Download failed - GID : {}- Message : error", entry.gid),
                        );
                    }
                    QueueItemStatus::Complete => {
                        host.log(
                            "DOWNLOADS",
                            &format!("Download complete - GID : {}", entry.gid),
                        );
                        if !result.completed.contains(&entry.gid) {
                            result.completed.push(entry.gid.clone());
                        }
                        let _ = last_completed_at;
                    }
                    _ => {}
                }
                if should_stop() {
                    host.stop_download(&entry.gid);
                }
                if status == QueueItemStatus::Downloading && limit_changed() {
                    host.apply_limit_speed(&entry.gid, true);
                }
                if !status.is_active() {
                    break;
                }
            }
            let status = host.status(&entry.gid);
            if let Some(item) = items.iter_mut().find(|item| item.gid == entry.gid) {
                item.status = status.clone();
            }
            if status == QueueItemStatus::Error && !result.failed.contains(&entry.gid) {
                result.failed.push(entry.gid.clone());
            }
            if status == QueueItemStatus::Stopped || should_stop() {
                result.stopped = true;
                result.queue_completed = false;
                host.log("DOWNLOADS", "Queue stopped");
                return result;
            }
        }
        if result.stopped {
            break;
        }
    }
    host.log("DOWNLOADS", "Queue completed");
    let _ = category;
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    fn item(gid: &str, status: QueueItemStatus) -> QueueItem {
        QueueItem {
            gid: gid.to_string(),
            status,
        }
    }

    #[test]
    fn queue_order_matches_upstream_reverse_switch() {
        let gids = vec!["a".to_string(), "b".to_string(), "c".to_string()];
        assert_eq!(order_gids(&gids, true), vec!["a", "b", "c"]);
        assert_eq!(order_gids(&gids, false), vec!["c", "b", "a"]);
    }

    #[test]
    fn first_start_time_targets_first_non_complete() {
        let items = vec![
            item("a", QueueItemStatus::Complete),
            item("b", QueueItemStatus::Error),
            item("c", QueueItemStatus::Waiting),
        ];
        let gids = vec!["a".into(), "b".into(), "c".into()];
        assert_eq!(first_non_complete_gid(&items, &gids).as_deref(), Some("b"));
    }

    #[test]
    fn wait_queue_rounds_up_after_30_seconds_and_wraps() {
        assert_eq!(next_start_time(23, 59, 45, 0, 5), "0:5");
        assert_eq!(next_start_time(10, 20, 45, 1, 50), "12:11");
        assert_eq!(next_start_time(10, 20, 30, 0, 5), "10:25");
        assert_eq!(parse_wait_queue("1", "30"), (1, 30));
    }

    #[test]
    fn plan_pass_skips_complete_and_waits_after_first_item() {
        let items = vec![
            item("a", QueueItemStatus::Complete),
            item("b", QueueItemStatus::Waiting),
            item("c", QueueItemStatus::Error),
        ];
        let gids = vec!["a".into(), "b".into(), "c".into()];
        let plan = plan_pass(
            &items,
            &order_gids(&gids, true),
            Some("23:30"),
            (0, 10),
            10 * 3600 + 20 * 60 + 40,
            &[],
        );
        assert_eq!(plan.len(), 2);
        assert_eq!(plan[0].gid, "b");
        assert_eq!(plan[0].start_time, None);
        assert_eq!(plan[0].end_time.as_deref(), Some("23:30"));
        assert_eq!(plan[1].gid, "c");
        assert_eq!(plan[1].start_time.as_deref(), Some("10:31"));
    }

    struct MockHost {
        scripts: std::collections::HashMap<String, Vec<QueueItemStatus>>,
        starts: Vec<String>,
        updates: Vec<QueueStartUpdate>,
        stopped: Vec<String>,
        logs: Vec<String>,
    }

    impl QueueHost for MockHost {
        fn status(&self, gid: &str) -> QueueItemStatus {
            self.scripts
                .get(gid)
                .and_then(|s| s.last())
                .cloned()
                .unwrap_or(QueueItemStatus::Complete)
        }
        fn update_add_link(&mut self, update: &QueueStartUpdate) {
            self.updates.push(update.clone());
        }
        fn start_download(&mut self, gid: &str) {
            self.starts.push(gid.to_string());
            if let Some(script) = self.scripts.get_mut(gid) {
                script.reverse();
            }
        }
        fn stop_download(&mut self, gid: &str) {
            self.stopped.push(gid.to_string());
        }
        fn apply_limit_speed(&mut self, _gid: &str, _active: bool) {}
        fn log(&mut self, _level: &str, message: &str) {
            self.logs.push(message.to_string());
        }
    }

    #[test]
    fn run_queue_retries_error_next_round_and_completes() {
        let mut scripts = std::collections::HashMap::new();
        scripts.insert(
            "a".to_string(),
            vec![QueueItemStatus::Error, QueueItemStatus::Complete],
        );
        let mut host = MockHost {
            scripts,
            starts: Vec::new(),
            updates: Vec::new(),
            stopped: Vec::new(),
            logs: Vec::new(),
        };
        let mut items = vec![
            item("a", QueueItemStatus::Waiting),
            item("b", QueueItemStatus::Complete),
        ];
        let gids = vec!["a".into(), "b".into()];
        let result = run_queue(
            &mut host,
            &mut items,
            &gids,
            true,
            "cat",
            None,
            None,
            (0, 0),
            0,
            &[],
            &|| false,
            &|| false,
            &|_| {},
        );
        assert_eq!(result.rounds_run, QUEUE_ROUNDS);
        assert_eq!(result.completed, vec!["a".to_string()]);
        assert_eq!(result.failed, vec!["a".to_string()]);
        assert!(result.queue_completed);
        assert_eq!(host.starts.len(), 2);
        assert!(host.logs.iter().any(|l| l == "Queue completed"));
    }
}
