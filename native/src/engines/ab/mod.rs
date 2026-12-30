//! AB Download Manager 的 Rust 逐行移植。
//!
//! 上游：https://github.com/amir1376/ab-download-manager （Apache-2.0）
//! 本模块只覆盖下载器核心（`downloader/core` 的 Kotlin 代码），
//! 保留上游版权并按 AGPL-3.0-or-later 兼容方式并入本项目。
//!
//! 当前批次：HTTP 响应信息、Content-Range 解析、分片模型与安全区分裂。

pub mod client;
pub mod connection;
pub mod default_categories;
pub mod destination;
pub mod download_item;
pub mod download_job;
pub mod http_part_downloader;
pub mod job_runner;
pub mod part;
pub mod part_store;
pub mod queue;
pub mod queue_manager;
pub mod response;
pub mod speed;
pub mod split;

pub use client::ReqwestAbClient;
pub use connection::{
    AbError, Connection, DestWriter, HttpCredentials, HttpDownloaderClient, SpeedLimiter,
};
pub use default_categories::{category_of_file_name, default_categories, Category};
pub use destination::FileDestination;
pub use download_item::{
    DownloadJobStatus, DownloadStatus, HttpCredentialsData, HttpDownloadItem, LENGTH_UNKNOWN,
};
pub use download_job::{
    HttpDownloadJob, JobError, PartSlot, PartStatusAction, RetryDecision, SchedulePlan,
};
pub use http_part_downloader::{HttpPartDownloader, PART_MAX_TRIES, RETRY_DELAY};
pub use job_runner::{AbJobRunner, JobControl, RunReport};
pub use part::{
    DownloadPart, MediaSegment, PartDownloadStatus, PartSplitSupport, Parts, RangedPart,
    SAFE_ZONE_SIZE,
};
pub use part_store::PartListFileStorage;
pub use queue::{
    current_local_time_snapshot, DownloadQueue, LocalTimeSnapshot, ManualDownloadQueue,
    QueueControl, QueueEvent, QueueModel, QueueRuntime, RuntimeTick, ScheduleTimes, ShakeResult,
    SCHEDULE_REARM_DELAY_MS, SHAKE_DEBOUNCE_MS,
};
pub use queue_manager::{
    FileQueueDatabase, MemoryQueueDatabase, QueueDatabase, QueueManager, DEFAULT_QUEUE_ID,
    DEFAULT_QUEUE_NAME, RESERVED_UNTIL_QUEUE_ID,
};
pub use response::{ContentRangeValue, HttpResponseInfo};
pub use speed::AbSpeedLimiter;
pub use split::split_to_range;
