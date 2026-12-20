//! 逐行移植自 XDM `media/muxer/impl/TransmuxingMuxer.kt`：
//! 纯原生重封装器（不依赖外部 ffmpeg）：按分段真实容器选择 TS / MP4 / Matroska / packed audio / FLV
//! 解复用器，把 HLS/DASH 分段写成 MP4 / Matroska / Ogg Opus；支持跨容器切换时的 TrackMerge、
//! 无损回退（TS 拼接、TS 合并、fMP4 拼接、外部容器原样发布）、Rust 实现同上游的异常式错误语义。
//!
//! 上游：XDM https://github.com/subhra74/xdm
//! Copyright 2026 Subhra Das Gupta
//! SPDX-License-Identifier: GPL-3.0-or-later WITH AdditionRef-XDM-Android-Official-Store-Builds
//! 本项目按 AGPL-3.0-or-later 兼容方式并入，保留上游版权与许可声明。

use std::any::Any;
use std::cell::RefCell;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs::{self, File, OpenOptions};
use std::io::{BufWriter, Read, Seek, SeekFrom, Write};
use std::panic::AssertUnwindSafe;
use std::path::Path;
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};

use super::container_writer::ContainerWriter;
use super::es_common::SampleSink;
use super::flv_demuxer::FlvDemuxer;
use super::mkv::matroska_demuxer::MatroskaDemuxer;
use super::mkv::mkv_writer::MkvWriter;
use super::mkv::TrackLostException;
use super::mp4_demuxer::Mp4Demuxer;
use super::mp4_writer::Mp4Writer;
use super::mux_container::{self, MuxContainer};
use super::muxer::{Muxer, OutputKind, SegmentInfo};
use super::ogg_writer::OggWriter;
use super::packed_audio_demuxer::PackedAudioDemuxer;
use super::remux_check::RemuxCheckException;
use super::sample_track::{SampleSpill, Track};
use super::segment_probe::{self, Container, Foreign, Located};
use super::track_merge::{Run, TrackMerge};
use super::ts_demuxer::TsDemuxer;
use super::ts_merge::{TsMerge, TsMergeInput};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum MuxErrorKind {
    TrackLost,
    RemuxCheck,
    StreamLost,
    NoMedia,
    Unsupported,
    Io,
}

#[derive(Clone, Debug)]
struct MuxError {
    kind: MuxErrorKind,
    message: String,
}

impl MuxError {
    fn new(kind: MuxErrorKind, message: impl Into<String>) -> Self {
        Self {
            kind,
            message: message.into(),
        }
    }
}

struct MuxState {
    timeline_start_sec: Option<f64>,
    last_error: Option<MuxError>,
    output_container: Option<String>,
    output_kind: OutputKind,
    segment_info: BTreeMap<String, SegmentInfo>,
    keep_original: bool,
    fail_remux_for_test: bool,
    fail_one_file_fallbacks_for_test: bool,
    /// The container the last transmux wrote or tried to write.
    planned_format: Option<String>,
}

impl MuxState {
    fn new() -> Self {
        Self {
            timeline_start_sec: None,
            last_error: None,
            output_container: None,
            output_kind: OutputKind::Remuxed,
            segment_info: BTreeMap::new(),
            keep_original: false,
            fail_remux_for_test: false,
            fail_one_file_fallbacks_for_test: false,
            planned_format: None,
        }
    }
}

/// Audio/video streams the demuxers of the current pass left out.
struct MuxContext {
    lost: Vec<String>,
    mixed_containers: bool,
    segment_info: BTreeMap<String, SegmentInfo>,
}

impl MuxContext {
    fn new(segment_info: &BTreeMap<String, SegmentInfo>) -> Self {
        Self {
            lost: Vec::new(),
            mixed_containers: false,
            segment_info: segment_info.clone(),
        }
    }
}

#[derive(Clone)]
struct WriterHandle {
    inner: Rc<RefCell<Box<dyn ContainerWriter>>>,
}

impl SampleSink for WriterHandle {
    fn write_sample_data(&mut self, data: &[u8], offset: usize, length: usize) -> i64 {
        self.inner
            .borrow_mut()
            .write_sample_data(data, offset, length)
    }
}

/// 上游 `TransmuxingMuxer`。
pub struct TransmuxingMuxer {
    container: Option<String>,
    stop_flag: Arc<AtomicBool>,
    state: Mutex<MuxState>,
}

impl TransmuxingMuxer {
    pub fn new(_app_dir: &str, container: Option<String>) -> Self {
        Self {
            container,
            stop_flag: Arc::new(AtomicBool::new(false)),
            state: Mutex::new(MuxState::new()),
        }
    }

