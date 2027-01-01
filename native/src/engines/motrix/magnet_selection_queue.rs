//! 逐行移植自 Motrix `src/main/window/magnet-selection-queue.ts`（2.7.3，MIT License，
//! Copyright (c) 2018-present Dr_rOot）。
//!
//! 只让一个可见磁力文件选择窗口保留 torrent 字节；等待中的任务在窗口关闭后按 taskId
//! 从持久化元数据重新读取。异步读取期间若有其他窗口打开，重新检查 canOpen。

use crate::engines::motrix::magnet_selection_timeout::MagnetFileSelectionPayload;
use std::collections::VecDeque;

/// 队列只存 taskId，实际 payload 在弹出时由宿主按需读取。
#[derive(Clone, Debug, Default)]
pub struct MagnetSelectionQueue {
    waiting: VecDeque<String>,
    current: Option<String>,
    reading: bool,
}

impl MagnetSelectionQueue {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn current(&self) -> Option<&str> {
        self.current.as_deref()
    }

    pub fn is_reading(&self) -> bool {
        self.reading
    }

    pub fn waiting_ids(&self) -> Vec<String> {
        self.waiting.iter().cloned().collect()
    }

    /// 上游 `offer`：当前窗口空且可打开、无人等待时立即展示，否则排队。
    /// 返回 Some(payload) 表示宿主应展示该选择窗口；None 表示忽略或已排队。
    pub fn offer(
        &mut self,
        selection: &MagnetFileSelectionPayload,
        is_pending: impl Fn(&str) -> bool,
        can_open: bool,
    ) -> Option<MagnetFileSelectionPayload> {
        let id = selection.task_id.as_str();
        if self.current.as_deref() == Some(id) || !is_pending(id) {
            return None;
        }
        if self.current.is_some()
            || self.reading
            || !self.waiting.is_empty()
            || !can_open
        {
            if !self.waiting.iter().any(|queued| queued == id) {
                self.waiting.push_back(id.to_string());
            }
            return None;
        }
        self.current = Some(id.to_string());
        Some(selection.clone())
    }

    /// 上游 `dismiss`：当前窗口被关闭，下一次 open_next 可展示等待项。
    pub fn dismiss(&mut self) {
        self.current = None;
    }

    /// 上游 `openNext`：按队列顺序读取等待任务，成功且仍待处理/renderer 可打开时展示。
    pub fn open_next(
        &mut self,
        can_open: impl Fn() -> bool,
        is_pending: impl Fn(&str) -> bool,
        mut read: impl FnMut(&str) -> Result<Option<MagnetFileSelectionPayload>, String>,
        mut on_read_error: impl FnMut(&str, String),
    ) -> Option<MagnetFileSelectionPayload> {
        if self.reading {
            return None;
        }
        self.reading = true;
        let mut presented = None;
        while let Some(id) = self.waiting.front().cloned() {
            if self.current.is_some() || !can_open() {
                break;
            }
            if is_pending(&id) {
                match read(&id) {
                    Ok(Some(selection)) if is_pending(&id) => {
                        if !can_open() {
                            break;
                        }
                        self.waiting.pop_front();
                        self.current = Some(selection.task_id.clone());
                        presented = Some(selection);
                        break;
                    }
                    Ok(_) => {}
                    Err(error) => on_read_error(&id, error),
                }
            }
            self.waiting.pop_front();
        }
        self.reading = false;
        presented
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn selection(task_id: &str) -> MagnetFileSelectionPayload {
        MagnetFileSelectionPayload {
            task_id: task_id.into(),
            torrent_base64: "dG9ycmVudA==".into(),
            save_dir: "/downloads".into(),
            ..Default::default()
        }
    }

    #[test]
    fn offers_first_immediately_and_queues_rest() {
        let mut queue = MagnetSelectionQueue::new();
        let first = queue.offer(&selection("a"), |_| true, true).unwrap();
        assert_eq!(first.task_id, "a");
        assert_eq!(queue.current(), Some("a"));
        assert!(queue.offer(&selection("b"), |_| true, true).is_none());
        assert!(queue.offer(&selection("b"), |_| true, true).is_none());
        assert_eq!(queue.waiting_ids(), vec!["b".to_string()]);
        // 重复 offer 当前窗口直接忽略。
        assert!(queue.offer(&selection("a"), |_| true, true).is_none());
        // 不存在/非待处理任务忽略。
        assert!(queue.offer(&selection("c"), |_| false, true).is_none());
    }

    #[test]
    fn open_next_reads_after_dismiss_and_skips_errors_or_no_longer_pending() {
        let mut queue = MagnetSelectionQueue::new();
        queue.offer(&selection("a"), |_| true, true).unwrap();
        queue.offer(&selection("b"), |_| true, true);
        queue.offer(&selection("c"), |_| true, true);
        queue.offer(&selection("d"), |_| true, true);
        queue.dismiss();
        let mut errors = Vec::new();
        let presented = queue
            .open_next(
                || true,
                |id| id != "c",
                |id| match id {
                    "b" => Err("metadata gone".into()),
                    "c" => Ok(Some(selection("c"))),
                    "d" => Ok(Some(selection("d"))),
                    _ => Ok(None),
                },
                |id, error| errors.push((id.to_string(), error)),
            )
            .unwrap();
        assert_eq!(presented.task_id, "d");
        assert_eq!(queue.current(), Some("d"));
        assert_eq!(errors, vec![("b".to_string(), "metadata gone".to_string())]);
        assert!(queue.waiting_ids().is_empty());
    }

    #[test]
    fn open_next_stops_when_cannot_open_and_preserves_waiting() {
        let mut queue = MagnetSelectionQueue::new();
        queue.offer(&selection("a"), |_| true, true).unwrap();
        queue.offer(&selection("b"), |_| true, true);
        queue.dismiss();
        assert!(queue
            .open_next(|| false, |_| true, |_| Ok(None), |_, _| {})
            .is_none());
        assert_eq!(queue.waiting_ids(), vec!["b".to_string()]);
        let selection = queue
            .open_next(|| true, |_| true, |_| Ok(Some(selection("b"))), |_, _| {})
            .unwrap();
        assert_eq!(selection.task_id, "b");
    }
}
