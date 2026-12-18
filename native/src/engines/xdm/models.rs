//! 上游 `downloaders/web/http/Models.kt` 的逐行移植。
//!
//! Kotlin 的 `AtomicReference`/`ReadWriteLock` 在 Rust 里分别落成 `Mutex` 与
//! `Atomic*`；`fileHandle` 由执行层的共享 `FileDestination` 承担，不在这里
//! 保存平台相关的随机写句柄。

use std::collections::HashMap;
use std::fs::{File, OpenOptions};
use std::io::{self, Seek, SeekFrom, Write};
use std::ops::{Deref, DerefMut};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, TryLockError};

use super::allocation::PartAllocation;
use super::response::HttpResponseReader;

pub type HeaderMap = HashMap<String, String>;

/// 上游 `downloaders/Misc.kt` 的 `AuthInfo`：下载项携带的 HTTP 认证信息。
#[derive(Clone, Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AuthInfo {
    pub user_name: String,
    pub password: Option<String>,
}

/// 分片表。持锁期间会记录线程号；等待超过 2 秒未拿到时打印持锁线程，
/// 便于定位 Rust 版（非重入锁）与上游可重入读写锁的差异。
#[derive(Debug, Default)]
pub struct ChunkTable {
    inner: Mutex<HashMap<i64, Arc<Chunk>>>,
    holder: AtomicU64,
}

fn thread_tag() -> u64 {
    use std::hash::{Hash, Hasher};
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    std::thread::current().id().hash(&mut hasher);
    hasher.finish()
}

impl ChunkTable {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn lock(&self) -> ChunkTableGuard<'_> {
        let me = thread_tag();
        let start = std::time::Instant::now();
        loop {
            match self.inner.try_lock() {
                Ok(guard) => {
                    self.holder.store(me, Ordering::SeqCst);
                    return ChunkTableGuard {
                        inner: guard,
                        holder: &self.holder,
                        me,
                    };
                }
                Err(TryLockError::Poisoned(error)) => {
                    self.holder.store(me, Ordering::SeqCst);
                    return ChunkTableGuard {
                        inner: error.into_inner(),
                        holder: &self.holder,
                        me,
                    };
                }
                Err(TryLockError::WouldBlock) => {
                    if start.elapsed().as_millis() >= 2000 {
                        debug_lock_wait(me, self.holder.load(Ordering::SeqCst));
                    }
                    std::thread::yield_now();
                }
            }
        }
    }
}

/// 只在 debug 构建里提示长时间等锁，用于发现同线程重入（release 构建无输出）。
fn debug_lock_wait(me: u64, holder: u64) {
    #[cfg(debug_assertions)]
    eprintln!("[chunk-table] thread {me} waits for {holder}");
    #[cfg(not(debug_assertions))]
    {
        let _ = (me, holder);
    }
}

pub struct ChunkTableGuard<'a> {
    inner: MutexGuard<'a, HashMap<i64, Arc<Chunk>>>,
    holder: &'a AtomicU64,
    me: u64,
}

impl Deref for ChunkTableGuard<'_> {
    type Target = HashMap<i64, Arc<Chunk>>;
    fn deref(&self) -> &Self::Target {
        &self.inner
    }
}

impl DerefMut for ChunkTableGuard<'_> {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.inner
    }
}

impl Drop for ChunkTableGuard<'_> {
    fn drop(&mut self) {
        if self.holder.load(Ordering::SeqCst) == self.me {
            self.holder.store(0, Ordering::SeqCst);
        }
    }
}

/// 上游 `ChunkConfirmedData`。
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ChunkConfirmedData {
    pub resume_support: bool,
    pub content_length: Option<i64>,
    pub final_url: Option<String>,
    pub content_disposition: Option<String>,
    pub content_type: Option<String>,
    pub last_modified_millis: Option<i64>,
    pub is_redirect: bool,
    pub validator: Option<String>,
}

/// 上游 `ChunkStatus`。
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum ChunkStatus {
    Finished,
    Downloading,
    Failed,
    Cancelled,
    #[default]
    Ready,
    /// 服务器返回 204/205：没有内容可保存，也不算失败。
    Skipped,
}

