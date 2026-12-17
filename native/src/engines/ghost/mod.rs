//! Ghost Downloader 3 的 Rust 逐行移植。
//!
//! 上游：https://github.com/XiaoYouChR/Ghost-Downloader-3
//! 许可证：GPL-3.0；本模块按 GPL/AGPL 兼容方式移植。
//! 当前批次：任务模型、状态机、文件名处理；HTTP 分段任务随后接入。

pub mod arxiv;
pub mod filesystem;
pub mod ftp;
pub mod github;
pub mod http;
pub mod huggingface;
pub mod pack;
pub mod runner;
pub mod task;
pub mod wrapped_link;
pub mod zip;

pub use arxiv::{parse_arxiv_id, ArxivId, ArxivParser, ArxivTask};
pub use ftp::{
    FtpConnectionInfo, FtpEncoding, FtpFile, FtpParser, FtpStep, FtpSubworker, FtpTask,
    FtpTimeouts, FTPS_DEFAULT_PORT, FTP_CONNECTION_TIMEOUT, FTP_DEFAULT_PORT, FTP_PATH_TIMEOUT,
    FTP_RETRY_DELAY, FTP_SOCKET_TIMEOUT, MAX_REASSIGN_SIZE_KB, PROXY_SCHEMES,
};
pub use github::{is_github_file_url, GitHubHttpTaskStep, GitHubParser, GitHubTask};
pub use http::{
    match_range, HttpSubworker, HttpTaskStep, PermanentDownloadError, RangeNotSupportedError,
};
pub use huggingface::{
    build_auth_headers, build_repo_url, correct_mirror_site, parse_huggingface_url, probe_site,
    to_auth_error, to_mirror_site, to_site_url, validate_mirror_site, HuggingFaceConfig,
    HuggingFaceFile, HuggingFaceParser, HuggingFaceStep, HuggingFaceTask,
};
pub use pack::{build_step, build_task, probe, HttpParser};
pub use runner::{RunHooks, RunOutcome};
pub use task::{
    RemoteFile, ResourceTaskOptions, Task, TaskError, TaskFile, TaskOptions, TaskStatus, TaskStep,
};
pub use wrapped_link::{to_inner_url, WrappedLinkParser};
pub use zip::{
    build_entries, build_zip_task, parse_central_offset, to_spans, SparseSource, SparseView,
    ZipEntry, ZipExtractStep, ZipInfo, ZipParser, ZipTask,
};
