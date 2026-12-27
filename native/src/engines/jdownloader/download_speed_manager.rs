//! 逐行移植自 JDownloader 2：
//! - `src/jd/controlling/downloadcontroller/DownloadSpeedManager.java`
//! - `src/jd/controlling/downloadcontroller/ManagedThrottledConnectionHandler.java`
//! - AppWork `org/appwork/utils/speedmeter/AverageSpeedMeter.java` / `SpeedMeterInterface.java`
//!
//! 上游 Copyright (C) JD-Team support@jdownloader.org（GPL-3.0）与
//! Copyright (c) 2009-2015, AppWork GmbH（AGPL-3.0），按 AGPL-3.0-or-later 兼容移植。
//!
//! 说明：
//! - Java 对象身份（`HashMap`/`addIfAbsent`/`remove`）以 `Arc::as_ptr` 指针地址表达。
//! - `DownloadSpeedManager` 的看门狗线程仍按上游 2000ms 周期运行；`tick(now_ms)` 暴露
//!   单轮算法便于确定性测试。
//! - AppWork `ThrottledConnection.setHandler(this)` 连接反向指针未建模（连接由外部传输层实现）。

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicI32, AtomicI64, Ordering};
use std::sync::{Arc, Mutex, Weak};
use std::thread;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

/// 对应 `SpeedMeterInterface.Resolution`。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Resolution {
    Seconds,
    MilliSeconds,
    MicroSeconds,
    NanoSeconds,
}

impl Resolution {
    pub const fn factor(self) -> i64 {
        match self {
            Resolution::Seconds => 1,
            Resolution::MilliSeconds => 1000,
            Resolution::MicroSeconds => 1000 * 1000,
            Resolution::NanoSeconds => 1000 * 1000 * 1000,
        }
    }
}

/// 对应 `org.appwork.utils.speedmeter.SpeedMeterInterface`。
pub trait SpeedMeterInterface: Send + Sync {
    fn reset_speedmeter(&self);
    fn get_value(&self, resolution: Resolution) -> i64;
    fn put_bytes(&self, bytes: i64, time: i64);
    fn get_resolution(&self) -> Resolution;
}

/// 对应 `org.appwork.utils.speedmeter.AverageSpeedMeter`。
pub struct AverageSpeedMeter {
    inner: Mutex<AverageSpeedMeterInner>,
    size: usize,
    resolution: Resolution,
}

struct AverageSpeedMeterInner {
    bytes: Vec<i64>,
    times: Vec<i64>,
    index: usize,
    changed: bool,
    stalled: i64,
    timeout: i64,
    total_value: i64,
    total_time: i64,
}

impl AverageSpeedMeter {
    pub fn new(size: usize) -> Self {
        Self::with_resolution(size, Resolution::MilliSeconds)
    }

    pub fn with_resolution(size: usize, resolution: Resolution) -> Self {
        let meter = Self {
            inner: Mutex::new(AverageSpeedMeterInner {
                bytes: vec![-1; size],
                times: vec![0; size],
                index: 0,
                changed: false,
                stalled: 0,
                timeout: -1,
                total_value: 0,
                total_time: 0,
            }),
            size,
            resolution,
        };
        meter.reset_speedmeter();
        meter
    }

    fn aggregate(inner: &mut AverageSpeedMeterInner, size: usize) {
        if !inner.changed {
            return;
        }
        let mut total_value = 0i64;
        let mut total_time = inner.stalled;
        for i in 0..size {
            if inner.bytes[i] < 0 {
                continue;
            }
            total_value += inner.bytes[i];
            total_time += inner.times[i];
        }
        inner.total_value = total_value;
        inner.total_time = total_time;
        inner.changed = false;
    }

    pub fn set_stall_timeout(&self, timeout: i64) {
        let mut inner = self.inner.lock().unwrap();
        inner.timeout = if timeout <= 0 { -1 } else { timeout };
    }

    pub fn size(&self) -> usize {
        self.size
    }
}

impl SpeedMeterInterface for AverageSpeedMeter {
    fn reset_speedmeter(&self) {
        let mut inner = self.inner.lock().unwrap();
        for i in 0..self.size {
            inner.bytes[i] = -1;
            inner.times[i] = 0;
        }
        inner.index = 0;
        inner.total_time = 0;
        inner.total_value = 0;
        inner.changed = true;
    }

