//! 逐行移植自 XDM `media/muxer/transmux/mkv/MkvWriter.kt`：
//! 把解复用后的 `Track` 写成 Matroska/WebM（`.mkv`/`.webm`）：EBML 头、Info、Tracks、
//! 按 DTS 交错的 Cluster/SimpleBlock、Cues 与 SeekHead；采样字节先落 spool 文件，
//! finish 时回拷，Segment/Cluster 的保留大小与 SeekHead/Cues 位置在结尾统一回填。
//!
//! 上游：XDM https://github.com/subhra74/xdm
//! Copyright 2026 Subhra Das Gupta
//! SPDX-License-Identifier: GPL-3.0-or-later WITH AdditionRef-XDM-Android-Official-Store-Builds
//! 本项目按 AGPL-3.0-or-later 兼容方式并入，保留上游版权与许可声明。

use std::fs::{self, File, OpenOptions};
use std::io::{BufWriter, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};

use super::super::box_buf::BoxBuf;
use super::super::codec_boxes::{CodecBoxes, OTI_MPEG1_VIDEO};
use super::super::container_writer::ContainerWriter;
use super::super::es_common::SampleSink;
use super::super::remux_check::{RemuxCheck, RemuxCheckException};
use super::super::sample_codec::{Codec, DisplayMatrix};
use super::super::sample_entries::SampleEntries;
use super::super::sample_track::{upper_median, Track};
use super::super::timeline::{
    leading_window, prepare as timeline_prepare, presentation_start_for_track,
};
use super::ebml_writer::{Ebml, EbmlBuf};
use super::TrackLostException;

const PCM_BLOCK_MS: i64 = 20;
/// Bytes reserved after the Segment header for the SeekHead (three entries) and its Void padding.
const SEEK_HEAD_SPACE: usize = 96;
const MAX_CLUSTER_REL_MS: i64 = 30_000;
const VIDEO_FOURCCS: [&str; 17] = [
    "avc1", "avc3", "hev1", "hvc1", "vp08", "vp09", "av01", "dva1", "dvav", "dvh1", "dvhe", "dav1",
    "vvc1", "vvi1", "jpeg", "mjpa", "mjpb",
];
const DOLBY_VISION_BOXES: [&str; 3] = ["dvcC", "dvvC", "dvwC"];

enum MkvError {
    Cancelled,
    TrackLost(String),
    RemuxCheck(String),
}

struct DolbyVisionConfig {
    kind: String,
    record: Vec<u8>,
}

struct TrackPlan {
    track_number: i32,
    codec_id: String,
    codec_private: Option<Vec<u8>>,
    dolby_vision: Option<DolbyVisionConfig>,
    pcm: bool,
    /// After `Timeline.prepare`: where the track's presentation starts (video: its first keyframe).
    start: i64,
    leading: usize,
}

impl TrackPlan {
    /// A leading picture presented before the first keyframe (RASL, open-GOP B-frames): MP4 hides it
    /// behind the edit list; Matroska has none, so it is left out.
    fn left_out(&self, track: &Track, i: usize) -> bool {
        i < self.leading && track.samples.pts(i) < self.start
    }
}

struct Entry {
    plan_index: usize,
    file_offset: i64,
    size: i32,
    keyframe: bool,
    abs_ms: i64,
}

/// 上游 `MkvWriter`。
pub struct MkvWriter {
    output: PathBuf,
    spool_file: PathBuf,
    spool: Option<BufWriter<File>>,
    spool_pos: i64,
    /// The EBML DocType: `webm` for a `.webm` output, else `matroska`.
    doc_type: String,
    /// Checked between clusters while finish copies the spool out: true drops the output.
    cancelled: Option<Box<dyn FnMut() -> bool>>,
    repair_timeline: bool,
    remux_check_fallback: Option<Box<dyn FnMut() -> bool>>,
    out: Option<BufWriter<File>>,
    position: i64,
    /// (placeholder file position, size value) for reserved 8-byte size fields to patch at close.
    size_patches: Vec<(i64, i64)>,
    /// Byte patches (file position, bytes) applied at close: the SeekHead.
    byte_patches: Vec<(i64, Vec<u8>)>,
    /// Cue points as (time ms, track number, cluster position from the segment data) triples.
    cues: Vec<i64>,
    cue_count: usize,
    /// File position where the Segment's data starts: SeekHead and Cues positions count from here.
    seg_content_start: i64,
}

impl MkvWriter {
    pub fn new(output: impl AsRef<Path>, spool_dir: Option<&Path>) -> Self {
        Self::with_options(output, spool_dir, "matroska", None)
    }

    pub fn with_options(
        output: impl AsRef<Path>,
        spool_dir: Option<&Path>,
        doc_type: &str,
        cancelled: Option<Box<dyn FnMut() -> bool>>,
    ) -> Self {
        let output = output.as_ref().to_path_buf();
        let dir = spool_dir.map(|d| d.to_path_buf()).unwrap_or_else(|| {
            output
                .parent()
                .filter(|p| !p.as_os_str().is_empty())
                .map(|p| p.to_path_buf())
                .unwrap_or_else(|| PathBuf::from("."))
        });
        let name = output
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_else(|| "output".to_string());
        let spool_file = dir.join(format!("{name}.spool"));
        let spool = BufWriter::with_capacity(
            1 << 20,
            OpenOptions::new()
                .create(true)
                .write(true)
                .truncate(true)
                .open(&spool_file)
                .expect("open mkv spool"),
        );
        Self {
            output,
            spool_file,
            spool: Some(spool),
            spool_pos: 0,
            doc_type: doc_type.to_string(),
            cancelled,
            repair_timeline: false,
            remux_check_fallback: None,
            out: None,
            position: 0,
            size_patches: Vec::new(),
            byte_patches: Vec::new(),
            cues: vec![0; 3 * 1024],
            cue_count: 0,
            seg_content_start: 0,
        }
    }

    fn write_raw(&mut self, bytes: &[u8]) {
        self.out
            .as_mut()
            .expect("mkv output closed")
            .write_all(bytes)
            .expect("write mkv");
        self.position += bytes.len() as i64;
    }

    fn write_raw_vec(&mut self, bytes: Vec<u8>) {
        self.write_raw(&bytes);
    }

    // ---- header / info / tracks ----

    /// `doc_type_version` 4 when BlockAdditionMapping (Matroska v4) is used; readers only need v2.
    fn write_ebml_header(&mut self, doc_type_version: i64) {
        let doc_type = self.doc_type.clone();
        let mut b = EbmlBuf::new();
        b.master(Ebml::EBML, |e| {
            e.uint(Ebml::EBML_VERSION, 1);
            e.uint(Ebml::EBML_READ_VERSION, 1);
            e.uint(Ebml::EBML_MAX_ID_LENGTH, 4);
            e.uint(Ebml::EBML_MAX_SIZE_LENGTH, 8);
            e.str(Ebml::DOC_TYPE, &doc_type);
            e.uint(Ebml::DOC_TYPE_VERSION, doc_type_version);
            e.uint(Ebml::DOC_TYPE_READ_VERSION, 2);
        });
        self.write_raw_vec(b.to_byte_array());
    }

    fn build_info(duration_ms: i64) -> Vec<u8> {
        let mut b = EbmlBuf::new();
        b.master(Ebml::INFO, |i| {
            i.uint(Ebml::TIMECODE_SCALE, 1_000_000);
            if duration_ms > 0 {
                i.float(Ebml::DURATION, duration_ms as f64);
            }
            i.str(Ebml::MUXING_APP, "xdm-transmuxer");
            i.str(Ebml::WRITING_APP, "xdm-transmuxer");
        });
        b.to_byte_array()
    }

