//! Gopeed 的 Rust 逐行移植。
//!
//! 上游：https://github.com/GopeedLab/gopeed
//! 许可证：GPL-3.0；本模块按 GPL/AGPL 兼容方式移植，保留上游版权。
//! 当前批次：HTTP 配置、校验和选项、If-Range 校验器、解析阶段与响应头解析；
//! Start 顺序流、Range 分段、慢启动扩连与单流降级已接入。

pub mod base;
pub mod fetcher;
pub mod helper;
pub mod http;
pub mod range;
pub mod resolve;
pub mod retry;
pub mod start;

pub use fetcher::{
    Chunk, Connection, ConnectionRole, ConnectionState, FetcherState, SlowStartController,
};
pub use http::{
    build_request_parts, format_range_header, ChecksumOption, Config, OptsExtra, ReqExtra,
    RequestParts, Stats, StatsConnection,
};
pub use range::start_ranges;
pub use resolve::{resolve, ResolveError, ResolveMeta, ResolveOutcome};
pub use retry::{RetryOutcome, RetryPolicy, RetryState};
pub use start::{start as start_gopeed, Progress as GopeedProgress, StartError, StartOutcome};