    fn lock_state(&self) -> MutexGuard<'_, MuxState> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn stopped(&self) -> bool {
        self.stop_flag.load(Ordering::SeqCst)
    }

    /// Tests: make every remux attempt fail, so the fallbacks after it run on ordinary input.
    pub(crate) fn set_fail_remux_for_test(&self, fail: bool) {
        self.lock_state().fail_remux_for_test = fail;
    }

    /// Tests: make the one-file fallbacks fail too, so the downloader's own fallbacks run.
    pub(crate) fn set_fail_one_file_fallbacks_for_test(&self, fail: bool) {
        self.lock_state().fail_one_file_fallbacks_for_test = fail;
    }

    // ---- single list of (possibly A+V) segments ----

    fn mux_inner(
        &self,
        segments: &[String],
        output: &Path,
        progress: &mut dyn FnMut(i32),
        temp_dir: &str,
        discontinuous: bool,
    ) -> bool {
        let mut st = self.lock_state();
        st.output_kind = OutputKind::Remuxed;
        let keep = st.keep_original;
        if keep
            && self.keep_ts(std::slice::from_ref(&segments.to_vec()))
            && self.keep_as_ts(segments, &[], output, &mut st)
        {
            return true;
        }
        if self.stopped() {
            return false;
        }
        let mut body = |writer: WriterHandle, ctx: &mut MuxContext| {
            self.demux_list(segments, writer, progress, ctx)
        };
        if self.remux(
            &mut st,
            output,
            temp_dir,
            &[segments.to_vec()],
            discontinuous,
            &mut body,
        ) {
            return true;
        }
        if !self.may_fall_back(&st) {
            return false;
        }
        self.single_list_fallback(segments, output, &mut st)
    }

    // ---- the original format kept (setKeepOriginalFormat) ----

    /// Every list is TS, or the second (the audio) is HLS packed audio: keep format as one `.ts`.
    fn keep_ts(&self, lists: &[Vec<String>]) -> bool {
        let kinds: Vec<Vec<String>> = lists
            .iter()
            .map(|list| Self::media(list))
            .filter(|list| !list.is_empty())
            .collect();
        if kinds.is_empty() {
            return false;
        }
        let all_kind = |list: &[String], kind: Container| {
            list.iter().all(|path| {
                segment_probe::locate(Path::new(path)).map(|l| l.container) == Some(kind)
            })
        };
        if !all_kind(&kinds[0], Container::Ts) {
            return false;
        }
        kinds
            .iter()
            .skip(1)
            .all(|list| all_kind(list, Container::Ts) || all_kind(list, Container::PackedAudio))
    }

    /// `primary` (video or the only list) written as one `.ts`: joined or merged with secondary.
    fn keep_as_ts(
        &self,
        all_primary: &[String],
        all_secondary: &[String],
        output: &Path,
        st: &mut MuxState,
    ) -> bool {
        let primary = Self::media(all_primary);
        let secondary = Self::media(all_secondary);
        let Some(p): Option<Vec<Located>> = primary
            .iter()
            .map(|path| segment_probe::locate(Path::new(path)))
            .collect()
        else {
            return false;
        };
        let ok = if secondary.is_empty() {
            let files: Vec<(String, i64)> = primary
                .iter()
                .cloned()
                .zip(p.iter().map(|l| l.offset))
                .collect();
            self.join(
                &files,
                output,
                "ts",
                OutputKind::Remuxed,
                "Original format kept: TS segments joined into one .ts",
                false,
                st,
            )
        } else {
            let Some(s): Option<Vec<Located>> = secondary
                .iter()
                .map(|path| segment_probe::locate(Path::new(path)))
                .collect()
            else {
                return false;
            };
            let packed = s.first().map(|l| l.container) == Some(Container::PackedAudio);
            let inputs =
                |list: &[String], loc: &[Located], info: &BTreeMap<String, SegmentInfo>| {
                    list.iter()
                        .enumerate()
                        .map(|(i, path)| {
                            TsMergeInput::new(
                                path.clone(),
                                loc[i].offset,
                                info.get(path).map(|seg| seg.section),
                            )
                        })
                        .collect::<Vec<_>>()
                };
            let p_inputs = inputs(&primary, &p, &st.segment_info);
            let s_inputs = inputs(&secondary, &s, &st.segment_info);
            let stop = self.stop_flag.clone();
            self.write(
                output,
                "ts",
                OutputKind::Remuxed,
                "Original format kept: renditions merged into one .ts",
                false,
                st,
                |out| Ok(TsMerge::new(stop.clone()).merge(&p_inputs, &s_inputs, packed, out)),
            )
        };
        ok
    }

    // ---- fallbacks ----

    fn may_fall_back(&self, st: &MuxState) -> bool {
        !self.stopped() && !is_out_of_space(st.last_error.as_ref().map(|e| e.message.as_str()))
    }

    fn remux(
        &self,
        st: &mut MuxState,
        output: &Path,
        temp_dir: &str,
        inputs: &[Vec<String>],
        discontinuous: bool,
        body: &mut dyn FnMut(WriterHandle, &mut MuxContext) -> Result<Vec<Track>, MuxError>,
    ) -> bool {
        if self.transmux(st, output, temp_dir, inputs, discontinuous, None, body) {
            return true;
        }
        let mut tried = st.planned_format.clone().unwrap_or_default();
        while self.may_fall_back(st)
            && matches!(
                st.last_error.as_ref().map(|e| e.kind),
                Some(MuxErrorKind::TrackLost)
            )
        {
            let next = if tried == mux_container::OPUS {
                Some("mka")
            } else if tried != "mp4" {
                Some("mp4")
            } else {
                None
            };
            let Some(next) = next else {
                return false;
            };
            if self.transmux(
                st,
                output,
                temp_dir,
                inputs,
                discontinuous,
                Some(next),
                body,
            ) {
                return true;
            }
            tried = next.to_string();
        }
        false
    }

    /// One list that couldn't be remuxed without leaving something out.
    fn single_list_fallback(&self, segments: &[String], output: &Path, st: &mut MuxState) -> bool {
        let reason = st.last_error.clone();
        if st.fail_one_file_fallbacks_for_test {
            return false;
        }
        let located: Vec<Option<Located>> = segments
            .iter()
            .map(|path| segment_probe::locate(Path::new(path)))
            .collect();
        let all_ts = located
            .iter()
            .all(|it| it.map(|l| l.container) == Some(Container::Ts));
        let done = if all_ts {
            let files: Vec<(String, i64)> = segments
                .iter()
                .cloned()
                .zip(
                    located
                        .iter()
                        .map(|it| it.expect("TS segment located").offset),
                )
                .collect();
            self.join(
                &files,
                output,
                "ts",
                OutputKind::TsFallback,
                "TS segments joined into one .ts",
                true,
                st,
            )
        } else if single_init_fmp4(segments, &located) {
            let files: Vec<(String, i64)> = segments
                .iter()
                .cloned()
                .zip(
                    located
                        .iter()
                        .map(|it| it.expect("fMP4 segment located").offset),
                )
                .collect();
            self.join(
                &files,
                output,
                "mp4",
                OutputKind::AsIs,
                "fMP4 segments joined into one fragmented .mp4",
                true,
                st,
            )
        } else {
            self.publish_as_is(segments, output, st)
        };
        if !done && self.may_fall_back(st) && st.last_error.is_none() {
            st.last_error = reason;
        }
        done
    }

    fn lossless_fallback_for_lists(inputs: &[Vec<String>], fail_one_file: bool) -> bool {
        if fail_one_file {
            return false;
        }
        let lists: Vec<&Vec<String>> = inputs.iter().filter(|it| !it.is_empty()).collect();
        let loc: Vec<Vec<Option<Located>>> = lists
            .iter()
            .map(|list| {
                list.iter()
                    .map(|path| segment_probe::locate(Path::new(path)))
                    .collect()
            })
            .collect();
        let all_ts = |i: usize| {
            loc[i]
                .iter()
                .all(|it| it.map(|l| l.container) == Some(Container::Ts))
        };
        match lists.len() {
            1 => all_ts(0) || single_init_fmp4(lists[0], &loc[0]),
            2 => {
                if !all_ts(0) {
                    return false;
                }
                let second: Vec<Container> = loc[1]
                    .iter()
                    .filter_map(|it| it.map(|l| l.container))
                    .collect();
                loc[1].iter().all(|it| it.is_some())
                    && !second.is_empty()
                    && (second.iter().all(|k| *k == Container::Ts)
                        || second.iter().all(|k| *k == Container::PackedAudio))
            }
            _ => false,
        }
    }

    /// Two renditions that couldn't be remuxed together: merged into one `.ts`.
    fn merge_fallback(
        &self,
        primary: &[String],
        secondary: &[String],
        output: &Path,
        st: &mut MuxState,
    ) -> bool {
        if primary.is_empty() {
            return self.single_list_fallback(secondary, output, st);
        }
        if secondary.is_empty() {
            return self.single_list_fallback(primary, output, st);
        }
        let reason = st.last_error.clone();
        if st.fail_one_file_fallbacks_for_test {
            return false;
        }
        let p: Vec<Option<Located>> = primary
            .iter()
            .map(|path| segment_probe::locate(Path::new(path)))
            .collect();
        let s: Vec<Option<Located>> = secondary
            .iter()
            .map(|path| segment_probe::locate(Path::new(path)))
            .collect();
        let sec_kinds: Vec<Option<Container>> =
            s.iter().map(|it| it.map(|l| l.container)).collect();
        let secondary_kind: Option<Container> = if sec_kinds.is_empty() {
            None
        } else {
            let first = sec_kinds[0];
            if sec_kinds.iter().all(|k| *k == first) {
                first
            } else {
                None
            }
        };
        if p.iter()
            .any(|it| it.map(|l| l.container) != Some(Container::Ts))
            || (secondary_kind != Some(Container::Ts)
                && secondary_kind != Some(Container::PackedAudio))
        {
            st.last_error = reason;
            return false;
        }
        let inputs =
            |list: &[String], loc: &[Option<Located>], info: &BTreeMap<String, SegmentInfo>| {
                list.iter()
                    .enumerate()
                    .map(|(i, path)| {
                        TsMergeInput::new(
                            path.clone(),
                            loc[i].expect("merge segment located").offset,
                            info.get(path).map(|seg| seg.section),
                        )
                    })
                    .collect::<Vec<_>>()
            };
        let p_inputs = inputs(primary, &p, &st.segment_info);
        let s_inputs = inputs(secondary, &s, &st.segment_info);
        let packed = secondary_kind == Some(Container::PackedAudio);
        let kind_name = if packed { "packed_audio" } else { "ts" };
        let what = format!("renditions merged into one .ts ({kind_name} secondary)");
        let stop = self.stop_flag.clone();
        let done = self.write(
            output,
            "ts",
            OutputKind::TsFallback,
            &what,
            true,
            st,
            |out| Ok(TsMerge::new(stop.clone()).merge(&p_inputs, &s_inputs, packed, out)),
        );
        if !done && self.may_fall_back(st) && st.last_error.is_none() {
            st.last_error = reason;
        }
        done
    }

    /// Writes `output` through `body` and records it as `container` / `kind`; deletes on stop/error.
    #[allow(clippy::too_many_arguments)]
    fn write<F>(
        &self,
        output: &Path,
        container: &str,
        kind: OutputKind,
        what: &str,
        fallback: bool,
        st: &mut MuxState,
        mut body: F,
    ) -> bool
    where
        F: FnMut(&mut dyn Write) -> std::io::Result<bool>,
    {
        let _ = (what, fallback);
        let file = match OpenOptions::new()
            .create(true)
            .write(true)
            .truncate(true)
            .open(output)
        {
            Ok(file) => file,
            Err(err) => {
                let _ = fs::remove_file(output);
                if !self.stopped() {
                    st.last_error = Some(MuxError::new(MuxErrorKind::Io, err.to_string()));
                }
                return false;
            }
        };
        let mut out = BufWriter::with_capacity(1 << 20, file);
        let outcome = std::panic::catch_unwind(AssertUnwindSafe(|| -> std::io::Result<bool> {
            let ok = body(&mut out)?;
            out.flush()?;
            out.get_mut().sync_data()?;
            Ok(ok)
        }));
        let ok = match outcome {
            Ok(Ok(ok)) => ok,
            Ok(Err(err)) => {
                drop(out);
                let _ = fs::remove_file(output);
                if !self.stopped() {
                    st.last_error = Some(MuxError::new(MuxErrorKind::Io, err.to_string()));
                }
                return false;
            }
            Err(payload) => {
                drop(out);
                let _ = fs::remove_file(output);
                if !self.stopped() {
                    st.last_error = Some(panic_to_error(&payload));
                }
                return false;
            }
        };
        if !ok || self.stopped() {
            drop(out);
            let _ = fs::remove_file(output);
            return false;
        }
        st.last_error = None;
        st.timeline_start_sec = None;
        st.output_container = Some(container.to_string());
        st.output_kind = kind;
        true
    }

    /// Files (each from its media start) joined byte for byte into `output`.
    #[allow(clippy::too_many_arguments)]
    fn join(
        &self,
        files: &[(String, i64)],
        output: &Path,
        container: &str,
        kind: OutputKind,
        what: &str,
        fallback: bool,
        st: &mut MuxState,
    ) -> bool {
        let stop = self.stop_flag.clone();
        self.write(output, container, kind, what, fallback, st, |out| {
            let mut buf = vec![0u8; 256 * 1024];
            for (path, from) in files {
                let mut input = File::open(path)?;
                input.seek(SeekFrom::Start((*from).max(0) as u64))?;
                while !stop.load(Ordering::SeqCst) {
                    let n = input.read(&mut buf)?;
                    if n == 0 {
                        break;
                    }
                    out.write_all(&buf[..n])?;
                }
                if stop.load(Ordering::SeqCst) {
                    return Ok(false);
                }
            }
            Ok(true)
        })
    }

    /// Publishes segments that no demuxer reads but are all one `SegmentProbe.Foreign` container.
    fn publish_as_is(&self, segments: &[String], output: &Path, st: &mut MuxState) -> bool {
        let kinds: Vec<Option<Foreign>> = segments
            .iter()
            .map(|path| segment_probe::foreign(Path::new(path)))
            .collect();
        let kind = kinds.first().copied().flatten();
        let Some(kind) = kind else {
            return false;
        };
        if kinds.iter().any(|it| *it != Some(kind)) {
            return false;
        }
        if segments.len() > 1 && !kind.concatenable() {
            st.last_error = Some(MuxError::new(
                MuxErrorKind::Unsupported,
                format!(
                    "{} {} segments with no audio or video XDM can read; {} files can't be joined as they are",
                    segments.len(),
                    kind.label(),
                    kind.label()
                ),
            ));
            return false;
        }
        let what = format!(
            "{}: {} published as it is (no demuxer reads it)",
            kind.label(),
            if segments.len() == 1 {
                "the file is".to_string()
            } else {
                format!("{} segments joined and", segments.len())
            }
        );
        let files: Vec<(String, i64)> = segments.iter().map(|s| (s.clone(), 0)).collect();
        self.join(
            &files,
            output,
            kind.extension(),
            OutputKind::AsIs,
            &what,
            true,
            st,
        )
    }

    /// Throws when the non-empty input list (one track of a merge) gave no audio or video.
    fn require_media(&self, list: &[String], tracks: &[Track], what: &str) -> Result<(), MuxError> {
        if list.is_empty() || self.stopped() || tracks.iter().any(|t| !t.samples.is_empty()) {
            return Ok(());
        }
        let first = &list[0];
        let kind = segment_probe::foreign(Path::new(first));
        let label = kind.map(|k| k.label()).unwrap_or("an unrecognised format");
        let file = first.rsplit('/').next().unwrap_or(first);
        Err(MuxError::new(
            MuxErrorKind::Unsupported,
            format!(
                "The {what} ({label}, {file}) has no audio or video XDM can read; not merging without it"
            ),
        ))
    }

    // ---- two separate files (e.g. video + audio) ----

    fn mux_two_files_inner(
        &self,
        file1: &str,
        file2: &str,
        output: &Path,
        progress: &mut dyn FnMut(i32),
        temp_dir: &str,
    ) -> bool {
        let mut st = self.lock_state();
        st.output_kind = OutputKind::Remuxed;
        let keep = st.keep_original;
        if keep
            && self.keep_ts(&[vec![file1.to_string()], vec![file2.to_string()]])
            && self.keep_as_ts(&[file1.to_string()], &[file2.to_string()], output, &mut st)
        {
            return true;
        }
        if self.stopped() {
            return false;
        }
        let mut body = |writer: WriterHandle, ctx: &mut MuxContext| {
            let first = self.demux_list(&[file1.to_string()], writer.clone(), &mut |_| {}, ctx)?;
            self.require_media(&[file1.to_string()], &first, "first track")?;
            let second = self.demux_list(&[file2.to_string()], writer.clone(), &mut |_| {}, ctx)?;
            self.require_media(&[file2.to_string()], &second, "second track")?;
            progress(100);
            let mut all = first;
            all.extend(second);
            Ok(all)
        };
        let ok = self.remux(
            &mut st,
            output,
            temp_dir,
            &[vec![file1.to_string()], vec![file2.to_string()]],
            false,
            &mut body,
        );
        if ok || !self.may_fall_back(&st) {
            return ok;
        }
        // Callers pass the video first.
        self.merge_fallback(&[file1.to_string()], &[file2.to_string()], output, &mut st)
    }

    // ---- separate audio playlist + video playlist ----

    #[allow(clippy::too_many_arguments)]
    fn mux_streams_inner(
        &self,
        audio_segments: &[String],
        video_segments: &[String],
        output: &Path,
        progress: &mut dyn FnMut(i32),
        temp_dir: &str,
        discontinuous: bool,
    ) -> bool {
        let mut st = self.lock_state();
        st.output_kind = OutputKind::Remuxed;
        let keep = st.keep_original;
        if keep && self.keep_original_lists(video_segments, audio_segments, output, &mut st) {
            return true;
        }
        if self.stopped() {
            return false;
        }
        let mut body = |writer: WriterHandle, ctx: &mut MuxContext| {
            self.mux_lists(audio_segments, video_segments, writer, progress, ctx)
        };
        let ok = self.remux(
            &mut st,
            output,
            temp_dir,
            &[audio_segments.to_vec(), video_segments.to_vec()],
            discontinuous,
            &mut body,
        );
        if ok || !self.may_fall_back(&st) {
            return ok;
        }
        self.merge_fallback(video_segments, audio_segments, output, &mut st)
    }

    fn media(list: &[String]) -> Vec<String> {
        list.iter()
            .filter(|path| {
                fs::File::open(path)
                    .and_then(|f| f.metadata())
                    .map(|m| m.len() > 0)
                    .unwrap_or(false)
            })
            .cloned()
            .collect()
    }

    /// Separate playlists kept as one `.ts`: video primary; an empty list leaves the other alone.
    fn keep_original_lists(
        &self,
        video: &[String],
        audio: &[String],
        output: &Path,
        st: &mut MuxState,
    ) -> bool {
        let (primary, secondary): (Vec<String>, Vec<String>) = if video.is_empty() {
            (audio.to_vec(), Vec::new())
        } else {
            (video.to_vec(), audio.to_vec())
        };
        self.keep_ts(&[primary.clone(), secondary.clone()])
            && self.keep_as_ts(&primary, &secondary, output, st)
    }

    fn mux_lists(
        &self,
        audio_segments: &[String],
        video_segments: &[String],
        writer: WriterHandle,
        progress: &mut dyn FnMut(i32),
        ctx: &mut MuxContext,
    ) -> Result<Vec<Track>, MuxError> {
        let total = (video_segments.len() + audio_segments.len()).max(1) as i32;
        let mut done = 0i32;
        let mut video = SegmentSource::new(video_segments, writer.clone(), self.stop_flag.clone());
        let mut audio = SegmentSource::new(audio_segments, writer, self.stop_flag.clone());
        while !self.stopped() && (video.has_next() || audio.has_next()) {
            let next_video = if !audio.has_next() {
                true
            } else if !video.has_next() {
                false
            } else {
                video.done() <= audio.done()
            };
            if next_video {
                video.feed_next(ctx)?;
            } else {
                audio.feed_next(ctx)?;
            }
            done += 1;
            progress((done * 100 / total).min(100));
        }
        let video_tracks = video.finish(ctx);
        let audio_tracks = audio.finish(ctx);
        self.require_media(video_segments, &video_tracks, "video track")?;
        self.require_media(audio_segments, &audio_tracks, "audio track")?;
        let mut all = video_tracks;
        all.extend(audio_tracks);
        Ok(all)
    }

    // ---- core ----

    fn transmux(
        &self,
        st: &mut MuxState,
        output: &Path,
        temp_dir: &str,
        inputs: &[Vec<String>],
        discontinuous: bool,
        force_format: Option<&str>,
        body: &mut dyn FnMut(WriterHandle, &mut MuxContext) -> Result<Vec<Track>, MuxError>,
    ) -> bool {
        st.last_error = None;
        st.output_container = None;
        if st.fail_remux_for_test {
            st.last_error = Some(MuxError::new(MuxErrorKind::Io, "remux failed (test)"));
            return false;
        }
        let requested = self.container.clone().unwrap_or_else(|| {
            let name = output
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_default();
            name.rsplit_once('.')
                .map(|(_, ext)| ext.to_string())
                .unwrap_or_default()
        });
        let matroska_input = inputs
            .iter()
            .any(|list| !list.is_empty() && self.container_of(&list[0]) == Container::Mkv);
        let format = force_format
            .map(|s| s.to_string())
            .unwrap_or_else(|| MuxContainer::plan(Some(&requested), matroska_input, false));
        st.planned_format = Some(format.clone());

        let stop = self.stop_flag.clone();
        let mut writer: Box<dyn ContainerWriter> = if format == mux_container::OPUS {
            Box::new(OggWriter::with_options(
                output,
                Some(Path::new(temp_dir)),
                Some(Box::new(move || stop.load(Ordering::SeqCst))),
            ))
        } else if MuxContainer::is_matroska(&format) {
            let stop = self.stop_flag.clone();
            Box::new(MkvWriter::with_options(
                output,
                Some(Path::new(temp_dir)),
                "matroska",
                Some(Box::new(move || stop.load(Ordering::SeqCst))),
            ))
        } else {
            Box::new(Mp4Writer::new(output, discontinuous))
        };
        writer.set_repair_timeline(discontinuous);
        let fallback_inputs = inputs.to_vec();
        let fail_one_file = st.fail_one_file_fallbacks_for_test;
        writer.set_remux_check_fallback(Some(Box::new(move || {
            Self::lossless_fallback_for_lists(&fallback_inputs, fail_one_file)
        })));

        let shared = Rc::new(RefCell::new(writer));
        let handle = WriterHandle {
            inner: Rc::clone(&shared),
        };
        let spill = SampleSpill::open(Path::new(temp_dir));
        let mut ctx = MuxContext::new(&st.segment_info);
        let stopped = || self.stop_flag.load(Ordering::SeqCst);

        let result = std::panic::catch_unwind(AssertUnwindSafe(|| -> Result<bool, MuxError> {
            let tracks = body(handle.clone(), &mut ctx)?;
            // A track with frames but no decoder configuration can't be written.
            for t in &tracks {
                if !t.samples.is_empty() && !t.is_ready() {
                    ctx.lost.push(format!(
                        "{} track with no usable decoder configuration ({} frames)",
                        t.codec,
                        t.samples.size()
                    ));
                }
            }
            if !ctx.lost.is_empty() && !stopped() {
                return Err(MuxError::new(
                    MuxErrorKind::StreamLost,
                    format!("Streams the remux can't carry: {}", ctx.lost.join(", ")),
                ));
            }
            if ctx.mixed_containers {
                shared.borrow_mut().set_repair_timeline(true);
            }
            if stopped() {
                shared.borrow_mut().abort();
                return Ok(false);
            }
            if tracks.iter().all(|t| t.samples.is_empty()) {
                shared.borrow_mut().abort();
                return Err(MuxError::new(
                    MuxErrorKind::NoMedia,
                    "No audio or video found in the downloaded segments",
                ));
            }
            st.timeline_start_sec = shared.borrow().presentation_zero(&tracks);
            let ok = shared.borrow_mut().finish(&tracks);
            if !ok {
                let _ = fs::remove_file(output);
            } else {
                st.output_container = Some(format.clone());
            }
            Ok(ok)
        }));
        spill.close();

        match result {
            Ok(Ok(ok)) => ok,
            Ok(Err(err)) => {
                shared.borrow_mut().abort();
                if !self.stopped() {
                    st.last_error = Some(err);
                }
                false
            }
            Err(payload) => {
                shared.borrow_mut().abort();
                if !self.stopped() {
                    st.last_error = Some(panic_to_error(&payload));
                }
                false
            }
        }
    }

    /// Demuxes a (homogeneous) list of segments into `writer`, picking the demuxer by container.
    fn demux_list(
        &self,
        segments: &[String],
        writer: WriterHandle,
        progress: &mut dyn FnMut(i32),
        ctx: &mut MuxContext,
    ) -> Result<Vec<Track>, MuxError> {
        let mut source = SegmentSource::new(segments, writer, self.stop_flag.clone());
        while !self.stopped() && source.has_next() {
            source.feed_next(ctx)?;
            if !segments.is_empty() {
                progress((source.fed * 100 / segments.len()) as i32);
            }
        }
        Ok(source.finish(ctx))
    }

    /// A segment list's container, from its first segment: bytes, else name, else MP4.
    fn container_of(&self, first_segment: &str) -> Container {
        segment_probe::locate(Path::new(first_segment))
            .map(|l| l.container)
            .or_else(|| segment_probe::from_name(first_segment))
            .unwrap_or(Container::Mp4)
    }
}

