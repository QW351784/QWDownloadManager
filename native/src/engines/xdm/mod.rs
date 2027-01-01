//! XDM 9.0.13 的 Rust 逐行移植。
//!
//! 上游：https://github.com/subhra74/xdm （GPL-3.0-or-later，附 XDM 官方商店
//! 构建例外）；本项目按 AGPL-3.0-or-later 兼容方式并入，保留上游版权。
//!
//! 当前批次：HTTP 模型、响应读取句柄、FAT32/exFAT 预分配。

pub mod ac3_reader;
pub mod adts_reader;
pub mod allocation;
pub mod annexb_reader;
pub mod audio_frames;
pub mod batch_models;
pub mod batch_retriever;
pub mod batch_state;
pub mod batch_task;
pub mod binary_io;
pub mod box_buf;
pub mod client;
pub mod codec_boxes;
pub mod codec_strings;
pub mod container_writer;
pub mod dash;
pub mod dash_task;
pub mod downloader;
pub mod dts_inference;
pub mod dts_reader;
pub mod es_common;
pub mod es_probe;
pub mod ffmpeg_muxer;
pub mod file_names;
pub mod flv_demuxer;
pub mod h264_reader;
pub mod h265_reader;
pub mod hls;
pub mod hls_task;
pub mod host;
pub mod latm_reader;
pub mod manifest;
pub mod mime_types;
pub mod mkv;
pub mod models;
pub mod mp4_demuxer;
pub mod mp4_init_probe;
pub mod mp4_keyframe_locator;
pub mod mp4_preview_reader;
pub mod mp4_writer;
pub mod mpeg_audio_reader;
pub mod mpeg_crc32;
pub mod mpeg_video_reader;
pub mod mux_container;
pub mod muxer;
pub mod ogg_writer;
pub mod opus_reader;
pub mod packed_audio_demuxer;
pub mod pes_assembler;
pub mod playlist_folder;
pub mod preview;
pub mod preview_server;
pub mod previews;
pub mod progress;
pub mod remux_check;
pub mod response;
pub mod retriever;
pub mod retry;
pub mod sample_codec;
pub mod sample_entries;
pub mod sample_track;
pub mod segment_probe;
pub mod speed;
pub mod state;
pub mod stream_select;
pub mod streaming;
pub mod streaming_preview;
pub mod streaming_task;
pub mod subtitle;
pub mod subtitles;
pub mod tail_racer;
pub mod timeline;
mod track_merge;
pub mod transmux_io;
pub mod transmuxing_muxer;
pub mod ts_demuxer;
pub mod ts_merge;
pub mod ts_types;
pub mod ttml;