    fn build_tracks(plans: &[TrackPlan], tracks: &[Track]) -> Vec<u8> {
        let mut b = EbmlBuf::new();
        b.master(Ebml::TRACKS, |tracks_buf| {
            for (pi, p) in plans.iter().enumerate() {
                let t = &tracks[pi];
                tracks_buf.master(Ebml::TRACK_ENTRY, |entry| {
                    entry.uint(Ebml::TRACK_NUMBER, p.track_number as i64);
                    entry.uint(Ebml::TRACK_UID, p.track_number as i64);
                    entry.uint(
                        Ebml::TRACK_TYPE,
                        if t.codec.is_video() {
                            Ebml::TRACK_TYPE_VIDEO
                        } else {
                            Ebml::TRACK_TYPE_AUDIO
                        },
                    );
                    entry.uint(Ebml::FLAG_LACING, 0);
                    // Only the first track of each type is the default.
                    let first_of_type = plans
                        .iter()
                        .enumerate()
                        .find(|(qi, _q)| tracks[*qi].codec.is_video() == t.codec.is_video())
                        .map(|(qi, _)| qi)
                        .unwrap_or(pi);
                    if first_of_type != pi {
                        entry.uint(Ebml::FLAG_DEFAULT, 0);
                    }
                    entry.str(Ebml::LANGUAGE, t.language.as_deref().unwrap_or("und"));
                    entry.str(Ebml::CODEC_ID, &p.codec_id);
                    let frame_duration = frame_duration_ns(t);
                    if frame_duration > 0 {
                        entry.uint(Ebml::DEFAULT_DURATION, frame_duration);
                    }
                    if let Some(private) = &p.codec_private {
                        if !private.is_empty() {
                            entry.bin(Ebml::CODEC_PRIVATE, private);
                        }
                    }
                    if t.codec_delay_ns > 0 {
                        entry.uint(Ebml::CODEC_DELAY, t.codec_delay_ns);
                    }
                    let pre_roll = if t.seek_pre_roll_ns > 0 {
                        t.seek_pre_roll_ns
                    } else if p.codec_id == "A_OPUS" {
                        80_000_000
                    } else {
                        0
                    };
                    if pre_roll > 0 {
                        entry.uint(Ebml::SEEK_PRE_ROLL, pre_roll);
                    }
                    if let Some(dv) = &p.dolby_vision {
                        entry.master(Ebml::BLOCK_ADDITION_MAPPING, |m| {
                            m.str(
                                Ebml::BLOCK_ADD_ID_NAME,
                                &format!("Dolby Vision configuration {}", dv.kind),
                            );
                            m.uint(Ebml::BLOCK_ADD_ID_TYPE, fourcc_value(&dv.kind));
                            m.bin(Ebml::BLOCK_ADD_ID_EXTRA_DATA, &dv.record);
                        });
                    }
                    if t.codec.is_video() {
                        entry.master(Ebml::VIDEO, |v| {
                            v.uint(Ebml::PIXEL_WIDTH, t.width.max(1) as i64);
                            v.uint(Ebml::PIXEL_HEIGHT, t.height.max(1) as i64);
                            if let Some(matrix) = &t.matrix {
                                if let Some([yaw, roll]) = DisplayMatrix::to_pose(matrix) {
                                    v.master(Ebml::PROJECTION, |pr| {
                                        if yaw != 0.0 {
                                            pr.float(Ebml::PROJECTION_POSE_YAW, yaw);
                                        }
                                        if roll != 0.0 {
                                            pr.float(Ebml::PROJECTION_POSE_ROLL, roll);
                                        }
                                    });
                                }
                            }
                        });
                    } else {
                        entry.master(Ebml::AUDIO, |a| {
                            if t.sample_rate > 0 {
                                a.float(Ebml::SAMPLING_FREQUENCY, t.sample_rate as f64);
                            }
                            a.uint(Ebml::CHANNELS, t.channel_count.max(1) as i64);
                            if t.audio_bit_depth > 0 {
                                a.uint(Ebml::BIT_DEPTH, t.audio_bit_depth as i64);
                            }
                        });
                    }
                });
            }
        });
        b.to_byte_array()
    }

    // ---- clusters ----

    /// Merges all tracks' samples into one stream; each track keeps decode order, interleaved by DTS.
    fn next_entry(
        plans: &[TrackPlan],
        tracks: &[Track],
        cursors: &mut [usize],
        global_min_ms: i64,
    ) -> Option<Entry> {
        loop {
            let mut best: Option<usize> = None;
            let mut best_dts_ms = i64::MAX;
            for (i, _p) in plans.iter().enumerate() {
                let samples = &tracks[i].samples;
                if cursors[i] >= samples.size() {
                    continue;
                }
                let dts_ms = ms_of(samples.dts(cursors[i]), tracks[i].timescale);
                if dts_ms < best_dts_ms {
                    best = Some(i);
                    best_dts_ms = dts_ms;
                }
            }
            let Some(best) = best else {
                return None;
            };
            let p = &plans[best];
            let track = &tracks[best];
            let samples = &track.samples;
            let first = cursors[best];
            cursors[best] += 1;
            if p.left_out(track, first) {
                continue;
            }
            let mut size = samples.sample_size(first);
            if p.pcm {
                // MP4 stores PCM one audio frame per sample: join contiguous frames into ~20 ms blocks.
                let limit = samples.pts(first) + PCM_BLOCK_MS * track.timescale as i64 / 1000;
                while cursors[best] < samples.size() {
                    let next = cursors[best];
                    if samples.file_offset(next) != samples.file_offset(first) + size as i64
                        || samples.pts(next) >= limit
                    {
                        break;
                    }
                    size += samples.sample_size(next);
                    cursors[best] += 1;
                }
            }
            return Some(Entry {
                plan_index: best,
                file_offset: samples.file_offset(first),
                size,
                keyframe: samples.is_keyframe(first),
                abs_ms: ms_of(samples.pts(first), track.timescale) - global_min_ms,
            });
        }
    }

    fn write_clusters(
        &mut self,
        plans: &[TrackPlan],
        tracks: &[Track],
        global_min_ms: i64,
    ) -> Result<(), MkvError> {
        let mut cursors = vec![0usize; plans.len()];
        let any_video = tracks.iter().any(|t| t.codec.is_video());
        let mut spool_in = File::open(&self.spool_file).expect("open mkv spool for reading");
        let mut copy_buf = [0u8; 64 * 1024];
        let mut cluster_time_ms: i64 = -1;
        let mut cluster_has_video = false;
        let mut cluster_patch_pos: i64 = -1;
        let mut cluster_content_start: i64 = -1;
        let mut cluster_pos: i64 = 0;

        while let Some(e) = Self::next_entry(plans, tracks, &mut cursors, global_min_ms) {
            let plan = &plans[e.plan_index];
            let is_video = tracks[e.plan_index].codec.is_video();
            let is_video_key = is_video && e.keyframe;
            let rel = if cluster_time_ms < 0 {
                0
            } else {
                e.abs_ms - cluster_time_ms
            };
            // A block's time is a signed 16-bit offset from its cluster's.
            let need_new_cluster = cluster_time_ms < 0
                || rel > MAX_CLUSTER_REL_MS
                || rel < i16::MIN as i64
                || (any_video && is_video_key && cluster_has_video)
                || (!any_video && rel > 2_000);
            if need_new_cluster {
                if self.cancelled.as_mut().map(|cb| cb()).unwrap_or(false) {
                    return Err(MkvError::Cancelled);
                }
                if cluster_patch_pos >= 0 {
                    self.size_patches
                        .push((cluster_patch_pos, self.position - cluster_content_start));
                }
                cluster_time_ms = e.abs_ms;
                cluster_pos = self.position - self.seg_content_start;
                // Audio-only: every cluster is a seek point (video: its keyframes, below).
                if !any_video {
                    self.add_cue(cluster_time_ms, plan.track_number as i64, cluster_pos);
                }
                self.write_raw(&Ebml::id_bytes(Ebml::CLUSTER));
                cluster_patch_pos = self.position;
                self.write_raw(&Ebml::reserved_size_bytes(0));
                cluster_content_start = self.position;
                // Timecode (absolute cluster time, in TimecodeScale ticks).
                let tc = Ebml::uint_bytes(cluster_time_ms);
                self.write_raw(&Ebml::id_bytes(Ebml::TIMECODE));
                self.write_raw(&Ebml::size_bytes(tc.len() as i64));
                self.write_raw(&tc);
                cluster_has_video = false;
            }
            let _ = &plan;
            if is_video_key {
                self.add_cue(e.abs_ms, plan.track_number as i64, cluster_pos);
            }
            self.write_simple_block(
                &e,
                plan,
                tracks,
                (e.abs_ms - cluster_time_ms) as i32,
                &mut spool_in,
                &mut copy_buf,
            );
            if is_video {
                cluster_has_video = true;
            }
        }
        if cluster_patch_pos >= 0 {
            self.size_patches
                .push((cluster_patch_pos, self.position - cluster_content_start));
        }
        drop(spool_in);
        Ok(())
    }

