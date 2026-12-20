//! 逐行移植自 XDM `media/muxer/transmux/mkv/MatroskaDemuxer.kt`：
//! Matroska / WebM 解复用器（DASH 初始化段 + 媒体段，或单文件），把每个
//! SimpleBlock / BlockGroup 帧写入 `SampleSink`；CodecID / CodecPrivate 原样保留，
//! 支持 zlib 压缩与 header stripping 两种 ContentEncoding，其余轨道丢弃并记入 `lostStreams`。
//!
//! 上游：XDM https://github.com/subhra74/xdm
//! Copyright 2026 Subhra Das Gupta
//! SPDX-License-Identifier: GPL-3.0-or-later WITH AdditionRef-XDM-Android-Official-Store-Builds
//! 本项目按 AGPL-3.0-or-later 兼容方式并入，保留上游版权与许可声明。

use std::cell::RefCell;
use std::collections::HashMap;
use std::fs::File;
use std::io::Read;
use std::path::Path;
use std::rc::Rc;

use flate2::read::ZlibDecoder;

use super::super::es_common::SampleSink;
use super::super::sample_codec::{Codec, DisplayMatrix};
use super::super::sample_track::Track;
use super::ebml_reader::EbmlReader;
use super::ebml_writer::Ebml;

/// Matroska `DiscardPadding` (in a BlockGroup): signed ns of audio to drop from the block's end.
const DISCARD_PADDING: i64 = 0x75A2;

#[derive(Clone)]
struct ContentEncoding {
    order: i64,
    scope: i64,
    kind: i64,
    algo: i64,
    settings: Option<Vec<u8>>,
}

impl ContentEncoding {
    fn supported(&self) -> bool {
        self.kind == 0 && (self.algo == 0 || self.algo == 3)
    }

    fn decode(&self, data: &[u8]) -> Vec<u8> {
        if self.algo == 3 {
            if let Some(settings) = &self.settings {
                let mut out = settings.clone();
                out.extend_from_slice(data);
                return out;
            }
            return data.to_vec();
        }
        inflate(data)
    }
}

fn inflate(data: &[u8]) -> Vec<u8> {
    let mut decoder = ZlibDecoder::new(data);
    let mut out = Vec::with_capacity(data.len() * 2);
    let mut buf = [0u8; 64 * 1024];
    loop {
        match decoder.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => out.extend_from_slice(&buf[..n]),
            Err(err) => panic!("Matroska content encoding inflate failed: {err}"),
        }
    }
    out
}

struct TrackState {
    track: Track,
    default_duration_ns: i64,
    /// Content encodings undone on every frame, in the order to undo them.
    frame_encodings: Vec<ContentEncoding>,
    /// The track's frames can't be decoded (encrypted, or an unsupported compression): skipped.
    dropped: bool,
}

/// 上游 `MatroskaDemuxer`。
pub struct MatroskaDemuxer {
    sink: Box<dyn SampleSink>,
    /// Track number -> the track its blocks go to now.
    by_number: HashMap<i64, Rc<RefCell<TrackState>>>,
    /// Every track in first-seen order, including ones a later `Tracks` replaced with another codec.
    ordered: Vec<Rc<RefCell<TrackState>>>,
    timecode_scale_ns: i64,
    reader: Option<EbmlReader>,
    /// Length of the segment being parsed: a block past it was cut off.
    file_length: i64,
    /// Tracks left out (encrypted, or an unsupported compression).
    pub lost_streams: Vec<String>,
}

impl MatroskaDemuxer {
    pub fn new(sink: Box<dyn SampleSink>) -> Self {
        Self {
            sink,
            by_number: HashMap::new(),
            ordered: Vec::new(),
            timecode_scale_ns: 1_000_000,
            reader: None,
            file_length: 0,
            lost_streams: Vec::new(),
        }
    }

    pub fn tracks(&self) -> Vec<Track> {
        self.ordered
            .iter()
            .map(|state| state.borrow().track.clone())
            .collect()
    }

    /// `from` is where the Matroska data starts when the file has other bytes in front of it.
    pub fn parse_segment(&mut self, path: impl AsRef<Path>, from: i64) {
        let mut reader = EbmlReader::new(File::open(path.as_ref()).expect("open matroska segment"));
        reader.seek(from);
        self.file_length = reader.length();
        let file_length = self.file_length;
        self.walk(&mut reader, file_length);
        self.reader = Some(reader);
    }

    pub fn finish(&mut self) {}

    // ---- level-1 walk (top level and inside Segment) ----

    fn walk(&mut self, reader: &mut EbmlReader, end: i64) {
        while reader.position() < end {
            let id = reader.read_id();
            if id < 0 {
                break;
            }
            let size = reader.read_size();
            let data_start = reader.position();
            let unknown = size < 0;
            // An element running past the end of the file (a cut download) is read as far as it goes.
            let data_end = if unknown {
                end
            } else {
                (data_start + size).min(end)
            };
            match id {
                // Entering a Segment: its children are the next level-1 elements — just fall through.
                Ebml::SEGMENT => {}
                Ebml::INFO => {
                    self.parse_info(reader, data_start, data_end);
                    reader.seek(data_end);
                }
                Ebml::TRACKS => {
                    self.parse_tracks(reader, data_start, data_end);
                    reader.seek(data_end);
                }
                Ebml::CLUSTER => self.parse_cluster(reader, data_start, data_end, unknown, end),
                _ => {
                    if unknown {
                        return;
                    }
                    reader.seek(data_end);
                }
            }
        }
    }

    // ---- Info ----

