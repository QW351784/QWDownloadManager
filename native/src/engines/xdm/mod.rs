//! XDM 9.0.12 的 Rust 逐行移植。
//!
//! 上游：https://github.com/subhra74/xdm （GPL-3.0-or-later，附 XDM 官方商店
//! 构建例外）；本项目按 AGPL-3.0-or-later 兼容方式并入，保留上游版权。
//!
//! 当前批次：HTTP 模型、响应读取句柄、FAT32/exFAT 预分配。

pub mod allocation;
pub mod client;
pub mod models;
pub mod response;
pub mod retriever;
pub mod retry;

pub use allocation::PartAllocation;
pub use client::ReqwestXdmClient;
pub use models::{
    Chunk, ChunkConfirmedData, ChunkStatus, ConnectResult, CopyResult, HeaderMap, HttpTaskContext,
    Refusal, RequestData,
};
pub use response::{HttpResponseMeta, HttpResponseReader};
pub use retriever::{
    ChunkController, HttpChunkRetriever, RetrieverConfig, XdmClientError, XdmHttpClient,
};
pub use retry::{
    classify, is_link_expired_status, retry_after_ms, DownloadClock, DownloadError, PartRetry,
    RetryDecision, RetryTimings, Trouble,
};