    fn write_simple_block(
        &mut self,
        e: &Entry,
        plan: &TrackPlan,
        tracks: &[Track],
        rel_ms: i32,
        spool_in: &mut File,
        copy_buf: &mut [u8],
    ) {
        let track = &tracks[e.plan_index];
        let track_num = Ebml::size_bytes(plan.track_number as i64); // track number is an EBML vint
        let keyframe = e.keyframe || !track.codec.is_video();
        let flags: u8 = if keyframe { 0x80 } else { 0x00 };
        let block_header_len = track_num.len() + 2 + 1;
        let block_size = block_header_len as i64 + e.size as i64;

        self.write_raw(&Ebml::id_bytes(Ebml::SIMPLE_BLOCK));
        self.write_raw(&Ebml::size_bytes(block_size));
        self.write_raw(&track_num);
        self.write_raw(&[((rel_ms >> 8) & 0xFF) as u8, (rel_ms & 0xFF) as u8]);
        self.write_raw(&[flags]);

        // Stream the frame payload straight from the spool.
        spool_in
            .seek(SeekFrom::Start(e.file_offset.max(0) as u64))
            .expect("seek mkv spool");
        let mut remaining = e.size;
        while remaining > 0 {
            let want = (remaining as usize).min(copy_buf.len());
            let n = spool_in.read(&mut copy_buf[..want]).unwrap_or(0);
            if n == 0 {
                break;
            }
            self.out
                .as_mut()
                .expect("mkv output closed")
                .write_all(&copy_buf[..n])
                .expect("write mkv block");
            self.position += n as i64;
            remaining -= n as i32;
        }
    }

    fn add_cue(&mut self, time_ms: i64, track_number: i64, cluster_pos: i64) {
        if 3 * (self.cue_count + 1) > self.cues.len() {
            let new_len = self.cues.len() * 2;
            self.cues.resize(new_len, 0);
        }
        self.cues[3 * self.cue_count] = time_ms;
        self.cues[3 * self.cue_count + 1] = track_number;
        self.cues[3 * self.cue_count + 2] = cluster_pos;
        self.cue_count += 1;
    }

    /// The Cues element, written in pieces so a long stream's index isn't built twice in memory.
    fn write_cues(&mut self) {
        let mut points: Vec<Vec<u8>> = Vec::with_capacity(self.cue_count);
        let mut total: i64 = 0;
        for i in 0..self.cue_count {
            let mut b = EbmlBuf::new();
            b.master(Ebml::CUE_POINT, |cp| {
                cp.uint(Ebml::CUE_TIME, self.cues[3 * i]);
                cp.master(Ebml::CUE_TRACK_POSITIONS, |tp| {
                    tp.uint(Ebml::CUE_TRACK, self.cues[3 * i + 1]);
                    tp.uint(Ebml::CUE_CLUSTER_POSITION, self.cues[3 * i + 2]);
                });
            });
            let p = b.to_byte_array();
            total += p.len() as i64;
            points.push(p);
        }
        self.write_raw(&Ebml::id_bytes(Ebml::CUES));
        self.write_raw(&Ebml::size_bytes(total));
        for p in points {
            self.write_raw(&p);
        }
    }

    /// A Void element of exactly `total` bytes (header included; at least 2).
    fn void_element(total: usize) -> Vec<u8> {
        let mut b = vec![0u8; total];
        b[0] = Ebml::VOID as u8;
        b[1] = (0x80 | (total - 2)) as u8;
        b
    }

    /// The SeekHead for `entries` (element ID, position from the segment data), padded with a Void.
    fn build_seek_head(entries: &[(i64, i64)]) -> Vec<u8> {
        let mut b = EbmlBuf::new();
        b.master(Ebml::SEEK_HEAD, |sh| {
            for (id, pos) in entries {
                sh.master(Ebml::SEEK, |seek| {
                    seek.bin(Ebml::SEEK_ID, &Ebml::id_bytes(*id));
                    seek.bin(Ebml::SEEK_POSITION, &(*pos as u64).to_be_bytes());
                });
            }
        });
        let head = b.to_byte_array();
        let rest = SEEK_HEAD_SPACE - head.len();
        assert!(
            rest >= 2,
            "SeekHead of {} bytes doesn't fit its reserved space",
            head.len()
        );
        let mut out = head;
        out.extend_from_slice(&Self::void_element(rest));
        out
    }

    fn finish_inner(&mut self, tracks: &[Track]) -> Result<bool, MkvError> {
        if let Some(mut spool) = self.spool.take() {
            spool.flush().expect("flush mkv spool");
            drop(spool);
        }
        let mut usable: Vec<Track> = tracks
            .iter()
            .filter(|t| !t.samples.is_empty() && t.is_ready())
            .cloned()
            .collect();
        if usable.is_empty() {
            let _ = fs::remove_file(&self.spool_file);
            return Ok(false);
        }

        let mut plans: Vec<TrackPlan> = Vec::with_capacity(usable.len());
        for (idx, t) in usable.iter_mut().enumerate() {
            let Some((codec_id, codec_private)) = self.resolve_codec(t) else {
                let suffix = t
                    .sample_entry_box
                    .as_ref()
                    .map(|box_bytes| {
                        let fourcc = if box_bytes.len() >= 8 {
                            String::from_utf8_lossy(&box_bytes[4..8]).into_owned()
                        } else {
                            String::new()
                        };
                        format!(" ({fourcc})")
                    })
                    .unwrap_or_default();
                let message = format!(
                    "Matroska has no codec ID for the {} track{}",
                    t.codec, suffix
                );
                let _ = fs::remove_file(&self.spool_file);
                return Err(MkvError::TrackLost(message));
            };
            let dolby_vision = dolby_vision_config(t);
            let pcm = codec_id.starts_with("A_PCM/");
            plans.push(TrackPlan {
                track_number: idx as i32 + 1,
                codec_id,
                codec_private,
                dolby_vision,
                pcm,
                start: 0,
                leading: 0,
            });
        }
        if plans.is_empty() {
            let _ = fs::remove_file(&self.spool_file);
            return Ok(false);
        }

        // The shared timeline step (as in the MP4 writer): sections back to back, jumps repaired.
        timeline_prepare(&mut usable, self.repair_timeline);
        {
            let fallback = self
                .remux_check_fallback
                .as_mut()
                .map(|f| f.as_mut() as &mut dyn FnMut() -> bool);
            if let Err(ex) = RemuxCheck::review(&usable, false, fallback) {
                let _ = fs::remove_file(&self.spool_file);
                return Err(MkvError::RemuxCheck(ex.message));
            }
        }
        for (idx, p) in plans.iter_mut().enumerate() {
            p.start = presentation_start_for_track(&usable[idx]);
            p.leading = leading_window(&usable[idx]);
        }

        // Normalize all tracks to a common zero so no absolute Matroska timecode is negative.
        let mut global_min_ms = i64::MAX;
        let mut end_ms = i64::MIN;
        for (idx, t) in usable.iter().enumerate() {
            let p = &plans[idx];
            let s = &t.samples;
            for i in 0..s.size() {
                if p.left_out(t, i) {
                    continue;
                }
                global_min_ms = global_min_ms.min(ms_of(s.pts(i), t.timescale));
                end_ms = end_ms.max(ms_of(
                    s.pts(i).wrapping_add(s.duration(i).max(0)),
                    t.timescale,
                ));
            }
        }
        let duration_ms = end_ms.wrapping_sub(global_min_ms);

        let file = OpenOptions::new()
            .create(true)
            .write(true)
            .truncate(true)
            .open(&self.output)
            .expect("open mkv output");
        self.out = Some(BufWriter::with_capacity(1 << 20, file));
        self.position = 0;
        self.size_patches.clear();
        self.byte_patches.clear();
        self.cue_count = 0;
        self.cues.fill(0);

        let doc_type_version = if plans.iter().any(|p| p.dolby_vision.is_some()) {
            4
        } else {
            2
        };
        self.write_ebml_header(doc_type_version);
        // Segment: reserved size, back-patched once all children are written.
        self.write_raw(&Ebml::id_bytes(Ebml::SEGMENT));
        let seg_patch = self.position;
        self.write_raw(&Ebml::reserved_size_bytes(0));
        let seg_content_start = self.position;
        self.seg_content_start = seg_content_start;

        // Room for the SeekHead, written at the end once the Cues position is known.
        let seek_head_pos = self.position;
        self.write_raw_vec(Self::void_element(SEEK_HEAD_SPACE));

        let info_pos = self.position - seg_content_start;
        self.write_raw_vec(Self::build_info(duration_ms));
        let tracks_pos = self.position - seg_content_start;
        self.write_raw_vec(Self::build_tracks(&plans, &usable));
        if let Err(err) = self.write_clusters(&plans, &usable, global_min_ms) {
            drop(self.out.take());
            let _ = fs::remove_file(&self.output);
            let _ = fs::remove_file(&self.spool_file);
            return Err(err);
        }
        let cues_pos = self.position - seg_content_start;
        if self.cue_count > 0 {
            self.write_cues();
        }
        let mut entries = vec![(Ebml::INFO, info_pos), (Ebml::TRACKS, tracks_pos)];
        if self.cue_count > 0 {
            entries.push((Ebml::CUES, cues_pos));
        }
        let seek_head = Self::build_seek_head(&entries);
        self.byte_patches.push((seek_head_pos, seek_head));
        self.size_patches
            .push((seg_patch, self.position - seg_content_start));

        let mut out = self.out.take().expect("mkv output open");
        out.flush().expect("flush mkv output");
        {
            let handle = out.get_mut();
            for (at, value) in &self.size_patches {
                handle
                    .seek(SeekFrom::Start((*at + 1) as u64))
                    .expect("seek mkv size patch");
                handle
                    .write_all(&(*value as u64).to_be_bytes()[1..8])
                    .expect("patch mkv size");
            }
            for (at, bytes) in &self.byte_patches {
                handle
                    .seek(SeekFrom::Start(*at as u64))
                    .expect("seek mkv byte patch");
                handle.write_all(bytes).expect("patch mkv bytes");
            }
            handle.sync_data().expect("sync mkv output");
        }
        drop(out);
        let _ = fs::remove_file(&self.spool_file);
        Ok(true)
    }