    fn get_value(&self, requested_resolution: Resolution) -> i64 {
        let mut inner = self.inner.lock().unwrap();
        Self::aggregate(&mut inner, self.size);
        let time = inner.total_time;
        let value = inner.total_value;
        drop(inner);
        if time > self.resolution.factor() {
            let scaled = value as f64
                * (self.resolution.factor() as f64 / requested_resolution.factor() as f64);
            (scaled / time as f64) as i64
        } else {
            0
        }
    }

    fn put_bytes(&self, bytes: i64, time: i64) {
        let mut inner = self.inner.lock().unwrap();
        let put = bytes.max(0);
        if put == 0 {
            inner.stalled += time.max(0);
            if inner.timeout > 0 && inner.stalled > inner.timeout {
                drop(inner);
                self.reset_speedmeter();
                return;
            }
        } else {
            let index = inner.index;
            inner.bytes[index] = put;
            inner.times[index] = time.max(0) + inner.stalled;
            inner.stalled = 0;
            inner.index += 1;
            if inner.index == self.size {
                inner.index = 0;
            }
        }
        inner.changed = true;
    }

    fn get_resolution(&self) -> Resolution {
        self.resolution
    }
}

/// 对应 AppWork `ThrottledConnection` 中本模块使用的方法。
pub trait ThrottledConnection: Send + Sync {
    /// 对应 `ThrottledConnection.transfered()`（上游拼写保留）。
    fn transfered(&self) -> i64;
    /// 对应 `ThrottledConnection.setLimit(int)`。
    fn set_limit(&self, limit: i32);
    /// 对应 `((SpeedMeterInterface) con).getValue(Resolution.SECONDS)`。
    fn get_speed_value_seconds(&self) -> i64 {
        0
    }
}

/// 对应 `jd.controlling.downloadcontroller.ManagedThrottledConnectionHandler`。
pub struct ManagedThrottledConnectionHandler {
    connections: Mutex<Vec<Arc<dyn ThrottledConnection>>>,
    limit: AtomicI32,
    traffic: AtomicI64,
    managed_by: Mutex<Option<Weak<DownloadSpeedManager>>>,
}

impl Default for ManagedThrottledConnectionHandler {
    fn default() -> Self {
        Self::new()
    }
}

impl ManagedThrottledConnectionHandler {
    pub fn new() -> Self {
        Self {
            connections: Mutex::new(Vec::new()),
            limit: AtomicI32::new(0),
            traffic: AtomicI64::new(0),
            managed_by: Mutex::new(None),
        }
    }

    /// 对应已弃用构造器 `ManagedThrottledConnectionHandler(DownloadLink)`。
    pub fn new_with_link(_link: &super::contract::DownloadLink) -> Self {
        Self::new()
    }

    /// 对应 `addThrottledConnection(ThrottledConnection con)`。
    pub fn add_throttled_connection(&self, connection: Arc<dyn ThrottledConnection>) -> bool {
        let connection_key = Arc::as_ptr(&connection) as *const () as usize;
        {
            let mut connections = self.connections.lock().unwrap();
            if connections
                .iter()
                .any(|existing| Arc::as_ptr(existing) as *const () as usize == connection_key)
            {
                return false;
            }
            connections.push(connection.clone());
        }
        let managed_limit = self
            .managed_by
            .lock()
            .unwrap()
            .as_ref()
            .and_then(Weak::upgrade)
            .map(|manager| manager.get_limit())
            .unwrap_or(0);
        if managed_limit > 0 || self.get_limit() > 0 {
            connection.set_limit(10);
        }
        true
    }

    /// 对应 `getConnections()`（返回浅拷贝列表；元素仍共享同一连接对象）。
    pub fn get_connections(&self) -> Vec<Arc<dyn ThrottledConnection>> {
        self.connections.lock().unwrap().clone()
    }

    pub fn get_limit(&self) -> i32 {
        self.limit.load(Ordering::SeqCst)
    }

    /// 对应 `setLimit(int newLimit)`：负数钳制为 0。
    pub fn set_limit(&self, new_limit: i32) {
        self.limit.store(new_limit.max(0), Ordering::SeqCst);
    }

