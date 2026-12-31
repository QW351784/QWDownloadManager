//! Gopeed 的 Rust 逐行移植。
//!
//! 上游：https://github.com/GopeedLab/gopeed
//! 许可证：GPL-3.0；本模块按 GPL/AGPL 兼容方式移植，保留上游版权。
//! 当前批次：HTTP 配置、校验和选项、If-Range 校验器、解析阶段与响应头解析；
//! Start 顺序流、Range 分段、慢启动扩连与单流降级已接入。

pub mod base;
pub mod bt;
pub mod bt_path_limit;
pub mod bt_trackers;
pub mod checksum;
pub mod fetcher;
pub mod helper;
pub mod http_header_rules;
pub mod http;
pub mod matcher;
pub mod prefetch;
pub mod range;
pub mod resolve;
pub mod resume;
pub mod response;
pub mod retry;
pub mod start;

pub use crate::engines::timeout_reader::TimeoutReader;
pub use checksum::verify_checksum;
pub use fetcher::{
    Chunk, Connection, ConnectionRole, ConnectionState, FetcherState, SlowStartController,
};
pub use http_header_rules::{
    apply_http_header_rules, http_header_rules_for_url, validate_http_header_rules, HttpHeaderRule,
};
pub use http::{
    build_request_parts, build_request_parts_full, format_range_header, ChecksumOption, Config, OptsExtra, ReqExtra,
    RequestParts, Stats, StatsConnection,
};
pub use prefetch::Prefetch;
pub use range::{start_ranges, start_ranges_with_options};
pub use resolve::{resolve, ResolveError, ResolveMeta, ResolveOutcome};
pub use resume::{
    load_resumable, read_snapshot, remove_snapshot, save_snapshot, RangeSpan, ResumeSnapshot,
};
pub use retry::{RetryOutcome, RetryPolicy, RetryState};
pub use start::{
    start as start_gopeed, start_with_options as start_gopeed_with_options,
    Progress as GopeedProgress, StartError, StartOptions, StartOutcome,
};
