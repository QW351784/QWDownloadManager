//! 逐行移植自 XDM `downloaders/web/streaming/downloader/dash/DashDownloaderTask.kt`：
//! DASH 任务上下文分段组装（AUDIO → VIDEO → 首条字幕）、初始化信息与容器扩展名。
//!
//! 上游：XDM https://github.com/subhra74/xdm
//! Copyright 2026 Subhra Das Gupta
//! SPDX-License-Identifier: GPL-3.0-or-later WITH AdditionRef-XDM-Android-Official-Store-Builds
//! 本项目按 AGPL-3.0-or-later 兼容方式并入，保留上游版权与许可声明。

use std::sync::atomic::Ordering;
use std::sync::Arc;

use super::dash::{DashSegment, SubtitleTrack};
use super::hls_task::unique_chunk_id;
use super::models::HeaderMap;
use super::mux_container::MuxContainer;
use super::state::load_dash_state;
use super::streaming::{DashTaskContext, StreamingChunk, SUBS_TAG};

/// 上游 `DashDownloadTaskInfo` 中构建任务上下文所需的字段。
#[derive(Clone, Debug)]
pub struct DashTaskSpec {
    pub id: i64,
    pub temp_dir: String,
    pub url: String,
    pub audio_mime: String,
    pub video_mime: String,
    pub headers: Option<HeaderMap>,
    pub cookie: Option<String>,
    pub audio_segments: Vec<DashSegment>,
    pub video_segments: Vec<DashSegment>,
    pub subtitles: Vec<SubtitleTrack>,
}

/// 上游 `DownloadStatusInfo.InitInfo`（DASH 分支字段与 HLS 相同）。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DashInitInfo {
    pub id: i64,
    pub url: String,
    pub is_redirect: bool,
    pub file_size: Option<i64>,
    pub content_disposition: Option<String>,
    pub content_type: Option<String>,
    pub video_ext: String,
}

fn dash_chunk(id: i64, sequence: i64, segment: &DashSegment, tag: &str) -> Arc<StreamingChunk> {
    Arc::new(
        StreamingChunk::new(id, sequence, segment.url.clone(), tag)
            .with_byte_range(
                segment
                    .range
                    .map(|(offset, length)| (offset as i64, length as i64)),
            )
            .with_duration(segment.duration)
            .with_init(segment.init),
    )
}

/// 上游 `dash.makeContext`：先恢复保存的状态；否则按 AUDIO、VIDEO、首条字幕后缀分段构建。
/// 各组分段的 `sequence` 与上游 `mapIndexed` 一致，从各自 0 开始。
pub fn make_dash_context(spec: &DashTaskSpec, config_dir: &str) -> DashTaskContext {
    if let Ok(context) = load_dash_state(spec.id, config_dir) {
        return context;
    }
    let mut chunks = Vec::new();
    for (index, segment) in spec.audio_segments.iter().enumerate() {
        chunks.push(dash_chunk(
            unique_chunk_id(),
            index as i64,
            segment,
            "AUDIO",
        ));
    }
    for (index, segment) in spec.video_segments.iter().enumerate() {
        chunks.push(dash_chunk(
            unique_chunk_id(),
            index as i64,
            segment,
            "VIDEO",
        ));
    }
    if let Some(subtitle) = spec.subtitles.first() {
        for (index, segment) in subtitle.segments.iter().enumerate() {
            chunks.push(dash_chunk(
                unique_chunk_id(),
                index as i64,
                segment,
                SUBS_TAG,
            ));
        }
    }
    let context = DashTaskContext::new(
        spec.id,
        chunks,
        spec.temp_dir.clone(),
        format!("{}.mp4", spec.id),
        spec.url.clone(),
        spec.audio_mime.clone(),
        spec.video_mime.clone(),
    );
    let mut context = context;
    context.headers = spec.headers.clone();
    context.cookie = spec.cookie.clone();
    context.has_separate_streams.store(true, Ordering::SeqCst);
    context
}

/// 上游 `DashDownloaderTask.fileExt()`：由音视频 MIME 推导容器，返回带点的扩展名。
pub fn dash_file_ext(context: &DashTaskContext) -> String {
    let container = MuxContainer::for_streams(
        &[
            Some(context.video_mime.as_str()),
            Some(context.audio_mime.as_str()),
        ],
        &[],
    );
    format!(".{container}")
}

/// 上游 `DashDownloaderTask.initDownload()`：DASH 分片已在清单解析阶段就绪，
/// 这里直接上报任务的初始化信息。
pub fn init_dash_download(context: &DashTaskContext) -> DashInitInfo {
    DashInitInfo {
        id: context.id,
        url: context.url.clone(),
        is_redirect: false,
        file_size: None,
        content_disposition: None,
        content_type: None,
        video_ext: dash_file_ext(context),
    }
}

/// 上游 `DashDownloaderTask.isIndependentSegment()`：DASH 固定返回 false。
pub fn dash_is_independent_segment() -> bool {
    false
}