    /// 对应 `getSpeed()`：累加各连接 `getValue(Resolution.SECONDS)`。
    pub fn get_speed(&self) -> i32 {
        let connections = self.get_connections();
        let mut ret = 0i64;
        for connection in connections {
            ret = ret.wrapping_add(connection.get_speed_value_seconds());
        }
        ret as i32
    }

    /// 对应 `getTraffic()`：已移除连接的累计流量 + 当前各连接 `transfered()`。
    pub fn get_traffic(&self) -> i64 {
        let connections = self.get_connections();
        let mut ret = self.traffic.load(Ordering::SeqCst);
        for connection in connections {
            ret = ret.wrapping_add(connection.transfered());
        }
        ret
    }

    /// 对应 `removeThrottledConnection(ThrottledConnection con)`：移除成功时把其
    /// `transfered()` 累加进历史流量。
    pub fn remove_throttled_connection(&self, connection: &Arc<dyn ThrottledConnection>) -> bool {
        let connection_key = Arc::as_ptr(connection) as *const () as usize;
        let removed = {
            let mut connections = self.connections.lock().unwrap();
            match connections
                .iter()
                .position(|existing| Arc::as_ptr(existing) as *const () as usize == connection_key)
            {
                Some(index) => Some(connections.remove(index)),
                None => None,
            }
        };
        if let Some(removed) = removed {
            self.traffic
                .fetch_add(removed.transfered(), Ordering::SeqCst);
            true
        } else {
            false
        }
    }

    pub fn size(&self) -> usize {
        self.connections.lock().unwrap().len()
    }

    pub(crate) fn set_managed_by(&self, manager: Option<Weak<DownloadSpeedManager>>) {
        *self.managed_by.lock().unwrap() = manager;
    }
}

struct ConnectionHelper {
    connection: Arc<dyn ThrottledConnection>,
    current_limit: i32,
    last_traffic: i64,
    last_timestamp: i64,
}

struct HandlerHelper {
    last_traffic: i64,
    last_timestamp: i64,
    connections: HashMap<usize, ConnectionHelper>,
}

/// 对应 `jd.controlling.downloadcontroller.DownloadSpeedManager`。
pub struct DownloadSpeedManager {
    connection_handlers: Mutex<Vec<Arc<ManagedThrottledConnectionHandler>>>,
    removed_handlers: Mutex<Vec<Arc<ManagedThrottledConnectionHandler>>>,
    speed_assign_help_map: Mutex<HashMap<usize, HandlerHelper>>,
    watchdog_running: AtomicBool,
    watchdog_enabled: bool,
    update_speed: i32,
    bandwidth: AtomicI32,
    speed_meter: Mutex<AverageSpeedMeter>,
    traffic: AtomicI64,
    connections: AtomicI32,
    limit: AtomicI32,
}

impl Default for DownloadSpeedManager {
    fn default() -> Self {
        Self::new()
    }
}

impl DownloadSpeedManager {
    pub fn new() -> Self {
        Self::with_watchdog(true)
    }

    fn with_watchdog(watchdog_enabled: bool) -> Self {
        Self {
            connection_handlers: Mutex::new(Vec::new()),
            removed_handlers: Mutex::new(Vec::new()),
            speed_assign_help_map: Mutex::new(HashMap::new()),
            watchdog_running: AtomicBool::new(false),
            watchdog_enabled,
            update_speed: 2000,
            bandwidth: AtomicI32::new(0),
            speed_meter: Mutex::new(AverageSpeedMeter::new(10)),
            traffic: AtomicI64::new(0),
            connections: AtomicI32::new(0),
            limit: AtomicI32::new(0),
        }
    }

    #[cfg(test)]
    fn new_without_watchdog() -> Self {
        Self::with_watchdog(false)
    }

    /// 对应 `addConnectionHandler(ManagedThrottledConnectionHandler handler)`。
    pub fn add_connection_handler(
        self: &Arc<Self>,
        handler: &Arc<ManagedThrottledConnectionHandler>,
    ) -> bool {
        let handler_key = Arc::as_ptr(handler) as usize;
        let added = {
            let mut handlers = self.connection_handlers.lock().unwrap();
            if handlers
                .iter()
                .any(|existing| Arc::as_ptr(existing) as *const () as usize == handler_key)
            {
                false
            } else {
                handlers.push(Arc::clone(handler));
                true
            }
        };
        if added {
            handler.set_managed_by(Some(Arc::downgrade(self)));
            self.start_watchdog();
        }
        added
    }

