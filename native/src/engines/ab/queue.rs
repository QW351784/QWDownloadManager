//! 上游 `queue/DownloadQueue.kt` / `QueueModel` / `ScheduleTimes.kt` 的移植。
//!
//! 队列本身不启动线程：`actual_shake` 只算出“该启动谁、该停谁”，由
//! `QueueControl` 落到真正的下载任务上。并发上限、空队列自动停止、取消/裁剪
//! 集合、上下移动与交换顺序都按 Kotlin 版逐条实现。

use std::collections::HashSet;

/// 上游 `QueueModel` 的可持久化部分。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct QueueModel {
    pub id: i64,
    pub name: String,
    pub queue_items: Vec<i64>,
    pub max_concurrent: i64,
    pub stop_queue_on_empty: bool,
    pub scheduled_times: ScheduleTimes,
}

impl QueueModel {
    pub fn new(id: i64, name: impl Into<String>) -> Self {
        Self {
            id,
            name: name.into(),
            queue_items: Vec::new(),
            max_concurrent: 3,
            stop_queue_on_empty: false,
            scheduled_times: ScheduleTimes::default(),
        }
    }
}

/// 上游 `ScheduleTimes`：每周哪几天、几点开始/结束。
///
/// 日期换算需要本地时区，这里只保留纯数据与“从某天某刻算最近工作日”的
/// 纯函数；真正定时器由上层结合系统时区调用。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ScheduleTimes {
    /// 周一..周日。
    pub days_of_week: [bool; 7],
    /// 从 00:00 起的分钟数。
    pub start_minute: i32,
    pub end_minute: i32,
    pub enabled_start_time: bool,
    pub enabled_end_time: bool,
}

impl Default for ScheduleTimes {
    fn default() -> Self {
        Self {
            days_of_week: [true; 7],
            start_minute: 2 * 60 + 30,
            end_minute: 7 * 60 + 30,
            enabled_start_time: false,
            enabled_end_time: false,
        }
    }
}

impl ScheduleTimes {
    pub fn new(
        days_of_week: [bool; 7],
        start_minute: i32,
        end_minute: i32,
        enabled_start_time: bool,
        enabled_end_time: bool,
    ) -> Result<Self, String> {
        if !days_of_week.iter().any(|day| *day) {
            return Err("we have always have one day".into());
        }
        Ok(Self {
            days_of_week,
            start_minute,
            end_minute,
            enabled_start_time,
            enabled_end_time,
        })
    }

    /// 上游 `getNearestDayOfWork`：0 表示今天，1..6 表示往后几天。
    pub fn nearest_day_of_work(&self, for_minute: i32, now_day: usize, now_minute: i32) -> i32 {
        let mut current_day = now_day % 7;
        let mut count = 0;
        loop {
            if self.days_of_week[current_day] {
                if count == 0 {
                    if now_minute < for_minute {
                        return 0;
                    }
                } else {
                    return count as i32;
                }
            }
            current_day = (current_day + 1) % 7;
            count += 1;
            if count > 7 {
                return -1;
            }
        }
    }
}

/// 上游 `DownloadManagerMinimalControl` 中队列用到的三个动作。
pub trait QueueControl {
    fn can_activate_job(&self, id: i64) -> bool;
    fn start_job(&mut self, id: i64);
    fn stop_job(&mut self, id: i64);
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ShakeResult {
    pub started: Vec<i64>,
    pub stopped: Vec<i64>,
    pub became_empty: bool,
    pub queue_stopped: bool,
}

/// 上游 `DownloadQueue` 的纯状态机。
#[derive(Clone, Debug)]
pub struct DownloadQueue {
    pub model: QueueModel,
    pub active: Vec<i64>,
    pub canceled: HashSet<i64>,
    pub trimmed: HashSet<i64>,
    pub is_active: bool,
    pub stopping: bool,
}

impl DownloadQueue {
    pub fn new(model: QueueModel) -> Self {
        Self {
            model,
            active: Vec::new(),
            canceled: HashSet::new(),
            trimmed: HashSet::new(),
            is_active: false,
            stopping: false,
        }
    }

    pub fn id(&self) -> i64 {
        self.model.id
    }

    pub fn start(&mut self, control: &mut dyn QueueControl) -> ShakeResult {
        if self.stopping {
            return ShakeResult::default();
        }
        self.canceled.clear();
        self.trimmed.clear();
        self.is_active = true;
        self.actual_shake(control, false)
    }

