//! 镜像池与镜像状态跟踪：1:1 移植自上游 `engine/http.rs`
//! （`same_origin`/`cross_origin_headers` 2025–2050、`is_http_scheme`/`endpoint_key`
//! 2162–2180、`PieceLease` 2181–2209、`MirrorPool` 2211–2560、`MirrorTracker` 2561–2668）。
//!
//! 差异仅限并发/工具原语：`Mutex` → 同语义薄封装、
//! `tokio_util::sync::CancellationToken` → `CancelToken`、`tracing::info!` → `eprintln!`、
//! `url::Url` → `reqwest::Url`。

use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Duration;

use reqwest::header::{HeaderMap, REFERER, USER_AGENT};

use super::task::{MirrorStat, MirrorState};
use super::uri_selector::{ServerStats, Strategy};

const RECLAIM_MIN_AGE: Duration = Duration::from_secs(2);
const RECLAIM_RECONNECT_SECS: f64 = 1.0;
const MIRROR_SPEED_WINDOW: Duration = Duration::from_millis(500);

/// `Mutex` 的等价薄封装：`lock()` 直接返回 guard（中毒即取回内部值）。
pub(crate) struct Mutex<T>(std::sync::Mutex<T>);

impl<T> Mutex<T> {
    pub(crate) fn new(value: T) -> Self {
        Self(std::sync::Mutex::new(value))
    }

    pub(crate) fn lock(&self) -> std::sync::MutexGuard<'_, T> {
        self.0.lock().unwrap_or_else(|e| e.into_inner())
    }
}

impl<T: Default> Default for Mutex<T> {
    fn default() -> Self {
        Self::new(T::default())
    }
}

/// `CancellationToken` 的最小等价实现：只保留取消标志语义。
#[derive(Clone, Default)]
pub(crate) struct CancelToken {
    flag: Arc<AtomicBool>,
    parent: Option<Arc<AtomicBool>>,
}

impl CancelToken {
    pub(crate) fn new() -> Self {
        Self::default()
    }

    pub(crate) fn cancel(&self) {
        self.flag.store(true, Ordering::Release);
    }

    pub(crate) fn is_cancelled(&self) -> bool {
        self.flag.load(Ordering::Acquire)
            || self
                .parent
                .as_ref()
                .is_some_and(|p| p.load(Ordering::Acquire))
    }

    /// 子令牌：父令牌取消时随之取消；取消子令牌不影响父令牌。
    pub(crate) fn child_token(&self) -> Self {
        Self {
            flag: Arc::new(AtomicBool::new(false)),
            parent: Some(self.flag.clone()),
        }
    }
}

/// `tokio::sync::watch` 的最小阻塞等价实现：保留“最新值”与变更等待语义。
pub(crate) mod watch {
    use super::Mutex;
    use std::sync::{Arc, Condvar};
    use std::time::Duration;

    struct Inner<T> {
        state: Mutex<(u64, T)>,
        signal: Condvar,
    }

    pub(crate) struct Sender<T: Clone> {
        inner: Arc<Inner<T>>,
    }

    impl<T: Clone> Clone for Sender<T> {
        fn clone(&self) -> Self {
            Self {
                inner: Arc::clone(&self.inner),
            }
        }
    }

    pub(crate) struct Receiver<T: Clone> {
        inner: Arc<Inner<T>>,
        seen: u64,
    }

    impl<T: Clone> Clone for Receiver<T> {
        fn clone(&self) -> Self {
            Self {
                inner: Arc::clone(&self.inner),
                seen: self.seen,
            }
        }
    }

    impl<T: Clone> Sender<T> {
        pub(crate) fn new(initial: T) -> Self {
            Self {
                inner: Arc::new(Inner {
                    state: Mutex::new((0, initial)),
                    signal: Condvar::new(),
                }),
            }
        }

        pub(crate) fn send(&self, value: T) -> Result<(), ()> {
            let mut guard = self.inner.state.lock();
            let version = guard.0.wrapping_add(1);
            *guard = (version, value);
            drop(guard);
            self.inner.signal.notify_all();
            Ok(())
        }

