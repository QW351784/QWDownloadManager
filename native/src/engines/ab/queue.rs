//! 上游 `queue/DownloadQueue.kt` / `QueueModel` / `ScheduleTimes.kt` 的移植。
//!
//! 队列本身不启动线程：`actual_shake` 只算出“该启动谁、该停谁”，由
//! `QueueControl` 落到真正的下载任务上。并发上限、空队列自动停止、取消/裁剪
//! 集合、上下移动与交换顺序都按 Kotlin 版逐条实现。

use std::collections::HashSet;

use serde::{Deserialize, Deserializer, Serialize, Serializer};

fn default_max_concurrent() -> i64 {
    2
}

/// 上游 `QueueModel` 的可持久化部分（`DownloadQueuePersistedDataAccess.kt`）。
///
/// 字段名按上游 kotlinx.serialization 的 camelCase 落盘；缺省字段用默认值，
/// 与 Kotlin `data class` 的默认参数一致。
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct QueueModel {
    pub id: i64,
    pub name: String,
    #[serde(default = "default_max_concurrent")]
    pub max_concurrent: i64,
    #[serde(default)]
    pub queue_items: Vec<i64>,
    #[serde(default)]
    pub scheduled_times: ScheduleTimes,
    #[serde(default)]
    pub stop_queue_on_empty: bool,
}

impl QueueModel {
    pub fn new(id: i64, name: impl Into<String>) -> Self {
        Self {
            id,
            name: name.into(),
            queue_items: Vec::new(),
            // 上游 `QueueModel` 默认 maxConcurrent = 2。
            max_concurrent: 2,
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

const DAY_NAMES: [&str; 7] = [
    "MONDAY",
    "TUESDAY",
    "WEDNESDAY",
    "THURSDAY",
    "FRIDAY",
    "SATURDAY",
    "SUNDAY",
];

fn format_local_time(minute_of_day: i32) -> String {
    format!(
        "{:02}:{:02}:00",
        minute_of_day.div_euclid(60),
        minute_of_day.rem_euclid(60)
    )
}

fn parse_local_time(value: &str) -> Result<i32, String> {
    let mut parts = value.split(':');
    let hour: i32 = parts
        .next()
        .ok_or_else(|| "missing hour".to_string())?
        .parse()
        .map_err(|_| "invalid hour".to_string())?;
    let minute: i32 = parts
        .next()
        .ok_or_else(|| "missing minute".to_string())?
        .parse()
        .map_err(|_| "invalid minute".to_string())?;
    if hour < 0 || minute < 0 || minute > 59 {
        return Err("time out of range".to_string());
    }
    Ok(hour * 60 + minute)
}

impl Serialize for ScheduleTimes {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        #[derive(Serialize)]
        #[serde(rename_all = "camelCase")]
        struct Wire<'a> {
            days_of_week: Vec<&'a str>,
            start_time: String,
            end_time: String,
            enabled_start_time: bool,
            enabled_end_time: bool,
        }
        let days_of_week = DAY_NAMES
            .iter()
            .enumerate()
            .filter(|(index, _)| self.days_of_week[*index])
            .map(|(_, name)| *name)
            .collect();
        Wire {
            days_of_week,
            start_time: format_local_time(self.start_minute),
            end_time: format_local_time(self.end_minute),
            enabled_start_time: self.enabled_start_time,
            enabled_end_time: self.enabled_end_time,
        }
        .serialize(serializer)
    }
}

impl<'de> Deserialize<'de> for ScheduleTimes {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        #[derive(Deserialize)]
        #[serde(rename_all = "camelCase")]
        struct Wire {
            days_of_week: Vec<String>,
            start_time: String,
            end_time: String,
            enabled_start_time: bool,
            enabled_end_time: bool,
        }
        let wire = Wire::deserialize(deserializer)?;
        let mut days = [false; 7];
        for day in &wire.days_of_week {
            let upper = day.to_ascii_uppercase();
            let Some(index) = DAY_NAMES.iter().position(|name| *name == upper) else {
                return Err(serde::de::Error::custom(format!("unknown day: {day}")));
            };
            days[index] = true;
        }
        if !days.iter().any(|day| *day) {
            return Err(serde::de::Error::custom("we have always have one day"));
        }
        let start_minute = parse_local_time(&wire.start_time).map_err(serde::de::Error::custom)?;
        let end_minute = parse_local_time(&wire.end_time).map_err(serde::de::Error::custom)?;
        Ok(ScheduleTimes {
            days_of_week: days,
            start_minute,
            end_minute,
            enabled_start_time: wire.enabled_start_time,
            enabled_end_time: wire.enabled_end_time,
        })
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

/// 上游 `queue/QueueEvent.kt`：队列定时器与空队列事件。
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum QueueEvent {
    QueueEndTimeReached { queue_id: i64, was_active: bool },
    OnQueueBecomesEmpty { queue_id: i64 },
    OnQueueStartTimeReached { queue_id: i64, was_active: bool },
}

/// 本地时间快照（携带换算到本地时间所需的字段），供定时器纯函数使用。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct LocalTimeSnapshot {
    /// Unix 毫秒时间戳。
    pub now_ms: i64,
    /// 周一 = 0 .. 周日 = 6，与 `nearest_day_of_work` 的 `now_day` 一致。
    pub weekday: usize,
    /// 当天从 00:00 起的分钟数。
    pub minute_of_day: i32,
    /// 本地当天 00:00 对应的 Unix 毫秒时间戳。
    pub local_midnight_ms: i64,
}

const DAY_MS: i64 = 86_400_000;

impl LocalTimeSnapshot {
    /// 按固定 UTC 偏移（分钟）从 Unix 毫秒换算本地时间，供测试与无时区环境使用。
    pub fn from_epoch_ms_with_offset(now_ms: i64, offset_minutes: i64) -> Self {
        let local_secs = now_ms.div_euclid(1000) + offset_minutes * 60;
        let day_index = local_secs.div_euclid(86_400);
        let secs_of_day = local_secs.rem_euclid(86_400);
        // 1970-01-01 是周四；周一=0 时周四为 3。
        let weekday = (day_index + 3).rem_euclid(7) as usize;
        // 换回真实 Unix 时间戳：减去时区偏移后才是本地午夜对应的 UTC 毫秒。
        let local_midnight_ms = (local_secs - secs_of_day - offset_minutes * 60) * 1000;
        Self {
            now_ms,
            weekday,
            minute_of_day: (secs_of_day / 60) as i32,
            local_midnight_ms,
        }
    }