pub use ac3_reader::Ac3Reader;
pub use adts_reader::AdtsReader;
pub use allocation::PartAllocation;
pub use annexb_reader::{AnnexBHandler, AnnexBReader, NalDecision};
pub use batch_models::{
    batch_part_file, batch_part_name, BatchDownloadTaskInfo, BatchFile, BatchItem, BatchTaskContext,
};
pub use batch_retriever::{BatchFileListener, BatchFileRetriever};
pub use batch_state::{load_batch_state, save_batch_state, TRACKS_TAIL};
pub use batch_task::{
    delete_batch_files, delete_batch_part_files, delete_batch_tracks, BatchDownloaderTask,
    BatchTaskConfig, MuxerFactory,
};
pub use box_buf::{BoxBuf, TableOut};
pub use client::ReqwestXdmClient;
pub use codec_boxes::{CodecBoxes, EsdsRates};
pub use container_writer::ContainerWriter;
pub use dash::{
    parse_mpd_manifest, parse_xs_duration, DashSegment, MpdEntry, Representation, SegmentBudget,
    SubtitleTrack, XlinkResolver,
};
pub use dash_task::{
    dash_file_ext, dash_is_independent_segment, init_dash_download, make_dash_context,
    post_process_dash_chunks, DashInitInfo, DashTaskSpec,
};
pub use dts_reader::DtsReader;
pub use es_common::{ByteArrayBuilder, ElementaryStreamReader, FrameClock, SampleSink, Vui};
pub use file_names::{
    decode_file_name, get_extension, get_file_ext_from_url, get_file_name, get_file_name_auto,
    get_file_name_keep, get_file_name_without_extension, get_name_from_content_disposition,
    plain_download_ext, sanitize_file_name,
};
pub use h264_reader::H264Reader;
pub use h265_reader::H265Reader;
pub use hls::{
    parse_attributes, parse_master_playlist, parse_media_segments, resolve_uri, HlsKeyStore,
    HlsMasterPlaylist, HlsMediaSegment, HlsPlaylist, HlsPlaylistStore, HlsSubtitleTrack,
};
pub use hls_task::{
    chunk_temp_file_name, decrypt_hls_chunk, file_ext_from_url, init_hls_download,
    make_hls_context, post_process_chunks, section_numbers, str_to_iv_bytes, unique_chunk_id,
    HlsInitError, HlsInitInfo, HlsInitOutcome, HlsPostProcessError, HlsTaskSpec,
};
pub use latm_reader::LatmReader;
pub use manifest::{
    download_manifest_bytes, fetch_with_retry, FetchFailureFlags, FetchRetryOutcome,
    ManifestFetchResult, MAX_MANIFEST_BYTES,
};
pub use mime_types::fix_extension;
pub use models::{
    AuthInfo, Chunk, ChunkConfirmedData, ChunkStatus, ConnectResult, CopyResult, HeaderMap,
    HttpTaskContext, Refusal, RequestData,
};
pub use mp4_init_probe::{
    parse as parse_mp4_init, parse_sidx_box, segment_ranges, Mp4InitInfo, Sidx, SidxRef,
};
pub use mp4_keyframe_locator::{Fragment, Keyframe, Plan, VideoTrack, Walk};
pub use mp4_preview_reader::{Frame, Mp4PreviewReader, Preview, UnavailableException};
pub use mpeg_audio_reader::{parse_mpeg_audio_header, MpegAudioFrame, MpegAudioReader};
pub use mpeg_video_reader::MpegVideoReader;
pub use mux_container::MuxContainer;
pub use remux_check::{
    Check as RemuxCheckKind, Finding as RemuxFinding, RemuxCheck, RemuxCheckException,
};
pub use response::{HttpResponseMeta, HttpResponseReader};
pub use retriever::{
    ChunkController, HttpChunkRetriever, RetrieverConfig, XdmClientError, XdmHttpClient,
};
pub use retry::{
    classify, is_link_expired_status, retry_after_ms, DownloadClock, DownloadError, PartRetry,
    RetryDecision, RetryTimings, Trouble,
};
pub use sample_entries::{AudioInfo, SampleEntries};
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
pub use es_probe as es_probe_api;
pub use ffmpeg_muxer::FFmpegMuxer;
pub use flv_demuxer::FlvDemuxer;
pub use mp4_demuxer::Mp4Demuxer;
pub use mp4_writer::Mp4Writer;
pub use mpeg_crc32::mpeg_crc32;
pub use muxer::{Muxer, OutputKind, SegmentInfo};
pub use ogg_writer::{is_opus_head, ogg_crc, opus_tags, samples_in, OggWriter};
pub use opus_reader::{opus_packet_samples, OpusReader};
pub use packed_audio_demuxer::{is_id3, PackedAudioDemuxer};
pub use pes_assembler::PesAssembler;
pub use playlist_folder::{PlaylistFolder, PlaylistSegment, ENTRY as PLAYLIST_ENTRY};
pub use sample_codec::{Codec, DisplayMatrix};
pub use sample_track::{upper_median, Sample, SampleSpill, SampleTable, Track};
pub use segment_probe::{
    extension_of as segment_extension_of, foreign as segment_foreign,
    from_name as segment_from_name, locate as locate_segment, Container as SegmentContainer,
    Foreign as ForeignContainer, Located as SegmentLocation,
};
pub use stream_select::{
    detect_stream_type, inspect_stream, select_dash, select_dash_with, select_hls, DashPreference,
    DashSelection, DashTrackInfo, HlsSelection, HlsVariantInfo, StreamInspection, StreamKind,
};
pub use streaming_task::StreamingDownloaderTask;
pub use timeline::{
    align_sections, assign_sample_durations, backward_jump, leading_window,
    prepare as prepare_timeline, presentation_end, presentation_start, typical_step,
};
pub use transmux_io::{find_start_code, unescape_rbsp, ParsableBitArray, ParsableByteArray};
pub use transmuxing_muxer::TransmuxingMuxer;
pub use ts_demuxer::TsDemuxer;
pub use ts_merge::{TsMerge, TsMergeInput};
pub use ts_types::{
    StreamMapping, StreamReader, StreamType, TimestampUnwrapper, UnsupportedCodecException,
};