        pub(crate) fn borrow(&self) -> T {
            self.inner.state.lock().1.clone()
        }

        pub(crate) fn subscribe(&self) -> Receiver<T> {
            let guard = self.inner.state.lock();
            Receiver {
                inner: Arc::clone(&self.inner),
                seen: guard.0,
            }
        }
    }

    impl<T: Clone> Receiver<T> {
        pub(crate) fn borrow(&self) -> T {
            self.inner.state.lock().1.clone()
        }

        pub(crate) fn wait_for_change(&mut self, limit: Duration) -> bool {
            let deadline = std::time::Instant::now() + limit;
            let mut guard = self.inner.state.lock();
            loop {
                if guard.0 != self.seen {
                    self.seen = guard.0;
                    return true;
                }
                let now = std::time::Instant::now();
                if now >= deadline {
                    return false;
                }
                let remaining = deadline - now;
                let (next, timeout) = self
                    .inner
                    .signal
                    .wait_timeout(guard, remaining)
                    .unwrap_or_else(|e| e.into_inner());
                guard = next;
                if timeout.timed_out() && guard.0 == self.seen {
                    return false;
                }
            }
        }
    }
}

fn same_origin(a: &str, b: &str) -> bool {
    match (reqwest::Url::parse(a), reqwest::Url::parse(b)) {
        (Ok(a), Ok(b)) => {
            a.scheme() == b.scheme()
                && a.host_str().map(str::to_ascii_lowercase)
                    == b.host_str().map(str::to_ascii_lowercase)
                && a.port_or_known_default() == b.port_or_known_default()
        }
        _ => false,
    }
}

fn cross_origin_headers(headers: &HeaderMap) -> HeaderMap {
    let mut out = HeaderMap::new();
    for name in [USER_AGENT, REFERER] {
        if let Some(v) = headers.get(&name) {
            out.insert(name, v.clone());
        }
    }
    out
}

fn is_http_scheme(uri: &str) -> bool {
    let lower = uri.get(..8).unwrap_or(uri).to_ascii_lowercase();
    lower.starts_with("http://") || lower.starts_with("https://")
}

fn endpoint_key(uri: &str) -> String {
    match reqwest::Url::parse(uri) {
        Ok(u) => {
            let host = u.host_str().unwrap_or("").to_ascii_lowercase();
            match u.port_or_known_default() {
                Some(p) => format!("{host}:{p}"),
                None if host.is_empty() => uri.to_string(),
                None => host,
            }
        }
        Err(_) => uri.to_string(),
    }
}

pub(crate) struct PieceLease {
    pub(crate) mirror: usize,
    pub(crate) started: std::time::Instant,
    pub(crate) start_completed: u32,
    pub(crate) length: u32,
    pub(crate) completed: Arc<AtomicU32>,
    pub(crate) stop: CancelToken,
}

impl PieceLease {
    pub(crate) fn mature(&self, now: std::time::Instant) -> bool {
        !self.stop.is_cancelled() && now.duration_since(self.started) >= RECLAIM_MIN_AGE
    }

    fn rate(&self, now: std::time::Instant) -> f64 {
        let done = self
            .completed
            .load(Ordering::Relaxed)
            .saturating_sub(self.start_completed);
        f64::from(done) / now.duration_since(self.started).as_secs_f64().max(0.001)
    }

    fn remaining(&self) -> f64 {
        f64::from(
            self.length
                .saturating_sub(self.completed.load(Ordering::Relaxed)),
        )
    }
}

pub(crate) struct MirrorPool {
    uris: Vec<String>,
    keys: Vec<String>,
    strategy: Strategy,
    stats: Mutex<ServerStats>,
    active: Mutex<std::collections::HashMap<String, usize>>,
    max_conn_per_server: usize,
    resolved: Mutex<Vec<Option<String>>>,
    changed: AtomicBool,
    rebalance: bool,
    endgame: AtomicBool,
    leases: Mutex<std::collections::HashMap<usize, PieceLease>>,
    settled: Vec<AtomicU64>,
}

