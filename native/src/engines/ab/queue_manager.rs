//! 上游 `queue/QueueManager.kt` 与 `db/QueueFileStorage.kt` 的逐行移植。
//!
//! `QueueManager` 负责队列集合的启动/增删、任务在队列间的归属以及默认主队列
//! （id=0、name="Main"，新队列 id 从 `RESERVED_UNTIL_QUEUE_ID + 1` 起分配）。
//! Kotlin 版通过 `MutableStateFlow`/`SharedFlow` 分发状态与事件；Rust 版让
//! 调用方直接读取 `QueueRuntime`，事件由 `tick_all` 收集返回。
//!
//! 文件存储与上游 `DownloadQueueFileStorageDatabase` 一致：队列目录下每个队列
//! 一个 `<id>.json`，写入走同目录临时文件 + rename 的原子替换。

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use super::queue::{
    LocalTimeSnapshot, QueueControl, QueueEvent, QueueModel, QueueRuntime, RuntimeTick,
    ScheduleTimes,
};

/// 上游 `DefaultQueueInfo`：默认主队列。
pub const DEFAULT_QUEUE_ID: i64 = 0;
pub const DEFAULT_QUEUE_NAME: &str = "Main";
/// 上游 `QueueManager.RESERVED_UNTIL_QUEUE_ID`：保留区，新增队列从这里往后编号。
pub const RESERVED_UNTIL_QUEUE_ID: i64 = 10;

/// 上游 `IDownloadQueueDatabase`：队列持久化 CRUD。
pub trait QueueDatabase: Send + Sync {
    fn get_all_queue_ids(&self) -> Vec<i64>;
    fn get_all_queues(&self) -> Vec<QueueModel>;
    fn set_all_queues(&self, queues: &[QueueModel]);
    fn delete_all_queues(&self);
    fn get_queue(&self, queue_id: i64) -> Option<QueueModel>;
    fn delete_queue(&self, queue_id: i64);
    fn update_queue(&self, model: &QueueModel);
    fn add_queue(&self, model: &QueueModel);
}

/// 上游 `DownloadQueueFileStorageDatabase(queueFolder)`。
#[derive(Clone, Debug)]
pub struct FileQueueDatabase {
    folder: PathBuf,
}

impl FileQueueDatabase {
    pub fn new(folder: impl Into<PathBuf>) -> Self {
        Self {
            folder: folder.into(),
        }
    }

    pub fn folder(&self) -> &Path {
        &self.folder
    }

    fn queue_file(&self, queue_id: i64) -> PathBuf {
        self.folder.join(format!("{queue_id}.json"))
    }

    fn queue_files(&self) -> Vec<PathBuf> {
        let Ok(entries) = fs::read_dir(&self.folder) else {
            return Vec::new();
        };
        entries
            .filter_map(|entry| entry.ok())
            .map(|entry| entry.path())
            .filter(|path| {
                path.is_file() && path.extension().and_then(|ext| ext.to_str()) == Some("json")
            })
            .collect()
    }

    fn write_atomic(&self, queue_id: i64, model: &QueueModel) {
        let _ = fs::create_dir_all(&self.folder);
        let path = self.queue_file(queue_id);
        let data = match serde_json::to_vec_pretty(model) {
            Ok(data) => data,
            Err(_) => return,
        };
        let mut tmp_name = path.as_os_str().to_os_string();
        tmp_name.push(".tmp");
        let tmp = PathBuf::from(tmp_name);
        if fs::write(&tmp, &data).is_ok() {
            let _ = fs::rename(&tmp, &path);
        } else {
            let _ = fs::remove_file(&tmp);
        }
    }
}

impl QueueDatabase for FileQueueDatabase {
    fn get_all_queue_ids(&self) -> Vec<i64> {
        let mut ids: Vec<i64> = self
            .queue_files()
            .iter()
            .filter_map(|path| {
                let stem = path.file_stem()?.to_str()?;
                stem.parse::<i64>().ok()
            })
            .collect();
        ids.sort_unstable();
        ids
    }

    fn get_all_queues(&self) -> Vec<QueueModel> {
        self.get_all_queue_ids()
            .into_iter()
            .filter_map(|id| self.get_queue(id))
            .collect()
    }

    fn set_all_queues(&self, queues: &[QueueModel]) {
        self.delete_all_queues();
        for queue in queues {
            self.add_queue(queue);
        }
    }