    /// 上游 `stopAsync`：清空活动集合并逐个停任务。
    pub fn stop(&mut self, control: &mut dyn QueueControl) -> ShakeResult {
        if self.stopping {
            return ShakeResult::default();
        }
        self.is_active = false;
        self.stopping = true;
        let stopped = std::mem::take(&mut self.active);
        for id in &stopped {
            control.stop_job(*id);
        }
        self.stopping = false;
        ShakeResult {
            stopped,
            ..Default::default()
        }
    }

    pub fn set_max_concurrent(
        &mut self,
        value: i64,
        control: &mut dyn QueueControl,
    ) -> ShakeResult {
        self.model.max_concurrent = if value <= 0 { i64::MAX } else { value };
        self.actual_shake(control, true)
    }

    pub fn set_stop_queue_on_empty(
        &mut self,
        enabled: bool,
        control: &mut dyn QueueControl,
    ) -> ShakeResult {
        self.model.stop_queue_on_empty = enabled;
        self.actual_shake(control, true)
    }

    pub fn on_download_canceled(&mut self, id: i64, control: &mut dyn QueueControl) -> ShakeResult {
        let removed = remove_value(&mut self.active, id);
        if self.is_active && !self.trimmed.remove(&id) {
            self.canceled.insert(id);
        }
        self.actual_shake(control, removed)
    }

    pub fn on_download_finished(&mut self, id: i64, control: &mut dyn QueueControl) -> ShakeResult {
        self.remove_from_queue(&[id]);
        self.actual_shake(control, true)
    }

    pub fn on_download_removed(&mut self, id: i64, control: &mut dyn QueueControl) -> ShakeResult {
        self.remove_from_queue(&[id]);
        self.actual_shake(control, true)
    }

    pub fn add_to_queue(&mut self, item: i64, control: &mut dyn QueueControl) -> ShakeResult {
        if !self.model.queue_items.contains(&item) {
            self.model.queue_items.push(item);
        }
        self.actual_shake(control, true)
    }

    pub fn remove_from_queue(&mut self, ids: &[i64]) {
        let remove: HashSet<i64> = ids.iter().copied().collect();
        self.model.queue_items.retain(|id| !remove.contains(id));
        self.active.retain(|id| !remove.contains(id));
        for id in ids {
            self.canceled.remove(id);
            self.trimmed.remove(id);
        }
        let mut seen = HashSet::new();
        self.model.queue_items.retain(|id| seen.insert(*id));
    }

    pub fn clear_queue(&mut self) {
        self.model.queue_items.clear();
        self.active.clear();
        self.canceled.clear();
        self.trimmed.clear();
    }

    /// 上游 `move(listOfIds, diff)`：按索引从大到小移动，跳过越界与已占位。
    pub fn move_items(&mut self, ids: &[i64], diff: i64) {
        if diff == 0 {
            return;
        }
        let mut moving: Vec<usize> = ids
            .iter()
            .filter_map(|id| self.model.queue_items.iter().position(|item| item == id))
            .collect();
        moving.sort_unstable_by(|left, right| right.cmp(left));
        if diff < 0 {
            moving.reverse();
        }
        if moving.is_empty() {
            return;
        }
        let len = self.model.queue_items.len();
        let mut dont_move = HashSet::new();
        for index in moving {
            let new_position = index as i64 + diff;
            if new_position < 0 || new_position >= len as i64 {
                dont_move.insert(index);
                continue;
            }
            let new_position = new_position as usize;
            if dont_move.contains(&new_position) {
                dont_move.insert(index);
                continue;
            }
            self.model.queue_items.swap(index, new_position);
        }
    }

    pub fn move_up(&mut self, ids: &[i64]) {
        self.move_items(ids, -1);
    }

    pub fn move_down(&mut self, ids: &[i64]) {
        self.move_items(ids, 1);
    }

    pub fn swap_orders(&mut self, order: usize, to_order: usize) {
        if order < self.model.queue_items.len() && to_order < self.model.queue_items.len() {
            self.model.queue_items.swap(order, to_order);
        }
    }

    pub fn swap_queue_item(&mut self, item: i64, to_position: usize) {
        if let Some(current) = self
            .model
            .queue_items
            .iter()
            .position(|value| *value == item)
        {
            if to_position < self.model.queue_items.len() {
                self.model.queue_items.swap(current, to_position);
            }
        }
    }

    pub fn get_order(&self, item: i64) -> Option<usize> {
        self.model
            .queue_items
            .iter()
            .position(|value| *value == item)
    }

    pub fn get_queue_item_from_order(&self, order: usize) -> Option<i64> {
        self.model.queue_items.get(order).copied()
    }

