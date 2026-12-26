//! 逐行移植自 AppWork `org.appwork.utils.UniqueAlltimeID` 与
//! JDownloader `org.jdownloader.controlling.UniqueAlltimeID`：
//! 基于当前毫秒时间戳的进程内单调递增唯一 ID（时间回拨或同毫秒时 +1）。
//! 上游 Copyright (C) AppWork GmbH（GPL-3.0，按 AGPL-3.0-or-later 兼容移植）。

use std::collections::HashSet;
use std::sync::atomic::{AtomicI64, Ordering};
use std::sync::OnceLock;
use std::time::{SystemTime, UNIX_EPOCH};

fn id_counter() -> &'static AtomicI64 {
    static ID: OnceLock<AtomicI64> = OnceLock::new();
    ID.get_or_init(|| AtomicI64::new(now_millis()))
}

fn now_millis() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_millis() as i64)
        .unwrap_or(0)
}

fn create_unique_alltime_id() -> i64 {
    loop {
        let last_id = id_counter().load(Ordering::SeqCst);
        let mut id = now_millis();
        if id < last_id {
            id = last_id + 1;
        } else if id == last_id {
            id += 1;
        }
        if id_counter()
            .compare_exchange(last_id, id, Ordering::SeqCst, Ordering::SeqCst)
            .is_ok()
        {
            return id;
        }
    }
}

#[derive(Clone, Copy, Debug)]
pub struct UniqueAlltimeID {
    id: i64,
}

impl UniqueAlltimeID {
    pub fn new() -> Self {
        Self {
            id: create_unique_alltime_id(),
        }
    }

    pub fn with_id(id: i64) -> Self {
        Self { id }
    }

    pub fn get_id(&self) -> i64 {
        self.id
    }

    /// 对应 `JDownloader UniqueAlltimeID.setID(long)`：写入并缓存 `idLong`。
    pub fn set_id(&mut self, id: i64) {
        self.id = id;
    }

    /// 对应 `JDownloader UniqueAlltimeID.getIDLong()`（id 始终已初始化，直接返回）。
    pub fn get_id_long(&self) -> i64 {
        self.id
    }

    /// 对应 `refresh()`：重新分配一个进程内唯一 ID。
    pub fn refresh(&mut self) {
        self.id = Self::next();
    }

    pub fn create() -> String {
        Self::next().to_string()
    }

    pub fn next() -> i64 {
        create_unique_alltime_id()
    }

    /// 对应 `JDownloader UniqueAlltimeID.createSet(long...)`。
    pub fn create_set(ids: Option<&[i64]>) -> HashSet<Self> {
        let mut ret = HashSet::new();
        if let Some(ids) = ids {
            for &id in ids {
                ret.insert(Self::with_id(id));
            }
        }
        ret
    }
}

impl Default for UniqueAlltimeID {
    fn default() -> Self {
        Self::new()
    }
}

impl PartialEq for UniqueAlltimeID {
    fn eq(&self, other: &Self) -> bool {
        self.id == other.id
    }
}

impl Eq for UniqueAlltimeID {}

impl std::hash::Hash for UniqueAlltimeID {
    fn hash<H: std::hash::Hasher>(&self, state: &mut H) {
        let id = self.id as u64;
        ((id ^ (id >> 32)) as u32).hash(state);
    }
}

impl std::fmt::Display for UniqueAlltimeID {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.id)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unique_alltime_ids_are_strictly_monotonic() {
        let first = UniqueAlltimeID::next();
        let second = UniqueAlltimeID::next();
        assert!(second > first);
        let created = UniqueAlltimeID::new();
        assert!(created.get_id() > second);
        assert_eq!(created.get_id_long(), created.get_id());
        assert_eq!(created.to_string(), created.get_id().to_string());
        let mut updated = UniqueAlltimeID::with_id(42);
        assert_eq!(updated.get_id(), 42);
        updated.set_id(43);
        assert_eq!(updated.get_id_long(), 43);
        updated.refresh();
        assert!(updated.get_id() > created.get_id());
        assert_eq!(UniqueAlltimeID::with_id(7), UniqueAlltimeID::with_id(7));
        assert_ne!(UniqueAlltimeID::with_id(7), UniqueAlltimeID::with_id(8));
        let set = UniqueAlltimeID::create_set(Some(&[1, 2, 2]));
        assert_eq!(set.len(), 2);
        assert!(set.contains(&UniqueAlltimeID::with_id(1)));
        assert!(set.contains(&UniqueAlltimeID::with_id(2)));
        assert!(UniqueAlltimeID::create_set(None).is_empty());
        let parsed: i64 = UniqueAlltimeID::create().parse().unwrap();
        assert!(parsed >= second);
    }
}
