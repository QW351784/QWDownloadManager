//! 上游 `connection/Connection.kt` / `connection/HttpDownloaderClient.kt` /
//! `connection/response/HttpResponseInfo.kt` 的客户端抽象与连接模型。
//!
//! Kotlin 的 `Source` 在这里落成 `Box<dyn Read + Send>`，`DestWriter` 落成
//! 一个只负责顺序写入的 trait；限速器按上游 `SpeedLimiter.source(acc)` 的
//! 包装顺序串联。

use std::fmt;
use std::io::{self, Read};
use std::sync::Arc;

use super::response::HttpResponseInfo;

/// 下载器核心错误。文案尽量与上游异常语义对应。
#[derive(Debug)]
pub enum AbError {
    Cancelled,
    Io(io::Error),
    UnexpectedStatus {
        status: i32,
        message: String,
    },
    ServerPartMismatch {
        start: i64,
        end: Option<i64>,
        expected_length: Option<i64>,
        actual_length: Option<i64>,
    },
    TooManyErrors {
        tries: u32,
        last: Option<String>,
    },
    /// 可重试的网络/读取错误（连不上、连接中断等）。
    Network(String),
    Critical(String),
}

impl fmt::Display for AbError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Cancelled => write!(f, "cancelled"),
            Self::Io(error) => write!(f, "{error}"),
            Self::UnexpectedStatus { status, message } => {
                write!(f, "unexpected response status {status}: {message}")
            }
            Self::ServerPartMismatch {
                start,
                end,
                expected_length,
                actual_length,
            } => write!(
                f,
                "server part is not the same as we expect: start={start}, end={end:?}, expected={expected_length:?}, actual={actual_length:?}"
            ),
            Self::TooManyErrors { tries, last } => {
                write!(f, "too many errors after {tries} tries: {last:?}")
            }
            Self::Network(message) => write!(f, "{message}"),
            Self::Critical(message) => write!(f, "{message}"),
        }
    }
}

impl std::error::Error for AbError {}

impl From<io::Error> for AbError {
    fn from(error: io::Error) -> Self {
        Self::Io(error)
    }
}

/// 上游 `IHttpDownloadCredentials` 的只读视图。
pub trait HttpCredentials: Send + Sync {
    fn link(&self) -> &str;
    fn headers(&self) -> Option<&std::collections::HashMap<String, String>>;
    fn username(&self) -> Option<&str>;
    fn password(&self) -> Option<&str>;
    fn download_page(&self) -> Option<&str>;
    fn user_agent(&self) -> Option<&str>;
}

/// 上游 `DestWriter`：分片按顺序写入目标文件。
pub trait DestWriter {
    fn write(&mut self, data: &[u8]) -> io::Result<()>;
    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

/// 上游 `SpeedLimiter.source(acc)`：把一个读取源再包一层。
pub trait SpeedLimiter: Send + Sync {
    fn wrap(&self, source: Box<dyn Read + Send>) -> Box<dyn Read + Send>;
}

/// 上游 `Connection<TResponseInfo>`。
pub struct Connection {
    pub source: Box<dyn Read + Send>,
    pub content_length: i64,
    pub response_info: HttpResponseInfo,
}

impl Connection {
    pub fn close(self) {
        drop(self);
    }

    /// 上游 `expectSuccess()`：非 2xx 抛出带状态码的异常。
    pub fn expect_success(&self) -> Result<(), AbError> {
        if (200..=299).contains(&self.response_info.status_code) {
            Ok(())
        } else {
            Err(AbError::UnexpectedStatus {
                status: self.response_info.status_code,
                message: self.response_info.message.clone(),
            })
        }
    }
}

/// 上游 `HttpDownloaderClient.connect(credentials, from, to)`。
pub trait HttpDownloaderClient: Send + Sync {
    /// 上游 `test(credentials)`：先 HEAD 0-255 探测，失败再退全量 HEAD。
    fn probe(&self, _credentials: &dyn HttpCredentials) -> Result<HttpResponseInfo, AbError> {
        Err(AbError::Critical("probe is not supported".into()))
    }

    fn connect(
        &self,
        credentials: &dyn HttpCredentials,
        from: i64,
        to: Option<i64>,
    ) -> Result<Connection, AbError>;
}

/// 按上游 `speedLimiters.fold` 的顺序包装读取源。
pub fn apply_speed_limiters(
    source: Box<dyn Read + Send>,
    limiters: &[Arc<dyn SpeedLimiter>],
) -> Box<dyn Read + Send> {
    limiters
        .iter()
        .fold(source, |acc, limiter| limiter.wrap(acc))
}
