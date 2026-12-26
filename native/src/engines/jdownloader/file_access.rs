//! 逐行移植自 JDownloader 2 `src/jd/controlling/downloadcontroller/FileAccessManager.java`
//! 与 `FileIsLockedException.java`：按 Java 对象身份（`==`）持有/释放路径锁。
//! 上游 Copyright (C) 2009 JD-Team support@jdownloader.org（GPL-3.0，按 AGPL-3.0-or-later 兼容移植）。

use std::collections::HashMap;
use std::fmt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

static NEXT_LOCK_HOLDER_ID: AtomicU64 = AtomicU64::new(1);

/// 对应作为 `lockHolder` 的 Java 对象：克隆共享同一对象身份（`Arc` 指针相等）。
#[derive(Clone)]
pub struct FileLockHolder {
    identity: Arc<()>,
    id: u64,
}

impl FileLockHolder {
    pub fn new() -> Self {
        Self {
            identity: Arc::new(()),
            id: NEXT_LOCK_HOLDER_ID.fetch_add(1, Ordering::Relaxed),
        }
    }

    fn same_object(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.identity, &other.identity)
    }
}

impl PartialEq for FileLockHolder {
    fn eq(&self, other: &Self) -> bool {
        self.same_object(other)
    }
}

impl Eq for FileLockHolder {}

impl Default for FileLockHolder {
    fn default() -> Self {
        Self::new()
    }
}

impl fmt::Debug for FileLockHolder {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "FileLockHolder#{}", self.id)
    }
}

impl fmt::Display for FileLockHolder {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "FileLockHolder#{}", self.id)
    }
}

/// 对应 `FileIsLockedException` / `IllegalArgumentException` 的锁失败原因。
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum FileLockError {
    /// `file must not be null!`
    NullFile,
    /// `newLockHolder must not be null!`
    NullHolder,
    /// `FileIsLockedException(currentHolder)`：`File is locked by ...`
    Locked(FileLockHolder),
}

impl FileLockError {
    pub fn lock_holder(&self) -> Option<&FileLockHolder> {
        match self {
            Self::Locked(holder) => Some(holder),
            _ => None,
        }
    }
}

impl fmt::Display for FileLockError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NullFile => f.write_str("file must not be null!"),
            Self::NullHolder => f.write_str("newLockHolder must not be null!"),
            Self::Locked(holder) => write!(f, "File is locked by {holder}"),
        }
    }
}

impl std::error::Error for FileLockError {}

/// 对应 `FileAccessManager`：同步 map 由 `Mutex` 提供，锁持有者按对象身份比较。
#[derive(Default)]
pub struct FileAccessManager {
    locks: Mutex<HashMap<PathBuf, FileLockHolder>>,
}

impl FileAccessManager {
    pub fn new() -> Self {
        Self::default()
    }