/// 上游 `ConnectResult`。
pub enum ConnectResult {
    Connected(HttpResponseReader),
    Retry { delay: i64 },
    ServerTrouble { retry_after_ms: Option<i64> },
    InvalidResponse,
    NoResume,
    TlsError,
    LinkExpired,
}

/// 上游 `Refusal`：链接在已下载部分数据后拒绝请求时的处理方式。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Refusal {
    Wait,
    Expired,
}

/// 上游 `CopyResult`。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CopyResult {
    Done,
    Retry,
    Cancel,
    DiskError,
    Eof,
}

/// 上游 `Chunk` 的并发状态。
#[derive(Debug)]
pub struct Chunk {
    pub id: i64,
    pub offset: i64,
    pub length: AtomicI64,
    pub downloaded: AtomicI64,
    pub status: Mutex<ChunkStatus>,
    pub last_take_over: AtomicI64,
    /// 已确认落盘的进度，对应 `.state` 的 `synced`。
    pub synced: AtomicI64,
    /// 该分片当前读取的响应取消标记；未保存。
    pub response_cancel: Arc<AtomicBool>,
    /// 该分片此刻是否持有打开的响应（上游 `response != null`）。
    pub response_active: AtomicBool,
}

impl Chunk {
    pub fn new(id: i64, offset: i64, length: i64) -> Self {
        Self {
            id,
            offset,
            length: AtomicI64::new(length),
            downloaded: AtomicI64::new(0),
            status: Mutex::new(ChunkStatus::Ready),
            last_take_over: AtomicI64::new(0),
            synced: AtomicI64::new(0),
            response_cancel: Arc::new(AtomicBool::new(false)),
            response_active: AtomicBool::new(false),
        }
    }

    pub fn with_downloaded(id: i64, offset: i64, length: i64, downloaded: i64) -> Self {
        let chunk = Self::new(id, offset, length);
        chunk.downloaded.store(downloaded, Ordering::SeqCst);
        chunk.synced.store(downloaded, Ordering::SeqCst);
        chunk
    }

    pub fn length(&self) -> i64 {
        self.length.load(Ordering::SeqCst)
    }

    pub fn downloaded(&self) -> i64 {
        self.downloaded.load(Ordering::SeqCst)
    }

    pub fn status(&self) -> ChunkStatus {
        *self.status.lock().unwrap_or_else(|e| e.into_inner())
    }

    pub fn set_status(&self, status: ChunkStatus) {
        *self.status.lock().unwrap_or_else(|e| e.into_inner()) = status;
    }

    /// 上游 `isAlreadyDone`：长度有效且已下载量达到长度。
    pub fn is_already_done(&self) -> bool {
        let length = self.length();
        length > 0 && self.downloaded() >= length
    }

    pub fn is_finished(&self) -> bool {
        self.status() == ChunkStatus::Finished
    }
}

/// 上游 `HttpTaskContext`。共享写入句柄由执行层持有，这里只保留可序列化状态。
pub struct HttpTaskContext {
    pub id: i64,
    pub chunks: ChunkTable,
    pub init: AtomicBool,
    pub total_size: Mutex<Option<i64>>,
    pub downloaded: AtomicI64,
    pub url: Mutex<String>,
    pub content_type: Mutex<Option<String>>,
    pub headers: Option<HeaderMap>,
    pub cookie: Option<String>,
    pub stop_flag: AtomicBool,
    pub completed: AtomicBool,
    pub temp_file_name: String,
    pub temp_file_created: AtomicBool,
    pub disk_error: AtomicBool,
    pub temp_folder: String,
    pub validator: Mutex<Option<String>>,
    pub no_range_support: AtomicBool,
    pub final_url: Mutex<Option<String>>,
    pub fills_gaps: AtomicBool,
    pub allocation: PartAllocation,
    /// 下载的共享随机写句柄；暂停/失败/完成后永久关闭。
    pub output: Mutex<Option<Arc<Mutex<File>>>>,
    pub output_closed: AtomicBool,
}