    /// 上游 `actualShake`：返回本次需要启动/停止的任务。
    pub fn actual_shake(
        &mut self,
        control: &mut dyn QueueControl,
        item_change_happened: bool,
    ) -> ShakeResult {
        let mut result = ShakeResult::default();
        if !self.is_active {
            return result;
        }
        if self.active.is_empty() && self.get_downloadable_item(control).is_none() {
            if self.model.stop_queue_on_empty {
                self.is_active = false;
                result.queue_stopped = true;
            }
            if item_change_happened {
                result.became_empty = true;
            }
            return result;
        }

        while (self.active.len() as i64) < self.model.max_concurrent {
            let Some(id) = self.get_downloadable_item(control) else {
                break;
            };
            self.active.push(id);
            control.start_job(id);
            result.started.push(id);
        }
        while (self.active.len() as i64) > self.model.max_concurrent {
            let Some(id) = self.remove_an_active_item(control) else {
                break;
            };
            result.stopped.push(id);
        }
        result
    }

    fn get_downloadable_item(&self, control: &mut dyn QueueControl) -> Option<i64> {
        self.model.queue_items.iter().copied().find(|id| {
            !self.active.contains(id)
                && !self.canceled.contains(id)
                && control.can_activate_job(*id)
        })
    }

    fn remove_an_active_item(&mut self, control: &mut dyn QueueControl) -> Option<i64> {
        let id = self.active.last().copied()?;
        self.trimmed.insert(id);
        remove_value(&mut self.active, id);
        control.stop_job(id);
        Some(id)
    }
}

fn remove_value(values: &mut Vec<i64>, value: i64) -> bool {
    if let Some(index) = values.iter().position(|item| *item == value) {
        values.remove(index);
        true
    } else {
        false
    }
}

/// 上游 `ManualDownloadQueue`：限制全局同时下载数的轻量队列。
///
/// Kotlin 版通过 `DownloadManagerEvents` 监听任务状态；Rust 这里把事件入口
/// 暴露为 `resume` / `pause` / `on_download_*`，由任务层在对应时机调用。
#[derive(Clone, Debug)]
pub struct ManualDownloadQueue {
    /// 0 或负数表示不限；内部统一存成 `i64::MAX`。
    pub max_concurrent: i64,
    pub active_items: Vec<i64>,
    pub total_items: Vec<i64>,
    pub trimmed_items: HashSet<i64>,
}

impl Default for ManualDownloadQueue {
    fn default() -> Self {
        Self::new()
    }
}

impl ManualDownloadQueue {
    pub fn new() -> Self {
        Self {
            max_concurrent: i64::MAX,
            active_items: Vec::new(),
            total_items: Vec::new(),
            trimmed_items: HashSet::new(),
        }
    }

    pub fn set_max_concurrent(
        &mut self,
        value: i64,
        control: &mut dyn QueueControl,
    ) -> ShakeResult {
        self.max_concurrent = if value <= 0 { i64::MAX } else { value };
        self.actual_shake(control)
    }

    /// 上游 `resume(item)`：加入队列并立即尝试启动。
    pub fn resume(&mut self, item: i64, control: &mut dyn QueueControl) -> ShakeResult {
        if !self.total_items.contains(&item) {
            self.total_items.push(item);
        }
        self.actual_shake(control)
    }

    /// 上游 `pause(item)`：交给任务层停止；取消事件随后走 `on_download_canceled`。
    pub fn pause(&mut self, item: i64, control: &mut dyn QueueControl) {
        self.trimmed_items.remove(&item);
        control.stop_job(item);
    }

    pub fn on_download_canceled(&mut self, id: i64, control: &mut dyn QueueControl) -> ShakeResult {
        if self.trimmed_items.remove(&id) {
            remove_value(&mut self.active_items, id);
        } else {
            self.remove_from_queue(&[id]);
        }
        self.actual_shake(control)
    }

    pub fn on_download_finished(&mut self, id: i64, control: &mut dyn QueueControl) -> ShakeResult {
        self.remove_from_queue(&[id]);
        self.actual_shake(control)
    }

    pub fn on_download_removed(&mut self, id: i64, control: &mut dyn QueueControl) -> ShakeResult {
        self.remove_from_queue(&[id]);
        self.actual_shake(control)
    }

    pub fn clear_queue(&mut self) {
        self.trimmed_items.clear();
        self.active_items.clear();
        self.total_items.clear();
    }

    pub fn remove_from_queue(&mut self, ids: &[i64]) {
        let remove: HashSet<i64> = ids.iter().copied().collect();
        self.total_items.retain(|id| !remove.contains(id));
        self.active_items.retain(|id| !remove.contains(id));
        self.trimmed_items.retain(|id| !remove.contains(id));
    }