fn single_init_fmp4(segments: &[String], located: &[Option<Located>]) -> bool {
    if segments.len() < 2
        || located
            .iter()
            .any(|it| it.map(|l| l.container) != Some(Container::Mp4))
    {
        return false;
    }
    let inits: Vec<usize> = segments
        .iter()
        .enumerate()
        .filter(|(i, _)| {
            top_level_boxes(&segments[*i], located[*i].expect("fmp4 located").offset)
                .contains("moov")
        })
        .map(|(i, _)| i)
        .collect();
    inits == vec![0]
        && (1..segments.len()).all(|i| {
            top_level_boxes(&segments[i], located[i].expect("fmp4 located").offset).contains("moof")
        })
}

fn top_level_boxes(path: &str, from: i64) -> HashSet<String> {
    let mut types = HashSet::new();
    let Ok(mut raf) = File::open(path) else {
        return types;
    };
    let length = raf.metadata().map(|m| m.len() as i64).unwrap_or(0);
    let mut pos = from;
    let mut h = [0u8; 16];
    while pos + 8 <= length && types.len() < 32 {
        if raf.seek(SeekFrom::Start(pos.max(0) as u64)).is_err()
            || raf.read_exact(&mut h[..8]).is_err()
        {
            break;
        }
        let mut size = u32::from_be_bytes([h[0], h[1], h[2], h[3]]) as i64;
        types.insert(String::from_utf8_lossy(&h[4..8]).into_owned());
        if size == 1 && pos + 16 <= length {
            if raf.read_exact(&mut h[8..16]).is_err() {
                break;
            }
            size = 0;
            for byte in &h[8..16] {
                size = (size << 8) | (*byte as i64 & 0xFF);
            }
        }
        if size < 8 {
            break;
        }
        pos += size;
    }
    types
}