    /// 把快照沿本地时间轴推进 `delta_ms`（用于定时器触发后延迟 1 秒重新排期）。
    pub fn plus_ms(&self, delta_ms: i64) -> Self {
        let secs_of_day = (self.now_ms - self.local_midnight_ms).div_euclid(1000);
        let total_secs = secs_of_day + delta_ms.div_euclid(1000);
        let day_offset = total_secs.div_euclid(86_400);
        let new_secs_of_day = total_secs.rem_euclid(86_400);
        Self {
            now_ms: self.now_ms + delta_ms,
            weekday: ((self.weekday as i64 + day_offset).rem_euclid(7)) as usize,
            minute_of_day: (new_secs_of_day / 60) as i32,
            local_midnight_ms: self.local_midnight_ms + day_offset * DAY_MS,
        }
    }
}

/// 读取当前本地时间快照：Unix 走 `localtime_r`（含 `tm_gmtoff` 偏移，跨平台
/// 处理夏令时），Windows 走 `GetLocalTime`。
pub fn current_local_time_snapshot() -> LocalTimeSnapshot {
    let now_ms = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|duration| duration.as_millis() as i64)
        .unwrap_or(0);
    #[cfg(unix)]
    {
        let seconds = now_ms.div_euclid(1000);
        let mut tm: libc::tm = unsafe { std::mem::zeroed() };
        let time = seconds as libc::time_t;
        let converted = unsafe { libc::localtime_r(&time, &mut tm) };
        if !converted.is_null() {
            let offset_minutes = (tm.tm_gmtoff / 60) as i64;
            return LocalTimeSnapshot::from_epoch_ms_with_offset(now_ms, offset_minutes);
        }
        LocalTimeSnapshot::from_epoch_ms_with_offset(now_ms, 0)
    }
    #[cfg(windows)]
    {
        let local = unsafe { windows::Win32::System::SystemInformation::GetLocalTime() };
        let seconds_of_day =
            local.wHour as i64 * 3600 + local.wMinute as i64 * 60 + local.wSecond as i64;
        LocalTimeSnapshot {
            now_ms,
            weekday: (local.wDayOfWeek as usize + 6) % 7,
            minute_of_day: local.wHour as i32 * 60 + local.wMinute as i32,
            local_midnight_ms: now_ms - seconds_of_day * 1000 - local.wMilliseconds as i64,
        }
    }
    #[cfg(not(any(unix, windows)))]
    {
        LocalTimeSnapshot::from_epoch_ms_with_offset(now_ms, 0)
    }
}