impl MirrorPool {
    pub(crate) fn new(
        uris: Vec<String>,
        strategy: Strategy,
        max_conn_per_server: usize,
        probed: Option<(String, String)>,
    ) -> Self {
        let keys: Vec<String> = uris.iter().map(|u| endpoint_key(u)).collect();
        let rebalance = strategy != Strategy::Inorder
            && keys.iter().collect::<std::collections::HashSet<_>>().len() > 1;
        let resolved = uris
            .iter()
            .map(|u| match &probed {
                Some((orig, fin)) if orig == u && fin != u && is_http_scheme(fin) => {
                    Some(fin.clone())
                }
                _ => None,
            })
            .collect();
        let settled = uris.iter().map(|_| AtomicU64::new(0)).collect();
        Self {
            resolved: Mutex::new(resolved),
            changed: AtomicBool::new(false),
            uris,
            keys,
            strategy,
            stats: Mutex::new(ServerStats::default()),
            active: Mutex::new(std::collections::HashMap::new()),
            max_conn_per_server: max_conn_per_server.max(1),
            rebalance,
            endgame: AtomicBool::new(false),
            leases: Mutex::new(std::collections::HashMap::new()),
            settled,
        }
    }

    pub(crate) fn distinct_endpoints(&self) -> usize {
        let mut s = std::collections::HashSet::new();
        for k in &self.keys {
            s.insert(k.as_str());
        }
        s.len().max(1)
    }

    pub(crate) fn rebalance_enabled(&self) -> bool {
        self.rebalance
    }

    pub(crate) fn begin_endgame(&self) {
        self.endgame.store(true, Ordering::Release);
    }

    pub(crate) fn mark_changed(&self) {
        self.changed.store(true, Ordering::Release);
    }

    pub(crate) fn is_changed(&self) -> bool {
        self.changed.load(Ordering::Acquire)
    }

    pub(crate) fn has_live(&self) -> bool {
        !self.uris.is_empty()
    }

    pub(crate) fn acquire(&self) -> Option<(usize, String)> {
        let stats = self.stats.lock();
        let mut active = self.active.lock();
        let all_blacklisted = self.keys.iter().all(|k| stats.is_blacklisted(k));
        let eligible: Vec<usize> = (0..self.uris.len())
            .filter(|&i| {
                let k = &self.keys[i];
                let at_cap = active.get(k).copied().unwrap_or(0) >= self.max_conn_per_server;
                let blacklisted = !all_blacklisted && stats.is_blacklisted(k);
                !at_cap && !blacklisted
            })
            .collect();
        let chosen = *eligible.first()?;
        let active_of = |i: usize| active.get(&self.keys[i]).copied().unwrap_or(0);
        let ema_of = |i: usize| stats.get(&self.keys[i]).map(|s| s.ema_bps).unwrap_or(0.0);
        let chosen = if self.rebalance {
            let rates = self.rates(&stats, &self.leases.lock(), std::time::Instant::now());
            let by_rate = |a: &usize, b: &usize| {
                rates[*a]
                    .unwrap_or(0.0)
                    .partial_cmp(&rates[*b].unwrap_or(0.0))
                    .unwrap_or(std::cmp::Ordering::Equal)
                    .then(b.cmp(a))
            };
            let fastest = eligible
                .iter()
                .copied()
                .filter(|&i| rates[i].is_some())
                .max_by(by_rate);
            match fastest {
                Some(i) if self.endgame.load(Ordering::Acquire) => i,
                _ => {
                    let known_max = rates.iter().flatten().copied().fold(0.0, f64::max);
                    let fallback = if known_max > 0.0 { known_max } else { 1.0 };
                    let load = |i: usize| {
                        (active_of(i) + 1) as f64 / rates[i].unwrap_or(fallback).max(1.0)
                    };
                    *eligible
                        .iter()
                        .min_by(|&&a, &&b| {
                            load(a)
                                .partial_cmp(&load(b))
                                .unwrap_or(std::cmp::Ordering::Equal)
                                .then(a.cmp(&b))
                        })
                        .unwrap_or(&chosen)
                }
            }
        } else {
            match self.strategy {
                Strategy::Inorder => eligible[0],
                Strategy::Adaptive => *eligible
                    .iter()
                    .min_by(|&&a, &&b| {
                        active_of(a).cmp(&active_of(b)).then(
                            ema_of(b)
                                .partial_cmp(&ema_of(a))
                                .unwrap_or(std::cmp::Ordering::Equal),
                        )
                    })
                    .unwrap_or(&chosen),
                Strategy::Feedback => *eligible
                    .iter()
                    .min_by_key(|&&i| (active_of(i), i))
                    .unwrap_or(&chosen),
            }
        };
        let key = self.keys[chosen].clone();
        *active.entry(key.clone()).or_insert(0) += 1;
        Some((chosen, key))
    }