fn is_out_of_space(error: Option<&str>) -> bool {
    let Some(error) = error else {
        return false;
    };
    let lower = error.to_ascii_lowercase();
    [
        "enospc",
        "no space left on device",
        "not enough space on the disk",
    ]
    .iter()
    .any(|needle| lower.contains(needle))
}

fn panic_to_error(payload: &(dyn Any + Send)) -> MuxError {
    if let Some(ex) = payload.downcast_ref::<TrackLostException>() {
        return MuxError::new(MuxErrorKind::TrackLost, ex.to_string());
    }
    if let Some(ex) = payload.downcast_ref::<RemuxCheckException>() {
        return MuxError::new(MuxErrorKind::RemuxCheck, ex.to_string());
    }
    let message = if let Some(text) = payload.downcast_ref::<String>() {
        text.clone()
    } else if let Some(text) = payload.downcast_ref::<&str>() {
        (*text).to_string()
    } else {
        "transmux failed".to_string()
    };
    MuxError::new(MuxErrorKind::Io, message)
}

/// One demuxer instance over part of a segment list.
struct Demux {
    container: Container,
    state: DemuxState,
    finished: bool,
}

enum DemuxState {
    Ts(TsDemuxer),
    Mkv(Box<MatroskaDemuxer>),
    Packed(Box<PackedAudioDemuxer>),
    Mp4(Box<Mp4Demuxer>),
    Flv(Box<FlvDemuxer>),
}

