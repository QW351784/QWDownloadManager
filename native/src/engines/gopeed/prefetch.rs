//! Gopeed Resolve 阶段的异步预取，对应上游 `Fetcher.asyncPrefetch` /
//! `stopPrefetchAndCopyData`（`internal/protocol/http/fetcher.go`）。
//!
//! 上游在 Resolve 拿到响应头后就把响应体交给后台 goroutine 写临时文件，
//! Start 时停止预取、把已下字节拷进目标文件，再从该偏移继续 Range 连接。
//! 这样既避免重新请求前缀（一次性 URL 只能取一次响应体），也省掉一次往返。
//!
//! 上游：https://github.com/GopeedLab/gopeed（GPL-3.0），保留上游版权。

use std::fs::{File, OpenOptions};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;

use crate::engines::gopeed::response::HttpResponse;

use crate::engines::gopeed::fetcher::{CONN_READ_BUFFER_SIZE, READ_TIMEOUT};
use crate::engines::timeout_reader::TimeoutReader;

static PREFETCH_SEQ: AtomicUsize = AtomicUsize::new(0);

/// 后台预取句柄：持有临时文件、已下字节数与停止信号。
pub struct Prefetch {
    path: PathBuf,
    size: Arc<AtomicI64>,
    stop: Arc<AtomicBool>,
    error: Arc<Mutex<Option<String>>>,
    done: Arc<AtomicBool>,
    handle: Option<JoinHandle<()>>,
}

impl Prefetch {
    /// 起一条后台线程读响应体。创建临时文件失败时把响应体原样退回，
    /// 调用方仍可走普通下载路径（对应上游 `prefetchErr` 的降级）。
    pub fn try_start(response: HttpResponse) -> Result<Self, (String, HttpResponse)> {
        let path = std::env::temp_dir().join(format!(
            "gopeed-prefetch-{}-{}",
            std::process::id(),
            PREFETCH_SEQ.fetch_add(1, Ordering::SeqCst)
        ));
        let mut file = match File::create(&path) {
            Ok(file) => file,
            Err(error) => {
                return Err((format!("create prefetch file: {error}"), response));
            }
        };
        let size = Arc::new(AtomicI64::new(0));
        let stop = Arc::new(AtomicBool::new(false));
        let error_slot = Arc::new(Mutex::new(None::<String>));
        let done = Arc::new(AtomicBool::new(false));

        let thread_size = size.clone();
        let thread_stop = stop.clone();
        let thread_error = error_slot.clone();
        let thread_done = done.clone();
        let handle = std::thread::spawn(move || {
            let mut buffer = vec![0u8; CONN_READ_BUFFER_SIZE];
            let mut reader = TimeoutReader::new(response, READ_TIMEOUT);
            loop {
                if thread_stop.load(Ordering::SeqCst) {
                    break;
                }
                match reader.read(&mut buffer) {
                    Ok(0) => break,
                    Ok(read) => {
                        if let Err(error) = file.write_all(&buffer[..read]) {
                            *thread_error.lock().unwrap() = Some(error.to_string());
                            break;
                        }
                        thread_size.fetch_add(read as i64, Ordering::SeqCst);
                    }
                    Err(error) => {
                        *thread_error.lock().unwrap() = Some(error.to_string());
                        break;
                    }
                }
            }
            let _ = file.flush();
            thread_done.store(true, Ordering::SeqCst);
        });

        Ok(Self {
            path,
            size,
            stop,
            error: error_slot,
            done,
            handle: Some(handle),
        })
    }

    /// 已写入临时文件的字节数，供调用方观察预取进度。
    pub fn prefetched(&self) -> i64 {
        self.size.load(Ordering::SeqCst)
    }

    /// 预取线程是否已经结束（读完整份响应、出错或被停止）。
    pub fn is_done(&self) -> bool {
        self.done.load(Ordering::SeqCst)
    }

    /// 预取线程是否因读取/写入错误提前退出。
    pub fn has_error(&self) -> bool {
        self.error.lock().unwrap().is_some()
    }

    fn stop_and_join(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }

    /// 上游 `stopPrefetchAndCopyData`：停止预取，把临时文件里的字节拷到目标
    /// 文件开头，返回可复用的前缀长度。预取出错则整段丢弃，退回全量请求。
    pub fn finish(mut self, target: &Path) -> Result<i64, String> {
        self.stop_and_join();
        if self.error.lock().unwrap().is_some() {
            let _ = std::fs::remove_file(&self.path);
            return Ok(0);
        }
        let prefetched = self.size.load(Ordering::SeqCst);
        if prefetched <= 0 {
            let _ = std::fs::remove_file(&self.path);
            return Ok(0);
        }
        if let Some(parent) = target.parent() {
            if !parent.as_os_str().is_empty() {
                std::fs::create_dir_all(parent)
                    .map_err(|error| format!("create target dir: {error}"))?;
            }
        }
        let mut source =
            File::open(&self.path).map_err(|error| format!("open prefetch file: {error}"))?;
        let mut destination = OpenOptions::new()
            .create(true)
            .write(true)
            .truncate(true)
            .open(target)
            .map_err(|error| format!("open target file: {error}"))?;
        // 上游 copyPrefetchData：必须精确复制 prefetched 字节；读错误、提前 EOF、
        // 短写或无进展都要中止，不能悄悄把不完整前缀当作已落盘数据。
        let mut buffer = vec![0u8; 32 * 1024];
        let mut copied = 0i64;
        while copied < prefetched {
            let remaining = (prefetched - copied) as usize;
            let want = remaining.min(buffer.len());
            let read = source
                .read(&mut buffer[..want])
                .map_err(|error| format!("read prefetch data: {error}"))?;
            if read == 0 {
                return Err(format!(
                    "read prefetch data: unexpected EOF after {copied} of {prefetched} bytes"
                ));
            }
            destination
                .write_all(&buffer[..read])
                .map_err(|error| format!("write target file: {error}"))?;
            copied += read as i64;
        }
        destination
            .flush()
            .map_err(|error| format!("flush target file: {error}"))?;
        let _ = std::fs::remove_file(&self.path);
        Ok(copied)
    }
}

impl Drop for Prefetch {
    fn drop(&mut self) {
        self.stop_and_join();
        let _ = std::fs::remove_file(&self.path);
    }
}