impl HttpTaskContext {
    pub fn new(
        id: i64,
        url: impl Into<String>,
        headers: Option<HeaderMap>,
        cookie: Option<String>,
        temp_folder: impl Into<String>,
        temp_file_name: impl Into<String>,
    ) -> Self {
        Self {
            id,
            chunks: ChunkTable::new(),
            init: AtomicBool::new(false),
            total_size: Mutex::new(None),
            downloaded: AtomicI64::new(0),
            url: Mutex::new(url.into()),
            content_type: Mutex::new(None),
            headers,
            cookie,
            stop_flag: AtomicBool::new(false),
            completed: AtomicBool::new(false),
            temp_file_name: temp_file_name.into(),
            temp_file_created: AtomicBool::new(false),
            disk_error: AtomicBool::new(false),
            temp_folder: temp_folder.into(),
            validator: Mutex::new(None),
            no_range_support: AtomicBool::new(false),
            final_url: Mutex::new(None),
            fills_gaps: AtomicBool::new(false),
            allocation: PartAllocation::new(),
            output: Mutex::new(None),
            output_closed: AtomicBool::new(false),
        }
    }

    pub fn part_file(&self) -> PathBuf {
        PathBuf::from(&self.temp_folder).join(&self.temp_file_name)
    }

    pub fn url(&self) -> String {
        self.url.lock().unwrap_or_else(|e| e.into_inner()).clone()
    }

    pub fn total_size(&self) -> Option<i64> {
        *self.total_size.lock().unwrap_or_else(|e| e.into_inner())
    }

    pub fn set_total_size(&self, size: Option<i64>) {
        *self.total_size.lock().unwrap_or_else(|e| e.into_inner()) = size;
    }

