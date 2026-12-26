//! Risuko（`YueMiyuki/Risuko`，MIT）源码级移植。
//!
//! 上游是 Rust + Tokio 的下载器；本项目按模块逐个搬运，保留
//! 字段名、常量、错误语义与 aria2 兼容的 RPC 输出形态，
//! 再把异步执行层接到本项目的线程任务调度上。

pub mod archive_pipeline;
pub mod archive_safety;
pub mod boot_id;
pub mod config;
pub(crate) mod cookie_store;
pub mod cookies;
pub mod error_code;
pub mod events;
pub mod falloc;
pub mod filename;
pub mod ftp;
pub mod ftp_client;
pub mod ftp_download;
pub mod full_engine;
pub mod hasher;
pub mod http;
pub mod limits;
pub mod m3u8;
pub mod manager;
pub mod media;
pub mod metalink;
pub mod mirror;
pub mod netrc;
pub mod options;
pub mod p2p;
pub(crate) mod part_claim;
pub mod proxy;
pub mod resume_meta;
pub mod routing;
pub mod rpc;
pub mod rpc_paths;
pub mod saved_login;
pub mod session;
pub mod sftp_download;
pub mod sftp_wire;
pub mod ssh_auth;
pub mod ssh_known_hosts;
pub mod stats;
pub mod task;
pub mod upload;
pub mod upload_ftp;
pub mod upload_manager;
pub mod upload_rules;
pub mod upload_s3;
pub mod upload_sftp;
pub mod upload_sink;
pub mod upload_webdav;
pub mod uri_selector;
pub mod usenet;
pub mod usenet_par2;
pub mod usenet_pipeline;
pub mod usenet_transport;
pub mod usenet_worker;
pub mod util;
pub mod ws;

pub use error_code::{classify_error, ErrorCode};
pub use stats::{
    DownloadStatsManager, DownloadStatsMinuteInput, DownloadStatsQuery, DownloadStatsStore,
    DownloadStatsTaskInput, DownloadStatsView, StatsStorage,
};
pub use task::{
    disk_component, generate_gid, is_invisible_format_char, now_ms, ChunkProgress, DownloadFile,
    DownloadTask, Ed2kKadTaskStatus, FileStamp, FileUri, M3u8StagingMigration, MirrorStat,
    MirrorState, PeerInfo, RpcKeyMask, TaskFileStamp, TaskKind, TaskPatch, TaskStatus,
    UpdateTaskOutcome, UsenetRepairFailure, UsenetTaskData, UsenetTaskFile, UsenetTaskOptions,
    UsenetTaskSegment,
};
