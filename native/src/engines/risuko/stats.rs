//! 上游 Risuko 下载统计存储 1:1 移植。
//!
//! 来源：`YueMiyuki/Risuko` `crates/risuko-engine/src/engine/stats.rs`
//! （commit 5e2c66c，MIT）。保留主键 `download_history_stats`、分片键
//! `download_history_speed_<part>`、30 天分片、365 天速度保留、30 天基线
//! 保留、按分钟聚合、去重合并（同键取最大值）与查询视图的排序规则。
//!
//! 差异只在并发原语：上游跑在 Tokio 上用 `tokio::sync::Mutex` 和
//! `spawn_blocking`，本项目是同步线程池，这里改成 `std::sync::Mutex`
//! 并把读写直接落同步存储；逻辑顺序与错误文案保持上游。

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::ops::{Range, RangeInclusive};
use std::sync::Mutex;

use serde::{Deserialize, Serialize};
use serde_json::Value;

pub const STATS_STORE_KEY: &str = "download_history_stats";
pub const SPEED_PART_KEY_PREFIX: &str = "download_history_speed_";
const STATS_VERSION: u32 = 2;
const SPEED_RETENTION_SECS: i64 = 365 * 24 * 60 * 60;
const SPEED_PARTITION_SECS: i64 = 30 * 24 * 60 * 60;
const BASELINE_RETENTION_SECS: i64 = 30 * 24 * 60 * 60;

/// 上游 `traits::StorageBackend` 的最小等价物：按字符串键存 JSON。
pub trait StatsStorage: Send + Sync {
    fn load(&self, key: &str) -> Result<Option<Value>, String>;
    fn save(&self, key: &str, value: &Value) -> Result<(), String>;