    pub fn move_items(&mut self, ids: &[i64], diff: i64) {
        if diff == 0 {
            return;
        }
        let mut moving: Vec<usize> = ids
            .iter()
            .filter_map(|id| self.total_items.iter().position(|item| item == id))
            .collect();
        moving.sort_unstable_by(|left, right| right.cmp(left));
        if diff < 0 {
            moving.reverse();
        }
        let len = self.total_items.len();
        let mut dont_move = HashSet::new();
        for index in moving {
            let new_position = index as i64 + diff;
            if new_position < 0 || new_position >= len as i64 {
                dont_move.insert(index);
                continue;
            }
            let new_position = new_position as usize;
            if dont_move.contains(&new_position) {
                dont_move.insert(index);
                continue;
            }
            self.total_items.swap(index, new_position);
        }
    }

    pub fn move_up(&mut self, ids: &[i64]) {
        self.move_items(ids, -1);
    }

    pub fn move_down(&mut self, ids: &[i64]) {
        self.move_items(ids, 1);
    }

    pub fn swap_orders(&mut self, order: usize, to_order: usize) {
        if order < self.total_items.len() && to_order < self.total_items.len() {
            self.total_items.swap(order, to_order);
        }
    }

    pub fn get_order(&self, item: i64) -> Option<usize> {
        self.total_items.iter().position(|value| *value == item)
    }

    pub fn get_queue_item_from_order(&self, order: usize) -> Option<i64> {
        self.total_items.get(order).copied()
    }

    /// 上游 `actualShake()`：先补足活动项，再裁掉超出的最右侧项。
    pub fn actual_shake(&mut self, control: &mut dyn QueueControl) -> ShakeResult {
        let mut result = ShakeResult::default();
        while (self.active_items.len() as i64) < self.max_concurrent {
            let Some(id) = self.next_downloadable_item(control) else {
                break;
            };
            self.active_items.push(id);
            control.start_job(id);
            result.started.push(id);
        }
        while (self.active_items.len() as i64) > self.max_concurrent {
            let Some(id) = self.active_items.last().copied() else {
                break;
            };
            self.trimmed_items.insert(id);
            remove_value(&mut self.active_items, id);
            control.stop_job(id);
            result.stopped.push(id);
        }
        result
    }

