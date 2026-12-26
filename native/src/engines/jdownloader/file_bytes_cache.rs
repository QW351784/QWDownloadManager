//! 逐行移植自 JDownloader 2 `src/jd/plugins/download/raf/FileBytesCache.java`：
//! `FileBytesCache` 写入缓冲、连续区间合并、按 flusher 分组并按文件偏移排序回写、
//! 写穿（write-through）降级、超时强制 flush、`flushIfContains` 与 `execute`。
//! 上游 Copyright (C) 2009 JD-Team support@jdownloader.org（GPL-3.0，按 AGPL-3.0-or-later 兼容移植）。
//! Rust 侧用 `Arc<dyn FileBytesCacheFlusher>` 指针相等模拟 Java 引用相等 `==`；
//! 写穿条目在入队时复制输入字节（Java 持有调用方数组引用）；时间戳可经 `write_at` 注入。

use std::panic::{catch_unwind, AssertUnwindSafe};
use std::sync::{Arc, Mutex};

use super::contract::current_time_millis;

/// 对应 `jd.plugins.download.raf.FileBytesCacheFlusher`。
pub trait FileBytesCacheFlusher: Send + Sync {
    /// 对应 `flush(byte[] writeCache, int writeCachePosition, int length, long fileWritePosition)`。
    fn flush(
        &self,
        write_cache: &[u8],
        write_cache_position: usize,
        length: usize,
        file_write_position: i64,
    );

    /// 对应 `flushed()`。
    fn flushed(&self);
}

#[derive(Clone)]
struct WriteCacheEntry {
    flusher: Arc<dyn FileBytesCacheFlusher>,
    write_cache_position: usize,
    file_write_position: i64,
    size: usize,
    /// `Some(buffer)` 对应 `WriteThroughEntry`：入队时复制 `readBuffer[0..length]`。
    write_through: Option<Vec<u8>>,
}

struct Inner {
    write_cache: Vec<u8>,
    write_cache_position: usize,
    last_write_cache_flush: i64,
    write_cache_entries: Vec<WriteCacheEntry>,
    flush_timeout: i64,
}

struct FlushBatch {
    write_cache: Vec<u8>,
    entries: Vec<WriteCacheEntry>,
}

/// 对应 `FileBytesCache`。
pub struct FileBytesCache {
    inner: Mutex<Inner>,
}

impl FileBytesCache {
    /// 对应 `FileBytesCache(int writeCacheSize, int flushTimeout)`。
    pub fn new(write_cache_size: usize, flush_timeout: i64) -> Self {
        Self {
            inner: Mutex::new(Inner {
                write_cache: vec![0; write_cache_size],
                write_cache_position: 0,
                last_write_cache_flush: -1,
                write_cache_entries: Vec::new(),
                flush_timeout,
            }),
        }
    }

    /// 对应 `write(flusher, fileWritePosition, readBuffer, length)`。
    pub fn write(
        &self,
        flusher: &Arc<dyn FileBytesCacheFlusher>,
        file_write_position: i64,
        read_buffer: &[u8],
        length: usize,
    ) {
        self.write_at(
            flusher,
            file_write_position,
            read_buffer,
            length,
            current_time_millis(),
        );
    }

    /// 测试/确定性调用版：`now_ms` 对应 `System.currentTimeMillis()`。
    pub fn write_at(
        &self,
        flusher: &Arc<dyn FileBytesCacheFlusher>,
        file_write_position: i64,
        read_buffer: &[u8],
        length: usize,
        now_ms: i64,
    ) {
        let mut flush_batch: Option<FlushBatch> = None;
        let mut direct_write = false;
        {
            let mut inner = self.inner.lock().unwrap();
            let write_cache_remaining = inner.write_cache.len() - inner.write_cache_position;
            let expired = inner.last_write_cache_flush > 0 && now_ms > inner.last_write_cache_flush;
            if length > write_cache_remaining || expired {
                if inner.contains(flusher) || expired {
                    let write_through = WriteCacheEntry {
                        flusher: Arc::clone(flusher),
                        write_cache_position: 0,
                        file_write_position,
                        size: length,
                        write_through: Some(read_buffer[..length].to_vec()),
                    };
                    inner.write_cache_entries.push(write_through);
                    flush_batch = Some(inner.prepare_flush());
                } else {
                    direct_write = true;
                }
            } else {
                let can_merge = inner
                    .write_cache_entries
                    .last()
                    .map(|entry| {
                        Arc::ptr_eq(&entry.flusher, flusher)
                            && entry.file_write_position + entry.size as i64 == file_write_position
                    })
                    .unwrap_or(false);
                let (entry_index, mut entry) = if can_merge {
                    let index = inner.write_cache_entries.len() - 1;
                    (index, inner.write_cache_entries[index].clone())
                } else {
                    (
                        usize::MAX,
                        WriteCacheEntry {
                            flusher: Arc::clone(flusher),
                            write_cache_position: inner.write_cache_position,
                            file_write_position,
                            size: 0,
                            write_through: None,
                        },
                    )
                };
                let cache_position = inner.write_cache_position;
                inner.write_cache[cache_position..cache_position + length]
                    .copy_from_slice(&read_buffer[..length]);
                inner.write_cache_position += length;
                entry.size += length;
                if entry_index == usize::MAX {
                    inner.write_cache_entries.push(entry);
                } else {
                    inner.write_cache_entries[entry_index] = entry;
                }
                if inner.last_write_cache_flush < 0 {
                    inner.last_write_cache_flush = now_ms + inner.flush_timeout;
                }
            }
        }

        if direct_write {
            // 上游 catch(Throwable) 后仅记日志，不影响调用方。
            let _ = catch_unwind(AssertUnwindSafe(|| {
                flusher.flush(read_buffer, 0, length, file_write_position);
                flusher.flushed();
            }));
        } else if let Some(batch) = flush_batch {
            self.flush_batch(batch);
        }
    }