    fn lock_map(&self) -> std::sync::MutexGuard<'_, HashMap<PathBuf, FileLockHolder>> {
        self.locks.lock().unwrap_or_else(|error| error.into_inner())
    }

    /// 对应 `unlock(File, Object)`：仅当 `lockHolder == currentHolder` 时移除并返回 true。
    pub fn unlock(&self, file: Option<&Path>, lock_holder: Option<&FileLockHolder>) -> bool {
        let (Some(file), Some(lock_holder)) = (file, lock_holder) else {
            return false;
        };
        let mut locks = self.lock_map();
        let key = file.to_path_buf();
        if locks
            .get(&key)
            .is_some_and(|current| current.same_object(lock_holder))
        {
            locks.remove(&key);
            true
        } else {
            false
        }
    }

    /// 对应 `lock(File, Object)`：null 入参抛 IllegalArgumentException；同持有者重入返回，
    /// 其他持有者抛 `FileIsLockedException(currentHolder)`。
    pub fn lock(
        &self,
        file: Option<&Path>,
        new_lock_holder: Option<&FileLockHolder>,
    ) -> Result<(), FileLockError> {
        let Some(file) = file else {
            return Err(FileLockError::NullFile);
        };
        let Some(new_lock_holder) = new_lock_holder else {
            return Err(FileLockError::NullHolder);
        };
        let mut locks = self.lock_map();
        let key = file.to_path_buf();
        if let Some(current) = locks.get(&key) {
            if current.same_object(new_lock_holder) {
                return Ok(());
            }
            return Err(FileLockError::Locked(current.clone()));
        }
        locks.insert(key, new_lock_holder.clone());
        Ok(())
    }

    /// 对应 `isLockedBy(File, Object)`：null 持有者返回 false，按身份比较。
    pub fn is_locked_by(&self, file: Option<&Path>, lock_holder: Option<&FileLockHolder>) -> bool {
        let (Some(file), Some(lock_holder)) = (file, lock_holder) else {
            return false;
        };
        self.lock_map()
            .get(&file.to_path_buf())
            .is_some_and(|current| current.same_object(lock_holder))
    }

    /// 对应 `holdsLocks(Object)`。
    pub fn holds_locks(&self, lock_holder: Option<&FileLockHolder>) -> bool {
        let Some(lock_holder) = lock_holder else {
            return false;
        };
        self.lock_map()
            .values()
            .any(|current| current.same_object(lock_holder))
    }

    /// 对应 `unlockAllHeldby(Object)`。
    pub fn unlock_all_held_by(&self, lock_holder: Option<&FileLockHolder>) {
        let Some(lock_holder) = lock_holder else {
            return;
        };
        self.lock_map()
            .retain(|_, current| !current.same_object(lock_holder));
    }

    /// 对应 `getLockHolder(File)`。
    pub fn get_lock_holder(&self, file: Option<&Path>) -> Option<FileLockHolder> {
        let file = file?;
        self.lock_map().get(&file.to_path_buf()).cloned()
    }

    /// 对应 `isLocked(File)`。
    pub fn is_locked(&self, file: Option<&Path>) -> bool {
        let Some(file) = file else {
            return false;
        };
        self.lock_map().contains_key(&file.to_path_buf())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lock_identity_reentrancy_and_unlock_all_match_upstream() {
        let manager = FileAccessManager::new();
        let holder = FileLockHolder::new();
        let other = FileLockHolder::new();
        let file = Path::new("/downloads/a.bin");

        assert_eq!(
            manager.lock(None, Some(&holder)),
            Err(FileLockError::NullFile)
        );
        assert_eq!(
            manager.lock(Some(file), None),
            Err(FileLockError::NullHolder)
        );

        assert!(manager.lock(Some(file), Some(&holder)).is_ok());
        assert!(manager.is_locked(Some(file)));
        assert!(manager.is_locked_by(Some(file), Some(&holder)));
        assert!(!manager.is_locked_by(Some(file), Some(&other)));
        assert!(!manager.is_locked_by(Some(file), None));
        assert!(manager.holds_locks(Some(&holder)));
        assert!(!manager.holds_locks(Some(&other)));
        assert!(manager
            .get_lock_holder(Some(file))
            .unwrap()
            .same_object(&holder));

        // 同对象重入成功；克隆仍是同一身份。
        let holder_clone = holder.clone();
        assert!(manager.lock(Some(file), Some(&holder_clone)).is_ok());
        // 其他对象失败并返回当前持有者。
        assert_eq!(
            manager.lock(Some(file), Some(&other)),
            Err(FileLockError::Locked(holder.clone()))
        );
        assert!(!manager.unlock(Some(file), Some(&other)));
        assert!(manager.is_locked(Some(file)));

        // unlockAllHeldby 清掉该持有者全部路径。
        let second = Path::new("/downloads/b.bin");
        manager.lock(Some(second), Some(&holder)).unwrap();
        manager.unlock_all_held_by(Some(&holder_clone));
        assert!(!manager.is_locked(Some(file)));
        assert!(!manager.is_locked(Some(second)));

        manager.lock(Some(file), Some(&holder)).unwrap();
        assert!(manager.unlock(Some(file), Some(&holder)));
        assert!(!manager.unlock(Some(file), Some(&holder)));
    }
}