impl ScheduleTimes {
    /// 上游 `getNearestTimeToStart`：下一次可开始时刻的 Unix 毫秒时间戳。
    pub fn nearest_time_to_start_ms(&self, now: LocalTimeSnapshot) -> i64 {
        let days = self
            .nearest_day_of_work(self.start_minute, now.weekday, now.minute_of_day)
            .max(0) as i64;
        now.local_midnight_ms + days * DAY_MS + self.start_minute as i64 * 60_000
    }

    /// 上游 `getNearestTimeToStop`：下一次应停止时刻的 Unix 毫秒时间戳。
    pub fn nearest_time_to_stop_ms(&self, now: LocalTimeSnapshot) -> i64 {
        let days = self
            .nearest_day_of_work(self.end_minute, now.weekday, now.minute_of_day)
            .max(0) as i64;
        now.local_midnight_ms + days * DAY_MS + self.end_minute as i64 * 60_000
    }
}

/// 上游 `DownloadQueue` 的抖 shake 延迟（毫秒）。
pub const SHAKE_DEBOUNCE_MS: i64 = 500;
/// 上游定时器触发后先等 1 秒再为下一次（通常是明天）排期。
pub const SCHEDULE_REARM_DELAY_MS: i64 = 1000;

/// 一次 `tick` 的产出：队列事件与本次实际执行 shake 的结果。
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct RuntimeTick {
    pub events: Vec<QueueEvent>,
    pub shake: ShakeResult,
}

/// 上游 `DownloadQueue` 的定时与防抖外壳：
/// 对应 `boot()` 里的 `setUpAutoStartJob`/`setUpAutoStopJob`（定时开始/停止，
/// 触发后等待 1 秒重新按当前时间算下一次）以及 500ms 合并的 `debouncedShake`。
///
/// Kotlin 版依赖协程 `delay`/`debounce`；Rust 版把这些异步调度改成显式状态：
/// 方法只更新状态并排期，由调用方周期性 `tick(now, control)` 推进。
#[derive(Clone, Debug)]
pub struct QueueRuntime {
    pub queue: DownloadQueue,
    pub booted: bool,
    pub next_start_ms: Option<i64>,
    pub next_stop_ms: Option<i64>,
    pub shake_due_ms: Option<i64>,
    pub shake_item_change: bool,
}

impl QueueRuntime {
    pub fn new(model: QueueModel) -> Self {
        Self {
            queue: DownloadQueue::new(model),
            booted: false,
            next_start_ms: None,
            next_stop_ms: None,
            shake_due_ms: None,
            shake_item_change: false,
        }
    }

    pub fn queue_id(&self) -> i64 {
        self.queue.id()
    }

    /// 上游 `boot()`：标记已启动并按 `scheduledTimes` 排定时器。
    pub fn boot(&mut self, now: LocalTimeSnapshot) {
        if self.booted {
            return;
        }
        self.booted = true;
        self.setup_timers(now);
    }

    fn ensure_booted(&self) -> Result<(), String> {
        if !self.booted {
            return Err("queue is not booted!".to_string());
        }
        Ok(())
    }

    /// 上游 `cancelAutoStartJob` + `cancelAutoStopJob` + `setUpAutoStartJob`/`setUpAutoStopJob`。
    pub fn setup_timers(&mut self, now: LocalTimeSnapshot) {
        let times = &self.queue.model.scheduled_times;
        self.next_start_ms = if times.enabled_start_time {
            Some(times.nearest_time_to_start_ms(now))
        } else {
            None
        };
        self.next_stop_ms = if times.enabled_end_time {
            Some(times.nearest_time_to_stop_ms(now))
        } else {
            None
        };
    }

    /// 上游 `setScheduledTimes`：更新配置并重建定时器。
    pub fn set_scheduled_times(&mut self, times: ScheduleTimes, now: LocalTimeSnapshot) {
        self.queue.model.scheduled_times = times;
        self.setup_timers(now);
    }

    /// 上游 `start()`：清空取消/裁剪集合、立即 shake（不延迟）。
    pub fn start(&mut self, control: &mut dyn QueueControl) -> Result<ShakeResult, String> {
        if self.queue.stopping {
            return Ok(ShakeResult::default());
        }
        self.ensure_booted()?;
        self.queue.canceled.clear();
        self.queue.trimmed.clear();
        self.queue.is_active = true;
        Ok(self.queue.actual_shake(control, false))
    }