    /// 对应 `flushIfContains(flusher)`：只有缓存中存在该 flusher 的条目时才 flush。
    pub fn flush_if_contains(&self, flusher: &Arc<dyn FileBytesCacheFlusher>) {
        let mut flush_batch = None;
        {
            let mut inner = self.inner.lock().unwrap();
            if inner.contains(flusher) {
                flush_batch = Some(inner.prepare_flush());
            }
        }
        if let Some(batch) = flush_batch {
            self.flush_batch(batch);
        }
    }

    /// 对应 `execute(Runnable task)`：在 Java 中 `synchronized` 执行；Rust 中顺序执行任务。
    pub fn execute<F: FnOnce()>(&self, task: F) {
        task();
    }

    /// 对应 `flush()`：先清空位置/超时标记与条目表，再按 flusher 分组并按文件偏移排序回写。
    pub fn flush(&self) {
        let batch = {
            let mut inner = self.inner.lock().unwrap();
            inner.prepare_flush()
        };
        self.flush_batch(batch);
    }

    fn flush_batch(&self, batch: FlushBatch) {
        // Java 用 HashMap 按 flusher 引用分组，顺序未定义；Rust 以首次出现顺序分组。
        let mut groups: Vec<(Arc<dyn FileBytesCacheFlusher>, Vec<WriteCacheEntry>)> = Vec::new();
        for entry in batch.entries {
            if let Some((_, entries)) = groups
                .iter_mut()
                .find(|(flusher, _)| Arc::ptr_eq(flusher, &entry.flusher))
            {
                entries.push(entry);
            } else {
                groups.push((Arc::clone(&entry.flusher), vec![entry]));
            }
        }
        for (flusher, mut entries) in groups {
            entries.sort_by(|left, right| left.file_write_position.cmp(&right.file_write_position));
            // 上游每个 flusher 的整组 flush+flushed 在同一个 try 内，异常后继续下一个 flusher。
            let _ = catch_unwind(AssertUnwindSafe(|| {
                for entry in &entries {
                    if let Some(buffer) = &entry.write_through {
                        flusher.flush(
                            buffer,
                            entry.write_cache_position,
                            entry.size,
                            entry.file_write_position,
                        );
                    } else {
                        flusher.flush(
                            &batch.write_cache,
                            entry.write_cache_position,
                            entry.size,
                            entry.file_write_position,
                        );
                    }
                }
                flusher.flushed();
            }));
        }
    }
}

impl Inner {
    fn contains(&self, flusher: &Arc<dyn FileBytesCacheFlusher>) -> bool {
        self.write_cache_entries
            .iter()
            .any(|entry| Arc::ptr_eq(&entry.flusher, flusher))
    }