    /// 对应 `removeConnectionHandler(ManagedThrottledConnectionHandler handler)`：
    /// 从活跃列表移除后加入待结算列表，由看门狗下一轮结算最后一段流量。
    pub fn remove_connection_handler(
        &self,
        handler: &Arc<ManagedThrottledConnectionHandler>,
    ) -> bool {
        let handler_key = Arc::as_ptr(handler) as usize;
        let removed = {
            let mut handlers = self.connection_handlers.lock().unwrap();
            match handlers
                .iter()
                .position(|existing| Arc::as_ptr(existing) as *const () as usize == handler_key)
            {
                Some(index) => Some(handlers.remove(index)),
                None => None,
            }
        };
        if let Some(removed) = removed {
            removed.set_managed_by(None);
            self.removed_handlers.lock().unwrap().push(removed);
            true
        } else {
            false
        }
    }

    fn start_watchdog(self: &Arc<Self>) {
        if !self.watchdog_enabled {
            return;
        }
        if self
            .watchdog_running
            .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
            .is_err()
        {
            return;
        }
        let manager = Arc::clone(self);
        let _ = thread::Builder::new()
            .name("DownloadSpeedManager".to_string())
            .spawn(move || {
                manager.run_watchdog();
            });
    }

    fn run_watchdog(&self) {
        self.speed_meter.lock().unwrap().reset_speedmeter();
        loop {
            {
                let handlers = self.connection_handlers.lock().unwrap();
                let removed = self.removed_handlers.lock().unwrap();
                if handlers.is_empty() && removed.is_empty() {
                    if self
                        .watchdog_running
                        .compare_exchange(true, false, Ordering::SeqCst, Ordering::SeqCst)
                        .is_ok()
                    {
                        self.bandwidth.store(0, Ordering::SeqCst);
                        self.connections.store(0, Ordering::SeqCst);
                        self.speed_meter.lock().unwrap().reset_speedmeter();
                    }
                    break;
                }
            }
            let sleep_time = self.update_speed.max(1000) as u64;
            thread::sleep(Duration::from_millis(sleep_time));
            self.tick(current_time_millis());
        }
    }