    fn delete_all_queues(&self) {
        for path in self.queue_files() {
            let _ = fs::remove_file(path);
        }
    }

    fn get_queue(&self, queue_id: i64) -> Option<QueueModel> {
        let data = fs::read(self.queue_file(queue_id)).ok()?;
        serde_json::from_slice(&data).ok()
    }

    fn delete_queue(&self, queue_id: i64) {
        let _ = fs::remove_file(self.queue_file(queue_id));
    }

    fn update_queue(&self, model: &QueueModel) {
        self.write_atomic(model.id, model);
    }

    fn add_queue(&self, model: &QueueModel) {
        self.write_atomic(model.id, model);
    }
}

/// 内存版队列数据库，供测试与不需要落盘的场景使用。
#[derive(Default)]
pub struct MemoryQueueDatabase {
    queues: Mutex<BTreeMap<i64, QueueModel>>,
}

impl MemoryQueueDatabase {
    pub fn new() -> Self {
        Self::default()
    }
}

impl QueueDatabase for MemoryQueueDatabase {
    fn get_all_queue_ids(&self) -> Vec<i64> {
        self.queues.lock().unwrap().keys().copied().collect()
    }

    fn get_all_queues(&self) -> Vec<QueueModel> {
        self.queues.lock().unwrap().values().cloned().collect()
    }

    fn set_all_queues(&self, queues: &[QueueModel]) {
        let mut map = self.queues.lock().unwrap();
        map.clear();
        for queue in queues {
            map.insert(queue.id, queue.clone());
        }
    }

    fn delete_all_queues(&self) {
        self.queues.lock().unwrap().clear();
    }

    fn get_queue(&self, queue_id: i64) -> Option<QueueModel> {
        self.queues.lock().unwrap().get(&queue_id).cloned()
    }

    fn delete_queue(&self, queue_id: i64) {
        self.queues.lock().unwrap().remove(&queue_id);
    }

    fn update_queue(&self, model: &QueueModel) {
        self.queues.lock().unwrap().insert(model.id, model.clone());
    }

    fn add_queue(&self, model: &QueueModel) {
        self.queues.lock().unwrap().insert(model.id, model.clone());
    }
}

/// 上游 `QueueManager`：队列集合管理与事件分发入口。
pub struct QueueManager {
    db: Arc<dyn QueueDatabase>,
    queues: Vec<QueueRuntime>,
    booted: bool,
}

impl QueueManager {
    pub fn new(db: Arc<dyn QueueDatabase>) -> Self {
        Self {
            db,
            queues: Vec::new(),
            booted: false,
        }
    }

    fn ensure_booted(&self) -> Result<(), String> {
        if !self.booted {
            return Err("please first boot QueueManager".to_string());
        }
        Ok(())
    }

    /// 上游 `boot()`：读取所有队列并启动；没有主队列时创建默认 `Main`。
    pub fn boot(&mut self, now: LocalTimeSnapshot) -> Result<(), String> {
        if self.booted {
            return Ok(());
        }
        let models = self.db.get_all_queues();
        let mut runtimes: Vec<QueueRuntime> = Vec::new();
        for model in models {
            let mut runtime = QueueRuntime::new(model);
            runtime.boot(now);
            runtimes.push(runtime);
        }
        let has_default = runtimes
            .iter()
            .any(|queue| queue.queue_id() == DEFAULT_QUEUE_ID);
        self.queues = runtimes;
        self.booted = true;
        if !has_default {
            self.add_default_queue(now)?;
        }
        Ok(())
    }

    fn add_default_queue(&mut self, now: LocalTimeSnapshot) -> Result<(), String> {
        let model = QueueModel::new(DEFAULT_QUEUE_ID, DEFAULT_QUEUE_NAME);
        self.db.add_queue(&model);
        let mut runtime = QueueRuntime::new(model);
        runtime.boot(now);
        self.queues.insert(0, runtime);
        Ok(())
    }

    /// 上游 `addQueue(name)`：分配新 id（至少从 11 开始）并落库启动。
    pub fn add_queue(
        &mut self,
        name: impl Into<String>,
        now: LocalTimeSnapshot,
    ) -> Result<i64, String> {
        self.ensure_booted()?;
        let max_id = self
            .db
            .get_all_queue_ids()
            .into_iter()
            .max()
            .map(|id| id.max(RESERVED_UNTIL_QUEUE_ID))
            .unwrap_or(RESERVED_UNTIL_QUEUE_ID);
        let queue_id = max_id + 1;
        let model = QueueModel::new(queue_id, name);
        self.db.add_queue(&model);
        let mut runtime = QueueRuntime::new(model);
        runtime.boot(now);
        self.queues.push(runtime);
        Ok(queue_id)
    }