    // ---- codec mapping ----

    /// Resolves the Matroska CodecID + CodecPrivate for `t`, or None if it can't be mapped.
    fn resolve_codec(&self, t: &mut Track) -> Option<(String, Option<Vec<u8>>)> {
        if !t.additional_sample_entries.is_empty() {
            // Matroska has one CodecPrivate per track; one CodecPrivate is kept.
        }
        // 1) Verbatim passthrough from a Matroska/WebM input.
        if let Some(id) = &t.matroska_codec_id {
            return Some((id.clone(), t.decoder_config_record.clone()));
        }

        // 2) Elementary-stream codecs produced by the TS/ES readers.
        let map: Option<(String, Option<Vec<u8>>)> = match t.codec {
            Codec::H264 => Some((
                "V_MPEG4/ISO/AVC".to_string(),
                Some(strip_box_header(|b| CodecBoxes::write_avc_c(b, t))),
            )),
            Codec::H265 => Some((
                "V_MPEGH/ISO/HEVC".to_string(),
                Some(strip_box_header(|b| CodecBoxes::write_hvc_c(b, t))),
            )),
            Codec::AV1 => Some(("V_AV1".to_string(), t.decoder_config_record.clone())),
            Codec::VP8 => Some(("V_VP8".to_string(), None)),
            Codec::VP9 => Some(("V_VP9".to_string(), t.decoder_config_record.clone())),
            Codec::Aac => Some(("A_AAC".to_string(), t.audio_specific_config.clone())),
            Codec::Mp3 => Some((format!("A_MPEG/L{}", t.mpeg_audio_layer), None)),
            Codec::Ac3 => Some(("A_AC3".to_string(), None)),
            Codec::Eac3 => Some(("A_EAC3".to_string(), None)),
            Codec::Opus => Some(("A_OPUS".to_string(), t.decoder_config_record.clone())),
            Codec::Vorbis => Some(("A_VORBIS".to_string(), t.decoder_config_record.clone())),
            Codec::MpegVideo => Some((
                if t.object_type_indication == OTI_MPEG1_VIDEO {
                    "V_MPEG1".to_string()
                } else {
                    "V_MPEG2".to_string()
                },
                t.decoder_config_record.clone(),
            )),
            Codec::Mpeg4Visual => Some((
                "V_MPEG4/ISO/ASP".to_string(),
                t.decoder_config_record.clone(),
            )),
            Codec::Dts => Some(("A_DTS".to_string(), None)),
            _ => None,
        };
        if map.is_some() {
            return map;
        }

        // 3) MP4 sample entry copied verbatim (OTHER_VIDEO/OTHER_AUDIO): map by its fourcc.
        if let Some(first) = t.sample_entry_box.clone() {
            let spool = self.spool_file.clone();
            return last_audio_config(t, &spool).or_else(|| from_sample_entry(t, &first, &spool));
        }
        None
    }
}

fn strip_box_header<F: FnOnce(&mut BoxBuf)>(body: F) -> Vec<u8> {
    let mut b = BoxBuf::new();
    body(&mut b);
    let full = b.to_byte_array();
    if full.len() > 8 {
        full[8..].to_vec()
    } else {
        Vec::new()
    }
}

/// AAC or FLAC from an MP4 input whose sample entry changes: config of the last entry in effect.
fn last_audio_config(t: &mut Track, spool_file: &Path) -> Option<(String, Option<Vec<u8>>)> {
    if t.codec.is_video() || t.additional_sample_entries.is_empty() || t.samples.is_empty() {
        return None;
    }
    let index = t.samples.description_index(t.samples.size() - 1);
    if index <= 1 {
        return None;
    }
    let entry = t
        .additional_sample_entries
        .get((index - 2) as usize)?
        .clone();
    let mapped = from_sample_entry(t, &entry, spool_file)?;
    if mapped.0 != "A_AAC" && mapped.0 != "A_FLAC" {
        return None;
    }
    if let Some(info) = SampleEntries::audio_info(&entry) {
        if info.sample_rate > 0 {
            t.sample_rate = info.sample_rate;
        }
    }
    Some(mapped)
}