    fn parse_info(&mut self, reader: &mut EbmlReader, start: i64, end: i64) {
        reader.seek(start);
        while reader.position() < end {
            let id = reader.read_id();
            if id < 0 {
                break;
            }
            let size = reader.read_size();
            let ds = reader.position();
            let de = ds + size;
            if id == Ebml::TIMECODE_SCALE {
                self.timecode_scale_ns = reader.read_uint(size);
            }
            reader.seek(de);
        }
    }

    // ---- Tracks / TrackEntry ----

    fn parse_tracks(&mut self, reader: &mut EbmlReader, start: i64, end: i64) {
        reader.seek(start);
        while reader.position() < end {
            let id = reader.read_id();
            if id < 0 {
                break;
            }
            let size = reader.read_size();
            let ds = reader.position();
            let de = ds + size;
            if id == Ebml::TRACK_ENTRY && de <= end {
                self.parse_track_entry(reader, ds, de);
            }
            reader.seek(de);
        }
    }

    fn parse_track_entry(&mut self, reader: &mut EbmlReader, start: i64, end: i64) {
        let mut number: i64 = -1;
        let mut kind: i64 = 0;
        let mut codec_id = String::new();
        let mut codec_private: Option<Vec<u8>> = None;
        let mut width = 0i32;
        let mut height = 0i32;
        let mut matrix: Option<[i32; 9]> = None;
        let mut sample_rate = 0.0f64;
        let mut channels = 0i32;
        let mut bit_depth = 0i32;
        let mut default_duration = 0i64;
        let mut codec_delay = 0i64;
        let mut seek_pre_roll = 0i64;
        let mut encodings: Vec<ContentEncoding> = Vec::new();

        reader.seek(start);
        while reader.position() < end {
            let id = reader.read_id();
            if id < 0 {
                break;
            }
            let size = reader.read_size();
            let ds = reader.position();
            let de = ds + size;
            match id {
                Ebml::TRACK_NUMBER => number = reader.read_uint(size),
                Ebml::TRACK_TYPE => kind = reader.read_uint(size),
                Ebml::CODEC_ID => codec_id = reader.read_string(size),
                Ebml::CODEC_PRIVATE => codec_private = Some(reader.read_bytes(size)),
                Ebml::DEFAULT_DURATION => default_duration = reader.read_uint(size),
                Ebml::CODEC_DELAY => codec_delay = reader.read_uint(size),
                Ebml::SEEK_PRE_ROLL => seek_pre_roll = reader.read_uint(size),
                Ebml::VIDEO => {
                    let (w, h, m) = self.parse_video(reader, ds, de);
                    width = w;
                    height = h;
                    matrix = m;
                }
                Ebml::AUDIO => {
                    let (sr, ch, bd) = self.parse_audio(reader, ds, de);
                    sample_rate = sr;
                    channels = ch;
                    bit_depth = bd;
                }
                Ebml::CONTENT_ENCODINGS => encodings = self.parse_content_encodings(reader, ds, de),
                _ => {}
            }
            reader.seek(de);
        }
        if number < 0 || codec_id.is_empty() {
            return;
        }

        // Undone last-applied first: the highest ContentEncodingOrder was applied last.
        let mut undo = encodings;
        undo.sort_by(|a, b| b.order.cmp(&a.order));
        if undo.iter().any(|e| !e.supported()) {
            let _ = (kind, codec_id.clone());
            if kind == Ebml::TRACK_TYPE_VIDEO || kind == Ebml::TRACK_TYPE_AUDIO {
                self.lost_streams
                    .push(format!("Matroska track {number} ({codec_id})"));
            }
            let mut track = Track::new(codec_for(&codec_id, kind == Ebml::TRACK_TYPE_VIDEO));
            let _ = &mut track;
            let mut state = TrackState {
                track,
                default_duration_ns: 0,
                frame_encodings: Vec::new(),
                dropped: false,
            };
            state.dropped = true;
            self.by_number.insert(number, Rc::new(RefCell::new(state)));
            return;
        }
        if let Some(private) = &codec_private {
            let mut decoded = private.clone();
            for e in &undo {
                if e.scope & 2 != 0 {
                    decoded = e.decode(&decoded);
                }
            }
            codec_private = Some(decoded);
        }
        let frame_encodings: Vec<ContentEncoding> =
            undo.into_iter().filter(|e| e.scope & 1 != 0).collect();

        // `Tracks` again: the same track number and codec continue the existing track.
        let existing = self.by_number.get(&number).cloned();
        if let Some(ex) = &existing {
            let same = {
                let state = ex.borrow();
                !state.dropped
                    && state.track.matroska_codec_id.as_deref() == Some(codec_id.as_str())
            };
            if same {
                {
                    let mut state = ex.borrow_mut();
                    state.default_duration_ns = default_duration;
                    state.frame_encodings = frame_encodings;
                }
                return;
            }
            let _changed = !ex.borrow().dropped;
        }

        let is_video = kind == Ebml::TRACK_TYPE_VIDEO;
        let mut track = Track::new(codec_for(&codec_id, is_video));
        if codec_id.starts_with("A_MPEG/L") {
            track.mpeg_audio_layer = codec_id
                .chars()
                .last()
                .map(|c| c as i32 - '0' as i32)
                .unwrap_or(3);
        }
        track.matroska_codec_id = Some(codec_id);
        track.decoder_config_record = codec_private;
        track.timescale = 1000; // milliseconds; block timecodes are converted to ms
        track.width = width;
        track.height = height;
        if is_video {
            track.matrix = matrix;
        }
        track.pts_only = true;
        track.codec_delay_ns = codec_delay;
        track.seek_pre_roll_ns = seek_pre_roll;
        track.sample_rate = sample_rate as i32;
        track.channel_count = channels;
        track.audio_bit_depth = bit_depth;
        let state = Rc::new(RefCell::new(TrackState {
            track,
            default_duration_ns: default_duration,
            frame_encodings,
            dropped: false,
        }));
        self.by_number.insert(number, Rc::clone(&state));
        self.ordered.push(state);
    }