impl Demux {
    fn new(container: Container, writer: WriterHandle) -> Self {
        let state = match container {
            Container::Ts => DemuxState::Ts(TsDemuxer::new(Box::new(writer))),
            Container::Mkv => DemuxState::Mkv(Box::new(MatroskaDemuxer::new(Box::new(writer)))),
            Container::PackedAudio => {
                DemuxState::Packed(Box::new(PackedAudioDemuxer::new(Box::new(writer))))
            }
            Container::Mp4 => DemuxState::Mp4(Box::new(Mp4Demuxer::new(Box::new(writer)))),
            Container::Flv => DemuxState::Flv(Box::new(FlvDemuxer::new(Box::new(writer)))),
        };
        Self {
            container,
            state,
            finished: false,
        }
    }

    fn feed(&mut self, seg: &str, from: i64, stop: &AtomicBool) -> Result<(), MuxError> {
        match &mut self.state {
            DemuxState::Ts(demux) => {
                let mut input =
                    File::open(seg).map_err(|e| MuxError::new(MuxErrorKind::Io, e.to_string()))?;
                input
                    .seek(SeekFrom::Start(from.max(0) as u64))
                    .map_err(|e| MuxError::new(MuxErrorKind::Io, e.to_string()))?;
                let mut buffer = vec![0u8; 256 * 1024];
                while !stop.load(Ordering::SeqCst) {
                    let n = match input.read(&mut buffer) {
                        Ok(n) => n,
                        Err(e) => return Err(MuxError::new(MuxErrorKind::Io, e.to_string())),
                    };
                    if n == 0 {
                        break;
                    }
                    demux.feed(&buffer[..n], n);
                }
                Ok(())
            }
            DemuxState::Mkv(demux) => {
                demux.parse_segment(Path::new(seg), from);
                Ok(())
            }
            DemuxState::Packed(demux) => {
                demux.parse_segment(Path::new(seg), from);
                Ok(())
            }
            DemuxState::Mp4(demux) => {
                demux.parse_segment(Path::new(seg), from);
                Ok(())
            }
            DemuxState::Flv(demux) => {
                demux.parse_segment(Path::new(seg), from);
                Ok(())
            }
        }
    }