/// Maps an MP4 stsd sample entry to a Matroska CodecID + CodecPrivate.
fn from_sample_entry(
    t: &mut Track,
    entry: &[u8],
    spool_file: &Path,
) -> Option<(String, Option<Vec<u8>>)> {
    if entry.len() < 8 {
        return None;
    }
    let fourcc = String::from_utf8_lossy(&entry[4..8]).into_owned();
    let video = t.codec.is_video() || VIDEO_FOURCCS.contains(&fourcc.as_str());
    let audio = if video {
        None
    } else {
        SampleEntries::audio_info(entry)
    };
    // Child config boxes begin after the sample-entry header: visual 78 bytes, audio 28 (v0) and
    // more for QuickTime v1/v2 entries.
    let child_start: usize = if video {
        8 + 78
    } else {
        audio.map(|a| a.child_start).unwrap_or(8 + 28) as usize
    };
    let mapped: Option<(String, Option<Vec<u8>>)> = match fourcc.as_str() {
        // Dolby Vision sample entries carry the base layer's config.
        "avc1" | "avc3" | "dva1" | "dvav" => Some((
            "V_MPEG4/ISO/AVC".to_string(),
            child_box(entry, child_start, "avcC"),
        )),
        "hev1" | "hvc1" | "dvh1" | "dvhe" => Some((
            "V_MPEGH/ISO/HEVC".to_string(),
            child_box(entry, child_start, "hvcC"),
        )),
        // VVC: `vvcC` is a full box; CodecPrivate is the record after version and flags.
        "vvc1" | "vvi1" => Some((
            "V_MPEGI/ISO/VVC".to_string(),
            child_box(entry, child_start, "vvcC")
                .filter(|it| it.len() > 4)
                .map(|it| it[4..].to_vec()),
        )),
        // Motion JPEG: every frame is a whole JPEG; no CodecPrivate.
        "jpeg" | "mjpa" | "mjpb" => Some(("V_MJPEG".to_string(), None)),
        "vp08" => Some(("V_VP8".to_string(), None)),
        "vp09" => Some(("V_VP9".to_string(), child_box(entry, child_start, "vpcC"))),
        "av01" | "dav1" => Some(("V_AV1".to_string(), child_box(entry, child_start, "av1C"))),
        // ProRes: the fourcc tells the profile; Matroska keeps it as CodecPrivate.
        "apch" | "apcn" | "apcs" | "apco" | "ap4h" | "ap4x" => {
            Some(("V_PRORES".to_string(), Some(entry[4..8].to_vec())))
        }
        // MPEG-4 Part 2 / MPEG-2 / MPEG-1 video by the esds object type.
        "mp4v" => {
            let mapped = child_box(entry, child_start, "esds").and_then(|esds| {
                let dsi = extract_asc(&esds);
                match esds_object_type(&esds) {
                    Some(0x20) => Some(("V_MPEG4/ISO/ASP".to_string(), dsi)),
                    Some(0x60..=0x65) => Some(("V_MPEG2".to_string(), dsi)),
                    Some(0x6A) => Some(("V_MPEG1".to_string(), dsi)),
                    _ => None,
                }
            });
            Some(mapped.unwrap_or_else(|| quick_time(entry)))
        }
        "mp4a" => {
            // QuickTime puts the esds inside a `wave` atom.
            let esds = child_box(entry, child_start, "esds")
                .or_else(|| wave_child(entry, child_start, "esds"));
            match esds.as_deref().and_then(esds_object_type) {
                Some(0x40) | Some(0x66) | Some(0x67) | Some(0x68) => {
                    Some(("A_AAC".to_string(), esds.as_deref().and_then(extract_asc)))
                }
                // MPEG-1 / MPEG-2 LSF audio: the object type doesn't say the layer, the frames do.
                Some(0x69) | Some(0x6B) => Some((
                    format!("A_MPEG/L{}", mpeg_audio_layer(t, Some(spool_file))),
                    None,
                )),
                Some(0xA5) => Some(("A_AC3".to_string(), None)),
                Some(0xA6) => Some(("A_EAC3".to_string(), None)),
                Some(0xA9) => Some(("A_DTS".to_string(), None)),
                _ => None,
            }
        }
        ".mp3" => Some(("A_MPEG/L3".to_string(), None)),
        "ac-3" => Some(("A_AC3".to_string(), None)),
        "ec-3" => Some(("A_EAC3".to_string(), None)),
        // Matroska wants an OpusHead, not the MP4 dOps payload.
        "Opus" => Some((
            "A_OPUS".to_string(),
            child_box(entry, child_start, "dOps")
                .and_then(|it| CodecBoxes::opus_head_from_dops(&it)),
        )),
        // FLAC: "fLaC" + metadata blocks; dfLa is a full box holding those blocks.
        "fLaC" => child_box(entry, child_start, "dfLa")
            .filter(|it| it.len() > 4)
            .map(|it| {
                let mut private = b"fLaC".to_vec();
                private.extend_from_slice(&it[4..]);
                ("A_FLAC".to_string(), Some(private))
            }),
        // ALAC magic cookie: the ALACSpecificConfig inside the (full box) alac child.
        "alac" => child_box(entry, child_start, "alac")
            .filter(|it| it.len() > 4)
            .map(|it| ("A_ALAC".to_string(), Some(it[4..].to_vec()))),
        "dtsc" | "dtsh" | "dtsl" => Some(("A_DTS".to_string(), None)),
        "dtse" => Some(("A_DTS/EXPRESS".to_string(), None)),
        "mlpa" => Some(("A_TRUEHD".to_string(), None)),
        // PCM: QuickTime sowt (LE) / twos (BE) / lpcm (v2 flags), ISO ipcm/fpcm (pcmC).
        "sowt" => pcm(t, true, false, audio.map(|a| a.bits).unwrap_or(16)),
        "twos" => pcm(t, false, false, audio.map(|a| a.bits).unwrap_or(16)),
        // QuickTime `raw `: unsigned 8-bit.
        "raw " => {
            t.audio_bit_depth = 8;
            Some(("A_PCM/INT/LIT".to_string(), None))
        }
        "lpcm" => {
            audio.and_then(|a| pcm(t, a.lpcm_flags & 0x2 == 0, a.lpcm_flags & 0x1 != 0, a.bits))
        }
        // QuickTime fixed-size PCM: big-endian unless `wave > enda` says little.
        "in24" | "in32" | "fl32" | "fl64" => {
            let little = wave_child(entry, child_start, "enda")
                .map(|e| e.iter().any(|b| *b != 0))
                .unwrap_or(false);
            let float = fourcc.starts_with("fl");
            let bits = fourcc[2..].parse::<i32>().unwrap_or(0);
            pcm(t, little, float, bits)
        }
        "ipcm" | "fpcm" => child_box(entry, child_start, "pcmC")
            .filter(|c| c.len() >= 6)
            .and_then(|c| pcm(t, c[4] & 1 != 0, fourcc == "fpcm", c[5] as i32)),
        // No Matroska codec ID exists for e.g. AC-4, MPEG-H or APAC.
        _ => {
            if video {
                Some(quick_time(entry))
            } else {
                None
            }
        }
    };
    mapped
}

/// Any other video sample entry: Matroska's V_QUICKTIME, whole entry as CodecPrivate.
fn quick_time(entry: &[u8]) -> (String, Option<Vec<u8>>) {
    ("V_QUICKTIME".to_string(), Some(entry.to_vec()))
}

/// The Matroska PCM codec for these properties, or None (big-endian float, signed 8-bit).
fn pcm(
    t: &mut Track,
    little_endian: bool,
    float: bool,
    bits: i32,
) -> Option<(String, Option<Vec<u8>>)> {
    if bits <= 0 {
        return None;
    }
    t.audio_bit_depth = bits;
    if float {
        if little_endian {
            Some(("A_PCM/FLOAT/IEEE".to_string(), None))
        } else {
            None
        }
    } else if bits == 8 {
        None // Matroska 8-bit PCM is unsigned; MP4's is signed
    } else if little_endian {
        Some(("A_PCM/INT/LIT".to_string(), None))
    } else {
        Some(("A_PCM/INT/BIG".to_string(), None))
    }
}

/// MPEG audio layer (1-3) from the first frame's header in the spool; 3 when it can't be read.
fn mpeg_audio_layer(t: &Track, spool_file: Option<&Path>) -> i32 {
    if t.samples.is_empty() {
        return 3;
    }
    let Some(spool_file) = spool_file else {
        return 3;
    };
    let mut header = [0u8; 4];
    let mut raf = match File::open(spool_file) {
        Ok(f) => f,
        Err(_) => return 3,
    };
    if raf
        .seek(SeekFrom::Start(t.samples.file_offset(0).max(0) as u64))
        .is_err()
        || raf.read(&mut header).unwrap_or(0) < 4
    {
        return 3;
    }
    if header[0] != 0xFF || (header[1] & 0xE0) != 0xE0 {
        return 3;
    }
    match (header[1] >> 1) & 0x03 {
        3 => 1,
        2 => 2,
        _ => 3,
    }
}

/// The Dolby Vision config record of a video track copied from MP4, if its sample entry has one.
fn dolby_vision_config(t: &Track) -> Option<DolbyVisionConfig> {
    let entry = t.sample_entry_box.as_ref()?;
    if !t.codec.is_video() || entry.len() < 8 + 78 {
        return None;
    }
    for kind in DOLBY_VISION_BOXES {
        if let Some(record) = child_box(entry, 8 + 78, kind) {
            return Some(DolbyVisionConfig {
                kind: kind.to_string(),
                record,
            });
        }
    }
    None
}

fn fourcc_value(s: &str) -> i64 {
    let mut acc = 0i64;
    for b in s.as_bytes() {
        acc = (acc << 8) | (*b as i64 & 0xFF);
    }
    acc
}