    fn prepare_flush(&mut self) -> FlushBatch {
        self.last_write_cache_flush = -1;
        self.write_cache_position = 0;
        let entries = std::mem::take(&mut self.write_cache_entries);
        FlushBatch {
            write_cache: self.write_cache.clone(),
            entries,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[derive(Clone)]
    struct RecordingFlusher {
        id: &'static str,
        events: Arc<Mutex<Vec<String>>>,
    }

    impl RecordingFlusher {
        fn new(
            id: &'static str,
            events: &Arc<Mutex<Vec<String>>>,
        ) -> Arc<dyn FileBytesCacheFlusher> {
            Arc::new(Self {
                id,
                events: Arc::clone(events),
            })
        }
    }

    impl FileBytesCacheFlusher for RecordingFlusher {
        fn flush(
            &self,
            write_cache: &[u8],
            write_cache_position: usize,
            length: usize,
            file_write_position: i64,
        ) {
            let data = &write_cache[write_cache_position..write_cache_position + length];
            self.events.lock().unwrap().push(format!(
                "{}:flush:{}:{}:{}:{}",
                self.id,
                file_write_position,
                length,
                write_cache_position,
                String::from_utf8_lossy(data)
            ));
        }

        fn flushed(&self) {
            self.events
                .lock()
                .unwrap()
                .push(format!("{}:flushed", self.id));
        }
    }

    #[test]
    fn file_bytes_cache_merges_adjacent_and_flushes_sorted_by_file_position() {
        let events = Arc::new(Mutex::new(Vec::new()));
        let a = RecordingFlusher::new("a", &events);
        let b = RecordingFlusher::new("b", &events);
        let cache = FileBytesCache::new(16, 1_000);

        cache.write_at(&a, 0, b"hello", 5, 100);
        cache.write_at(&a, 5, b"world", 5, 100);
        cache.write_at(&b, 10, b"BB", 2, 100);
        cache.write_at(&a, 100, b"zz", 2, 100);
        assert!(events.lock().unwrap().is_empty());

        cache.flush();
        assert_eq!(
            *events.lock().unwrap(),
            vec![
                "a:flush:0:10:0:helloworld".to_string(),
                "a:flush:100:2:12:zz".to_string(),
                "a:flushed".to_string(),
                "b:flush:10:2:10:BB".to_string(),
                "b:flushed".to_string(),
            ]
        );

        // flush 清空缓存位置与条目，后续写入从 0 重新开始。
        events.lock().unwrap().clear();
        cache.write_at(&b, 20, b"ok", 2, 200);
        cache.flush();
        assert_eq!(
            *events.lock().unwrap(),
            vec!["b:flush:20:2:0:ok".to_string(), "b:flushed".to_string()]
        );
    }

    #[test]
    fn file_bytes_cache_timeout_uses_write_through_and_direct_fallback() {
        let events = Arc::new(Mutex::new(Vec::new()));
        let a = RecordingFlusher::new("a", &events);
        let b = RecordingFlusher::new("b", &events);

        // 超时（now > 100 + 100 = 200）时，即使新写入仍能放进缓存，也走写穿并 flush 已有条目。
        let cache = FileBytesCache::new(8, 100);
        cache.write_at(&a, 0, b"1234", 4, 100);
        cache.write_at(&a, 4, b"5678", 4, 150);
        cache.write_at(&a, 8, b"WXYZ", 4, 201);
        assert_eq!(
            *events.lock().unwrap(),
            vec![
                "a:flush:0:8:0:12345678".to_string(),
                "a:flush:8:4:0:WXYZ".to_string(),
                "a:flushed".to_string(),
            ]
        );

        // 新 flusher 且未超时、空间不足 -> 直接 flush 原始 readBuffer，不进入缓存。
        events.lock().unwrap().clear();
        let cache2 = FileBytesCache::new(4, 1_000);
        cache2.write_at(&a, 0, b"ab", 2, 100);
        cache2.write_at(&b, 50, b"XYZ", 3, 150);
        assert_eq!(
            *events.lock().unwrap(),
            vec!["b:flush:50:3:0:XYZ".to_string(), "b:flushed".to_string()]
        );
        cache2.flush();
        assert_eq!(
            *events.lock().unwrap(),
            vec![
                "b:flush:50:3:0:XYZ".to_string(),
                "b:flushed".to_string(),
                "a:flush:0:2:0:ab".to_string(),
                "a:flushed".to_string(),
            ]
        );
    }

    #[test]
    fn file_bytes_cache_flush_if_contains_and_execute_match_upstream() {
        let events = Arc::new(Mutex::new(Vec::new()));
        let a = RecordingFlusher::new("a", &events);
        let b = RecordingFlusher::new("b", &events);
        let cache = FileBytesCache::new(8, 1_000);

        cache.write_at(&a, 0, b"abc", 3, 100);
        cache.flush_if_contains(&b);
        assert!(!events
            .lock()
            .unwrap()
            .iter()
            .any(|event| event.starts_with("b:")));
        assert!(events.lock().unwrap().is_empty());

        cache.flush_if_contains(&a);
        assert_eq!(
            *events.lock().unwrap(),
            vec!["a:flush:0:3:0:abc".to_string(), "a:flushed".to_string()]
        );

        events.lock().unwrap().clear();
        cache.flush_if_contains(&a);
        assert!(events.lock().unwrap().is_empty());

        let flag = Arc::new(Mutex::new(false));
        let flag_clone = Arc::clone(&flag);
        cache.execute(move || {
            *flag_clone.lock().unwrap() = true;
        });
        assert!(*flag.lock().unwrap());
    }
}