    /// 上游 `deleteQueue(id)`：主队列不可删除。
    pub fn delete_queue(&mut self, queue_id: i64) -> Result<(), String> {
        self.ensure_booted()?;
        if queue_id == DEFAULT_QUEUE_ID {
            return Ok(());
        }
        if let Some(index) = self
            .queues
            .iter()
            .position(|queue| queue.queue_id() == queue_id)
        {
            self.queues[index].dispose();
            self.db.delete_queue(queue_id);
            self.queues.remove(index);
        }
        Ok(())
    }

    pub fn get_main_queue(&self) -> Result<&QueueRuntime, String> {
        self.ensure_booted()?;
        self.queues
            .iter()
            .find(|queue| queue.queue_id() == DEFAULT_QUEUE_ID)
            .ok_or_else(|| "we can't find main queue".to_string())
    }

    pub fn get_all(&self) -> &[QueueRuntime] {
        &self.queues
    }

    pub fn get_queue(&self, queue_id: i64) -> Result<&QueueRuntime, String> {
        self.ensure_booted()?;
        self.queues
            .iter()
            .find(|queue| queue.queue_id() == queue_id)
            .ok_or_else(|| format!("queue {queue_id} not found"))
    }

    pub fn get_queue_mut(&mut self, queue_id: i64) -> Result<&mut QueueRuntime, String> {
        self.ensure_booted()?;
        self.queues
            .iter_mut()
            .find(|queue| queue.queue_id() == queue_id)
            .ok_or_else(|| format!("queue {queue_id} not found"))
    }

    /// 上游 `canDelete(queue)`：只有主队列不可删除。
    pub fn can_delete(&self, queue_id: i64) -> bool {
        queue_id != DEFAULT_QUEUE_ID
    }

    pub fn is_item_in_queue(&self, download_id: i64) -> bool {
        self.find_item_in_queue(download_id).is_some()
    }

    pub fn find_item_in_queue(&self, download_id: i64) -> Option<i64> {
        self.queues.iter().find_map(|queue| {
            queue
                .queue
                .model
                .queue_items
                .contains(&download_id)
                .then_some(queue.queue_id())
        })
    }

    /// 上游 `QueueInfoPersistedData.setModel`：模型变化时写回数据库。
    pub fn save_queue(&self, queue_id: i64) -> Result<(), String> {
        let queue = self.get_queue(queue_id)?;
        self.db.update_queue(&queue.queue.model);
        Ok(())
    }

    /// 改动队列状态的统一入口：闭包执行完后自动落库。
    pub fn update_queue<R>(
        &mut self,
        queue_id: i64,
        update: impl FnOnce(&mut QueueRuntime) -> R,
    ) -> Result<R, String> {
        let result = {
            let queue = self.get_queue_mut(queue_id)?;
            update(queue)
        };
        self.db.update_queue(&self.get_queue(queue_id)?.queue.model);
        Ok(result)
    }

    /// 上游 `addToQueue(queueId, downloadId)`：已在本队列直接忽略，在别的队列先移出。
    pub fn add_to_queue(
        &mut self,
        queue_id: i64,
        download_id: i64,
        now: LocalTimeSnapshot,
    ) -> Result<(), String> {
        self.ensure_booted()?;
        let target = self.get_queue(queue_id)?.queue_id();
        let existing = self.find_item_in_queue(download_id);
        if existing == Some(target) {
            return Ok(());
        }
        if let Some(other) = existing {
            self.update_queue(other, |queue| {
                queue.remove_from_queue(&[download_id]);
            })?;
        }
        self.update_queue(target, |queue| {
            queue.add_to_queue(download_id, now.now_ms);
        })?;
        Ok(())
    }

    pub fn add_to_queue_many(
        &mut self,
        queue_id: i64,
        download_ids: &[i64],
        now: LocalTimeSnapshot,
    ) -> Result<(), String> {
        for download_id in download_ids {
            self.add_to_queue(queue_id, *download_id, now)?;
        }
        Ok(())
    }