    pub(crate) fn target(&self, idx: usize, base: &HeaderMap) -> (String, HeaderMap, bool) {
        let cached = self.resolved.lock().get(idx).cloned().flatten();
        match cached {
            Some(url) => {
                let headers = if same_origin(&self.uris[idx], &url) {
                    base.clone()
                } else {
                    cross_origin_headers(base)
                };
                (url, headers, true)
            }
            None => (self.uris[idx].clone(), base.clone(), false),
        }
    }

    pub(crate) fn record_resolved(&self, idx: usize, final_url: &str) {
        if final_url != self.uris[idx] && is_http_scheme(final_url) {
            if let Some(slot) = self.resolved.lock().get_mut(idx) {
                *slot = Some(final_url.to_string());
            }
        }
    }

    pub(crate) fn forget_resolved(&self, idx: usize) {
        if let Some(slot) = self.resolved.lock().get_mut(idx) {
            *slot = None;
        }
    }

    pub(crate) fn release(&self, key: &str) {
        let mut active = self.active.lock();
        if let Some(c) = active.get_mut(key) {
            *c = c.saturating_sub(1);
        }
    }
    pub(crate) fn record_success(&self, key: &str, bytes: u64, secs: f64) {
        self.stats.lock().record_success(key, bytes, secs);
    }
    pub(crate) fn record_failure(&self, key: &str) {
        self.stats.lock().record_failure(key);
    }

    pub(crate) fn lease(&self, piece: usize, lease: PieceLease) {
        self.leases.lock().insert(piece, lease);
    }

    pub(crate) fn end_lease(&self, piece: usize) {
        let mut leases = self.leases.lock();
        if let Some(lease) = leases.remove(&piece) {
            let done = lease
                .completed
                .load(Ordering::Relaxed)
                .saturating_sub(lease.start_completed);
            if let Some(settled) = self.settled.get(lease.mirror) {
                settled.fetch_add(u64::from(done), Ordering::Relaxed);
            }
        }
    }

    fn mirror_usage(&self) -> Vec<(u64, u32, bool)> {
        let stats = self.stats.lock();
        let leases = self.leases.lock();
        let mut usage: Vec<(u64, u32, bool)> = self
            .settled
            .iter()
            .zip(&self.keys)
            .map(|(settled, key)| {
                (
                    settled.load(Ordering::Relaxed),
                    0,
                    stats.is_blacklisted(key),
                )
            })
            .collect();
        for lease in leases.values() {
            if let Some(slot) = usage.get_mut(lease.mirror) {
                let done = lease
                    .completed
                    .load(Ordering::Relaxed)
                    .saturating_sub(lease.start_completed);
                slot.0 += u64::from(done);
                slot.1 += 1;
            }
        }
        usage
    }