/// objectTypeIndication of the DecoderConfigDescriptor (tag 0x04) in an esds payload.
fn esds_object_type(esds: &[u8]) -> Option<i32> {
    let mut p = 4usize; // skip version/flags
    let read_len = |p: &mut usize| -> usize {
        let mut v = 0usize;
        while *p < esds.len() {
            let b = esds[*p] as usize;
            *p += 1;
            v = (v << 7) | (b & 0x7F);
            if b & 0x80 == 0 {
                break;
            }
        }
        v
    };
    while p < esds.len() {
        let tag = esds[p] as i32;
        p += 1;
        let len = read_len(&mut p);
        match tag {
            0x03 => p = es_descriptor_body(esds, p),
            0x04 => {
                return if p < esds.len() {
                    Some(esds[p] as i32)
                } else {
                    None
                }
            }
            _ => p = p.saturating_add(len),
        }
    }
    None
}

/// Contents of the box `name` inside the QuickTime `wave` atom of a sample entry, if any.
fn wave_child(entry: &[u8], child_start: usize, name: &str) -> Option<Vec<u8>> {
    child_box(entry, child_start, "wave").and_then(|wave| child_box(&wave, 0, name))
}

/// Returns the *contents* (payload without size+type) of the first child box named `name`.
fn child_box(data: &[u8], start: usize, name: &str) -> Option<Vec<u8>> {
    let mut p = start;
    while p + 8 <= data.len() {
        let size = u32::from_be_bytes([data[p], data[p + 1], data[p + 2], data[p + 3]]) as usize;
        if size < 8 || p + size > data.len() {
            break;
        }
        let kind = &data[p + 4..p + 8];
        if kind == name.as_bytes() {
            return Some(data[p + 8..p + size].to_vec());
        }
        p += size;
    }
    None
}

/// Position of the first nested descriptor of an ES_Descriptor whose fields start at `start`.
fn es_descriptor_body(esds: &[u8], start: usize) -> usize {
    if start + 3 > esds.len() {
        return esds.len();
    }
    let flags = esds[start + 2];
    let mut p = start + 3;
    if flags & 0x80 != 0 {
        p += 2;
    }
    if flags & 0x40 != 0 {
        p += 1 + if p < esds.len() { esds[p] as usize } else { 0 };
    }
    if flags & 0x20 != 0 {
        p += 2;
    }
    p
}

/// Extracts the AudioSpecificConfig bytes (descriptor tag 0x05) from an esds payload.
fn extract_asc(esds: &[u8]) -> Option<Vec<u8>> {
    let mut p = 4usize; // skip version/flags
    let read_len = |p: &mut usize| -> usize {
        let mut v = 0usize;
        while *p < esds.len() {
            let b = esds[*p] as usize;
            *p += 1;
            v = (v << 7) | (b & 0x7F);
            if b & 0x80 == 0 {
                break;
            }
        }
        v
    };
    while p < esds.len() {
        let tag = esds[p] as i32;
        p += 1;
        let len = read_len(&mut p);
        match tag {
            0x03 => p = es_descriptor_body(esds, p),
            0x04 => p += 13, // DecoderConfigDescriptor fixed fields, then DecoderSpecificInfo
            0x05 => {
                return if p + len <= esds.len() {
                    Some(esds[p..p + len].to_vec())
                } else {
                    None
                }
            }
            _ => p = p.saturating_add(len),
        }
    }
    None
}

// ---- time helpers ----

/// The track's typical frame duration in ns: upper median of steps between first PTSs.
fn frame_duration_ns(t: &Track) -> i64 {
    let s = &t.samples;
    if s.size() < 2 || t.timescale <= 0 {
        return 0;
    }
    let mut pts: Vec<i64> = (0..s.size().min(2048)).map(|i| s.pts(i)).collect();
    pts.sort();
    let step = upper_median(|sink| {
        for i in 1..pts.len() {
            let d = pts[i] - pts[i - 1];
            if d > 0 {
                sink(d);
            }
        }
    });
    if step > 0 {
        step.wrapping_mul(1_000_000_000) / t.timescale as i64
    } else {
        0
    }
}

fn ms_of(ticks: i64, timescale: i32) -> i64 {
    let ts = if timescale > 0 {
        timescale as i64
    } else {
        1000
    };
    ticks.wrapping_mul(1000).wrapping_add(ts / 2) / ts
}

impl SampleSink for MkvWriter {
    fn write_sample_data(&mut self, data: &[u8], offset: usize, length: usize) -> i64 {
        let at = self.spool_pos;
        self.spool
            .as_mut()
            .expect("mkv spool closed")
            .write_all(&data[offset..offset + length])
            .expect("write mkv spool");
        self.spool_pos += length as i64;
        at
    }
}

impl ContainerWriter for MkvWriter {
    fn repair_timeline(&self) -> bool {
        self.repair_timeline
    }

    fn set_repair_timeline(&mut self, value: bool) {
        self.repair_timeline = value;
    }

    fn remux_check_fallback(&mut self) -> Option<&mut dyn FnMut() -> bool> {
        self.remux_check_fallback
            .as_mut()
            .map(|f| f.as_mut() as &mut dyn FnMut() -> bool)
    }

    fn set_remux_check_fallback(&mut self, fallback: Option<Box<dyn FnMut() -> bool>>) {
        self.remux_check_fallback = fallback;
    }

    fn finish(&mut self, tracks: &[Track]) -> bool {
        match self.finish_inner(tracks) {
            Ok(value) => value,
            Err(MkvError::Cancelled) => {
                drop(self.out.take());
                let _ = fs::remove_file(&self.output);
                let _ = fs::remove_file(&self.spool_file);
                false
            }
            Err(MkvError::TrackLost(message)) => {
                let _ = fs::remove_file(&self.spool_file);
                std::panic::panic_any(TrackLostException::new(message));
            }
            Err(MkvError::RemuxCheck(message)) => {
                let _ = fs::remove_file(&self.spool_file);
                std::panic::panic_any(RemuxCheckException { message });
            }
        }
    }