    /// 上游 `stop()`/`stopAsync()`：停活全部活动项。同步执行，事件由任务层回灌。
    pub fn stop(&mut self, control: &mut dyn QueueControl) {
        if self.queue.stopping {
            return;
        }
        self.queue.is_active = false;
        self.queue.stopping = true;
        let active = self.queue.active.clone();
        for id in active {
            control.stop_job(id);
        }
        self.queue.stopping = false;
    }

    fn request_shake(&mut self, item_change_happened: bool, now_ms: i64) {
        self.shake_due_ms = Some(now_ms + SHAKE_DEBOUNCE_MS);
        self.shake_item_change = self.shake_item_change || item_change_happened;
    }

    /// 上游 `actualShake` + 事件投递。
    fn run_actual_shake(
        &mut self,
        item_change_happened: bool,
        control: &mut dyn QueueControl,
    ) -> RuntimeTick {
        let result = self.queue.actual_shake(control, item_change_happened);
        let mut events = Vec::new();
        if result.became_empty {
            events.push(QueueEvent::OnQueueBecomesEmpty {
                queue_id: self.queue_id(),
            });
        }
        RuntimeTick {
            events,
            shake: result,
        }
    }

    /// 推进定时器与防抖 shake；调用方按需每 100~250ms 调一次。
    pub fn tick(&mut self, now: LocalTimeSnapshot, control: &mut dyn QueueControl) -> RuntimeTick {
        let mut out = RuntimeTick::default();
        if !self.booted {
            return out;
        }
        if let Some(due) = self.shake_due_ms {
            if now.now_ms >= due {
                self.shake_due_ms = None;
                let item_change = std::mem::take(&mut self.shake_item_change);
                let tick = self.run_actual_shake(item_change, control);
                out.events.extend(tick.events);
                out.shake = merge_shake(out.shake, tick.shake);
            }
        }
        if let Some(due) = self.next_start_ms {
            if now.now_ms >= due {
                self.next_start_ms = None;
                let was_active = self.queue.is_active;
                out.events.push(QueueEvent::OnQueueStartTimeReached {
                    queue_id: self.queue_id(),
                    was_active,
                });
                if !self.queue.stopping {
                    self.queue.canceled.clear();
                    self.queue.trimmed.clear();
                    self.queue.is_active = true;
                    let tick = self.queue.actual_shake(control, false);
                    out.shake = merge_shake(out.shake, tick);
                }
                let rearm = now.plus_ms(SCHEDULE_REARM_DELAY_MS);
                self.setup_timers(rearm);
            }
        }
        if let Some(due) = self.next_stop_ms {
            if now.now_ms >= due {
                self.next_stop_ms = None;
                let was_active = self.queue.is_active;
                out.events.push(QueueEvent::QueueEndTimeReached {
                    queue_id: self.queue_id(),
                    was_active,
                });
                self.stop(control);
                let rearm = now.plus_ms(SCHEDULE_REARM_DELAY_MS);
                self.setup_timers(rearm);
            }
        }
        out
    }

    pub fn set_name(&mut self, name: impl Into<String>) {
        self.queue.model.name = name.into();
    }

    pub fn set_max_concurrent(&mut self, value: i64, now_ms: i64) {
        self.queue.model.max_concurrent = if value <= 0 { i64::MAX } else { value };
        self.request_shake(false, now_ms);
    }

    pub fn set_stop_queue_on_empty(&mut self, enabled: bool, now_ms: i64) {
        self.queue.model.stop_queue_on_empty = enabled;
        self.request_shake(false, now_ms);
    }

    pub fn on_download_canceled(&mut self, id: i64, now_ms: i64) {
        let removed = self.queue.active.iter().position(|item| *item == id);
        let removed = match removed {
            Some(index) => {
                self.queue.active.remove(index);
                true
            }
            None => false,
        };
        if self.queue.is_active {
            if !self.queue.trimmed.remove(&id) {
                self.queue.canceled.insert(id);
            }
        }
        self.request_shake(removed, now_ms);
    }

    pub fn on_download_finished(&mut self, id: i64, now_ms: i64) {
        self.queue.remove_from_queue(&[id]);
        self.request_shake(true, now_ms);
    }

