//! 上游 `downloaders/web/http/TailRacer.kt` 的逐行移植。
//!
//! 尾块抢占：对一个已经小到不能拆分的分片，再开一条连接把它剩下的字节整段读进内存；
//! 分片自己的连接继续跑，谁先拿到谁赢。抢占者从不直接写分片文件，只有在分片仍需要
//! 这些字节时才在下载的锁下由 `commit` 写入。

use std::io::Read;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use super::models::{ChunkStatus, HttpTaskContext};
use super::response::HttpResponseReader;
use super::retriever::XdmHttpClient;

/// 上游 `THREAD_PREFIX`。
pub const THREAD_PREFIX: &str = "xdm-tail-race-";
/// 上游 `SLEEP_STEP_MS`。
pub const SLEEP_STEP_MS: i64 = 100;

/// 提交结果：只有分片仍需要这些字节才写入。
pub type CommitFn = dyn Fn(i64, i64, Vec<u8>) -> bool + Send + Sync;

/// 线程结束时回调一次。
pub type ExitFn = dyn Fn() + Send + Sync;

fn now_millis() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

/// 上游 `TailRacer`。
pub struct TailRacer {
    pub chunk_id: i64,
    context: Arc<HttpTaskContext>,
    client: Arc<dyn XdmHttpClient>,
    grace_ms: i64,
    commit: Arc<CommitFn>,
    on_exit: Arc<ExitFn>,
    cancelled: AtomicBool,
}

impl TailRacer {
    pub fn new(
        chunk_id: i64,
        context: Arc<HttpTaskContext>,
        client: Arc<dyn XdmHttpClient>,
        grace_ms: i64,
        commit: Arc<CommitFn>,
        on_exit: Arc<ExitFn>,
    ) -> Self {
        Self {
            chunk_id,
            context,
            client,
            grace_ms,
            commit,
            on_exit,
            cancelled: AtomicBool::new(false),
        }
    }

    /// 上游 `start()`：起线程跑抢占；起不来就当作已结束。
    pub fn start(self: Arc<Self>) {
        let racer = self.clone();
        match std::thread::Builder::new()
            .name(format!("{THREAD_PREFIX}{}", self.chunk_id))
            .spawn(move || racer.run())
        {
            Ok(_) => {}
            Err(_) => (self.on_exit)(),
        }
    }

    /// 上游 `cancel()`：从任意线程停止抢占。读取循环每轮都查这个标记，
    /// 读到即返回并丢弃响应（等价上游取消响应、打断阻塞的读取）。
    pub fn cancel(&self) {
        self.cancelled.store(true, Ordering::SeqCst);
    }

    fn run(&self) {
        self.race();
        (self.on_exit)();
    }

    fn race(&self) {
        // 分片很可能自己就完成了：先给它一点时间再另开连接。
        if !self.sleep_unless_cancelled(self.grace_ms) {
            return;
        }
        let (start, end) = {
            let chunks = self.context.chunks.lock();
            match chunks.get(&self.chunk_id) {
                Some(chunk) => (
                    chunk.offset + chunk.downloaded(),
                    chunk.offset + chunk.length(),
                ),
                None => return,
            }
        };
        let len = end - start;
        if !(1..=super::RACE_MAX_BYTES).contains(&len) {
            return;
        }
        let url = self
            .context
            .final_url()
            .unwrap_or_else(|| self.context.url());
        let headers = self.context.range_headers(start, Some(end - 1));
        let response = self.client.get_response(
            &url,
            Some(&headers),
            self.context.cookie.as_deref(),
            start,
            Some(end - 1),
        );
        let mut response = match response {
            Ok(response) => response,
            Err(_) => return,
        };
        let _flag = self.context_chunk_cancel_flag();
        if self.is_cancelled() {
            return;
        }
        if response.meta.status_code != 206 || response.meta.content_length != Some(len) {
            return;
        }
        let mut buffer = vec![0u8; len as usize];
        let mut read = 0usize;
        while read < buffer.len() {
            match response.read_some(&mut buffer[read..]) {
                Ok(0) => return,
                Ok(n) => {
                    if self.is_cancelled() {
                        return;
                    }
                    read += n;
                }
                Err(_) => return,
            }
        }
        let _ = (self.commit)(start, end, buffer);
    }

    /// 分片的响应取消标记；抢占者用它打断分片自己的读取。
    fn context_chunk_cancel_flag(&self) -> Arc<AtomicBool> {
        let chunks = self.context.chunks.lock();
        chunks
            .get(&self.chunk_id)
            .map(|chunk| chunk.response_cancel.clone())
            .unwrap_or_else(|| Arc::new(AtomicBool::new(false)))
    }

    /// 抢占结束的判定：被取消、下载停止、分片完成或消失。
    fn is_cancelled(&self) -> bool {
        if self.cancelled.load(Ordering::SeqCst)
            || self.context.stop_flag.load(Ordering::SeqCst)
            || self.context.completed.load(Ordering::SeqCst)
        {
            return true;
        }
        let chunks = self.context.chunks.lock();
        match chunks.get(&self.chunk_id) {
            None => true,
            Some(chunk) => matches!(
                chunk.status(),
                ChunkStatus::Finished | ChunkStatus::Cancelled
            ),
        }
    }

    /// 上游 `sleepUnlessCancelled`：被取消时返回 false。
    fn sleep_unless_cancelled(&self, millis: i64) -> bool {
        let deadline = now_millis() + millis;
        while !self.is_cancelled() {
            let left = deadline - now_millis();
            if left <= 0 {
                return true;
            }
            std::thread::sleep(Duration::from_millis(left.min(SLEEP_STEP_MS) as u64));
        }
        false
    }
}