    fn parse_content_encodings(
        &mut self,
        reader: &mut EbmlReader,
        start: i64,
        end: i64,
    ) -> Vec<ContentEncoding> {
        let mut out = Vec::new();
        reader.seek(start);
        while reader.position() < end {
            let id = reader.read_id();
            if id < 0 {
                break;
            }
            let size = reader.read_size();
            let ds = reader.position();
            let de = ds + size;
            if id == Ebml::CONTENT_ENCODING {
                // Defaults from the spec: order 0, scope 1 (frames), type 0 (compression), algo 0 (zlib).
                let mut order = 0i64;
                let mut scope = 1i64;
                let mut kind = 0i64;
                let mut algo = 0i64;
                let mut settings: Option<Vec<u8>> = None;
                while reader.position() < de {
                    let cid = reader.read_id();
                    if cid < 0 {
                        break;
                    }
                    let csize = reader.read_size();
                    let cds = reader.position();
                    let cde = cds + csize;
                    match cid {
                        Ebml::CONTENT_ENCODING_ORDER => order = reader.read_uint(csize),
                        Ebml::CONTENT_ENCODING_SCOPE => scope = reader.read_uint(csize),
                        Ebml::CONTENT_ENCODING_TYPE => kind = reader.read_uint(csize),
                        Ebml::CONTENT_COMPRESSION => {
                            while reader.position() < cde {
                                let pid = reader.read_id();
                                if pid < 0 {
                                    break;
                                }
                                let psize = reader.read_size();
                                let pde = reader.position() + psize;
                                match pid {
                                    Ebml::CONTENT_COMP_ALGO => algo = reader.read_uint(psize),
                                    Ebml::CONTENT_COMP_SETTINGS => {
                                        settings = Some(reader.read_bytes(psize))
                                    }
                                    _ => {}
                                }
                                reader.seek(pde);
                            }
                        }
                        _ => {}
                    }
                    reader.seek(cde);
                }
                out.push(ContentEncoding {
                    order,
                    scope,
                    kind,
                    algo,
                    settings,
                });
            }
            reader.seek(de);
        }
        out
    }

    fn parse_video(
        &mut self,
        reader: &mut EbmlReader,
        start: i64,
        end: i64,
    ) -> (i32, i32, Option<[i32; 9]>) {
        reader.seek(start);
        let mut w = 0i32;
        let mut h = 0i32;
        let mut matrix: Option<[i32; 9]> = None;
        while reader.position() < end {
            let id = reader.read_id();
            if id < 0 {
                break;
            }
            let size = reader.read_size();
            let ds = reader.position();
            let de = ds + size;
            match id {
                Ebml::PIXEL_WIDTH => w = reader.read_uint(size) as i32,
                Ebml::PIXEL_HEIGHT => h = reader.read_uint(size) as i32,
                Ebml::PROJECTION => matrix = self.parse_projection(reader, ds, de),
                _ => {}
            }
            reader.seek(de);
        }
        (w, h, matrix)
    }

    /// The display matrix of a rectangular projection's pose (rotation, and yaw 180 for a mirrored
    /// picture), as ffmpeg writes it; None for none, or for a 360° projection (not carried).
    fn parse_projection(
        &mut self,
        reader: &mut EbmlReader,
        start: i64,
        end: i64,
    ) -> Option<[i32; 9]> {
        reader.seek(start);
        let mut kind = 0i64;
        let mut yaw = 0.0f64;
        let mut pitch = 0.0f64;
        let mut roll = 0.0f64;
        while reader.position() < end {
            let id = reader.read_id();
            if id < 0 {
                break;
            }
            let size = reader.read_size();
            let de = reader.position() + size;
            match id {
                Ebml::PROJECTION_TYPE => kind = reader.read_uint(size),
                Ebml::PROJECTION_POSE_YAW => yaw = reader.read_float(size),
                Ebml::PROJECTION_POSE_PITCH => pitch = reader.read_float(size),
                Ebml::PROJECTION_POSE_ROLL => roll = reader.read_float(size),
                _ => {}
            }
            reader.seek(de);
        }
        if kind != 0 {
            return None;
        }
        DisplayMatrix::from_pose(yaw, pitch, roll)
    }

    fn parse_audio(&mut self, reader: &mut EbmlReader, start: i64, end: i64) -> (f64, i32, i32) {
        reader.seek(start);
        let mut sr = 0.0f64;
        let mut ch = 0i32;
        let mut bd = 0i32;
        while reader.position() < end {
            let id = reader.read_id();
            if id < 0 {
                break;
            }
            let size = reader.read_size();
            let de = reader.position() + size;
            match id {
                Ebml::SAMPLING_FREQUENCY => sr = reader.read_float(size),
                Ebml::CHANNELS => ch = reader.read_uint(size) as i32,
                Ebml::BIT_DEPTH => bd = reader.read_uint(size) as i32,
                _ => {}
            }
            reader.seek(de);
        }
        (sr, ch, bd)
    }

    // ---- Cluster / blocks ----