    /// 看门狗单轮（上游 `while(true)` 循环体）。`now_ms` 对应当前毫秒时间戳。
    /// 返回本轮 sleep 时长（毫秒）。
    pub fn tick(&self, now_ms: i64) -> i64 {
        {
            let handlers = self.connection_handlers.lock().unwrap();
            let removed = self.removed_handlers.lock().unwrap();
            if handlers.is_empty() && removed.is_empty() {
                return 0;
            }
        }
        let sleep_time = self.update_speed.max(1000) as i64;
        let mut new_bandwidth = 0i64;
        let last_round_traffic = self.traffic.load(Ordering::SeqCst);
        let removed_handlers: Vec<Arc<ManagedThrottledConnectionHandler>> = {
            let mut removed = self.removed_handlers.lock().unwrap();
            std::mem::take(&mut *removed)
        };
        let current_handlers = self.connection_handlers.lock().unwrap().clone();
        let mut helper_map = self.speed_assign_help_map.lock().unwrap();

        // 结算已移除 handler 的最后一段流量。
        for manager_handler in &removed_handlers {
            let handler_key = Arc::as_ptr(manager_handler) as usize;
            let (traffic_difference, band_width) = match helper_map.remove(&handler_key) {
                Some(mut helper) => {
                    let latest_timestamp = std::mem::replace(&mut helper.last_timestamp, now_ms);
                    let latest_traffic =
                        std::mem::replace(&mut helper.last_traffic, manager_handler.get_traffic());
                    let traffic_difference = (helper.last_traffic - latest_traffic).max(0);
                    let time_difference = (helper.last_timestamp - latest_timestamp).max(0);
                    let band_width = if time_difference > 0 {
                        traffic_difference * 1000 / time_difference
                    } else {
                        0
                    };
                    (traffic_difference, band_width)
                }
                None => {
                    let traffic_difference = manager_handler.get_traffic();
                    let band_width = traffic_difference * 1000 / sleep_time;
                    (traffic_difference, band_width)
                }
            };
            new_bandwidth = new_bandwidth.wrapping_add(band_width);
            self.traffic.fetch_add(traffic_difference, Ordering::SeqCst);
        }

        // 本轮连接助手列表（handler key, connection key）。
        let mut current_helpers: Vec<(usize, usize)> = Vec::new();
        for manager_handler in &current_handlers {
            let handler_key = Arc::as_ptr(manager_handler) as usize;
            let handler_traffic = manager_handler.get_traffic();
            if !helper_map.contains_key(&handler_key) {
                helper_map.insert(
                    handler_key,
                    HandlerHelper {
                        last_traffic: handler_traffic,
                        last_timestamp: now_ms,
                        connections: HashMap::new(),
                    },
                );
            } else {
                let helper = helper_map.get_mut(&handler_key).unwrap();
                let latest_timestamp = std::mem::replace(&mut helper.last_timestamp, now_ms);
                let latest_traffic = std::mem::replace(&mut helper.last_traffic, handler_traffic);
                let traffic_difference = (helper.last_traffic - latest_traffic).max(0);
                let time_difference = (helper.last_timestamp - latest_timestamp).max(0);
                if time_difference > 0 {
                    new_bandwidth =
                        new_bandwidth.wrapping_add(traffic_difference * 1000 / time_difference);
                }
                self.traffic.fetch_add(traffic_difference, Ordering::SeqCst);
            }

            let helper = helper_map.get_mut(&handler_key).unwrap();
            for connection in manager_handler.get_connections() {
                let connection_key = Arc::as_ptr(&connection) as *const () as usize;
                if let Some(connection_helper) = helper.connections.get_mut(&connection_key) {
                    connection_helper.last_timestamp = now_ms;
                    connection_helper.last_traffic = connection.transfered();
                } else {
                    helper.connections.insert(
                        connection_key,
                        ConnectionHelper {
                            connection: Arc::clone(&connection),
                            current_limit: 0,
                            last_traffic: connection.transfered(),
                            last_timestamp: now_ms,
                        },
                    );
                }
                current_helpers.push((handler_key, connection_key));
            }
        }

        self.bandwidth.store(new_bandwidth as i32, Ordering::SeqCst);
        let traffic_delta = (self.traffic.load(Ordering::SeqCst) - last_round_traffic).max(0);
        self.speed_meter
            .lock()
            .unwrap()
            .put_bytes(traffic_delta, sleep_time);
        self.connections
            .store(current_helpers.len() as i32, Ordering::SeqCst);

        // 重新计算每个连接的新限速。
        let current_limit = self.limit.load(Ordering::SeqCst);
        let mut limit_left = current_limit;
        let mut left = current_helpers.len() as i32;
        let mut computed_limits: Vec<(usize, usize, i32)> = Vec::new();
        for &(handler_key, connection_key) in &current_helpers {
            let new_limit = if left != 0 { limit_left / left } else { 0 };
            let helper = helper_map.get_mut(&handler_key).unwrap();
            let connection_helper = helper.connections.get_mut(&connection_key).unwrap();
            if current_limit > 0 {
                connection_helper.current_limit = new_limit.max(10);
            } else {
                connection_helper.current_limit = 0;
            }
            left -= 1;
            limit_left -= connection_helper.current_limit;
            computed_limits.push((handler_key, connection_key, connection_helper.current_limit));
        }
        // 分配新限速给每个连接（需释放 helper_map 借用后再调用外部 set_limit）。
        drop(helper_map);
        for (handler_key, connection_key, limit) in computed_limits {
            let helper_map = self.speed_assign_help_map.lock().unwrap();
            if let Some(helper) = helper_map.get(&handler_key) {
                if let Some(connection_helper) = helper.connections.get(&connection_key) {
                    connection_helper.connection.set_limit(limit);
                }
            }
        }
        sleep_time
    }

    /// 对应 `setLimit(int newLimit)`：负数钳制为 0。
    pub fn set_limit(&self, new_limit: i32) {
        self.limit.store(new_limit.max(0), Ordering::SeqCst);
    }

    pub fn get_limit(&self) -> i32 {
        self.limit.load(Ordering::SeqCst)
    }

    /// 当前下载速度（字节/秒）。
    pub fn get_speed(&self) -> i32 {
        self.bandwidth.load(Ordering::SeqCst)
    }

    /// 对应 `getSpeedMeter()` 的当前速度值（秒分辨率）。
    pub fn get_speed_meter_value_seconds(&self) -> i64 {
        self.speed_meter
            .lock()
            .unwrap()
            .get_value(Resolution::Seconds)
    }