/// 上游 `DashDownloaderTask.postProcessChunks()`：DASH 无可后处理步骤。
pub fn post_process_dash_chunks() {}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engines::xdm::state::save_dash_state;
    use std::path::PathBuf;

    fn temp_dir(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "xdm-dash-task-{name}-{}-{}",
            std::process::id(),
            unique_chunk_id() as u64
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn segment(url: &str, range: Option<(u64, u64)>, duration: f64, init: bool) -> DashSegment {
        DashSegment {
            url: url.to_string(),
            range,
            duration,
            init,
        }
    }

    fn make_spec(id: i64, dir: &PathBuf) -> DashTaskSpec {
        DashTaskSpec {
            id,
            temp_dir: dir.to_string_lossy().into_owned(),
            url: "https://cdn/manifest.mpd".into(),
            audio_mime: "audio/mp4".into(),
            video_mime: "video/mp4".into(),
            headers: Some(HeaderMap::from([("X-Test".into(), "1".into())])),
            cookie: Some("sid=1".into()),
            audio_segments: vec![
                segment("https://cdn/a-init.mp4", Some((0, 100)), 0.0, true),
                segment("https://cdn/a0.m4s", Some((100, 500)), 4.0, false),
            ],
            video_segments: vec![
                segment("https://cdn/v-init.mp4", None, 0.0, true),
                segment("https://cdn/v0.m4s", None, 4.0, false),
                segment("https://cdn/v1.m4s", None, 4.0, false),
            ],
            subtitles: vec![
                SubtitleTrack {
                    name: "English".into(),
                    language: "en".into(),
                    segments: vec![segment("https://cdn/en.vtt", None, 0.0, false)],
                    is_default: true,
                    forced: false,
                },
                SubtitleTrack {
                    name: "French".into(),
                    language: "fr".into(),
                    segments: vec![segment("https://cdn/fr.vtt", None, 0.0, false)],
                    is_default: false,
                    forced: false,
                },
            ],
        }
    }

    #[test]
    fn fresh_context_orders_audio_video_then_first_subtitle_with_restarting_sequences() {
        let dir = temp_dir("fresh");
        let spec = make_spec(40, &dir);
        let context = make_dash_context(&spec, &dir.to_string_lossy());
        assert_eq!(context.id, 40);
        assert_eq!(context.temp_file_name, "40.mp4");
        assert_eq!(context.url, "https://cdn/manifest.mpd");
        assert_eq!(context.audio_mime, "audio/mp4");
        assert_eq!(context.video_mime, "video/mp4");
        assert_eq!(context.cookie.as_deref(), Some("sid=1"));
        assert_eq!(
            context
                .headers
                .as_ref()
                .unwrap()
                .get("X-Test")
                .map(String::as_str),
            Some("1")
        );
        assert!(context.has_separate_streams.load(Ordering::SeqCst));
        assert_eq!(context.chunks.len(), 6);

        assert_eq!(context.chunks[0].tag, "AUDIO");
        assert_eq!(context.chunks[0].sequence, 0);
        assert!(context.chunks[0].init);
        assert_eq!(context.chunks[0].byte_range, Some((0, 100)));
        assert_eq!(context.chunks[1].tag, "AUDIO");
        assert_eq!(context.chunks[1].sequence, 1);
        assert_eq!(context.chunks[1].byte_range, Some((100, 500)));
        assert_eq!(context.chunks[1].duration, 4.0);
        assert!(!context.chunks[1].is_encrypted());

        assert_eq!(context.chunks[2].tag, "VIDEO");
        assert_eq!(context.chunks[2].sequence, 0);
        assert!(context.chunks[2].init);
        assert_eq!(context.chunks[2].byte_range, None);
        assert_eq!(context.chunks[4].sequence, 2);
        assert_eq!(context.chunks[4].url, "https://cdn/v1.m4s");

        // 只取第一条字幕，且 sequence 从 0 重新开始（与上游 mapIndexed 一致）。
        assert_eq!(context.chunks[5].tag, SUBS_TAG);
        assert_eq!(context.chunks[5].sequence, 0);
        assert_eq!(context.chunks[5].url, "https://cdn/en.vtt");
        assert_eq!(
            context
                .chunks
                .iter()
                .map(|chunk| chunk.id)
                .collect::<std::collections::HashSet<_>>()
                .len(),
            6
        );
    }

    #[test]
    fn saved_state_wins_over_task_spec() {
        let dir = temp_dir("restore");
        let config = dir.to_string_lossy().into_owned();
        let spec = make_spec(41, &dir);
        let mut saved = make_dash_context(&spec, &config);
        saved.completed.store(true, Ordering::SeqCst);
        saved.set_muxed_container(Some("mkv".into()));
        saved.chunks[0].downloaded.store(44, Ordering::SeqCst);
        save_dash_state(&saved, &config).unwrap();

        let mut different = spec.clone();
        different.video_segments.clear();
        let restored = make_dash_context(&different, &config);
        assert!(restored.completed.load(Ordering::SeqCst));
        assert_eq!(restored.muxed_container().as_deref(), Some("mkv"));
        assert_eq!(restored.chunks.len(), 6);
        assert_eq!(restored.chunks[0].downloaded.load(Ordering::SeqCst), 44);
    }

    #[test]
    fn file_ext_and_init_info_follow_mime_types() {
        let dir = temp_dir("ext");
        let spec = make_spec(42, &dir);
        let context = make_dash_context(&spec, &dir.to_string_lossy());
        assert_eq!(dash_file_ext(&context), ".mp4");
        let info = init_dash_download(&context);
        assert_eq!(
            info,
            DashInitInfo {
                id: 42,
                url: "https://cdn/manifest.mpd".into(),
                is_redirect: false,
                file_size: None,
                content_disposition: None,
                content_type: None,
                video_ext: ".mp4".into(),
            }
        );

        let mut webm = spec.clone();
        webm.id = 43;
        webm.video_mime = "video/webm".into();
        webm.audio_mime = "audio/webm".into();
        let webm_context = make_dash_context(&webm, &dir.to_string_lossy());
        assert_eq!(dash_file_ext(&webm_context), ".mkv");
        assert_eq!(init_dash_download(&webm_context).video_ext, ".mkv");
        assert!(!dash_is_independent_segment());
        post_process_dash_chunks();
    }
}
