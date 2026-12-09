//! Gopeed 的 Rust 逐行移植。
//!
//! 上游：https://github.com/GopeedLab/gopeed
//! 许可证：GPL-3.0；本模块按 GPL/AGPL 兼容方式移植，保留上游版权。
//! 当前批次：HTTP 配置、校验和选项、If-Range 校验器、解析阶段与响应头解析；
//! Start 连接循环随后接入。

pub mod base;
pub mod fetcher;
pub mod helper;
pub mod http;
pub mod resolve;
pub mod retry;

pub use fetcher::{
    Chunk, Connection, ConnectionRole, ConnectionState, FetcherState, SlowStartController,
};
pub use resolve::{build_resolve_meta, resolve, ResolveError, ResolveMeta, ResolveOutcome};
pub use retry::{RetryOutcome, RetryPolicy, RetryState};
pub use http::{
    build_request_parts, format_range_header, ChecksumOption, Config, OptsExtra, ReqExtra,
    RequestParts, Stats, StatsConnection,
};