    /// 上游 `clearQueue(queueId)`。
    pub fn clear_queue(&mut self, queue_id: i64) -> Result<(), String> {
        self.update_queue(queue_id, |queue| queue.clear_queue())
    }

    pub fn set_scheduled_times(
        &mut self,
        queue_id: i64,
        times: ScheduleTimes,
        now: LocalTimeSnapshot,
    ) -> Result<(), String> {
        self.update_queue(queue_id, |queue| queue.set_scheduled_times(times, now))
    }

    pub fn set_max_concurrent(
        &mut self,
        queue_id: i64,
        value: i64,
        now_ms: i64,
    ) -> Result<(), String> {
        self.update_queue(queue_id, |queue| queue.set_max_concurrent(value, now_ms))
    }

    pub fn set_stop_queue_on_empty(
        &mut self,
        queue_id: i64,
        enabled: bool,
        now_ms: i64,
    ) -> Result<(), String> {
        self.update_queue(queue_id, |queue| {
            queue.set_stop_queue_on_empty(enabled, now_ms)
        })
    }

    pub fn set_name(&mut self, queue_id: i64, name: impl Into<String>) -> Result<(), String> {
        self.update_queue(queue_id, |queue| queue.set_name(name))
    }

    pub fn start_queue(
        &mut self,
        queue_id: i64,
        control: &mut dyn QueueControl,
    ) -> Result<super::queue::ShakeResult, String> {
        let result = self.get_queue_mut(queue_id)?.start(control);
        self.save_queue(queue_id)?;
        result
    }

    pub fn stop_queue(
        &mut self,
        queue_id: i64,
        control: &mut dyn QueueControl,
    ) -> Result<(), String> {
        {
            let queue = self.get_queue_mut(queue_id)?;
            queue.stop(control);
        }
        self.save_queue(queue_id)?;
        Ok(())
    }

    pub fn on_download_finished(
        &mut self,
        queue_id: i64,
        download_id: i64,
        now_ms: i64,
    ) -> Result<(), String> {
        self.update_queue(queue_id, |queue| {
            queue.on_download_finished(download_id, now_ms)
        })
    }

    pub fn on_download_canceled(
        &mut self,
        queue_id: i64,
        download_id: i64,
        now_ms: i64,
    ) -> Result<(), String> {
        self.update_queue(queue_id, |queue| {
            queue.on_download_canceled(download_id, now_ms)
        })
    }

    pub fn on_download_removed(&mut self, queue_id: i64, download_id: i64) -> Result<(), String> {
        self.update_queue(queue_id, |queue| queue.on_download_removed(download_id))
    }

    pub fn move_up(&mut self, queue_id: i64, ids: &[i64]) -> Result<(), String> {
        self.update_queue(queue_id, |queue| queue.move_up(ids))
    }

    pub fn move_down(&mut self, queue_id: i64, ids: &[i64]) -> Result<(), String> {
        self.update_queue(queue_id, |queue| queue.move_down(ids))
    }

    pub fn swap_orders(
        &mut self,
        queue_id: i64,
        order: usize,
        to_order: usize,
    ) -> Result<(), String> {
        self.update_queue(queue_id, |queue| queue.swap_orders(order, to_order))
    }

    /// 推进所有队列的定时器/防抖，返回每个队列本次的产出与事件。
    pub fn tick_all(
        &mut self,
        now: LocalTimeSnapshot,
        control: &mut dyn QueueControl,
    ) -> Result<Vec<(i64, RuntimeTick)>, String> {
        self.ensure_booted()?;
        let mut results = Vec::new();
        let mut changed: Vec<i64> = Vec::new();
        for queue in self.queues.iter_mut() {
            let before = queue.queue.model.clone();
            let tick = queue.tick(now, control);
            if queue.queue.model != before {
                changed.push(queue.queue_id());
            }
            results.push((queue.queue_id(), tick));
        }
        for queue_id in changed {
            self.save_queue(queue_id)?;
        }
        Ok(results)
    }