    fn finish(&mut self) {
        if self.finished {
            return;
        }
        self.finished = true;
        match &mut self.state {
            DemuxState::Ts(demux) => demux.finish(),
            DemuxState::Mkv(demux) => demux.finish(),
            DemuxState::Packed(demux) => demux.finish(),
            DemuxState::Mp4(demux) => demux.finish(),
            DemuxState::Flv(demux) => demux.finish(),
        }
    }

    fn tracks(&self) -> Vec<Track> {
        match &self.state {
            DemuxState::Ts(demux) => demux.tracks(),
            DemuxState::Mkv(demux) => demux.tracks(),
            DemuxState::Packed(demux) => demux.tracks(),
            DemuxState::Mp4(demux) => demux.tracks(),
            DemuxState::Flv(demux) => demux.tracks(),
        }
    }

    fn lost(&self) -> Vec<String> {
        match &self.state {
            DemuxState::Ts(demux) => demux.lost_streams.clone(),
            DemuxState::Mkv(demux) => demux.lost_streams.clone(),
            DemuxState::Flv(demux) => demux.lost_streams.clone(),
            _ => Vec::new(),
        }
    }

    fn section_start(&mut self) {
        if let DemuxState::Ts(demux) = &mut self.state {
            demux.section_start();
        }
    }

    /// Whether the demuxer can be left and fed again later.
    fn resumable(&self) -> bool {
        matches!(
            self.container,
            Container::Mp4 | Container::Mkv | Container::Flv
        )
    }
}

/// One playlist's segments fed one at a time into the demuxer for their container.
struct SegmentSource<'a> {
    segments: &'a [String],
    writer: WriterHandle,
    stop: Arc<AtomicBool>,
    fed: usize,
    first: Container,
    used: Vec<Demux>,
    active: Option<usize>,
    recorded: HashMap<usize, usize>,
    runs: Vec<Run>,
    switches: usize,
    shifted: usize,
    max_shift: i64,
    last_section: Option<i32>,
}

impl<'a> SegmentSource<'a> {
    fn new(segments: &'a [String], writer: WriterHandle, stop: Arc<AtomicBool>) -> Self {
        let first = if segments.is_empty() {
            Container::Mp4
        } else {
            segment_probe::locate(Path::new(&segments[0]))
                .map(|l| l.container)
                .or_else(|| segment_probe::from_name(&segments[0]))
                .unwrap_or(Container::Mp4)
        };
        Self {
            segments,
            writer,
            stop,
            fed: 0,
            first,
            used: Vec::new(),
            active: None,
            recorded: HashMap::new(),
            runs: Vec::new(),
            switches: 0,
            shifted: 0,
            max_shift: 0,
            last_section: None,
        }
    }

    fn has_next(&self) -> bool {
        self.fed < self.segments.len()
    }

    /// Share of the segments fed so far.
    fn done(&self) -> f64 {
        if self.segments.is_empty() {
            1.0
        } else {
            self.fed as f64 / self.segments.len() as f64
        }
    }

