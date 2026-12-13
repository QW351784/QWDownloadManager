//! AB Download Manager 的 Rust 逐行移植。
//!
//! 上游：https://github.com/amir1376/ab-download-manager （Apache-2.0）
//! 本模块只覆盖下载器核心（`downloader/core` 的 Kotlin 代码），
//! 保留上游版权并按 AGPL-3.0-or-later 兼容方式并入本项目。
//!
//! 当前批次：HTTP 响应信息、Content-Range 解析、分片模型与安全区分裂。

pub mod connection;
pub mod http_part_downloader;
pub mod part;
pub mod response;

pub use connection::{
    AbError, Connection, DestWriter, HttpCredentials, HttpDownloaderClient, SpeedLimiter,
};
pub use http_part_downloader::{HttpPartDownloader, PART_MAX_TRIES, RETRY_DELAY};
pub use part::{
    DownloadPart, MediaSegment, PartDownloadStatus, PartSplitSupport, Parts, RangedPart,
    SAFE_ZONE_SIZE,
};
pub use response::{ContentRangeValue, HttpResponseInfo};