    fn rates(
        &self,
        stats: &ServerStats,
        leases: &std::collections::HashMap<usize, PieceLease>,
        now: std::time::Instant,
    ) -> Vec<Option<f64>> {
        let mut live: std::collections::HashMap<&str, (f64, u32)> =
            std::collections::HashMap::new();
        for lease in leases.values().filter(|l| l.mature(now)) {
            let entry = live
                .entry(self.keys[lease.mirror].as_str())
                .or_insert((0.0, 0));
            entry.0 += lease.rate(now);
            entry.1 += 1;
        }
        self.keys
            .iter()
            .map(|k| match live.get(k.as_str()) {
                Some(&(sum, n)) => Some(sum / f64::from(n)),
                None => stats.get(k).map(|s| s.ema_bps).filter(|&r| r > 0.0),
            })
            .collect()
    }

    fn has_room(
        &self,
        key: &str,
        stats: &ServerStats,
        active: &std::collections::HashMap<String, usize>,
    ) -> bool {
        !stats.is_blacklisted(key)
            && active.get(key).copied().unwrap_or(0) < self.max_conn_per_server
    }

    pub(crate) fn rebalance_tick(&self) -> bool {
        if !self.rebalance {
            return false;
        }
        if self.endgame.load(Ordering::Acquire) {
            self.reclaim_slowest()
        } else {
            self.shed_slow_connection()
        }
    }

    fn shed_slow_connection(&self) -> bool {
        let stats = self.stats.lock();
        let active = self.active.lock();
        let leases = self.leases.lock();
        let now = std::time::Instant::now();
        let rates = self.rates(&stats, &leases, now);
        let mut by_key: std::collections::HashMap<&str, f64> = std::collections::HashMap::new();
        for (i, rate) in rates.iter().enumerate() {
            if let Some(rate) = rate {
                by_key.insert(self.keys[i].as_str(), *rate);
            }
        }
        if by_key.len() < 2 {
            return false;
        }
        let best = by_key
            .iter()
            .filter(|(k, _)| self.has_room(k, &stats, &active))
            .map(|(_, &r)| r)
            .fold(0.0, f64::max);
        let rate_sum: f64 = by_key.values().sum();
        let total: usize = active.values().sum();
        if best <= 0.0 || rate_sum <= 0.0 {
            return false;
        }
        let over_share = |key: &str| {
            let Some(&rate) = by_key.get(key) else {
                return false;
            };
            let held = active.get(key).copied().unwrap_or(0);
            let share = (total as f64 * rate / rate_sum).ceil().max(1.0) as usize;
            rate * 2.0 < best && held > share
        };
        let victim = leases
            .iter()
            .filter(|(_, l)| l.mature(now) && over_share(&self.keys[l.mirror]))
            .min_by(|a, b| {
                a.1.rate(now)
                    .partial_cmp(&b.1.rate(now))
                    .unwrap_or(std::cmp::Ordering::Equal)
            });
        let Some((piece, lease)) = victim else {
            return false;
        };
        eprintln!(
            "Moving piece {piece} off slow mirror {}",
            self.keys[lease.mirror]
        );
        lease.stop.cancel();
        true
    }

    fn reclaim_slowest(&self) -> bool {
        let stats = self.stats.lock();
        let active = self.active.lock();
        let leases = self.leases.lock();
        let now = std::time::Instant::now();
        let rates = self.rates(&stats, &leases, now);
        let mut reclaimed = false;
        for (piece, lease) in leases.iter() {
            let remaining = lease.remaining();
            if !lease.mature(now) || remaining <= 0.0 {
                continue;
            }
            let victim_key = &self.keys[lease.mirror];
            let alt_rate = (0..self.uris.len())
                .filter(|&i| {
                    let k = &self.keys[i];
                    k != victim_key && self.has_room(k, &stats, &active)
                })
                .filter_map(|i| rates[i])
                .fold(0.0, f64::max);
            let eta_here = remaining / lease.rate(now).max(1.0);
            let eta_alt = remaining / alt_rate.max(f64::MIN_POSITIVE) + RECLAIM_RECONNECT_SECS;
            if alt_rate > 0.0 && eta_here > eta_alt * 2.0 {
                eprintln!("Reclaiming piece {piece} from slow mirror {victim_key}");
                lease.stop.cancel();
                reclaimed = true;
            }
        }
        reclaimed
    }
}