    fn feed_next(&mut self, ctx: &mut MuxContext) -> Result<(), MuxError> {
        let seg = self.segments[self.fed].clone();
        let found = segment_probe::locate(Path::new(&seg));
        let current_container = self.active.map(|i| self.used[i].container);
        let target = match current_container {
            None => self.first,
            Some(current) => match found {
                Some(found) if found.container != current => found.container,
                _ => current,
            },
        };
        let switched = match self.active {
            None => true,
            Some(i) => self.used[i].container != target,
        };
        let index = if !switched {
            self.active.expect("active demuxer")
        } else {
            self.switch_to(target, &seg, ctx)
        };
        // A discontinuity in the playlist before this segment: its section opens at a keyframe.
        let section = ctx.segment_info.get(&seg).map(|info| info.section);
        if section.is_some()
            && self.last_section.is_some()
            && section != self.last_section
            && !switched
        {
            self.used[index].section_start();
        }
        if let Some(section) = section {
            self.last_section = Some(section);
        }
        let from = self.start_of(found, target);
        let stop = self.stop.clone();
        self.used[index].feed(&seg, from, &stop)?;
        self.fed += 1;
        self.record();
        Ok(())
    }

    fn switch_to(&mut self, target: Container, _seg: &str, ctx: &mut MuxContext) -> usize {
        if let Some(left_idx) = self.active {
            self.switches += 1;
            ctx.mixed_containers = true;
            let resumable = self.used[left_idx].resumable();
            if !resumable {
                self.used[left_idx].finish();
                self.record();
            }
        }
        let existing = self
            .used
            .iter()
            .enumerate()
            .rev()
            .find(|(_, d)| d.container == target && !d.finished)
            .map(|(i, _)| i);
        let next = match existing {
            Some(index) => index,
            None => {
                let demux = Demux::new(target, self.writer.clone());
                self.used.push(demux);
                self.used.len() - 1
            }
        };
        self.active = Some(next);
        next
    }

    /// Notes the samples each track gained since the last call, as runs in reading order.
    fn record(&mut self) {
        let groups: Vec<Vec<Track>> = self.used.iter().map(|d| d.tracks()).collect();
        for group in groups {
            for t in group {
                let id = t.samples.identity();
                let n = t.samples.size();
                let before = self.recorded.get(&id).copied().unwrap_or(0);
                if n > before {
                    self.runs.push(Run {
                        track: t.clone(),
                        from: before,
                        to: n,
                    });
                    self.recorded.insert(id, n);
                }
            }
        }
    }

    /// Where this segment's media starts.
    fn start_of(&mut self, found: Option<Located>, container: Container) -> i64 {
        match found {
            Some(found) if found.container == container && found.offset != 0 => {
                self.shifted += 1;
                if found.offset > self.max_shift {
                    self.max_shift = found.offset;
                }
                found.offset
            }
            _ => 0,
        }
    }

    fn finish(&mut self, ctx: &mut MuxContext) -> Vec<Track> {
        if self.segments.is_empty() {
            return Vec::new();
        }
        let _ = (self.first, self.shifted, self.max_shift);
        for d in &mut self.used {
            d.finish();
        }
        self.record();
        for d in &self.used {
            for stream in d.lost() {
                if !ctx.lost.contains(&stream) {
                    ctx.lost.push(stream);
                }
            }
        }
        let _ = self.switches;
        if self.used.len() == 1 {
            self.used[0].tracks()
        } else {
            let groups: Vec<Vec<Track>> = self.used.iter().map(|d| d.tracks()).collect();
            TrackMerge::merge(&self.runs, &groups)
        }
    }
}

impl Muxer for TransmuxingMuxer {
    fn mux(
        &self,
        segments: &[String],
        output: &Path,
        progress: &mut dyn FnMut(i32),
        temp_dir: &str,
        _independent_segment: bool,
        _is_mp4: bool,
        discontinuous: bool,
    ) -> bool {
        self.mux_inner(segments, output, progress, temp_dir, discontinuous)
    }

    fn mux_two_files(
        &self,
        file1: &str,
        file2: &str,
        output: &Path,
        progress: &mut dyn FnMut(i32),
        temp_dir: &str,
    ) -> bool {
        self.mux_two_files_inner(file1, file2, output, progress, temp_dir)
    }

    fn mux_streams(
        &self,
        audio_segments: &[String],
        video_segments: &[String],
        output: &Path,
        progress: &mut dyn FnMut(i32),
        temp_dir: &str,
        _independent_segment: bool,
        _is_mp4: bool,
        discontinuous: bool,
    ) -> bool {
        self.mux_streams_inner(
            audio_segments,
            video_segments,
            output,
            progress,
            temp_dir,
            discontinuous,
        )
    }

    fn stop(&self) {
        self.stop_flag.store(true, Ordering::SeqCst);
    }

    fn timeline_start_sec(&self) -> Option<f64> {
        self.lock_state().timeline_start_sec
    }

    fn last_error(&self) -> Option<String> {
        self.lock_state()
            .last_error
            .as_ref()
            .map(|e| e.message.clone())
    }

    fn output_container(&self) -> Option<String> {
        self.lock_state().output_container.clone()
    }

    fn output_kind(&self) -> OutputKind {
        self.lock_state().output_kind
    }

    fn set_segment_info(&self, info: BTreeMap<String, SegmentInfo>) {
        self.lock_state().segment_info = info;
    }