    fn abort(&mut self) {
        if let Some(mut spool) = self.spool.take() {
            let _ = spool.flush();
        }
        drop(self.out.take());
        let _ = fs::remove_file(&self.output);
        let _ = fs::remove_file(&self.spool_file);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engines::xdm::mkv::ebml_reader::EbmlReader;
    use crate::engines::xdm::mkv::matroska_demuxer::MatroskaDemuxer;
    use std::cell::RefCell;
    use std::rc::Rc;

    struct Capture(Rc<RefCell<Vec<u8>>>);

    impl SampleSink for Capture {
        fn write_sample_data(&mut self, data: &[u8], offset: usize, length: usize) -> i64 {
            let mut out = self.0.borrow_mut();
            let at = out.len() as i64;
            out.extend_from_slice(&data[offset..offset + length]);
            at
        }
    }

    fn temp_dir(name: &str) -> PathBuf {
        let dir =
            std::env::temp_dir().join(format!("qw-mkv-writer-{}-{}", std::process::id(), name));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn add_sample(writer: &mut MkvWriter, track: &mut Track, pts: i64, key: bool, data: &[u8]) {
        let off = writer.write_sample_data(data, 0, data.len());
        track.samples.add(off, data.len() as i32, pts, pts, key, 1);
    }

    fn sample_bytes(track: &Track, sink: &[u8], i: usize) -> Vec<u8> {
        let off = track.samples.file_offset(i) as usize;
        let size = track.samples.sample_size(i) as usize;
        sink[off..off + size].to_vec()
    }

    fn ebml_header_fields(path: &Path) -> (String, i64) {
        let mut r = EbmlReader::new(File::open(path).unwrap());
        assert_eq!(r.read_id(), Ebml::EBML);
        let size = r.read_size();
        let end = r.position() + size;
        let mut doc_type = String::new();
        let mut version = 0i64;
        while r.position() < end {
            let id = r.read_id();
            let len = r.read_size();
            match id {
                Ebml::DOC_TYPE => doc_type = r.read_string(len),
                Ebml::DOC_TYPE_VERSION => version = r.read_uint(len),
                _ => r.skip(len),
            }
        }
        (doc_type, version)
    }

    #[test]
    fn writes_webm_roundtrip_with_clusters_cues_and_seekhead() {
        let dir = temp_dir("webm");
        let output = dir.join("out.webm");
        let mut writer = MkvWriter::with_options(&output, None, "webm", None);

        let mut video = Track::new(Codec::VP9);
        video.matroska_codec_id = Some("V_VP9".to_string());
        video.decoder_config_record = Some(vec![0xAA, 0xBB]);
        video.timescale = 1000;
        video.width = 320;
        video.height = 240;
        video.matrix = DisplayMatrix::from_pose(0.0, 0.0, 90.0);
        add_sample(&mut writer, &mut video, 0, true, &[1, 2, 3]);
        add_sample(&mut writer, &mut video, 40, false, &[4, 5]);
        add_sample(&mut writer, &mut video, 1000, true, &[6, 7, 8, 9]);
        video.samples.derive_durations();

        let mut audio = Track::new(Codec::Opus);
        audio.matroska_codec_id = Some("A_OPUS".to_string());
        audio.decoder_config_record = Some(b"OpusHead\x01\x02\x00\x00\x00\x00\x00\x00".to_vec());
        audio.timescale = 1000;
        audio.sample_rate = 48000;
        audio.channel_count = 2;
        add_sample(&mut writer, &mut audio, 0, true, &[9]);
        add_sample(&mut writer, &mut audio, 20, true, &[8]);
        audio.samples.derive_durations();

        assert!(writer.finish(&[video.clone(), audio.clone()]));
        assert!(!dir.join("out.webm.spool").exists());
        let bytes = std::fs::read(&output).unwrap();
        assert_eq!(&bytes[0..4], &[0x1A, 0x45, 0xDF, 0xA3]);
        assert_eq!(ebml_header_fields(&output), ("webm".to_string(), 2));
        assert!(bytes
            .windows(b"xdm-transmuxer".len())
            .any(|w| w == b"xdm-transmuxer"));
        assert!(bytes.windows(4).any(|w| w == [0x1C, 0x53, 0xBB, 0x6B])); // Cues

        let sink = Rc::new(RefCell::new(Vec::new()));
        let mut demuxer = MatroskaDemuxer::new(Box::new(Capture(sink.clone())));
        demuxer.parse_segment(&output, 0);
        let tracks = demuxer.tracks();
        assert_eq!(tracks.len(), 2);
        let v = &tracks[0];
        assert_eq!(v.codec, Codec::VP9);
        assert_eq!(v.matroska_codec_id.as_deref(), Some("V_VP9"));
        assert_eq!(v.decoder_config_record.as_deref(), Some(&[0xAA, 0xBB][..]));
        assert_eq!((v.width, v.height), (320, 240));
        assert_eq!(v.matrix, DisplayMatrix::from_pose(0.0, 0.0, 90.0));
        assert_eq!(v.samples.size(), 3);
        assert_eq!(v.samples.pts(0), 0);
        assert_eq!(v.samples.pts(1), 40);
        assert_eq!(v.samples.pts(2), 1000);
        assert!(v.samples.is_keyframe(0));
        assert!(!v.samples.is_keyframe(1));
        assert!(v.samples.is_keyframe(2));
        let sink_bytes = sink.borrow();
        assert_eq!(sample_bytes(v, &sink_bytes, 0), vec![1, 2, 3]);
        assert_eq!(sample_bytes(v, &sink_bytes, 1), vec![4, 5]);
        assert_eq!(sample_bytes(v, &sink_bytes, 2), vec![6, 7, 8, 9]);

        let a = &tracks[1];
        assert_eq!(a.codec, Codec::Opus);
        assert_eq!(
            a.decoder_config_record.as_deref(),
            Some(b"OpusHead\x01\x02\x00\x00\x00\x00\x00\x00".as_slice())
        );
        assert_eq!(a.sample_rate, 48000);
        assert_eq!(a.channel_count, 2);
        assert_eq!(a.seek_pre_roll_ns, 80_000_000);
        assert_eq!(a.samples.size(), 2);
        assert_eq!(a.samples.pts(0), 0);
        assert_eq!(a.samples.pts(1), 20);
        assert_eq!(sample_bytes(a, &sink_bytes, 0), vec![9]);
        assert_eq!(sample_bytes(a, &sink_bytes, 1), vec![8]);
        drop(sink_bytes);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn maps_es_aac_and_uses_matroska_doc_type() {
        let dir = temp_dir("aac");
        let output = dir.join("out.mkv");
        let mut writer = MkvWriter::new(&output, None);
        let mut audio = Track::new(Codec::Aac);
        audio.audio_specific_config = Some(vec![0x12, 0x10]);
        audio.sample_rate = 44100;
        audio.channel_count = 2;
        audio.timescale = 1000;
        add_sample(&mut writer, &mut audio, 0, true, &[1]);
        add_sample(&mut writer, &mut audio, 1000, true, &[2, 2]);
        add_sample(&mut writer, &mut audio, 2500, true, &[3, 3, 3]);
        audio.samples.derive_durations();
        assert!(writer.finish(&[audio]));
        assert_eq!(ebml_header_fields(&output), ("matroska".to_string(), 2));

        let sink = Rc::new(RefCell::new(Vec::new()));
        let mut demuxer = MatroskaDemuxer::new(Box::new(Capture(sink.clone())));
        demuxer.parse_segment(&output, 0);
        let tracks = demuxer.tracks();
        assert_eq!(tracks.len(), 1);
        let a = &tracks[0];
        assert_eq!(a.codec, Codec::Aac);
        assert_eq!(a.matroska_codec_id.as_deref(), Some("A_AAC"));
        assert_eq!(a.decoder_config_record.as_deref(), Some(&[0x12, 0x10][..]));
        assert_eq!(a.sample_rate, 44100);
        assert_eq!(a.channel_count, 2);
        assert_eq!(a.samples.size(), 3);
        assert_eq!(a.samples.pts(0), 0);
        assert_eq!(a.samples.pts(1), 1000);
        assert_eq!(a.samples.pts(2), 2500);
        let sink_bytes = sink.borrow();
        assert_eq!(sample_bytes(a, &sink_bytes, 0), vec![1]);
        assert_eq!(sample_bytes(a, &sink_bytes, 1), vec![2, 2]);
        assert_eq!(sample_bytes(a, &sink_bytes, 2), vec![3, 3, 3]);
        drop(sink_bytes);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn maps_mp4_sample_entries_and_dolby_vision() {
        let dir = temp_dir("sample-entry");
        let output = dir.join("out.mkv");
        let mut writer = MkvWriter::new(&output, None);

        // vp09 visual sample entry (86-byte header) carrying a vpcC child.
        let mut entry = vec![0u8; 86];
        entry[4..8].copy_from_slice(b"vp09");
        entry.extend_from_slice(&12u32.to_be_bytes());
        entry.extend_from_slice(b"vpcC");
        entry.extend_from_slice(&[1, 2, 3, 4]);
        let len = entry.len() as u32;
        entry[0..4].copy_from_slice(&len.to_be_bytes());
        let mut video = Track::new(Codec::OtherVideo);
        video.sample_entry_box = Some(entry);
        video.timescale = 1000;
        video.width = 320;
        video.height = 180;
        add_sample(&mut writer, &mut video, 0, true, &[7, 7]);
        video.samples.derive_durations();
        assert!(writer.finish(&[video]));

        let sink = Rc::new(RefCell::new(Vec::new()));
        let mut demuxer = MatroskaDemuxer::new(Box::new(Capture(sink.clone())));
        demuxer.parse_segment(&output, 0);
        let tracks = demuxer.tracks();
        assert_eq!(tracks[0].codec, Codec::VP9);
        assert_eq!(tracks[0].matroska_codec_id.as_deref(), Some("V_VP9"));
        assert_eq!(
            tracks[0].decoder_config_record.as_deref(),
            Some(&[1, 2, 3, 4][..])
        );
        assert_eq!(sample_bytes(&tracks[0], &sink.borrow(), 0), vec![7, 7]);

        // avc1 entry with avcC + dvcC: Dolby Vision mapping bumps the EBML DocTypeVersion to 4.
        let output2 = dir.join("dv.mkv");
        let mut writer2 = MkvWriter::new(&output2, None);
        let mut entry2 = vec![0u8; 86];
        entry2[4..8].copy_from_slice(b"avc1");
        entry2.extend_from_slice(&12u32.to_be_bytes());
        entry2.extend_from_slice(b"avcC");
        entry2.extend_from_slice(&[1, 1, 0, 0]);
        entry2.extend_from_slice(&16u32.to_be_bytes());
        entry2.extend_from_slice(b"dvcC");
        entry2.extend_from_slice(&[1, 2, 3, 4, 5, 6, 7, 8]);
        let len2 = entry2.len() as u32;
        entry2[0..4].copy_from_slice(&len2.to_be_bytes());
        let mut video2 = Track::new(Codec::OtherVideo);
        video2.sample_entry_box = Some(entry2);
        video2.timescale = 1000;
        video2.width = 1920;
        video2.height = 1080;
        add_sample(&mut writer2, &mut video2, 0, true, &[5]);
        video2.samples.derive_durations();
        assert!(writer2.finish(&[video2]));
        assert_eq!(ebml_header_fields(&output2), ("matroska".to_string(), 4));
        let bytes2 = std::fs::read(&output2).unwrap();
        assert!(bytes2
            .windows(b"Dolby Vision configuration dvcC".len())
            .any(|w| w == b"Dolby Vision configuration dvcC"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    fn audio_entry(fourcc: &[u8; 4], channels: u16, bits: u16, rate: u16) -> Vec<u8> {
        let mut e = vec![0u8; 36];
        e[0..4].copy_from_slice(&36u32.to_be_bytes());
        e[4..8].copy_from_slice(fourcc);
        e[16..18].copy_from_slice(&0u16.to_be_bytes()); // version 0
        e[24..26].copy_from_slice(&channels.to_be_bytes());
        e[26..28].copy_from_slice(&bits.to_be_bytes());
        e[32..34].copy_from_slice(&rate.to_be_bytes());
        e
    }

    #[test]
    fn resolves_esds_pcm_and_sample_entry_helpers() {
        let dir = temp_dir("helpers");
        let spool = dir.join("x.spool");

        // Build an esds payload: ES_Descriptor -> DecoderConfigDescriptor (OTI 0x40) -> ASC.
        let mut esds = vec![0, 0, 0, 0];
        esds.extend_from_slice(&[0x03, 0x03, 0x00, 0x01, 0x00]);
        esds.extend_from_slice(&[0x04, 0x0F, 0x40]);
        esds.extend_from_slice(&[0u8; 12]);
        esds.extend_from_slice(&[0x05, 0x02, 0x12, 0x10]);
        assert_eq!(esds_object_type(&esds), Some(0x40));
        assert_eq!(extract_asc(&esds), Some(vec![0x12, 0x10]));

        // mp4a audio entry with an esds child.
        let mut mp4a = audio_entry(b"mp4a", 2, 16, 44100);
        mp4a.extend_from_slice(&((8 + esds.len()) as u32).to_be_bytes());
        mp4a.extend_from_slice(b"esds");
        mp4a.extend_from_slice(&esds);
        let total = mp4a.len() as u32;
        mp4a[0..4].copy_from_slice(&total.to_be_bytes());
        let mut audio = Track::new(Codec::OtherAudio);
        assert_eq!(
            from_sample_entry(&mut audio, &mp4a, &spool),
            Some(("A_AAC".to_string(), Some(vec![0x12, 0x10])))
        );

        // sowt (little-endian 16-bit PCM set via the audio header bits field).
        let sowt = audio_entry(b"sowt", 1, 16, 48000);
        let mut pcm_track = Track::new(Codec::OtherAudio);
        assert_eq!(
            from_sample_entry(&mut pcm_track, &sowt, &spool),
            Some(("A_PCM/INT/LIT".to_string(), None))
        );
        assert_eq!(pcm_track.audio_bit_depth, 16);

        // raw: unsigned 8-bit PCM.
        let raw = audio_entry(b"raw ", 1, 8, 8000);
        let mut raw_track = Track::new(Codec::OtherAudio);
        assert_eq!(
            from_sample_entry(&mut raw_track, &raw, &spool),
            Some(("A_PCM/INT/LIT".to_string(), None))
        );
        assert_eq!(raw_track.audio_bit_depth, 8);

        // wave > esds for mp4a (QuickTime layout).
        let mut wave = audio_entry(b"mp4a", 2, 16, 44100);
        let mut wave_body = Vec::new();
        wave_body.extend_from_slice(&((8 + esds.len()) as u32).to_be_bytes());
        wave_body.extend_from_slice(b"esds");
        wave_body.extend_from_slice(&esds);
        wave.extend_from_slice(&((8 + wave_body.len()) as u32).to_be_bytes());
        wave.extend_from_slice(b"wave");
        wave.extend_from_slice(&wave_body);
        let wave_total = wave.len() as u32;
        wave[0..4].copy_from_slice(&wave_total.to_be_bytes());
        let mut wave_track = Track::new(Codec::OtherAudio);
        assert_eq!(
            from_sample_entry(&mut wave_track, &wave, &spool),
            Some(("A_AAC".to_string(), Some(vec![0x12, 0x10])))
        );

        // last_audio_config picks the sample entry in effect for the final sample.
        let mut last = Track::new(Codec::OtherAudio);
        last.sample_entry_box = Some(audio_entry(b"mp4a", 2, 16, 48000));
        last.additional_sample_entries = vec![mp4a];
        last.samples.add(0, 1, 0, 0, true, 2);
        assert_eq!(
            last_audio_config(&mut last, &spool),
            Some(("A_AAC".to_string(), Some(vec![0x12, 0x10])))
        );
        assert_eq!(last.sample_rate, 44100);

        assert_eq!(fourcc_value("dvcC"), 0x6476_6343);
        assert_eq!(ms_of(1000, 1000), 1000);
        assert_eq!(ms_of(-500, 1000), -499);
        assert_eq!(ms_of(1, 3), 333);

        let mut timed = Track::new(Codec::VP9);
        timed.timescale = 1000;
        for pts in [0i64, 40, 80] {
            timed.samples.add(0, 1, pts, pts, true, 1);
        }
        assert_eq!(frame_duration_ns(&timed), 40_000_000);

        // Valid boxes return their payload; malformed sizes stop the scan.
        let mut data = Vec::new();
        data.extend_from_slice(&12u32.to_be_bytes());
        data.extend_from_slice(b"avcC");
        data.extend_from_slice(&[9, 9, 9, 9]);
        assert_eq!(child_box(&data, 0, "avcC"), Some(vec![9, 9, 9, 9]));
        assert_eq!(child_box(&data, 0, "hvcC"), None);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn cancelled_finish_and_abort_remove_output_and_spool() {
        let dir = temp_dir("cancel");
        let output = dir.join("out.mkv");
        let mut writer =
            MkvWriter::with_options(&output, None, "matroska", Some(Box::new(|| true)));
        let mut video = Track::new(Codec::VP8);
        video.matroska_codec_id = Some("V_VP8".to_string());
        video.timescale = 1000;
        add_sample(&mut writer, &mut video, 0, true, &[1, 2]);
        assert!(!writer.finish(&[video]));
        assert!(!output.exists());
        assert!(!dir.join("out.mkv.spool").exists());

        let output2 = dir.join("out2.mkv");
        let mut writer2 = MkvWriter::new(&output2, None);
        let mut video2 = Track::new(Codec::VP8);
        video2.matroska_codec_id = Some("V_VP8".to_string());
        add_sample(&mut writer2, &mut video2, 0, true, &[1]);
        writer2.abort();
        assert!(!output2.exists());
        assert!(!dir.join("out2.mkv.spool").exists());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    #[should_panic]
    fn unmappable_track_panics_track_lost() {
        let dir = temp_dir("lost");
        let output = dir.join("out.mkv");
        let mut writer = MkvWriter::new(&output, None);
        let mut audio = Track::new(Codec::OtherAudio);
        audio.timescale = 1000;
        add_sample(&mut writer, &mut audio, 0, true, &[1]);
        writer.finish(&[audio]);
    }
}