    /// 对应 `getTraffic()`：累计流量字节。
    pub fn get_traffic(&self) -> i64 {
        self.traffic.load(Ordering::SeqCst)
    }

    pub fn connections(&self) -> i32 {
        self.connections.load(Ordering::SeqCst)
    }
}

fn current_time_millis() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_millis() as i64)
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engines::jdownloader::contract::DownloadLink;

    struct FakeConnection {
        transferred: AtomicI64,
        limit: AtomicI32,
    }

    impl FakeConnection {
        fn new(transferred: i64) -> Arc<Self> {
            Arc::new(Self {
                transferred: AtomicI64::new(transferred),
                limit: AtomicI32::new(0),
            })
        }
    }

    impl ThrottledConnection for FakeConnection {
        fn transfered(&self) -> i64 {
            self.transferred.load(Ordering::SeqCst)
        }

        fn set_limit(&self, limit: i32) {
            self.limit.store(limit, Ordering::SeqCst);
        }
    }

    #[test]
    fn average_speed_meter_matches_appwork_semantics() {
        let meter = AverageSpeedMeter::new(2);
        assert_eq!(meter.get_resolution(), Resolution::MilliSeconds);
        // 未超过最小持续时间（1000ms）返回 0。
        meter.put_bytes(500, 500);
        assert_eq!(meter.get_value(Resolution::MilliSeconds), 0);
        // 500 字节 / 1500ms（stalled 合并）-> 333 字节/秒（整数除法截断）。
        meter.put_bytes(0, 1000);
        assert_eq!(meter.get_value(Resolution::Seconds), 333);
        // 新样本 1000 字节 / 1000ms；旧样本 500/1500；合计 1500/2500 -> 600 字节/秒。
        meter.put_bytes(1000, 1000);
        assert_eq!(meter.get_value(Resolution::Seconds), 600);
        // 毫秒分辨率下 1500 字节 / 2500ms = 0.6 -> Java `(long)` 截断为 0。
        assert_eq!(meter.get_value(Resolution::MilliSeconds), 0);
        // 环回覆盖第一个槽位：样本变为 1500/1000 与 1000/2000 -> 2500/3000 = 833 字节/秒。
        meter.put_bytes(1500, 1000);
        assert_eq!(meter.get_value(Resolution::Seconds), 833);
        meter.reset_speedmeter();
        assert_eq!(meter.get_value(Resolution::Seconds), 0);

        let stalled = AverageSpeedMeter::new(2);
        stalled.set_stall_timeout(1000);
        stalled.put_bytes(1000, 500);
        stalled.put_bytes(0, 600);
        // stalled=600 未超过 timeout=1000：总时长 1100ms > 1000ms，1000*1000/1100=909。
        assert_eq!(stalled.get_value(Resolution::Seconds), 909);
        assert_eq!(stalled.get_value(Resolution::MilliSeconds), 0);
        // 再 stall 500ms：stalled=1100 > timeout，触发 resetSpeedmeter -> 0。
        stalled.put_bytes(0, 500);
        assert_eq!(stalled.get_value(Resolution::Seconds), 0);
        let _ = stalled.get_resolution();
    }

    #[test]
    fn managed_handler_tracks_connections_traffic_and_limits() {
        let manager = Arc::new(DownloadSpeedManager::new_without_watchdog());
        let handler = Arc::new(ManagedThrottledConnectionHandler::new());
        let _ = ManagedThrottledConnectionHandler::new_with_link(&DownloadLink::new(
            "a.bin",
            "https://example.com/a.bin",
            "example.com",
        ));
        let c1 = FakeConnection::new(100);
        let c2 = FakeConnection::new(200);
        let c1_dyn: Arc<dyn ThrottledConnection> = c1.clone();
        assert!(handler.add_throttled_connection(c1_dyn.clone()));
        assert!(!handler.add_throttled_connection(c1_dyn.clone()));
        assert!(handler.add_throttled_connection(c2.clone()));
        assert_eq!(handler.size(), 2);
        assert_eq!(handler.get_traffic(), 300);
        assert_eq!(handler.get_limit(), 0);

        // 无管理器限速且自身限速为 0：新连接不会预设 10。
        assert_eq!(c1.limit.load(Ordering::SeqCst), 0);

        // 管理器记录 handler 后（限速 > 0），新连接预设 10。
        manager.add_connection_handler(&handler);
        manager.set_limit(1000);
        let c3 = FakeConnection::new(0);
        assert!(handler.add_throttled_connection(c3.clone()));
        assert_eq!(c3.limit.load(Ordering::SeqCst), 10);
        assert_eq!(manager.get_limit(), 1000);

        handler.set_limit(-5);
        assert_eq!(handler.get_limit(), 0);
        handler.set_limit(12);
        assert_eq!(handler.get_limit(), 12);

        // 移除连接时把其 transfered 计入历史流量。
        assert!(handler.remove_throttled_connection(&c1_dyn));
        assert!(!handler.remove_throttled_connection(&c1_dyn));
        assert_eq!(handler.size(), 2);
        handler.set_limit(0);
        assert_eq!(handler.get_traffic(), 300);
        assert_eq!(handler.get_speed(), 0);
    }

    #[test]
    fn speed_manager_tick_assigns_limits_and_settles_removed_handlers() {
        let manager = Arc::new(DownloadSpeedManager::new_without_watchdog());
        manager.set_limit(-100);
        assert_eq!(manager.get_limit(), 0);
        manager.set_limit(1000);

        let handler = Arc::new(ManagedThrottledConnectionHandler::new());
        let c1 = FakeConnection::new(0);
        let c2 = FakeConnection::new(0);
        handler.add_throttled_connection(c1.clone());
        handler.add_throttled_connection(c2.clone());
        assert!(manager.add_connection_handler(&handler));
        assert!(!manager.add_connection_handler(&handler));

        // 第一轮：建立基线，无流量；限速 1000 平分给两个连接。
        assert_eq!(manager.tick(1_000), 2000);
        assert_eq!(manager.get_speed(), 0);
        assert_eq!(manager.get_traffic(), 0);
        assert_eq!(manager.connections(), 2);
        assert_eq!(c1.limit.load(Ordering::SeqCst), 500);
        assert_eq!(c2.limit.load(Ordering::SeqCst), 500);

        // 第二轮：两个连接各新增 2000 字节，间隔 2000ms -> 2000 字节/秒。
        c1.transferred.store(2000, Ordering::SeqCst);
        c2.transferred.store(2000, Ordering::SeqCst);
        manager.tick(3_000);
        assert_eq!(manager.get_traffic(), 4000);
        assert_eq!(manager.get_speed(), 2000);
        assert_eq!(manager.connections(), 2);
        assert_eq!(c1.limit.load(Ordering::SeqCst), 500);
        assert_eq!(c2.limit.load(Ordering::SeqCst), 500);

        // 第三轮：限速为 0 时清除连接限速。
        manager.set_limit(0);
        c1.transferred.store(3000, Ordering::SeqCst);
        manager.tick(5_000);
        assert_eq!(c1.limit.load(Ordering::SeqCst), 0);
        assert_eq!(c2.limit.load(Ordering::SeqCst), 0);

        // 移除 handler 并在下一轮结算最后一段流量（2 个连接合计 3000+2000=5000）。
        let speed_before_remove = manager.get_speed();
        assert!(manager.remove_connection_handler(&handler));
        assert!(!manager.remove_connection_handler(&handler));
        c1.transferred.store(4000, Ordering::SeqCst);
        c2.transferred.store(3500, Ordering::SeqCst);
        manager.tick(7_000);
        // 第三轮（5000ms）已累计 +1000 -> 5000；移除结算（7000ms）再 +2500 -> 7500。
        assert_eq!(manager.get_traffic(), 7500);
        assert_eq!(manager.connections(), 0);
        assert!(speed_before_remove >= 0);

        // 无活跃/待结算 handler 时 tick 为空操作。
        assert_eq!(manager.tick(9_000), 0);
    }

    #[test]
    fn added_handler_returns_ten_limit_when_manager_has_limit() {
        let manager = Arc::new(DownloadSpeedManager::new_without_watchdog());
        manager.set_limit(1);
        let handler = Arc::new(ManagedThrottledConnectionHandler::new());
        handler.set_limit(1);
        let c = FakeConnection::new(0);
        handler.add_throttled_connection(c.clone());
        assert_eq!(c.limit.load(Ordering::SeqCst), 10);
        manager.add_connection_handler(&handler);
    }
}