    fn set_keep_original_format(&self, keep: bool) {
        self.lock_state().keep_original = keep;
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    use crate::engines::xdm::mp4_writer::Mp4Writer;
    use crate::engines::xdm::sample_codec::Codec;
    use std::path::PathBuf;

    struct DiscardSink;

    impl SampleSink for DiscardSink {
        fn write_sample_data(&mut self, _data: &[u8], _offset: usize, _length: usize) -> i64 {
            0
        }
    }

    fn temp_dir(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "qw-transmuxing-muxer-{}-{}",
            std::process::id(),
            name
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(dir.join("tmp")).unwrap();
        dir
    }

    fn write_aac_mp4(path: &Path) {
        let mut writer = Mp4Writer::new(path, false);
        let mut track = Track::new(Codec::Aac);
        track.timescale = 48_000;
        track.sample_rate = 48_000;
        track.channel_count = 2;
        track.audio_specific_config = Some(vec![0x12, 0x10]);
        for i in 0..4 {
            let data = vec![i as u8 + 1; 10];
            let at = writer.write_sample_data(&data, 0, data.len());
            track
                .samples
                .add(at, 10, i as i64 * 1024, i as i64 * 1024, true, 1);
        }
        track.samples.set_last_duration(1024);
        assert!(writer.finish(&[track]));
    }

    #[test]
    fn transmuxes_mp4_segment_into_matroska_and_reports_container() {
        let dir = temp_dir("mp4-to-mkv");
        let segment = dir.join("seg1.mp4");
        write_aac_mp4(&segment);
        let output = dir.join("out.webm");
        let muxer = TransmuxingMuxer::new("", Some("webm".to_string()));
        let mut seen = Vec::new();
        let ok = muxer.mux(
            &[segment.to_string_lossy().into_owned()],
            &output,
            &mut |p| seen.push(p),
            dir.join("tmp").to_str().unwrap(),
            false,
            false,
            false,
        );
        assert!(ok, "mux failed: {:?}", muxer.last_error());
        assert_eq!(muxer.output_container().as_deref(), Some("mkv"));
        assert_eq!(muxer.output_kind(), OutputKind::Remuxed);
        assert!(!seen.is_empty());
        assert_eq!(seen.last(), Some(&100));
        assert!(muxer.timeline_start_sec().is_some());
        assert!(muxer.last_error().is_none());

        let mut demux = MatroskaDemuxer::new(Box::new(DiscardSink));
        demux.parse_segment(&output, 0);
        demux.finish();
        let tracks = demux.tracks();
        assert_eq!(tracks.len(), 1);
        assert_eq!(tracks[0].codec, Codec::Aac);
        assert_eq!(tracks[0].samples.size(), 4);
        let total: i64 = (0..4)
            .map(|i| tracks[0].samples.sample_size(i) as i64)
            .sum();
        assert_eq!(total, 40);
    }

    #[test]
    fn publish_as_is_copies_unrecognised_but_known_foreign_container() {
        let dir = temp_dir("publish-as-is");
        let segment = dir.join("segment.flv");
        let mut bytes = b"FLV\x01\x00\x00\x00\x00\x09\x00\x00\x00\x00".to_vec();
        bytes.extend_from_slice(b"payload-bytes");
        fs::write(&segment, &bytes).unwrap();
        let output = dir.join("out.flv");
        let muxer = TransmuxingMuxer::new("", None);
        muxer.set_fail_remux_for_test(true);
        let ok = muxer.mux(
            &[segment.to_string_lossy().into_owned()],
            &output,
            &mut |_| {},
            dir.join("tmp").to_str().unwrap(),
            false,
            false,
            false,
        );
        assert!(ok, "fallback failed: {:?}", muxer.last_error());
        assert_eq!(muxer.output_kind(), OutputKind::AsIs);
        assert_eq!(muxer.output_container().as_deref(), Some("flv"));
        assert_eq!(fs::read(&output).unwrap(), bytes);
    }

    #[test]
    fn no_media_reports_reason_and_removes_output() {
        let dir = temp_dir("no-media");
        let segment = dir.join("seg.mp4");
        write_aac_mp4(&segment);
        // Valid output path but the demuxer list is empty: nothing to write.
        let output = dir.join("out.mkv");
        let muxer = TransmuxingMuxer::new("", Some("mkv".to_string()));
        muxer.set_fail_one_file_fallbacks_for_test(true);
        let ok = muxer.mux(
            &[],
            &output,
            &mut |_| {},
            dir.join("tmp").to_str().unwrap(),
            false,
            false,
            false,
        );
        assert!(!ok);
        assert!(!output.exists());
        // There is no non-empty track, so the one-file fallback also fails (nothing to copy).
        let err = muxer.last_error().unwrap_or_default();
        assert!(
            err.contains("No audio or video"),
            "unexpected error: {err:?}"
        );
    }

    #[test]
    fn track_merge_renumbers_slots_and_rescales_samples() {
        let mut a = Track::new(Codec::Aac);
        a.timescale = 48_000;
        a.sample_rate = 48_000;
        a.channel_count = 2;
        a.audio_specific_config = Some(vec![0x12, 0x10]);
        a.samples.add(0, 5, 1024, 0, true, 1);
        a.samples.add(10, 5, 2048, 1024, true, 1);
        let mut b = Track::new(Codec::Aac);
        b.timescale = 24_000;
        b.sample_rate = 48_000;
        b.channel_count = 2;
        b.audio_specific_config = Some(vec![0x12, 0x10]);
        b.samples.add(20, 6, 1024, 0, true, 1);
        let runs = vec![
            Run {
                track: a.clone(),
                from: 0,
                to: 1,
            },
            Run {
                track: b.clone(),
                from: 0,
                to: 1,
            },
            Run {
                track: a.clone(),
                from: 1,
                to: 2,
            },
        ];
        let merged = TrackMerge::merge(&runs, &[vec![a], vec![b]]);
        assert_eq!(merged.len(), 1);
        assert_eq!(merged[0].codec, Codec::Aac);
        assert_eq!(merged[0].samples.size(), 3);
        // Scaled to the merged track's timescale (the first source's, 48 kHz).
        assert_eq!(merged[0].timescale, 48_000);
        assert_eq!(merged[0].samples.pts(0), 1024);
        assert_eq!(merged[0].samples.pts(1), 2048);
        assert_eq!(merged[0].samples.pts(2), 2048);
        assert_eq!(merged[0].samples.sample_size(0), 5);
        assert_eq!(merged[0].samples.sample_size(2), 5);

        // A second merge group with the same track count reuses the same slots in order.
        let mut v = Track::new(Codec::VP9);
        v.timescale = 90_000;
        v.width = 640;
        v.height = 360;
        v.sample_entry_box = Some(vec![0, 0, 0, 8, b'v', b'p', b'0', b'9']);
        v.samples.add(0, 4, 3000, 0, true, 1);
        let merged2 = TrackMerge::merge(
            &[Run {
                track: v.clone(),
                from: 0,
                to: 1,
            }],
            &[vec![v]],
        );
        assert_eq!(merged2.len(), 1);
        assert_eq!(merged2[0].codec, Codec::VP9);
        assert_eq!(merged2[0].samples.size(), 1);
    }
}

/// 上游 `NoMediaException`：分段里没有可识别的音频或视频。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NoMediaException(pub String);

impl std::fmt::Display for NoMediaException {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for NoMediaException {}

/// 上游 `StreamLostException`：重封装会漏掉音频或视频流（读取器/写入器都不支持的编码）。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StreamLostException(pub String);

impl std::fmt::Display for StreamLostException {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for StreamLostException {}

/// 上游 `UnsupportedContainerException`：合并时或分段无法直接拼接时的未知容器。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct UnsupportedContainerException(pub String);

impl std::fmt::Display for UnsupportedContainerException {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for UnsupportedContainerException {}