    fn parse_cluster(
        &mut self,
        reader: &mut EbmlReader,
        start: i64,
        end: i64,
        unknown: bool,
        hard_end: i64,
    ) {
        reader.seek(start);
        let mut cluster_tc = 0i64;
        let limit = if unknown { hard_end } else { end };
        while reader.position() < limit {
            let elem_start = reader.position();
            let id = reader.read_id();
            if id < 0 {
                break;
            }
            let size = reader.read_size();
            let ds = reader.position();
            let de = ds + size;
            // A block cut off by the end of the file: the segment ends before it.
            if (id == Ebml::SIMPLE_BLOCK || id == Ebml::BLOCK_GROUP)
                && (size < 0 || de > self.file_length)
            {
                reader.seek(self.file_length);
                return;
            }
            match id {
                Ebml::TIMECODE => {
                    cluster_tc = reader.read_uint(size);
                    reader.seek(de);
                }
                Ebml::SIMPLE_BLOCK => {
                    self.parse_block(reader, ds, de, cluster_tc, None);
                    reader.seek(de);
                }
                Ebml::BLOCK_GROUP => {
                    self.parse_block_group(reader, ds, de, cluster_tc);
                    reader.seek(de);
                }
                // Any other level-1 element ends an unknown-size cluster: rewind for the outer walk.
                Ebml::CLUSTER
                | Ebml::CUES
                | Ebml::SEEK_HEAD
                | Ebml::TAGS
                | Ebml::INFO
                | Ebml::TRACKS
                | Ebml::SEGMENT
                | Ebml::EBML => {
                    reader.seek(elem_start);
                    return;
                }
                _ => reader.seek(de),
            }
        }
    }

    fn parse_block_group(
        &mut self,
        reader: &mut EbmlReader,
        start: i64,
        end: i64,
        cluster_tc: i64,
    ) {
        let mut block_start: i64 = -1;
        let mut block_end: i64 = -1;
        let mut has_reference = false;
        let mut discard_padding_ns = 0i64;
        reader.seek(start);
        while reader.position() < end {
            let id = reader.read_id();
            if id < 0 {
                break;
            }
            let size = reader.read_size();
            let ds = reader.position();
            let de = ds + size;
            match id {
                Ebml::BLOCK => {
                    block_start = ds;
                    block_end = de;
                }
                Ebml::REFERENCE_BLOCK => has_reference = true,
                DISCARD_PADDING => {
                    if (1..=8).contains(&size) {
                        // A signed integer: sign-extend from its byte length.
                        let shift = 64 - 8 * size as u32;
                        let v = reader.read_uint(size);
                        discard_padding_ns = if shift == 0 { v } else { (v << shift) >> shift };
                    }
                }
                _ => {}
            }
            reader.seek(de);
        }
        if block_start < 0 {
            return;
        }
        let state = self.block_state(reader, block_start);
        let before = state
            .as_ref()
            .map(|s| s.borrow().track.samples.size())
            .unwrap_or(0);
        self.parse_block(
            reader,
            block_start,
            block_end,
            cluster_tc,
            Some(!has_reference),
        );
        // Audio to drop from the end of this block's last frame (Opus end trimming): kept for the
        // Ogg writer's final granule position. Only the stream's last such block matters.
        if let Some(state) = state {
            let size = state.borrow().track.samples.size();
            if discard_padding_ns > 0 && size > before {
                let mut st = state.borrow_mut();
                st.track.end_padding_ns = discard_padding_ns;
                st.track.end_padding_sample = size as i32 - 1;
            }
        }
    }

    /// The track a Block at `block_start` belongs to (its first vint).
    fn block_state(
        &self,
        reader: &mut EbmlReader,
        block_start: i64,
    ) -> Option<Rc<RefCell<TrackState>>> {
        reader.seek(block_start);
        let number = reader.read_size();
        self.by_number
            .get(&number)
            .filter(|state| !state.borrow().dropped)
            .cloned()
    }

    /// Parses a (Simple)Block: header + one or more (optionally laced) frames.
    fn parse_block(
        &mut self,
        reader: &mut EbmlReader,
        start: i64,
        end: i64,
        cluster_tc: i64,
        keyframe_override: Option<bool>,
    ) {
        reader.seek(start);
        let track_number = reader.read_size();
        let rel = reader.read_s16() as i64;
        let flags = reader.read_uint(1) as i32;
        let state = match self.by_number.get(&track_number) {
            Some(s) if !s.borrow().dropped => Rc::clone(s),
            _ => {
                reader.seek(end);
                return;
            }
        };

        let keyframe = keyframe_override.unwrap_or((flags & 0x80) != 0);
        let lacing = (flags >> 1) & 0x03;
        let abs_ticks = cluster_tc + rel;
        let base_pts_ms = abs_ticks * self.timecode_scale_ns / 1_000_000;
        let frame_dur_ms = state.borrow().default_duration_ns / 1_000_000;

        let payload_start = reader.position();
        let frame_sizes: Vec<i64> = if lacing == 0 {
            vec![end - payload_start]
        } else {
            Self::read_lace_sizes(reader, lacing, payload_start, end)
        };

        let mut offset = if lacing == 0 {
            payload_start
        } else {
            reader.position()
        };
        let encodings = state.borrow().frame_encodings.clone();
        let track = state.borrow().track.clone();
        let mut decoded_size = 0i32;
        for (i, fsize) in frame_sizes.iter().enumerate() {
            let sz = *fsize as i32;
            if sz <= 0 {
                continue;
            }
            // A short read (lace sizes past the block): drop this and the following frames.
            let out_offset = if encodings.is_empty() {
                self.copy_frame(reader, offset, sz)
            } else {
                self.decode_frame(reader, offset, sz, &encodings, &mut decoded_size)
            };
            if out_offset < 0 {
                break;
            }
            let pts = base_pts_ms + i as i64 * frame_dur_ms;
            track.samples.add(
                out_offset,
                if encodings.is_empty() {
                    sz
                } else {
                    decoded_size
                },
                pts,
                pts,
                keyframe,
                1,
            );
            offset += sz as i64;
        }
    }