    pub fn on_download_removed(&mut self, id: i64) {
        self.queue.remove_from_queue(&[id]);
    }

    pub fn add_to_queue(&mut self, item: i64, now_ms: i64) {
        if !self.queue.model.queue_items.contains(&item) {
            self.queue.model.queue_items.push(item);
        }
        self.request_shake(true, now_ms);
    }

    pub fn clear_queue(&mut self) {
        self.queue.model.queue_items.clear();
        self.queue.active.clear();
        self.queue.canceled.clear();
        self.queue.trimmed.clear();
        self.shake_due_ms = None;
        self.shake_item_change = false;
    }

    pub fn remove_from_queue(&mut self, ids: &[i64]) {
        self.queue.remove_from_queue(ids);
    }

    pub fn move_items(&mut self, ids: &[i64], diff: i64) {
        self.queue.move_items(ids, diff);
    }

    pub fn move_up(&mut self, ids: &[i64]) {
        self.queue.move_up(ids);
    }

    pub fn move_down(&mut self, ids: &[i64]) {
        self.queue.move_down(ids);
    }

    pub fn swap_orders(&mut self, order: usize, to_order: usize) {
        self.queue.swap_orders(order, to_order);
    }

    /// 上游 `dispose()`：取消定时器与防抖状态。
    pub fn dispose(&mut self) {
        self.next_start_ms = None;
        self.next_stop_ms = None;
        self.shake_due_ms = None;
        self.shake_item_change = false;
        self.booted = false;
    }
}