    fn next_downloadable_item(&mut self, control: &dyn QueueControl) -> Option<i64> {
        loop {
            let id = self
                .total_items
                .iter()
                .copied()
                .find(|id| !self.active_items.contains(id))?;
            if control.can_activate_job(id) {
                return Some(id);
            }
            self.remove_from_queue(&[id]);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[derive(Default)]
    struct FakeControl {
        blocked: HashSet<i64>,
        started: Vec<i64>,
        stopped: Vec<i64>,
    }

    impl QueueControl for FakeControl {
        fn can_activate_job(&self, id: i64) -> bool {
            !self.blocked.contains(&id)
        }

        fn start_job(&mut self, id: i64) {
            self.started.push(id);
        }

        fn stop_job(&mut self, id: i64) {
            self.stopped.push(id);
        }
    }

    fn queue_with(items: &[i64], max: i64) -> DownloadQueue {
        let mut model = QueueModel::new(1, "q");
        model.queue_items = items.to_vec();
        model.max_concurrent = max;
        DownloadQueue::new(model)
    }

    #[test]
    fn manual_queue_starts_trims_and_restarts() {
        let mut queue = ManualDownloadQueue::new();
        let mut control = FakeControl::default();
        queue.set_max_concurrent(2, &mut control);
        queue.resume(10, &mut control);
        queue.resume(20, &mut control);
        queue.resume(30, &mut control);
        assert_eq!(control.started, vec![10, 20]);
        assert_eq!(queue.active_items, vec![10, 20]);

        let result = queue.set_max_concurrent(1, &mut control);
        assert_eq!(result.stopped, vec![20]);
        assert!(queue.trimmed_items.contains(&20));
        assert_eq!(queue.active_items, vec![10]);

        queue.on_download_canceled(20, &mut control);
        assert_eq!(queue.total_items, vec![10, 20, 30]);
        queue.on_download_finished(10, &mut control);
        assert_eq!(queue.active_items, vec![20]);
        assert_eq!(control.started.last(), Some(&20));
    }

    #[test]
    fn manual_queue_pause_then_cancel_removes_item() {
        let mut queue = ManualDownloadQueue::new();
        let mut control = FakeControl::default();
        queue.set_max_concurrent(1, &mut control);
        queue.resume(7, &mut control);
        queue.pause(7, &mut control);
        assert_eq!(control.stopped, vec![7]);
        assert_eq!(queue.total_items, vec![7]);
        queue.on_download_canceled(7, &mut control);
        assert!(queue.total_items.is_empty());
        assert!(queue.active_items.is_empty());
    }

    #[test]
    fn manual_queue_move_and_swap_orders() {
        let mut queue = ManualDownloadQueue::new();
        let mut control = FakeControl::default();
        queue.resume(1, &mut control);
        queue.resume(2, &mut control);
        queue.resume(3, &mut control);
        queue.move_up(&[3]);
        assert_eq!(queue.total_items, vec![1, 3, 2]);
        queue.swap_orders(0, 2);
        assert_eq!(queue.total_items, vec![2, 3, 1]);
        assert_eq!(queue.get_order(3), Some(1));
        assert_eq!(queue.get_queue_item_from_order(0), Some(2));
    }

    #[test]
    fn starts_up_to_max_concurrent_in_order() {
        let mut queue = queue_with(&[10, 20, 30], 2);
        let mut control = FakeControl::default();
        let result = queue.start(&mut control);
        assert_eq!(result.started, vec![10, 20]);
        assert_eq!(queue.active, vec![10, 20]);
        assert!(!result.became_empty);
    }

    #[test]
    fn cancel_moves_to_canceled_and_starts_next() {
        let mut queue = queue_with(&[10, 20, 30], 1);
        let mut control = FakeControl::default();
        queue.start(&mut control);
        control.started.clear();
        let result = queue.on_download_canceled(10, &mut control);
        assert_eq!(result.started, vec![20]);
        assert!(queue.canceled.contains(&10));
        assert!(!queue.active.contains(&10));
    }

    #[test]
    fn trimming_stops_last_and_marks_trimmed() {
        let mut queue = queue_with(&[10, 20], 2);
        let mut control = FakeControl::default();
        queue.start(&mut control);
        let result = queue.set_max_concurrent(1, &mut control);
        assert_eq!(result.stopped, vec![20]);
        assert!(queue.trimmed.contains(&20));
        assert_eq!(queue.active, vec![10]);
    }

    #[test]
    fn cancel_of_trimmed_item_does_not_enter_canceled_set() {
        let mut queue = queue_with(&[10, 20], 2);
        let mut control = FakeControl::default();
        queue.start(&mut control);
        queue.set_max_concurrent(1, &mut control);
        queue.on_download_canceled(20, &mut control);
        assert!(!queue.canceled.contains(&20));
    }

    #[test]
    fn empty_queue_stops_when_configured() {
        let mut queue = queue_with(&[], 2);
        queue.model.stop_queue_on_empty = true;
        let mut control = FakeControl::default();
        let result = queue.start(&mut control);
        assert!(!result.became_empty);
        assert!(result.queue_stopped);
        assert!(!queue.is_active);
    }

    #[test]
    fn move_up_and_down_swap_adjacent_items() {
        let mut queue = queue_with(&[1, 2, 3, 4], 4);
        queue.move_up(&[3]);
        assert_eq!(queue.model.queue_items, vec![1, 3, 2, 4]);
        queue.move_down(&[3]);
        assert_eq!(queue.model.queue_items, vec![1, 2, 3, 4]);
        queue.move_up(&[1]);
        assert_eq!(queue.model.queue_items, vec![1, 2, 3, 4]);
    }

    #[test]
    fn block_jobs_are_skipped_until_available() {
        let mut queue = queue_with(&[1, 2, 3], 2);
        let mut control = FakeControl::default();
        control.blocked.insert(1);
        let result = queue.start(&mut control);
        assert_eq!(result.started, vec![2, 3]);
    }

    #[test]
    fn remove_from_queue_clears_active_and_sets() {
        let mut queue = queue_with(&[1, 2], 2);
        queue.active = vec![1, 2];
        queue.canceled.insert(1);
        queue.trimmed.insert(2);
        queue.remove_from_queue(&[1, 2]);
        assert!(queue.model.queue_items.is_empty());
        assert!(queue.active.is_empty());
        assert!(queue.canceled.is_empty());
        assert!(queue.trimmed.is_empty());
    }

    #[test]
    fn nearest_day_of_work_matches_kotlin_rules() {
        let times = ScheduleTimes::default();
        assert_eq!(times.nearest_day_of_work(180, 0, 60), 0);
        assert_eq!(times.nearest_day_of_work(60, 0, 180), 1);
        let mut only_monday = ScheduleTimes::default();
        only_monday.days_of_week = [true, false, false, false, false, false, false];
        assert_eq!(only_monday.nearest_day_of_work(60, 2, 0), 5);
    }
}