    /// 上游 `keep_unreadable_copy`：解析失败的旧记录留一份副本再覆盖。
    fn keep_unreadable_copy(&self, key: &str, value: &Value) {
        let _ = self.save(&format!("{key}.unreadable"), value);
    }
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TaskBaseline {
    pub completed_length: u64,
    pub kind: String,
    #[serde(default)]
    pub seen_minute: i64,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SpeedAggregate {
    pub download_sum: u64,
    pub upload_sum: u64,
    pub samples: u64,
    pub received_bytes: u64,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SpeedMinuteBucket {
    pub month: String,
    pub protocols: BTreeMap<String, SpeedAggregate>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DownloadStatsStore {
    pub version: u32,
    pub baselines: HashMap<String, TaskBaseline>,
    pub monthly: BTreeMap<String, BTreeMap<String, u64>>,
    pub speed: BTreeMap<i64, SpeedMinuteBucket>,
}

impl Default for DownloadStatsStore {
    fn default() -> Self {
        Self {
            version: STATS_VERSION,
            baselines: HashMap::new(),
            monthly: BTreeMap::new(),
            speed: BTreeMap::new(),
        }
    }
}

#[derive(Clone, Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DownloadStatsMinuteInput {
    pub minute: i64,
    pub month: String,
    pub tasks: Vec<DownloadStatsTaskInput>,
}

#[derive(Clone, Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DownloadStatsTaskInput {
    pub gid: String,
    pub kind: String,
    #[serde(default)]
    pub first_completed_length: Option<u64>,
    pub completed_length: u64,
    pub download_speed_sum: u64,
    pub upload_speed_sum: u64,
    pub samples: u64,
}

#[derive(Clone, Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DownloadStatsQuery {
    pub start: i64,
    pub end: i64,
    pub start_month: String,
    pub end_month: String,
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DownloadStatsView {
    pub monthly: Vec<MonthlyProtocolTotal>,
    pub speed: Vec<SpeedPoint>,
    pub protocol_totals: Vec<ProtocolTotal>,
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct MonthlyProtocolTotal {
    pub month: String,
    pub total: u64,
    pub protocols: Vec<ProtocolTotal>,
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ProtocolTotal {
    pub protocol: String,
    pub received_bytes: u64,
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SpeedPoint {
    pub minute: i64,
    pub protocols: Vec<ProtocolSpeedPoint>,
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ProtocolSpeedPoint {
    pub protocol: String,
    pub download_speed: u64,
    pub upload_speed: u64,
    pub received_bytes: u64,
    pub samples: u64,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct StoredMain<'a> {
    version: u32,
    baselines: &'a HashMap<String, TaskBaseline>,
    monthly: &'a BTreeMap<String, BTreeMap<String, u64>>,
    speed: BTreeMap<i64, SpeedMinuteBucket>,
    speed_parts: &'a BTreeSet<i64>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct StoredIndex {
    #[serde(default)]
    speed_parts: Vec<i64>,
}

#[derive(Default)]
struct StatsState {
    store: DownloadStatsStore,
    speed_parts: BTreeSet<i64>,
    dirty_parts: BTreeSet<i64>,
}

struct StatsWrites {
    parts: Vec<(i64, Value)>,
    main: Value,
}

impl StatsState {
    fn reset(&mut self, stored_parts: Vec<i64>) {
        self.store = DownloadStatsStore::default();
        self.dirty_parts.extend(self.speed_parts.iter().copied());
        self.dirty_parts.extend(stored_parts);
    }

    fn take_writes(&mut self) -> Result<StatsWrites, String> {
        let mut speed_parts = self.speed_parts.clone();
        let mut parts = Vec::with_capacity(self.dirty_parts.len());
        for &part in &self.dirty_parts {
            let buckets: BTreeMap<_, _> = self.store.speed.range(partition_range(part)).collect();
            if buckets.is_empty() {
                speed_parts.remove(&part);
            } else {
                speed_parts.insert(part);
            }
            parts.push((part, stored_value(&buckets)?));
        }
        let main = stored_value(&StoredMain {
            version: STATS_VERSION,
            baselines: &self.store.baselines,
            monthly: &self.store.monthly,
            speed: BTreeMap::new(),
            speed_parts: &speed_parts,
        })?;
        self.speed_parts = speed_parts;
        self.dirty_parts.clear();
        Ok(StatsWrites { parts, main })
    }
}

pub struct DownloadStatsManager {
    state: Mutex<StatsState>,
    persist_lock: Mutex<()>,
    storage: std::sync::Arc<dyn StatsStorage>,
}

impl DownloadStatsManager {
    pub fn new(storage: std::sync::Arc<dyn StatsStorage>) -> Self {
        Self {
            state: Mutex::new(StatsState::default()),
            persist_lock: Mutex::new(()),
            storage,
        }
    }

    pub fn load(&self) -> Result<(), String> {
        self.load_at(current_secs())
    }

    fn load_at(&self, now: i64) -> Result<(), String> {
        let persist = self
            .persist_lock
            .try_lock()
            .map_err(|_| "stats store busy during load".to_string())?;
        let Some(val) = self.storage.load(STATS_STORE_KEY)? else {
            return Ok(());
        };
        let data_val = val.get("data").unwrap_or(&val);
        let parsed = DownloadStatsStore::deserialize(data_val)
            .and_then(|store| StoredIndex::deserialize(data_val).map(|index| (store, index)));
        let (mut data, index) = parsed.map_err(|e| {
            self.storage.keep_unreadable_copy(STATS_STORE_KEY, &val);
            format!("Failed to parse stats data: {e}")
        })?;
        data.version = STATS_VERSION;

        let mut speed_parts = BTreeSet::new();
        let mut dirty_parts = BTreeSet::new();
        if data.speed.is_empty() {
            for part in index.speed_parts {
                // 上游在此打一条 warn；本项目不引入日志依赖，只保留加载失败时的跳过行为。
                self.load_partition(part, &mut data.speed, &mut speed_parts);
            }
        } else {
            dirty_parts.extend(data.speed.keys().map(|minute| speed_partition(*minute)));
            for part in recent_partitions(now) {
                self.load_partition(part, &mut data.speed, &mut speed_parts);
            }
        }

        let mut state = self
            .state
            .try_lock()
            .map_err(|_| "stats store busy during load".to_string())?;
        *state = StatsState {
            store: data,
            speed_parts,
            dirty_parts,
        };
        if state.dirty_parts.is_empty() {
            return Ok(());
        }
        self.save_locked(&persist, state)
    }

    /// 上游 `record_minute`：按分钟累加、更新每个 gid 的基线、扣掉保留窗口。
    pub fn record_minute(&self, input: DownloadStatsMinuteInput) -> Result<(), String> {
        if input.tasks.is_empty() {
            return Ok(());
        }

        let minute = input.minute - input.minute.rem_euclid(60);
        let month = normalize_month(&input.month);
        let _persist = self
            .persist_lock
            .try_lock()
            .map_err(|_| "stats store busy during record".to_string())?;
        let writes = {
            let mut guard = self
                .state
                .try_lock()
                .map_err(|_| "stats store busy during record".to_string())?;
            let state = &mut *guard;
            let store = &mut state.store;

            for task in input.tasks {
                let gid = task.gid.trim();
                if gid.is_empty() {
                    continue;
                }
                let kind = normalize_kind(&task.kind);
                let samples = task.samples.max(1);
                let first_completed_length =
                    task.first_completed_length.unwrap_or(task.completed_length);
                let baseline =
                    store
                        .baselines
                        .entry(gid.to_string())
                        .or_insert_with(|| TaskBaseline {
                            completed_length: first_completed_length,
                            kind: kind.clone(),
                            seen_minute: minute,
                        });

                let received = task
                    .completed_length
                    .saturating_sub(baseline.completed_length);
                baseline.completed_length = task.completed_length;
                baseline.kind = kind.clone();
                baseline.seen_minute = minute;

                if received > 0 {
                    *store
                        .monthly
                        .entry(month.clone())
                        .or_default()
                        .entry(kind.clone())
                        .or_default() += received;
                }

                let bucket = store
                    .speed
                    .entry(minute)
                    .or_insert_with(|| SpeedMinuteBucket {
                        month: month.clone(),
                        protocols: BTreeMap::new(),
                    });
                let speed = bucket.protocols.entry(kind).or_default();
                speed.download_sum = speed.download_sum.saturating_add(task.download_speed_sum);
                speed.upload_sum = speed.upload_sum.saturating_add(task.upload_speed_sum);
                speed.samples = speed.samples.saturating_add(samples);
                speed.received_bytes = speed.received_bytes.saturating_add(received);
                state.dirty_parts.insert(speed_partition(minute));
            }

            prune_baselines(&mut store.baselines, minute);
            prune_speed(state, minute);
            state.take_writes()?
        };
        write_stats_or_rollback(self.storage.as_ref(), &self.state, writes)
    }

    pub fn query(&self, query: DownloadStatsQuery) -> Result<DownloadStatsView, String> {
        let query = normalize_query(query)?;
        let state = self
            .state
            .lock()
            .map_err(|_| "stats store poisoned".to_string())?;
        Ok(build_view(&state.store, query))
    }

    pub fn export(&self) -> Value {
        match self.state.lock() {
            Ok(state) => serde_json::to_value(&state.store).unwrap_or(Value::Null),
            Err(_) => Value::Null,
        }
    }

    /// 上游 `merge`：同键取最大值，避免两台机器的统计互相覆盖。
    pub fn merge(&self, value: Value) -> Result<(), String> {
        let data_val = value.get("data").cloned().unwrap_or(value);
        let incoming: DownloadStatsStore = serde_json::from_value(data_val)
            .map_err(|e| format!("Failed to parse stats data: {e}"))?;
        let _persist = self
            .persist_lock
            .try_lock()
            .map_err(|_| "stats store busy during merge".to_string())?;
        let writes = {
            let mut guard = self
                .state
                .try_lock()
                .map_err(|_| "stats store busy during merge".to_string())?;
            let state = &mut *guard;
            state
                .dirty_parts
                .extend(incoming.speed.keys().map(|minute| speed_partition(*minute)));
            merge_store(&mut state.store, incoming);
            if let Some(last_minute) = state.store.speed.keys().next_back().copied() {
                prune_speed(state, last_minute);
            }
            state.take_writes()?
        };
        write_stats_or_rollback(self.storage.as_ref(), &self.state, writes)
    }

    pub fn clear_sync(&self) -> Result<(), String> {
        self.clear_sync_at(current_secs())
    }

    fn clear_sync_at(&self, now: i64) -> Result<(), String> {
        let persist = self
            .persist_lock
            .try_lock()
            .map_err(|_| "stats store busy during clear".to_string())?;
        let stored_parts = partitions_holding_data(self.storage.as_ref(), now);
        let mut state = self
            .state
            .try_lock()
            .map_err(|_| "stats store busy during clear".to_string())?;
        state.reset(stored_parts);
        self.save_locked(&persist, state)
    }

    fn load_partition(
        &self,
        part: i64,
        speed: &mut BTreeMap<i64, SpeedMinuteBucket>,
        speed_parts: &mut BTreeSet<i64>,
    ) -> bool {
        let key = partition_key(part);
        match self.storage.load(&key) {
            Ok(Some(val)) => {
                let part_val = val.get("data").unwrap_or(&val);
                match BTreeMap::<i64, SpeedMinuteBucket>::deserialize(part_val) {
                    Ok(buckets) => {
                        if !buckets.is_empty() {
                            speed_parts.insert(part);
                        }
                        for (minute, bucket) in buckets {
                            speed.entry(minute).or_insert(bucket);
                        }
                    }
                    Err(_) => {
                        self.storage.keep_unreadable_copy(&key, &val);
                    }
                }
                true
            }
            Ok(None) => false,
            Err(_) => {
                speed_parts.insert(part);
                true
            }
        }
    }

    fn save_locked(
        &self,
        _persist: &std::sync::MutexGuard<'_, ()>,
        mut state: std::sync::MutexGuard<'_, StatsState>,
    ) -> Result<(), String> {
        let writes = state.take_writes()?;
        drop(state);
        if let Err((unsaved, e)) = write_stats(self.storage.as_ref(), writes) {
            if let Ok(mut state) = self.state.try_lock() {
                state.dirty_parts.extend(unsaved);
            }
            return Err(e);
        }
        Ok(())
    }
}

/// 上游 `persist_writes` 在失败时把未写成功的分片重新标脏。
fn write_stats_or_rollback(
    storage: &dyn StatsStorage,
    state: &Mutex<StatsState>,
    writes: StatsWrites,
) -> Result<(), String> {
    match write_stats(storage, writes) {
        Ok(()) => Ok(()),
        Err((unsaved, e)) => {
            if !unsaved.is_empty() {
                if let Ok(mut state) = state.lock() {
                    state.dirty_parts.extend(unsaved);
                }
            }
            Err(e)
        }
    }
}

fn partitions_holding_data(storage: &dyn StatsStorage, now: i64) -> Vec<i64> {
    recent_partitions(now)
        .filter(|&part| match storage.load(&partition_key(part)) {
            Ok(Some(val)) => !val
                .get("data")
                .unwrap_or(&val)
                .as_object()
                .is_some_and(serde_json::Map::is_empty),
            Ok(None) => false,
            Err(_) => true,
        })
        .collect()
}

fn write_stats(storage: &dyn StatsStorage, writes: StatsWrites) -> Result<(), (Vec<i64>, String)> {
    let mut parts = writes.parts.into_iter();
    while let Some((part, value)) = parts.next() {
        if let Err(e) = storage.save(&partition_key(part), &value) {
            let unsaved = std::iter::once(part)
                .chain(parts.map(|(part, _)| part))
                .collect();
            return Err((unsaved, e));
        }
    }
    storage
        .save(STATS_STORE_KEY, &writes.main)
        .map_err(|e| (Vec::new(), e))
}

fn build_view(store: &DownloadStatsStore, query: DownloadStatsQuery) -> DownloadStatsView {
    let start = query.start.min(query.end);
    let end = query.start.max(query.end);
    let mut monthly: BTreeMap<String, BTreeMap<String, u64>> = BTreeMap::new();
    let mut speed_protocols: BTreeMap<String, ()> = BTreeMap::new();
    let mut speed = Vec::new();

    for (minute, bucket) in store.speed.range(start..=end) {
        let mut point_protocols = Vec::new();
        for (protocol, agg) in &bucket.protocols {
            speed_protocols.entry(protocol.clone()).or_default();
            point_protocols.push(ProtocolSpeedPoint {
                protocol: protocol.clone(),
                download_speed: avg(agg.download_sum, agg.samples),
                upload_speed: avg(agg.upload_sum, agg.samples),
                received_bytes: agg.received_bytes,
                samples: agg.samples,
            });
        }
        speed.push(SpeedPoint {
            minute: *minute,
            protocols: point_protocols,
        });
    }

    for (month, protocols) in &store.monthly {
        if month >= &query.start_month && month <= &query.end_month {
            monthly.insert(month.clone(), protocols.clone());
        }
    }

    let monthly = monthly
        .into_iter()
        .map(|(month, protocols)| {
            let protocols = protocol_totals(protocols);
            let total = protocols.iter().map(|p| p.received_bytes).sum();
            MonthlyProtocolTotal {
                month,
                total,
                protocols,
            }
        })
        .collect::<Vec<_>>();

    let mut protocol_map: BTreeMap<String, u64> = BTreeMap::new();
    for month in &monthly {
        for item in &month.protocols {
            *protocol_map.entry(item.protocol.clone()).or_default() += item.received_bytes;
        }
    }
    for protocol in speed_protocols.keys() {
        protocol_map.entry(protocol.clone()).or_default();
    }
    let protocol_totals = protocol_totals(protocol_map);

    DownloadStatsView {
        monthly,
        speed,
        protocol_totals,
    }
}

fn merge_store(store: &mut DownloadStatsStore, incoming: DownloadStatsStore) {
    for (gid, baseline) in incoming.baselines {
        store
            .baselines
            .entry(gid)
            .and_modify(|current| {
                let seen_minute = current.seen_minute.max(baseline.seen_minute);
                if baseline.completed_length > current.completed_length {
                    *current = baseline.clone();
                }
                current.seen_minute = seen_minute;
            })
            .or_insert(baseline);
    }

    for (month, protocols) in incoming.monthly {
        let target = store.monthly.entry(month).or_default();
        for (protocol, bytes) in protocols {
            let target_bytes = target.entry(protocol).or_default();
            *target_bytes = (*target_bytes).max(bytes);
        }
    }

    for (minute, bucket) in incoming.speed {
        let target = store
            .speed
            .entry(minute)
            .or_insert_with(|| SpeedMinuteBucket {
                month: bucket.month.clone(),
                protocols: BTreeMap::new(),
            });
        if target.month.is_empty() {
            target.month = bucket.month;
        }
        for (protocol, agg) in bucket.protocols {
            let target_agg = target.protocols.entry(protocol).or_default();
            target_agg.download_sum = target_agg.download_sum.max(agg.download_sum);
            target_agg.upload_sum = target_agg.upload_sum.max(agg.upload_sum);
            target_agg.samples = target_agg.samples.max(agg.samples);
            target_agg.received_bytes = target_agg.received_bytes.max(agg.received_bytes);
        }
    }
}

fn protocol_totals(protocols: BTreeMap<String, u64>) -> Vec<ProtocolTotal> {
    let mut result = protocols
        .into_iter()
        .map(|(protocol, received_bytes)| ProtocolTotal {
            protocol,
            received_bytes,
        })
        .collect::<Vec<_>>();
    result.sort_by(|a, b| {
        b.received_bytes
            .cmp(&a.received_bytes)
            .then_with(|| a.protocol.cmp(&b.protocol))
    });
    result
}

fn prune_speed(state: &mut StatsState, current_minute: i64) {
    let cutoff = current_minute.saturating_sub(SPEED_RETENTION_SECS);
    while let Some(entry) = state.store.speed.first_entry() {
        if *entry.key() >= cutoff {
            break;
        }
        state.dirty_parts.insert(speed_partition(*entry.key()));
        entry.remove();
    }
    let cutoff_part = speed_partition(cutoff);
    state
        .dirty_parts
        .extend(state.speed_parts.range(..cutoff_part).copied());
}

fn prune_baselines(baselines: &mut HashMap<String, TaskBaseline>, current_minute: i64) {
    let cutoff = current_minute.saturating_sub(BASELINE_RETENTION_SECS);
    baselines.retain(|_, baseline| {
        if baseline.seen_minute == 0 {
            baseline.seen_minute = current_minute;
        }
        baseline.seen_minute >= cutoff
    });
}

fn current_secs() -> i64 {
    i64::try_from(crate::engines::risuko::task::now_ms() / 1_000).unwrap_or(i64::MAX)
}

fn speed_partition(minute: i64) -> i64 {
    minute.div_euclid(SPEED_PARTITION_SECS)
}

fn recent_partitions(now: i64) -> RangeInclusive<i64> {
    speed_partition(now.saturating_sub(SPEED_RETENTION_SECS))..=speed_partition(now)
}

fn partition_range(part: i64) -> Range<i64> {
    let start = part.saturating_mul(SPEED_PARTITION_SECS);
    start..start.saturating_add(SPEED_PARTITION_SECS)
}

fn partition_key(part: i64) -> String {
    format!("{SPEED_PART_KEY_PREFIX}{part}")
}

fn stored_value<T: Serialize>(data: &T) -> Result<Value, String> {
    let data = serde_json::to_value(data).map_err(|e| format!("Serialize stats failed: {e}"))?;
    Ok(serde_json::json!({ "data": data }))
}

fn avg(sum: u64, samples: u64) -> u64 {
    sum.checked_div(samples).unwrap_or(0)
}

fn normalize_kind(kind: &str) -> String {
    let trimmed = kind.trim().to_ascii_lowercase();
    if trimmed.is_empty() {
        "unknown".to_string()
    } else {
        trimmed
    }
}

fn normalize_month(month: &str) -> String {
    let trimmed = month.trim();
    if is_valid_month(trimmed) {
        trimmed.to_string()
    } else {
        "unknown".to_string()
    }
}

fn normalize_query(mut query: DownloadStatsQuery) -> Result<DownloadStatsQuery, String> {
    query.start_month = validate_query_month(&query.start_month, "startMonth")?;
    query.end_month = validate_query_month(&query.end_month, "endMonth")?;
    if query.start_month > query.end_month {
        std::mem::swap(&mut query.start_month, &mut query.end_month);
    }
    Ok(query)
}

fn validate_query_month(month: &str, field: &str) -> Result<String, String> {
    let trimmed = month.trim();
    if is_valid_month(trimmed) {
        Ok(trimmed.to_string())
    } else {
        Err(format!("Invalid {field}: expected YYYY-MM"))
    }
}

fn is_valid_month(month: &str) -> bool {
    if month.len() != 7 || month.as_bytes().get(4) != Some(&b'-') {
        return false;
    }
    if !month[..4].bytes().all(|b| b.is_ascii_digit())
        || !month[5..].bytes().all(|b| b.is_ascii_digit())
    {
        return false;
    }
    matches!(month[5..].parse::<u8>(), Ok(1..=12))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::sync::Arc;

    #[derive(Default)]
    struct MemStorage {
        data: Mutex<HashMap<String, Value>>,
    }

    impl StatsStorage for MemStorage {
        fn load(&self, key: &str) -> Result<Option<Value>, String> {
            Ok(self.data.lock().unwrap().get(key).cloned())
        }
        fn save(&self, key: &str, value: &Value) -> Result<(), String> {
            self.data
                .lock()
                .unwrap()
                .insert(key.to_string(), value.clone());
            Ok(())
        }
    }

    fn manager() -> (DownloadStatsManager, Arc<MemStorage>) {
        let storage = Arc::new(MemStorage::default());
        (DownloadStatsManager::new(storage.clone()), storage)
    }

    fn minute_input(
        minute: i64,
        gid: &str,
        completed: u64,
        speed: u64,
    ) -> DownloadStatsMinuteInput {
        DownloadStatsMinuteInput {
            minute,
            month: "2026-12".into(),
            tasks: vec![DownloadStatsTaskInput {
                gid: gid.into(),
                kind: "HTTP".into(),
                first_completed_length: None,
                completed_length: completed,
                download_speed_sum: speed,
                upload_speed_sum: 0,
                samples: 1,
            }],
        }
    }

    #[test]
    fn first_sample_only_records_speed_because_baseline_starts_at_task_value() {
        let (manager, _) = manager();
        manager
            .record_minute(minute_input(1_000, "g1", 500, 42))
            .unwrap();
        let exported = manager.export();
        assert!(exported["monthly"].as_object().unwrap().is_empty());
        assert_eq!(
            exported["speed"]["960"]["protocols"]["http"]["samples"],
            json!(1)
        );
    }

    #[test]
    fn later_samples_add_the_delta_to_monthly_and_speed() {
        let (manager, _) = manager();
        manager
            .record_minute(minute_input(1_000, "g1", 500, 42))
            .unwrap();
        manager
            .record_minute(minute_input(1_060, "g1", 1_000, 300))
            .unwrap();
        let view = manager
            .query(DownloadStatsQuery {
                start: 0,
                end: 100_000,
                start_month: "2026-12".into(),
                end_month: "2026-12".into(),
            })
            .unwrap();
        assert_eq!(view.monthly[0].month, "2026-12");
        assert_eq!(view.monthly[0].protocols[0].protocol, "http");
        assert_eq!(view.monthly[0].protocols[0].received_bytes, 500);
        let point = view.speed.iter().find(|p| p.minute == 1_020).unwrap();
        assert_eq!(point.protocols[0].download_speed, 300);
        assert_eq!(point.protocols[0].received_bytes, 500);
    }

    #[test]
    fn an_empty_minute_write_is_a_noop() {
        let (manager, _) = manager();
        let input = DownloadStatsMinuteInput {
            minute: 10,
            month: "2026-12".into(),
            tasks: Vec::new(),
        };
        manager.record_minute(input).unwrap();
        assert!(manager.export()["speed"].as_object().unwrap().is_empty());
    }

    #[test]
    fn months_out_of_range_are_unified_to_unknown() {
        let (manager, _) = manager();
        let mut input = minute_input(1_000, "g1", 500, 1);
        input.month = "2026-13".into();
        input.tasks[0].first_completed_length = Some(0);
        manager.record_minute(input).unwrap();
        assert!(manager.export()["monthly"]["unknown"].is_object());
    }

    #[test]
    fn invalid_query_month_is_rejected_with_the_upstream_message() {
        let (manager, _) = manager();
        let err = manager
            .query(DownloadStatsQuery {
                start: 0,
                end: 1,
                start_month: "2026/12".into(),
                end_month: "2026-12".into(),
            })
            .unwrap_err();
        assert_eq!(err, "Invalid startMonth: expected YYYY-MM");
    }

    #[test]
    fn merge_keeps_the_largest_value_per_key() {
        let (manager, _) = manager();
        manager
            .merge(json!({"data": {
                "version": 2,
                "baselines": {"a": {"completedLength": 10, "kind": "http", "seenMinute": 5}},
                "monthly": {"2026-12": {"http": 100}},
                "speed": {}
            }}))
            .unwrap();
        manager
            .merge(json!({"data": {
                "version": 2,
                "baselines": {"a": {"completedLength": 8, "kind": "http", "seenMinute": 9}},
                "monthly": {"2026-12": {"http": 40}},
                "speed": {}
            }}))
            .unwrap();

        let exported = manager.export();
        assert_eq!(exported["baselines"]["a"]["completedLength"], json!(10));
        assert_eq!(exported["baselines"]["a"]["seenMinute"], json!(9));
        assert_eq!(exported["monthly"]["2026-12"]["http"], json!(100));
    }

    #[test]
    fn clear_wipes_memory_and_rewrites_empty_store() {
        let (manager, storage) = manager();
        manager
            .record_minute(minute_input(1_000, "g1", 500, 42))
            .unwrap();
        manager
            .record_minute(minute_input(1_060, "g1", 1_000, 42))
            .unwrap();
        assert!(!manager.export()["monthly"].as_object().unwrap().is_empty());
        manager.clear_sync().unwrap();
        assert!(manager.export()["monthly"].as_object().unwrap().is_empty());
        let stored = storage.load(STATS_STORE_KEY).unwrap().unwrap();
        assert_eq!(stored["data"]["monthly"].as_object().unwrap().len(), 0);
    }

    #[test]
    fn speed_partitions_are_30_day_buckets_and_keys_use_the_upstream_prefix() {
        let part = speed_partition(SPEED_PARTITION_SECS * 41 + 5);
        assert_eq!(part, 41);
        assert_eq!(partition_key(41), "download_history_speed_41");
        assert_eq!(partition_range(41).start, SPEED_PARTITION_SECS * 41);
    }

    #[test]
    fn load_restores_partitions_written_by_an_earlier_run() {
        let (writer, storage) = manager();
        writer
            .record_minute(minute_input(1_000, "g1", 500, 42))
            .unwrap();
        writer
            .record_minute(minute_input(1_060, "g1", 900, 77))
            .unwrap();

        let reader = DownloadStatsManager::new(storage.clone());
        reader.load().unwrap();
        let view = reader
            .query(DownloadStatsQuery {
                start: 0,
                end: 100_000,
                start_month: "2026-12".into(),
                end_month: "2026-12".into(),
            })
            .unwrap();
        assert_eq!(view.monthly[0].protocols[0].received_bytes, 400);
        let point = view.speed.iter().find(|p| p.minute == 1_020).unwrap();
        assert_eq!(point.protocols[0].download_speed, 77);
    }

    #[test]
    fn month_validation_accepts_only_yyyy_mm() {
        assert!(is_valid_month("2026-12"));
        assert!(is_valid_month("1999-01"));
        assert!(!is_valid_month("2026-00"));
        assert!(!is_valid_month("2026-13"));
        assert!(!is_valid_month("2026-1"));
        assert!(!is_valid_month("26-12"));
    }
}