    /// Reads lace sizes; leaves the reader positioned at the first frame's bytes.
    fn read_lace_sizes(
        reader: &mut EbmlReader,
        lacing: i32,
        payload_start: i64,
        end: i64,
    ) -> Vec<i64> {
        reader.seek(payload_start);
        let frame_count = reader.read_uint(1) as i32 + 1;
        let mut sizes = vec![0i64; frame_count.max(0) as usize];
        match lacing {
            0x01 => {
                // fixed
                let each = (end - reader.position()) / frame_count as i64;
                for v in sizes.iter_mut() {
                    *v = each;
                }
            }
            0x02 => {
                // Xiph
                let mut sum = 0i64;
                for i in 0..frame_count - 1 {
                    let mut s = 0i64;
                    let mut b;
                    loop {
                        b = reader.read_uint(1);
                        s += b;
                        if b != 255 {
                            break;
                        }
                    }
                    sizes[i as usize] = s;
                    sum += s;
                }
                sizes[(frame_count - 1) as usize] = (end - reader.position()) - sum;
            }
            0x03 => {
                // EBML
                let mut sum = 0i64;
                let first = reader.read_size();
                sizes[0] = first;
                sum += first;
                let mut prev = first;
                for i in 1..frame_count - 1 {
                    let Some((value, len)) = reader.read_vint_with_len() else {
                        break;
                    };
                    let bias = (1i64 << (7 * len - 1)) - 1;
                    prev += value - bias;
                    sizes[i as usize] = prev;
                    sum += prev;
                }
                if frame_count >= 2 {
                    sizes[(frame_count - 1) as usize] = (end - reader.position()) - sum;
                }
            }
            _ => {}
        }
        sizes
    }

    /// Reads a frame stored with `encodings`, undoes them and writes the result; -1 on a short read.
    fn decode_frame(
        &mut self,
        reader: &mut EbmlReader,
        offset: i64,
        size: i32,
        encodings: &[ContentEncoding],
        decoded_size: &mut i32,
    ) -> i64 {
        if offset + size as i64 > self.file_length {
            return -1;
        }
        reader.seek(offset);
        let mut data = reader.read_bytes(size as i64);
        for e in encodings {
            data = e.decode(&data);
        }
        *decoded_size = data.len() as i32;
        self.sink.write_sample_data(&data, 0, data.len())
    }

    /// Copies a frame into the sink; -1 (nothing written) when the file has fewer than `size` bytes.
    fn copy_frame(&mut self, reader: &mut EbmlReader, offset: i64, size: i32) -> i64 {
        if offset + size as i64 > self.file_length {
            return -1;
        }
        reader.seek(offset);
        let mut data = vec![0u8; size as usize];
        let mut read = 0usize;
        while read < size as usize {
            let n = reader.read_bytes_into(&mut data, read, size as usize - read);
            if n <= 0 {
                return -1;
            }
            read += n as usize;
        }
        self.sink.write_sample_data(&data, 0, size as usize)
    }
}