fn merge_shake(mut left: ShakeResult, right: ShakeResult) -> ShakeResult {
    left.started.extend(right.started);
    left.stopped.extend(right.stopped);
    left.became_empty |= right.became_empty;
    left.queue_stopped |= right.queue_stopped;
    left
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

    #[test]
    fn queue_model_default_max_concurrent_matches_upstream() {
        assert_eq!(QueueModel::new(1, "q").max_concurrent, 2);
    }

    #[test]
    fn local_time_snapshot_maps_epoch_and_weekday() {
        // 2026-12-19 00:00:00 UTC = 周六；UTC+8 为周六 08:00。
        let utc_midnight = 1_797_638_400_000i64;
        let utc = LocalTimeSnapshot::from_epoch_ms_with_offset(utc_midnight, 0);
        assert_eq!(utc.weekday, 5);
        assert_eq!(utc.minute_of_day, 0);
        assert_eq!(utc.local_midnight_ms, utc_midnight);
        let cst = LocalTimeSnapshot::from_epoch_ms_with_offset(utc_midnight, 480);
        assert_eq!(cst.weekday, 5);
        assert_eq!(cst.minute_of_day, 8 * 60);
        assert_eq!(cst.local_midnight_ms, utc_midnight - 8 * 3600 * 1000);
        let next_day = utc.plus_ms(DAY_MS);
        assert_eq!(next_day.weekday, 6);
        assert_eq!(next_day.local_midnight_ms, utc_midnight + DAY_MS);
    }

    #[test]
    fn nearest_time_to_start_rolls_to_next_workday() {
        let mut times = ScheduleTimes::default();
        times.start_minute = 2 * 60 + 30;
        times.days_of_week = [true, false, false, false, false, false, false];
        // 周一 01:00 本地：还没到 02:30，应排到当天 02:30。
        let monday_0100 = 1_797_638_400_000i64; // 只需本地午夜基准，星期几由快照显式指定
        let mut now = LocalTimeSnapshot::from_epoch_ms_with_offset(monday_0100, 0);
        now.weekday = 0;
        now.minute_of_day = 60;
        now.local_midnight_ms = monday_0100;
        assert_eq!(
            times.nearest_time_to_start_ms(now),
            monday_0100 + (2 * 60 + 30) * 60_000
        );
        // 周一 03:00：今天已过，排到下周一。
        now.minute_of_day = 180;
        assert_eq!(
            times.nearest_time_to_start_ms(now),
            monday_0100 + 7 * DAY_MS + (2 * 60 + 30) * 60_000
        );
    }

    #[test]
    fn runtime_auto_start_timer_starts_queue_and_rearms() {
        let mut times = ScheduleTimes::default();
        times.start_minute = 60; // 01:00
        times.end_minute = 120; // 02:00
        times.enabled_start_time = true;
        times.enabled_end_time = true;
        let mut model = QueueModel::new(0, "Main");
        model.queue_items = vec![1, 2];
        model.scheduled_times = times;
        let base = 1_797_638_400_000i64; // 当天 00:00 本地
        let now = LocalTimeSnapshot::from_epoch_ms_with_offset(base, 0);
        let mut runtime = QueueRuntime::new(model);
        runtime.boot(now);
        assert_eq!(runtime.next_start_ms, Some(base + 3600_000));
        assert_eq!(runtime.next_stop_ms, Some(base + 7200_000));
        let mut control = FakeControl::default();
        // 未到点不触发。
        let early = LocalTimeSnapshot::from_epoch_ms_with_offset(base + 59 * 60_000, 0);
        let tick = runtime.tick(early, &mut control);
        assert!(tick.events.is_empty());
        assert!(!runtime.queue.is_active);
        // 到点：发事件、启动、重排到下一天。
        let at_start = LocalTimeSnapshot::from_epoch_ms_with_offset(base + 3600_000, 0);
        let tick = runtime.tick(at_start, &mut control);
        assert_eq!(
            tick.events,
            vec![QueueEvent::OnQueueStartTimeReached {
                queue_id: 0,
                was_active: false
            }]
        );
        assert_eq!(tick.shake.started, vec![1, 2]);
        assert!(runtime.queue.is_active);
        assert_eq!(runtime.next_start_ms, Some(base + DAY_MS + 3600_000));
        assert_eq!(runtime.next_stop_ms, Some(base + 7200_000));
        // 到停止时间：发事件并停活。
        let at_stop = LocalTimeSnapshot::from_epoch_ms_with_offset(base + 7200_000, 0);
        let tick = runtime.tick(at_stop, &mut control);
        assert_eq!(
            tick.events,
            vec![QueueEvent::QueueEndTimeReached {
                queue_id: 0,
                was_active: true
            }]
        );
        assert!(control.stopped.contains(&1));
        assert!(control.stopped.contains(&2));
        assert!(!runtime.queue.is_active);
        assert_eq!(runtime.next_stop_ms, Some(base + DAY_MS + 7200_000));
    }

    #[test]
    fn runtime_debounces_shake_and_merges_item_change_flag() {
        let mut runtime = QueueRuntime::new(QueueModel::new(1, "q"));
        let base = 1_000_000i64;
        let now = LocalTimeSnapshot::from_epoch_ms_with_offset(base, 0);
        runtime.boot(now);
        let mut control = FakeControl::default();
        runtime.add_to_queue(10, base);
        runtime.add_to_queue(11, base + 100);
        // 上游 debounce 每次新事件重置 500ms 窗口并合并 itemChange 标记。
        assert_eq!(runtime.shake_due_ms, Some(base + 600));
        assert!(runtime.shake_item_change);
        // 防抖窗口内不执行。
        let tick = runtime.tick(
            LocalTimeSnapshot::from_epoch_ms_with_offset(base + 400, 0),
            &mut control,
        );
        assert!(tick.shake.started.is_empty());
        assert!(runtime.queue.active.is_empty());
        // 500ms 后合并成一次 actual_shake（需要先启动队列才会下载）。
        runtime.queue.is_active = true;
        let tick = runtime.tick(
            LocalTimeSnapshot::from_epoch_ms_with_offset(base + 600, 0),
            &mut control,
        );
        assert_eq!(tick.shake.started, vec![10, 11]);
        assert_eq!(runtime.shake_due_ms, None);
        assert!(!runtime.shake_item_change);
    }

    #[test]
    fn runtime_emits_empty_event_only_when_item_change_happened() {
        let mut runtime = QueueRuntime::new(QueueModel::new(2, "q"));
        let base = 2_000_000i64;
        runtime.boot(LocalTimeSnapshot::from_epoch_ms_with_offset(base, 0));
        let mut control = FakeControl::default();
        runtime.queue.is_active = true;
        runtime.on_download_removed(99);
        let tick = runtime.tick(
            LocalTimeSnapshot::from_epoch_ms_with_offset(base + 600, 0),
            &mut control,
        );
        assert!(tick.events.is_empty(), "没有 itemChange 不应报空队列");
        runtime.on_download_finished(5, base + 1000);
        let tick = runtime.tick(
            LocalTimeSnapshot::from_epoch_ms_with_offset(base + 1600, 0),
            &mut control,
        );
        assert!(tick
            .events
            .contains(&QueueEvent::OnQueueBecomesEmpty { queue_id: 2 }));
    }
}