#[derive(Default)]
pub struct MirrorTracker {
    pool: Mutex<Option<Arc<MirrorPool>>>,
    last: Mutex<Vec<MirrorStat>>,
    sample: Mutex<Option<(std::time::Instant, Vec<u64>)>>,
}

pub(crate) struct MirrorTrackerAttachment<'a>(&'a MirrorTracker);

impl Drop for MirrorTrackerAttachment<'_> {
    fn drop(&mut self) {
        self.0.detach();
    }
}

impl MirrorTracker {
    #[cfg(test)]
    pub(crate) fn with_stats(stats: Vec<MirrorStat>) -> Self {
        Self {
            last: Mutex::new(stats),
            ..Self::default()
        }
    }

    pub(crate) fn attach(&self, pool: Arc<MirrorPool>) -> MirrorTrackerAttachment<'_> {
        *self.sample.lock() = None;
        *self.pool.lock() = Some(pool);
        MirrorTrackerAttachment(self)
    }

    pub(crate) fn clear(&self) {
        *self.pool.lock() = None;
        *self.sample.lock() = None;
        self.last.lock().clear();
    }

    fn detach(&self) {
        let mut stats = self.snapshot();
        for stat in &mut stats {
            stat.speed = 0;
            stat.connections = 0;
            if stat.state == MirrorState::Active {
                stat.state = MirrorState::Idle;
            }
        }
        *self.pool.lock() = None;
        *self.sample.lock() = None;
        *self.last.lock() = stats;
    }

    pub fn snapshot(&self) -> Vec<MirrorStat> {
        let Some(pool) = self.pool.lock().clone() else {
            return self.last.lock().clone();
        };
        let usage = pool.mirror_usage();
        let now = std::time::Instant::now();
        let mut last = self.last.lock();
        let mut sample = self.sample.lock();
        let speeds: Vec<u64> = match sample.as_ref() {
            Some((at, _)) if now.duration_since(*at) < MIRROR_SPEED_WINDOW => usage
                .iter()
                .enumerate()
                .map(|(i, _)| last.get(i).map(|s| s.speed).unwrap_or(0))
                .collect(),
            Some((at, prev)) if prev.len() == usage.len() => {
                let secs = now.duration_since(*at).as_secs_f64();
                let speeds = usage
                    .iter()
                    .zip(prev)
                    .map(|(u, p)| (u.0.saturating_sub(*p) as f64 / secs) as u64)
                    .collect();
                *sample = Some((now, usage.iter().map(|u| u.0).collect()));
                speeds
            }
            _ => {
                *sample = Some((now, usage.iter().map(|u| u.0).collect()));
                vec![0; usage.len()]
            }
        };
        let stats: Vec<MirrorStat> = pool
            .uris
            .iter()
            .zip(usage)
            .zip(speeds)
            .map(
                |((uri, (completed, connections, failing)), speed)| MirrorStat {
                    uri: uri.clone(),
                    completed,
                    speed,
                    connections,
                    state: if failing {
                        MirrorState::Failing
                    } else if connections > 0 {
                        MirrorState::Active
                    } else {
                        MirrorState::Idle
                    },
                },
            )
            .collect();
        *last = stats.clone();
        stats
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Instant;

    fn pool(uris: &[&str], strategy: Strategy, cap: usize) -> MirrorPool {
        MirrorPool::new(
            uris.iter().map(|u| u.to_string()).collect(),
            strategy,
            cap,
            None,
        )
    }

    #[test]
    fn endpoint_key_and_scheme_detection() {
        assert_eq!(
            endpoint_key("https://A.example.com:8443/x"),
            "a.example.com:8443"
        );
        assert_eq!(endpoint_key("http://host/x"), "host:80");
        assert_eq!(endpoint_key("not a url"), "not a url");
        assert!(is_http_scheme("HTTPS://x"));
        assert!(!is_http_scheme("ftp://x"));
        assert!(same_origin("https://a/b", "https://a:443/c"));
        assert!(!same_origin("https://a/b", "http://a/b"));
    }

    #[test]
    fn cross_origin_keeps_only_ua_and_referer() {
        let mut base = HeaderMap::new();
        base.insert(USER_AGENT, "ua".parse().unwrap());
        base.insert(REFERER, "ref".parse().unwrap());
        base.insert("x-auth", "secret".parse().unwrap());
        let out = cross_origin_headers(&base);
        assert_eq!(out.len(), 2);
        assert!(out.get("x-auth").is_none());
    }

    #[test]
    fn acquire_respects_per_server_cap_and_release_frees_slot() {
        let q = pool(&["http://a/1", "http://a/2"], Strategy::Feedback, 2);
        assert_eq!(q.distinct_endpoints(), 1);
        // 两条 URI 同属一个 endpoint：并发计数按 key 累加，策略可复用同一下标
        let (_, k0) = q.acquire().unwrap();
        let (_, k1) = q.acquire().unwrap();
        assert_eq!((k0.as_str(), k1.as_str()), ("a:80", "a:80"));
        assert!(q.acquire().is_none(), "同一 endpoint 已达并发上限");
        q.release(&k0);
        assert!(q.acquire().is_some());
    }

    #[test]
    fn blacklisted_mirror_is_skipped_until_all_fail() {
        let q = pool(&["http://a/1", "http://b/1"], Strategy::Inorder, 4);
        for _ in 0..3 {
            q.record_failure("a:80");
        }
        let (i, key) = q.acquire().unwrap();
        assert_eq!(key, "b:80");
        assert_eq!(q.uris[i], "http://b/1");
        // 全部拉黑时仍允许复用，避免死锁
        for _ in 0..3 {
            q.record_failure("b:80");
        }
        assert!(q.acquire().is_some());
    }

    #[test]
    fn lease_accounting_flows_into_mirror_usage() {
        let q = pool(&["http://a/1", "http://b/1"], Strategy::Adaptive, 2);
        let completed = Arc::new(AtomicU32::new(5));
        q.lease(
            3,
            PieceLease {
                mirror: 1,
                started: Instant::now() - Duration::from_secs(5),
                start_completed: 2,
                length: 100,
                completed: Arc::clone(&completed),
                stop: CancelToken::new(),
            },
        );
        completed.store(9, Ordering::Relaxed);
        let usage = q.mirror_usage();
        assert_eq!(usage[1].0, 7);
        assert_eq!(usage[1].1, 1);
        q.end_lease(3);
        let usage = q.mirror_usage();
        assert_eq!(usage[1].0, 7);
        assert_eq!(usage[1].1, 0);
    }

    #[test]
    fn lease_maturity_and_rates() {
        let completed = Arc::new(AtomicU32::new(1000));
        let lease = PieceLease {
            mirror: 0,
            started: Instant::now() - Duration::from_secs(4),
            start_completed: 0,
            length: 4000,
            completed,
            stop: CancelToken::new(),
        };
        let now = Instant::now();
        assert!(lease.mature(now));
        assert!((lease.rate(now) - 250.0).abs() < 1.0);
        assert_eq!(lease.remaining(), 3000.0);
        lease.stop.cancel();
        assert!(!lease.mature(now));
    }

    #[test]
    fn tracker_snapshot_without_pool_returns_last_stats() {
        let t = MirrorTracker::default();
        assert!(t.snapshot().is_empty());
        let t = MirrorTracker::with_stats(vec![MirrorStat {
            uri: "http://a/1".into(),
            completed: 1,
            speed: 2,
            connections: 3,
            state: MirrorState::Active,
        }]);
        let snap = t.snapshot();
        assert_eq!(snap.len(), 1);
        assert_eq!(snap[0].state, MirrorState::Active);
    }
}