    pub fn final_url(&self) -> Option<String> {
        self.final_url
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    pub fn validator(&self) -> Option<String> {
        self.validator
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    /// 上游 `rangeHeaders(bounded)`：带 `If-Range` 的 Range 请求头。
    pub fn range_headers(&self, from: i64, to: Option<i64>) -> HeaderMap {
        let mut headers = self.headers.clone().unwrap_or_default();
        let range = match to {
            Some(to) => format!("bytes={from}-{to}"),
            None => format!("bytes={from}-"),
        };
        headers.insert("Range".into(), range);
        if let Some(validator) = self.validator() {
            headers.insert("If-Range".into(), validator);
        }
        headers
    }

    /// 上游 `HttpTaskContext.output(open)`：惰性打开共享写句柄。
    pub fn output(&self) -> io::Result<Option<Arc<Mutex<File>>>> {
        if self.output_closed.load(Ordering::SeqCst) {
            return Ok(None);
        }
        let mut output = self.output.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(file) = output.as_ref() {
            return Ok(Some(file.clone()));
        }
        let path = self.part_file();
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let file = OpenOptions::new()
            .create(true)
            .read(true)
            .write(true)
            .truncate(false)
            .open(&path)?;
        if let Some(size) = self.total_size() {
            if size > 0 && !self.allocation.is_active() && file.metadata()?.len() == 0 {
                file.set_len(size as u64)?;
            }
        }
        self.temp_file_created.store(true, Ordering::SeqCst);
        let file = Arc::new(Mutex::new(file));
        *output = Some(file.clone());
        Ok(Some(file))
    }

    /// 上游 `closeOutput()`：等待进行中的写入结束后关闭，且不再重开。
    pub fn close_output(&self) {
        self.output_closed.store(true, Ordering::SeqCst);
        let file = self.output.lock().unwrap_or_else(|e| e.into_inner()).take();
        if let Some(file) = file {
            let _ = file.lock().unwrap_or_else(|e| e.into_inner()).flush();
        }
    }

    /// 按绝对偏移写入；`PartAllocation` 填盘期间先等待。
    pub fn write_at(&self, offset: i64, data: &[u8]) -> io::Result<()> {
        self.allocation.wait_writes_allowed(|| {
            self.stop_flag.load(Ordering::SeqCst) || self.completed.load(Ordering::SeqCst)
        })?;
        let Some(file) = self.output()? else {
            return Err(io::Error::new(
                io::ErrorKind::Interrupted,
                "part file output is closed",
            ));
        };
        let mut file = file.lock().unwrap_or_else(|e| e.into_inner());
        file.seek(SeekFrom::Start(offset.max(0) as u64))?;
        file.write_all(data)
    }

    /// 不等待 `PartAllocation` 的写入：填盘线程自己走这条路径（上游取 `Guarded.inner`）。
    pub fn write_at_raw(&self, offset: i64, data: &[u8]) -> io::Result<()> {
        let Some(file) = self.output()? else {
            return Err(io::Error::new(
                io::ErrorKind::Interrupted,
                "part file output is closed",
            ));
        };
        let mut file = file.lock().unwrap_or_else(|e| e.into_inner());
        file.seek(SeekFrom::Start(offset.max(0) as u64))?;
        file.write_all(data)
    }

    pub fn flush_output(&self) -> io::Result<()> {
        let file = self
            .output
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        if let Some(file) = file {
            file.lock().unwrap_or_else(|e| e.into_inner()).flush()?;
        }
        Ok(())
    }

    /// 上游 `piecesMakeUpFile`：已知长度时分片必须从 0 到 size 连续且全部完成。
    pub fn pieces_make_up_file(&self, actual_file_length: i64) -> bool {
        let chunks = self.chunks.lock();
        self.pieces_make_up_file_with(&chunks, actual_file_length)
    }

    /// 上游 `piecesMakeUpFile`，由已持有分片表的调用方使用。
    pub fn pieces_make_up_file_with(
        &self,
        chunks: &HashMap<i64, Arc<Chunk>>,
        actual_file_length: i64,
    ) -> bool {
        let Some(size) = self.total_size() else {
            return true;
        };
        if actual_file_length != size {
            return false;
        }
        let mut sorted: Vec<_> = chunks.values().cloned().collect();
        sorted.sort_by_key(|chunk| chunk.offset);
        let mut next = 0i64;
        for chunk in sorted {
            if chunk.offset != next || chunk.downloaded() < chunk.length() {
                return false;
            }
            next += chunk.length();
        }
        next == size
    }
}

/// 上游 `RequestData`。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RequestData {
    pub url: String,
    pub offset: i64,
    pub downloaded: i64,
    pub length: i64,
    pub first_request: bool,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn chunk_progress_and_completion() {
        let chunk = Chunk::new(1, 100, 50);
        assert!(!chunk.is_already_done());
        chunk.downloaded.store(50, Ordering::SeqCst);
        assert!(chunk.is_already_done());
        chunk.set_status(ChunkStatus::Finished);
        assert!(chunk.is_finished());
    }

    #[test]
    fn context_part_file_and_range_headers() {
        let mut headers = HeaderMap::new();
        headers.insert("X-Test".into(), "1".into());
        let ctx = HttpTaskContext::new(7, "http://x/f", Some(headers), None, "/tmp", "f.part");
        assert_eq!(ctx.part_file(), PathBuf::from("/tmp/f.part"));
        *ctx.validator.lock().unwrap() = Some("Wed, 21 Oct 2015 07:28:00 GMT".into());
        let headers = ctx.range_headers(10, Some(19));
        assert_eq!(headers.get("Range").unwrap(), "bytes=10-19");
        assert_eq!(
            headers.get("If-Range").unwrap(),
            "Wed, 21 Oct 2015 07:28:00 GMT"
        );
        assert_eq!(headers.get("X-Test").unwrap(), "1");
    }

    #[test]
    fn pieces_make_up_file_requires_contiguous_complete_ranges() {
        let ctx = HttpTaskContext::new(1, "http://x", None, None, "/tmp", "a");
        ctx.set_total_size(Some(10));
        let mut chunks = ctx.chunks.lock();
        let first = Chunk::with_downloaded(1, 0, 5, 5);
        first.set_status(ChunkStatus::Finished);
        let second = Chunk::with_downloaded(2, 5, 5, 5);
        second.set_status(ChunkStatus::Finished);
        chunks.insert(1, Arc::new(first));
        chunks.insert(2, Arc::new(second));
        drop(chunks);
        assert!(ctx.pieces_make_up_file(10));
        assert!(!ctx.pieces_make_up_file(9));
        ctx.chunks
            .lock()
            .get(&2)
            .unwrap()
            .downloaded
            .store(4, Ordering::SeqCst);
        assert!(!ctx.pieces_make_up_file(10));
    }
}
