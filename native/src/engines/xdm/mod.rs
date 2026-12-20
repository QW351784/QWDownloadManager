//! XDM 9.0.12 的 Rust 逐行移植。
//!
//! 上游：https://github.com/subhra74/xdm （GPL-3.0-or-later，附 XDM 官方商店
//! 构建例外）；本项目按 AGPL-3.0-or-later 兼容方式并入，保留上游版权。
//!
//! 当前批次：HTTP 模型、响应读取句柄、FAT32/exFAT 预分配。

pub mod allocation;
pub mod audio_frames;
pub mod client;
pub mod dash;
pub mod dash_task;
pub mod downloader;
pub mod ffmpeg_muxer;
pub mod hls;
pub mod hls_task;
pub mod host;
pub mod manifest;
pub mod models;
pub mod mp4_init_probe;
pub mod mpeg_crc32;
pub mod mux_container;
pub mod muxer;
pub mod playlist_folder;
pub mod progress;
pub mod response;
pub mod retriever;
pub mod retry;
pub mod segment_probe;
pub mod speed;
pub mod state;
pub mod streaming;
pub mod streaming_task;
pub mod subtitle;
pub mod subtitles;
pub mod tail_racer;
pub mod ts_merge;
pub mod ttml;

pub use allocation::PartAllocation;
pub use client::ReqwestXdmClient;
pub use dash::{
    parse_mpd_manifest, parse_xs_duration, DashSegment, MpdEntry, Representation, SegmentBudget,
    SubtitleTrack, XlinkResolver,
};
pub use dash_task::{
    dash_file_ext, dash_is_independent_segment, init_dash_download, make_dash_context,
    post_process_dash_chunks, DashInitInfo, DashTaskSpec,
};
pub use hls::{
    parse_attributes, parse_master_playlist, parse_media_segments, resolve_uri, HlsKeyStore,
    HlsMasterPlaylist, HlsMediaSegment, HlsPlaylist, HlsPlaylistStore, HlsSubtitleTrack,
};
pub use hls_task::{
    chunk_temp_file_name, decrypt_hls_chunk, file_ext_from_url, init_hls_download,
    make_hls_context, post_process_chunks, section_numbers, str_to_iv_bytes, unique_chunk_id,
    HlsInitError, HlsInitInfo, HlsInitOutcome, HlsPostProcessError, HlsTaskSpec,
};
pub use manifest::{
    download_manifest_bytes, fetch_with_retry, FetchFailureFlags, FetchRetryOutcome,
    ManifestFetchResult, MAX_MANIFEST_BYTES,
};
pub use models::{
    AuthInfo, Chunk, ChunkConfirmedData, ChunkStatus, ConnectResult, CopyResult, HeaderMap,
    HttpTaskContext, Refusal, RequestData,
};
pub use mp4_init_probe::{
    parse as parse_mp4_init, parse_sidx_box, segment_ranges, Mp4InitInfo, Sidx, SidxRef,
};
pub use mux_container::MuxContainer;
pub use response::{HttpResponseMeta, HttpResponseReader};
pub use retriever::{
    ChunkController, HttpChunkRetriever, RetrieverConfig, XdmClientError, XdmHttpClient,
};
pub use retry::{
    classify, is_link_expired_status, retry_after_ms, DownloadClock, DownloadError, PartRetry,
    RetryDecision, RetryTimings, Trouble,
};
pub use streaming::{
    DashTaskContext, HlsTaskContext, StreamingChunk, StreamingChunkRetriever, SUBS_TAG,
};
pub use subtitle::{subtitle_file_name, to_srt, Cue, TimestampMap};
pub use subtitles::{
    decode_subtitle, detect_subtitle_format, srt_bytes, srt_file_name, subtitle_cues,
    subtitle_to_srt, summarize_subtitle, SubtitleFormat, SubtitleSummary,
};
pub use ttml::{parse_ttml, ttml_language, ttml_time, TtmlRates};

/// 上游 `RACE_MAX_BYTES`：尾块抢占最多读这么多（正好是不能拆分的上限）。
pub const RACE_MAX_BYTES: i64 = 256 * 1024;

/// 上游 `PartAllocation.MIN_BYTES` 的便捷别名。
pub const MIN_SPLIT_BYTES: i64 = 256 * 1024;
pub use audio_frames::{audio_frame_at, AudioFrame, AudioKind};
pub use ffmpeg_muxer::FFmpegMuxer;
pub use mpeg_crc32::mpeg_crc32;
pub use muxer::{Muxer, OutputKind, SegmentInfo};
pub use playlist_folder::{PlaylistFolder, PlaylistSegment, ENTRY as PLAYLIST_ENTRY};
pub use segment_probe::{
    extension_of as segment_extension_of, foreign as segment_foreign,
    from_name as segment_from_name, locate as locate_segment, Container as SegmentContainer,
    Foreign as ForeignContainer, Located as SegmentLocation,
};
pub use streaming_task::StreamingDownloaderTask;
pub use ts_merge::{TsMerge, TsMergeInput};
