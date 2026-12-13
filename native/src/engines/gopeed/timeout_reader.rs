//! 上游 `timeout_reader.go` 的逐行移植。
//!
//! `TimeoutReader` 在一次 `Read` 没有进展超过 `timeout` 时判定超时。
//! 计时器只在 `Read` 内部计时，调用方两次读取之间的空闲不计入。
//! 超时后本次及后续 `Read` 都返回 `TimedOut`，与上游 `context.DeadlineExceeded` 对应。
//!
//! 与上游的差异：Go 版通过 `cancel` 取消所属 HTTP 请求来打断阻塞的 `Read`；
//! reqwest 阻塞版无法从外部取消正在进行的读，因此这里只能等底层 `Read`
//! 返回后再报超时（等价于上游 `cancel == nil` 的降级路径）。可选的
//! `cancel` 标志只用于通知上层循环尽快停止。

use std::io::{self, Read};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

/// 单次读无进展超时后返回的错误文案。
pub const READ_TIMEOUT_MESSAGE: &str = "read timeout";

/// 包装一个 `Read`，对单次读取计时。
pub struct TimeoutReader<R> {
    reader: R,
    timeout: Duration,
    cancel: Option<Arc<AtomicBool>>,
    timed_out: bool,
}

impl<R: Read> TimeoutReader<R> {
    /// 不带取消标志。超时只能在底层 `Read` 返回后上报。
    pub fn new(reader: R, timeout: Duration) -> Self {
        Self {
            reader,
            timeout,
            cancel: None,
            timed_out: false,
        }
    }

    /// 带取消标志；超时时置位，供上层循环尽快退出。
    pub fn with_cancel(reader: R, timeout: Duration, cancel: Arc<AtomicBool>) -> Self {
        Self {
            reader,
            timeout,
            cancel: Some(cancel),
            timed_out: false,
        }
    }

    /// 是否已经发生过读超时。
    pub fn timed_out(&self) -> bool {
        self.timed_out
    }
}

impl<R: Read> Read for TimeoutReader<R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if self.timed_out {
            return Err(timeout_error());
        }
        let started = Instant::now();
        let result = self.reader.read(buf);
        if started.elapsed() > self.timeout {
            self.timed_out = true;
            if let Some(cancel) = &self.cancel {
                cancel.store(true, Ordering::SeqCst);
            }
            return Err(timeout_error());
        }
        result
    }
}

fn timeout_error() -> io::Error {
    io::Error::new(io::ErrorKind::TimedOut, READ_TIMEOUT_MESSAGE)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;
    use std::thread;
    use std::time::Duration;

    struct SlowReader {
        delay: Duration,
        data: Vec<u8>,
    }

    impl Read for SlowReader {
        fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
            thread::sleep(self.delay);
            let count = self.data.len().min(buf.len());
            buf[..count].copy_from_slice(&self.data[..count]);
            self.data.drain(..count);
            Ok(count)
        }
    }

    #[test]
    fn passes_through_fast_reads() {
        let mut reader = TimeoutReader::new(Cursor::new(b"hello".to_vec()), Duration::from_secs(1));
        let mut buffer = [0u8; 5];
        let read = reader.read(&mut buffer).unwrap();
        assert_eq!(read, 5);
        assert_eq!(&buffer, b"hello");
        assert!(!reader.timed_out());
    }

    #[test]
    fn reports_timeout_and_sticks_after_slow_read() {
        let slow = SlowReader {
            delay: Duration::from_millis(150),
            data: b"slow".to_vec(),
        };
        let mut reader = TimeoutReader::new(slow, Duration::from_millis(20));
        let mut buffer = [0u8; 8];
        let error = reader.read(&mut buffer).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::TimedOut);
        assert!(reader.timed_out());
        let error = reader.read(&mut buffer).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::TimedOut);
    }

    #[test]
    fn idle_between_reads_is_not_counted() {
        let mut reader =
            TimeoutReader::new(Cursor::new(b"abcdef".to_vec()), Duration::from_millis(50));
        let mut buffer = [0u8; 3];
        assert_eq!(reader.read(&mut buffer).unwrap(), 3);
        thread::sleep(Duration::from_millis(120));
        assert_eq!(reader.read(&mut buffer).unwrap(), 3);
        assert!(!reader.timed_out());
    }

    #[test]
    fn timeout_sets_cancel_flag() {
        let cancel = Arc::new(AtomicBool::new(false));
        let slow = SlowReader {
            delay: Duration::from_millis(150),
            data: b"x".to_vec(),
        };
        let mut reader =
            TimeoutReader::with_cancel(slow, Duration::from_millis(20), cancel.clone());
        let mut buffer = [0u8; 4];
        assert!(reader.read(&mut buffer).is_err());
        assert!(cancel.load(Ordering::SeqCst));
    }
}