fn codec_for(codec_id: &str, is_video: bool) -> Codec {
    match codec_id {
        "V_VP8" => Codec::VP8,
        "V_VP9" => Codec::VP9,
        "V_AV1" => Codec::AV1,
        "V_MPEG4/ISO/AVC" => Codec::H264,
        "V_MPEGH/ISO/HEVC" => Codec::H265,
        "A_OPUS" => Codec::Opus,
        "A_VORBIS" => Codec::Vorbis,
        "A_AAC" => Codec::Aac,
        "A_AC3" => Codec::Ac3,
        "A_EAC3" => Codec::Eac3,
        "A_MPEG/L1" | "A_MPEG/L2" | "A_MPEG/L3" => Codec::Mp3,
        _ => {
            if is_video {
                Codec::OtherVideo
            } else {
                Codec::OtherAudio
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engines::xdm::mkv::ebml_writer::EbmlBuf;
    use flate2::write::ZlibEncoder;
    use flate2::Compression;
    use std::io::Write;
    use std::path::PathBuf;

    struct CaptureSink(Rc<RefCell<Vec<u8>>>);

    impl SampleSink for CaptureSink {
        fn write_sample_data(&mut self, data: &[u8], offset: usize, length: usize) -> i64 {
            let mut out = self.0.borrow_mut();
            let at = out.len() as i64;
            out.extend_from_slice(&data[offset..offset + length]);
            at
        }
    }

    fn temp_file(name: &str, bytes: &[u8]) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("qw-matroska-{}-{}", std::process::id(), name));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("in.mkv");
        std::fs::write(&path, bytes).unwrap();
        path
    }

    fn simple_block(track: i64, rel: i16, flags: u8, payload: &[u8]) -> Vec<u8> {
        let mut body = Ebml::size_bytes(track);
        body.extend_from_slice(&rel.to_be_bytes());
        body.push(flags);
        body.extend_from_slice(payload);
        let mut b = EbmlBuf::new();
        b.bin(Ebml::SIMPLE_BLOCK, &body);
        b.to_byte_array()
    }

    fn block_group(
        track: i64,
        rel: i16,
        flags: u8,
        payload: &[u8],
        reference: bool,
        discard_padding: Option<i64>,
    ) -> Vec<u8> {
        let mut b = EbmlBuf::new();
        b.master(Ebml::BLOCK_GROUP, |g| {
            let mut body = Ebml::size_bytes(track);
            body.extend_from_slice(&rel.to_be_bytes());
            body.push(flags);
            body.extend_from_slice(payload);
            g.bin(Ebml::BLOCK, &body);
            if reference {
                g.bin(Ebml::REFERENCE_BLOCK, &[-1i8 as u8]);
            }
            if let Some(pad) = discard_padding {
                g.bin(DISCARD_PADDING, &pad.to_be_bytes());
            }
        });
        b.to_byte_array()
    }

    fn cluster(tc: i64, blocks: &[Vec<u8>]) -> Vec<u8> {
        let mut b = EbmlBuf::new();
        b.master(Ebml::CLUSTER, |c| {
            c.uint(Ebml::TIMECODE, tc);
            for block in blocks {
                c.raw(block);
            }
        });
        b.to_byte_array()
    }

    fn tracks(entries: impl FnOnce(&mut EbmlBuf)) -> Vec<u8> {
        let mut b = EbmlBuf::new();
        b.master(Ebml::TRACKS, entries);
        b.to_byte_array()
    }

    fn segment(children: impl FnOnce(&mut EbmlBuf)) -> Vec<u8> {
        let mut b = EbmlBuf::new();
        b.master(Ebml::SEGMENT, children);
        b.to_byte_array()
    }

    fn zlib(data: &[u8]) -> Vec<u8> {
        let mut e = ZlibEncoder::new(Vec::new(), Compression::default());
        e.write_all(data).unwrap();
        e.finish().unwrap()
    }

    #[test]
    fn parses_info_tracks_and_blocks() {
        let file = segment(|s| {
            s.master(Ebml::INFO, |i| {
                i.uint(Ebml::TIMECODE_SCALE, 1_000_000);
            });
            s.raw(&tracks(|t| {
                t.master(Ebml::TRACK_ENTRY, |e| {
                    e.uint(Ebml::TRACK_NUMBER, 1);
                    e.uint(Ebml::TRACK_TYPE, 1);
                    e.str(Ebml::CODEC_ID, "V_VP9");
                    e.uint(Ebml::DEFAULT_DURATION, 33_333_333);
                    e.master(Ebml::VIDEO, |v| {
                        v.uint(Ebml::PIXEL_WIDTH, 640);
                        v.uint(Ebml::PIXEL_HEIGHT, 360);
                        v.master(Ebml::PROJECTION, |p| {
                            p.float(Ebml::PROJECTION_POSE_ROLL, 90.0);
                        });
                    });
                });
                t.master(Ebml::TRACK_ENTRY, |e| {
                    e.uint(Ebml::TRACK_NUMBER, 2);
                    e.uint(Ebml::TRACK_TYPE, 2);
                    e.str(Ebml::CODEC_ID, "A_OPUS");
                    e.bin(
                        Ebml::CODEC_PRIVATE,
                        b"OpusHead\x01\x02\x00\x00\x00\x00\x00\x00",
                    );
                    e.uint(Ebml::DEFAULT_DURATION, 20_000_000);
                    e.uint(Ebml::CODEC_DELAY, 6_500_000);
                    e.uint(Ebml::SEEK_PRE_ROLL, 80_000_000);
                    e.master(Ebml::AUDIO, |a| {
                        a.float(Ebml::SAMPLING_FREQUENCY, 48000.0);
                        a.uint(Ebml::CHANNELS, 2);
                        a.uint(Ebml::BIT_DEPTH, 16);
                    });
                });
            }));
            s.raw(&cluster(
                1000,
                &[
                    simple_block(1, 0, 0x80, &[1, 2, 3]),
                    block_group(2, 20, 0x00, &[9, 8, 7, 6], false, Some(5_000_000)),
                ],
            ));
        });
        let path = temp_file("basic", &file);
        let sink = Rc::new(RefCell::new(Vec::new()));
        let mut d = MatroskaDemuxer::new(Box::new(CaptureSink(sink.clone())));
        d.parse_segment(&path, 0);
        let ts = d.tracks();
        assert_eq!(ts.len(), 2);
        let v = &ts[0];
        assert_eq!(v.codec, Codec::VP9);
        assert_eq!(v.matroska_codec_id.as_deref(), Some("V_VP9"));
        assert_eq!(v.timescale, 1000);
        assert!(v.pts_only);
        assert_eq!((v.width, v.height), (640, 360));
        assert_eq!(v.matrix, DisplayMatrix::from_pose(0.0, 0.0, 90.0));
        assert_eq!(v.samples.size(), 1);
        assert_eq!(v.samples.file_offset(0), 0);
        assert_eq!(v.samples.sample_size(0), 3);
        assert_eq!(v.samples.pts(0), 1000);
        assert_eq!(v.samples.dts(0), 1000);
        assert!(v.samples.is_keyframe(0));

        let a = &ts[1];
        assert_eq!(a.codec, Codec::Opus);
        assert_eq!(
            a.decoder_config_record.as_deref(),
            Some(b"OpusHead\x01\x02\x00\x00\x00\x00\x00\x00".as_slice())
        );
        assert_eq!(a.codec_delay_ns, 6_500_000);
        assert_eq!(a.seek_pre_roll_ns, 80_000_000);
        assert_eq!(a.sample_rate, 48000);
        assert_eq!(a.channel_count, 2);
        assert_eq!(a.audio_bit_depth, 16);
        assert_eq!(a.samples.size(), 1);
        assert_eq!(a.samples.file_offset(0), 3);
        assert_eq!(a.samples.sample_size(0), 4);
        assert_eq!(a.samples.pts(0), 1020);
        // No ReferenceBlock in the BlockGroup => keyframe.
        assert!(a.samples.is_keyframe(0));
        assert_eq!(a.end_padding_ns, 5_000_000);
        assert_eq!(a.end_padding_sample, 0);
        assert_eq!(*sink.borrow(), vec![1, 2, 3, 9, 8, 7, 6]);
        let _ = std::fs::remove_dir_all(path.parent().unwrap());
    }

    #[test]
    fn unknown_size_cluster_timecode_scale_and_truncation() {
        let mut file = Vec::new();
        // Unknown-size cluster: parsed until the next level-1 element (INFO) rewinds the walk.
        file.extend_from_slice(&Ebml::id_bytes(Ebml::CLUSTER));
        file.push(0xFF);
        file.extend_from_slice(&{
            let mut b = EbmlBuf::new();
            b.uint(Ebml::TIMECODE, 0);
            b.to_byte_array()
        });
        file.extend_from_slice(&simple_block(1, 0, 0x80, &[0xAA]));
        let info = {
            let mut b = EbmlBuf::new();
            b.master(Ebml::INFO, |i| {
                i.uint(Ebml::TIMECODE_SCALE, 2_000_000);
            });
            b.to_byte_array()
        };
        file.extend_from_slice(&info);
        file.extend_from_slice(&cluster(10, &[simple_block(1, 0, 0x80, &[0xBB])]));
        // Unknown-size cluster whose block runs past EOF: dropped, parser seeks to file end.
        file.extend_from_slice(&Ebml::id_bytes(Ebml::CLUSTER));
        file.push(0xFF);
        file.extend_from_slice(&{
            let mut b = EbmlBuf::new();
            b.uint(Ebml::TIMECODE, 50);
            b.to_byte_array()
        });
        file.extend_from_slice(&Ebml::id_bytes(Ebml::SIMPLE_BLOCK));
        file.extend_from_slice(&Ebml::size_bytes(100));
        file.extend_from_slice(&[0x81, 0x00]);

        let tr = tracks(|t| {
            t.master(Ebml::TRACK_ENTRY, |e| {
                e.uint(Ebml::TRACK_NUMBER, 1);
                e.uint(Ebml::TRACK_TYPE, 1);
                e.str(Ebml::CODEC_ID, "V_VP8");
            });
        });
        // Put Tracks in front of the clusters (walk's Segment is not needed).
        let mut doc = tr;
        doc.extend_from_slice(&file);
        let path = temp_file("unknown", &doc);
        let sink = Rc::new(RefCell::new(Vec::new()));
        let mut d = MatroskaDemuxer::new(Box::new(CaptureSink(sink.clone())));
        d.parse_segment(&path, 0);
        let ts = d.tracks();
        assert_eq!(ts.len(), 1);
        assert_eq!(ts[0].codec, Codec::VP8);
        assert_eq!(ts[0].samples.size(), 2);
        assert_eq!(ts[0].samples.pts(0), 0);
        assert_eq!(ts[0].samples.pts(1), 20);
        assert_eq!(*sink.borrow(), vec![0xAA, 0xBB]);
        let _ = std::fs::remove_dir_all(path.parent().unwrap());
    }

    #[test]
    fn repeated_tracks_continue_or_start_new_on_codec_change() {
        let code = |id: &str, dur: i64| {
            tracks(|t| {
                t.master(Ebml::TRACK_ENTRY, |e| {
                    e.uint(Ebml::TRACK_NUMBER, 1);
                    e.uint(Ebml::TRACK_TYPE, 1);
                    e.str(Ebml::CODEC_ID, id);
                    e.uint(Ebml::DEFAULT_DURATION, dur);
                });
            })
        };
        let file = segment(|s| {
            s.raw(&code("V_VP9", 33_000_000));
            s.raw(&cluster(0, &[simple_block(1, 0, 0x80, b"a")]));
            s.raw(&code("V_VP9", 40_000_000));
            s.raw(&cluster(0, &[simple_block(1, 0, 0x80, b"b")]));
            s.raw(&code("V_VP8", 40_000_000));
            s.raw(&cluster(0, &[simple_block(1, 0, 0x80, b"c")]));
        });
        let path = temp_file("repeat", &file);
        let sink = Rc::new(RefCell::new(Vec::new()));
        let mut d = MatroskaDemuxer::new(Box::new(CaptureSink(sink.clone())));
        d.parse_segment(&path, 0);
        let ts = d.tracks();
        assert_eq!(ts.len(), 2);
        assert_eq!(ts[0].codec, Codec::VP9);
        assert_eq!(ts[0].samples.size(), 2);
        assert_eq!(ts[0].samples.sample_size(0), 1);
        assert_eq!(ts[0].samples.sample_size(1), 1);
        assert_eq!(ts[1].codec, Codec::VP8);
        assert_eq!(ts[1].samples.size(), 1);
        assert_eq!(ts[1].samples.file_offset(0), 2);
        assert_eq!(*sink.borrow(), b"abc".to_vec());
        let _ = std::fs::remove_dir_all(path.parent().unwrap());
    }

    #[test]
    fn undoes_content_encodings_and_reads_lacing() {
        let compressed = zlib(b"hello");
        let stripped_private = b"XYZ".to_vec();
        let file = segment(|s| {
            s.raw(&tracks(|t| {
                t.master(Ebml::TRACK_ENTRY, |e| {
                    e.uint(Ebml::TRACK_NUMBER, 1);
                    e.uint(Ebml::TRACK_TYPE, 1);
                    e.str(Ebml::CODEC_ID, "V_VP9");
                    e.bin(Ebml::CODEC_PRIVATE, &stripped_private);
                    e.master(Ebml::CONTENT_ENCODINGS, |ce| {
                        ce.master(Ebml::CONTENT_ENCODING, |en| {
                            en.uint(Ebml::CONTENT_ENCODING_ORDER, 0);
                            en.uint(Ebml::CONTENT_ENCODING_SCOPE, 2);
                            en.uint(Ebml::CONTENT_ENCODING_TYPE, 0);
                            en.master(Ebml::CONTENT_COMPRESSION, |c| {
                                c.uint(Ebml::CONTENT_COMP_ALGO, 3);
                                c.bin(Ebml::CONTENT_COMP_SETTINGS, b"AB");
                            });
                        });
                        ce.master(Ebml::CONTENT_ENCODING, |en| {
                            en.uint(Ebml::CONTENT_ENCODING_ORDER, 1);
                            en.uint(Ebml::CONTENT_ENCODING_SCOPE, 1);
                            en.uint(Ebml::CONTENT_ENCODING_TYPE, 0);
                            en.master(Ebml::CONTENT_COMPRESSION, |c| {
                                c.uint(Ebml::CONTENT_COMP_ALGO, 0);
                            });
                        });
                    });
                });
                t.master(Ebml::TRACK_ENTRY, |e| {
                    e.uint(Ebml::TRACK_NUMBER, 2);
                    e.uint(Ebml::TRACK_TYPE, 1);
                    e.str(Ebml::CODEC_ID, "V_VP9");
                    e.uint(Ebml::DEFAULT_DURATION, 10_000_000);
                });
            }));
            let fixed_laced = [&[0x01u8][..], b"aabb"].concat();
            s.raw(&cluster(
                0,
                &[
                    simple_block(1, 0, 0x80, &compressed),
                    simple_block(2, 0, 0x82, &fixed_laced),
                ],
            ));
        });
        let path = temp_file("encodings", &file);
        let sink = Rc::new(RefCell::new(Vec::new()));
        let mut d = MatroskaDemuxer::new(Box::new(CaptureSink(sink.clone())));
        d.parse_segment(&path, 0);
        let ts = d.tracks();
        assert_eq!(
            ts[0].decoder_config_record.as_deref(),
            Some(b"ABXYZ".as_slice())
        );
        assert_eq!(ts[0].samples.size(), 1);
        assert_eq!(ts[0].samples.sample_size(0), 5);
        assert_eq!(ts[1].samples.size(), 2);
        assert_eq!(ts[1].samples.sample_size(0), 2);
        assert_eq!(ts[1].samples.sample_size(1), 2);
        assert_eq!(ts[1].samples.pts(0), 0);
        assert_eq!(ts[1].samples.pts(1), 10);
        assert!(ts[1].samples.is_keyframe(0));
        assert!(ts[1].samples.is_keyframe(1));
        assert_eq!(*sink.borrow(), b"helloaabb".to_vec());
        let _ = std::fs::remove_dir_all(path.parent().unwrap());

        // Xiph lacing: 3 frames of 2/2/2 bytes.
        let mut payload = vec![2u8, 2, 2];
        payload.extend_from_slice(b"aabbcc");
        let xiph = temp_file("xiph", &payload);
        let mut r = EbmlReader::new(File::open(&xiph).unwrap());
        assert_eq!(
            MatroskaDemuxer::read_lace_sizes(&mut r, 0x02, 0, payload.len() as i64),
            vec![2, 2, 2]
        );
        let _ = std::fs::remove_dir_all(xiph.parent().unwrap());

        // EBML lacing: frameCount 2 => 3 frames, first 2, delta +1 => 3, last computed 5.
        let mut data = vec![0u8; 13];
        data[0] = 2;
        data[1] = Ebml::size_bytes(2)[0];
        data[2] = 0xC0; // vint value 64, bias 63, delta +1
        let ebml = temp_file("ebml-lace", &data);
        let mut r = EbmlReader::new(File::open(&ebml).unwrap());
        assert_eq!(
            MatroskaDemuxer::read_lace_sizes(&mut r, 0x03, 0, data.len() as i64),
            vec![2, 3, 5]
        );
        let _ = std::fs::remove_dir_all(ebml.parent().unwrap());
    }

    #[test]
    fn drops_unsupported_content_encodings_and_keeps_other_tracks() {
        let file = segment(|s| {
            s.raw(&tracks(|t| {
                t.master(Ebml::TRACK_ENTRY, |e| {
                    e.uint(Ebml::TRACK_NUMBER, 1);
                    e.uint(Ebml::TRACK_TYPE, 1);
                    e.str(Ebml::CODEC_ID, "V_MPEG4/ISO/AVC");
                    e.master(Ebml::CONTENT_ENCODINGS, |ce| {
                        ce.master(Ebml::CONTENT_ENCODING, |en| {
                            en.uint(Ebml::CONTENT_ENCODING_TYPE, 0);
                            en.master(Ebml::CONTENT_COMPRESSION, |c| {
                                c.uint(Ebml::CONTENT_COMP_ALGO, 1);
                            });
                        });
                    });
                });
                t.master(Ebml::TRACK_ENTRY, |e| {
                    e.uint(Ebml::TRACK_NUMBER, 2);
                    e.uint(Ebml::TRACK_TYPE, 2);
                    e.str(Ebml::CODEC_ID, "A_OPUS");
                });
            }));
            s.raw(&cluster(
                0,
                &[
                    simple_block(1, 0, 0x80, b"skip"),
                    simple_block(2, 0, 0x80, b"keep"),
                ],
            ));
        });
        let path = temp_file("dropped", &file);
        let sink = Rc::new(RefCell::new(Vec::new()));
        let mut d = MatroskaDemuxer::new(Box::new(CaptureSink(sink.clone())));
        d.parse_segment(&path, 0);
        assert_eq!(
            d.lost_streams,
            vec!["Matroska track 1 (V_MPEG4/ISO/AVC)".to_string()]
        );
        let ts = d.tracks();
        assert_eq!(ts.len(), 1);
        assert_eq!(ts[0].codec, Codec::Opus);
        assert_eq!(ts[0].samples.size(), 1);
        assert_eq!(*sink.borrow(), b"keep".to_vec());
        let _ = std::fs::remove_dir_all(path.parent().unwrap());
    }
}