    /// 把所有队列的事件摊平，顺序与 `tick_all` 返回顺序一致。
    pub fn tick_events(
        &mut self,
        now: LocalTimeSnapshot,
        control: &mut dyn QueueControl,
    ) -> Result<Vec<QueueEvent>, String> {
        Ok(self
            .tick_all(now, control)?
            .into_iter()
            .flat_map(|(_, tick)| tick.events)
            .collect())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engines::ab::queue::SHAKE_DEBOUNCE_MS;
    use std::collections::HashSet;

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

    fn now_at(base_ms: i64) -> LocalTimeSnapshot {
        LocalTimeSnapshot::from_epoch_ms_with_offset(base_ms, 0)
    }

    #[test]
    fn queue_model_json_uses_camel_case_and_day_names() {
        let mut model = QueueModel::new(11, "night");
        model.queue_items = vec![2, 5];
        let mut times = ScheduleTimes::default();
        times.days_of_week = [true, false, true, false, false, false, true];
        times.start_minute = 2 * 60 + 30;
        times.end_minute = 7 * 60 + 30;
        times.enabled_start_time = true;
        times.enabled_end_time = true;
        model.scheduled_times = times.clone();
        let json = serde_json::to_value(&model).unwrap();
        assert_eq!(json["maxConcurrent"], 2);
        assert_eq!(json["queueItems"], serde_json::json!([2, 5]));
        assert_eq!(
            json["scheduledTimes"]["daysOfWeek"],
            serde_json::json!(["MONDAY", "WEDNESDAY", "SUNDAY"])
        );
        assert_eq!(json["scheduledTimes"]["startTime"], "02:30:00");
        assert_eq!(json["scheduledTimes"]["endTime"], "07:30:00");
        let parsed: QueueModel = serde_json::from_value(json).unwrap();
        assert_eq!(parsed, model);
        // 缺省字段回落到 Kotlin data class 默认值。
        let minimal: QueueModel = serde_json::from_str(r#"{"id":1,"name":"q"}"#).unwrap();
        assert_eq!(minimal.max_concurrent, 2);
        assert!(minimal.queue_items.is_empty());
        assert!(!minimal.stop_queue_on_empty);
    }

    #[test]
    fn file_database_round_trips_queues() {
        let dir = std::env::temp_dir().join(format!(
            "qwget-ab-qdb-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let db = FileQueueDatabase::new(&dir);
        let mut model = QueueModel::new(0, "Main");
        model.queue_items = vec![9, 3];
        db.add_queue(&model);
        let other = QueueModel::new(11, "night");
        db.add_queue(&other);
        assert_eq!(db.get_all_queue_ids(), vec![0, 11]);
        assert_eq!(db.get_queue(0), Some(model.clone()));
        assert_eq!(db.get_all_queues().len(), 2);
        assert!(dir.join("0.json").is_file());
        let mut updated = model.clone();
        updated.max_concurrent = 5;
        db.update_queue(&updated);
        assert_eq!(db.get_queue(0).unwrap().max_concurrent, 5);
        db.delete_queue(11);
        assert_eq!(db.get_all_queue_ids(), vec![0]);
        assert_eq!(db.get_queue(11), None);
        // 损坏的 JSON 在 getAllQueues 里被跳过而不是 panic。
        fs::write(dir.join("12.json"), b"{not json").unwrap();
        assert_eq!(db.get_all_queues().len(), 1);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn boot_creates_main_queue_and_add_queue_starts_at_reserved_plus_one() {
        let db = Arc::new(MemoryQueueDatabase::new());
        let mut manager = QueueManager::new(db.clone());
        assert!(manager.get_main_queue().is_err(), "boot 前应报错");
        let now = now_at(1_000_000);
        manager.boot(now).unwrap();
        let main = manager.get_main_queue().unwrap();
        assert_eq!(main.queue.model.name, "Main");
        assert_eq!(main.queue.model.max_concurrent, 2);
        assert!(db.get_queue(0).is_some());
        // 再次 boot 幂等。
        manager.boot(now).unwrap();
        assert_eq!(manager.get_all().len(), 1);
        let id = manager.add_queue("night", now).unwrap();
        assert_eq!(id, RESERVED_UNTIL_QUEUE_ID + 1);
        assert_eq!(db.get_queue(11).unwrap().name, "night");
        let next = manager.add_queue("work", now).unwrap();
        assert_eq!(next, 12);
        assert!(manager.can_delete(11));
        assert!(!manager.can_delete(0));
        manager.delete_queue(0).unwrap();
        assert_eq!(manager.get_all().len(), 3, "主队列不可删除");
        manager.delete_queue(11).unwrap();
        assert!(db.get_queue(11).is_none());
        assert_eq!(manager.get_all().len(), 2);
    }

    #[test]
    fn add_to_queue_moves_item_and_persists() {
        let db = Arc::new(MemoryQueueDatabase::new());
        let mut manager = QueueManager::new(db.clone());
        let now = now_at(2_000_000);
        manager.boot(now).unwrap();
        let night = manager.add_queue("night", now).unwrap();
        manager.add_to_queue(0, 7, now).unwrap();
        manager.add_to_queue(0, 8, now).unwrap();
        assert_eq!(manager.find_item_in_queue(7), Some(0));
        assert!(manager.is_item_in_queue(8));
        // 再次加入同队列不重复。
        manager.add_to_queue(0, 7, now).unwrap();
        assert_eq!(db.get_queue(0).unwrap().queue_items, vec![7, 8]);
        // 移到别的队列：自动从原队列移除。
        manager.add_to_queue(night, 7, now).unwrap();
        assert_eq!(manager.find_item_in_queue(7), Some(night));
        assert_eq!(db.get_queue(0).unwrap().queue_items, vec![8]);
        assert_eq!(db.get_queue(night).unwrap().queue_items, vec![7]);
        manager.add_to_queue_many(night, &[8, 9], now).unwrap();
        assert_eq!(db.get_queue(night).unwrap().queue_items, vec![7, 8, 9]);
        // 重启管理器后从数据库恢复队列与任务。
        drop(manager);
        let mut reopened = QueueManager::new(db.clone());
        reopened.boot(now).unwrap();
        assert_eq!(reopened.get_all().len(), 2);
        assert_eq!(reopened.find_item_in_queue(8), Some(night));
        assert_eq!(
            reopened.get_queue(0).unwrap().queue.model.queue_items,
            Vec::<i64>::new()
        );
    }

    #[test]
    fn manager_persists_mutation_helpers_and_clear_queue() {
        let db = Arc::new(MemoryQueueDatabase::new());
        let mut manager = QueueManager::new(db.clone());
        let now = now_at(3_000_000);
        manager.boot(now).unwrap();
        manager.add_to_queue_many(0, &[1, 2, 3], now).unwrap();
        manager.set_max_concurrent(0, 1, now.now_ms).unwrap();
        assert_eq!(db.get_queue(0).unwrap().max_concurrent, 1);
        manager
            .set_stop_queue_on_empty(0, true, now.now_ms)
            .unwrap();
        assert!(db.get_queue(0).unwrap().stop_queue_on_empty);
        manager.move_up(0, &[2]).unwrap();
        assert_eq!(db.get_queue(0).unwrap().queue_items, vec![2, 1, 3]);
        manager.swap_orders(0, 0, 2).unwrap();
        assert_eq!(db.get_queue(0).unwrap().queue_items, vec![3, 1, 2]);
        manager.set_name(0, "renamed").unwrap();
        assert_eq!(db.get_queue(0).unwrap().name, "renamed");
        let mut times = ScheduleTimes::default();
        times.enabled_start_time = true;
        manager.set_scheduled_times(0, times, now).unwrap();
        assert!(db.get_queue(0).unwrap().scheduled_times.enabled_start_time);
        manager.clear_queue(0).unwrap();
        assert!(db.get_queue(0).unwrap().queue_items.is_empty());
        assert!(manager.get_queue(99).is_err());
    }

    #[test]
    fn tick_all_returns_events_from_each_queue() {
        let db = Arc::new(MemoryQueueDatabase::new());
        let mut manager = QueueManager::new(db.clone());
        let base = 1_797_638_400_000i64; // 本地 00:00
        let now = now_at(base);
        manager.boot(now).unwrap();
        manager.add_to_queue(0, 4, now).unwrap();
        let mut times = ScheduleTimes::default();
        times.start_minute = 60;
        times.enabled_start_time = true;
        manager.set_scheduled_times(0, times, now).unwrap();
        let mut control = FakeControl::default();
        // 防抖窗口到点：启动任务 4。
        let tick = manager
            .tick_all(now_at(base + SHAKE_DEBOUNCE_MS), &mut control)
            .unwrap();
        assert!(tick[0].1.shake.started.is_empty(), "队列还未激活不启动");
        // 到 01:00 定时器触发。
        let events = manager
            .tick_events(now_at(base + 3600_000), &mut control)
            .unwrap();
        assert!(events.contains(&QueueEvent::OnQueueStartTimeReached {
            queue_id: 0,
            was_active: false,
        }));
        assert_eq!(control.started, vec![4]);
    }
}
