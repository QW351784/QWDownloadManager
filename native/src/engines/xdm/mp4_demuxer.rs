//! 逐行移植自 XDM `media/muxer/transmux/iso/Mp4Demuxer.kt`：
//! ISO-BMFF（MP4）解复用器，支持 fMP4/CMAF 初始化段+媒体段和渐进式单文件 MP4；
//! 采样媒体与 stsd sample entry 原样复制，时间轴沿 tfdt/stts 与 edit list 对齐。
//!
//! 上游：XDM https://github.com/subhra74/xdm
//! Copyright 2026 Subhra Das Gupta
//! SPDX-License-Identifier: GPL-3.0-or-later WITH AdditionRef-XDM-Android-Official-Store-Builds
//! 本项目按 AGPL-3.0-or-later 兼容方式并入，保留上游版权与许可声明。

use std::collections::{HashMap, HashSet};
use std::fs::File;
use std::io::{Read, Seek, SeekFrom};
use std::path::Path;

use super::es_common::SampleSink;
use super::sample_codec::{Codec, DisplayMatrix};
use super::sample_entries::SampleEntries;
use super::sample_track::Track;
use super::transmux_io::ParsableByteArray;

struct TrackState {
    track: Track,
    input_track_id: i32,
    /// Timescale of the current init segment; samples are rescaled to [Track.timescale].
    input_timescale: i32,
    /// Output stsd index (1-based) of each input sample entry of the current init segment.
    entry_map: Vec<i32>,
    /// Input sample description index from `trex`, used when a `tfhd` doesn't give one.
    default_description_index: i32,
    default_sample_duration: i64,
    default_sample_size: i64,
    default_sample_flags: i64,
    /// Input ticks added to every DTS/PTS so the track sits on the movie (presentation) timeline.
    edit_shift: i64,
    /// Decode time just past the last fragment's samples: where a traf without tfdt continues.
    fragment_end: i64,
}

impl TrackState {
    fn scale(&self, v: i64) -> i64 {
        if self.input_timescale == self.track.timescale || self.input_timescale <= 0 {
            v
        } else {
            v * self.track.timescale as i64 / self.input_timescale as i64
        }
    }

    /// Output stsd index for a 1-based input index; out of range falls back to the first entry.
    fn output_index(&self, input_index: i32) -> i32 {
        let idx = input_index - 1;
        if idx >= 0 && (idx as usize) < self.entry_map.len() {
            self.entry_map[idx as usize]
        } else {
            self.entry_map.first().copied().unwrap_or(1)
        }
    }
}

/// 上游 `Mp4Demuxer`。
pub struct Mp4Demuxer {
    sink: Box<dyn SampleSink>,
    /// Every output track, in first-seen order.
    states: Vec<TrackState>,
    /// Input track_ID -> index in states, for the most recent init segment (moov).
    current: HashMap<i32, usize>,
    /// trackId -> [dur, size, flags, description index]
    trex_defaults: HashMap<i32, [i64; 4]>,
    /// mvhd timescale of the most recent moov (edit list segment durations are in it).
    movie_timescale: i64,
    /// Bytes in front of the MP4 data in the segment being parsed.
    file_shift: i64,
    /// Length of the segment being parsed: sample data past it was cut off.
    file_length: i64,
    /// Samples of the current segment dropped because their data runs past file_length.
    cut_samples: i32,
}

impl Mp4Demuxer {
    pub fn new(sink: Box<dyn SampleSink>) -> Self {
        Self {
            sink,
            states: Vec::new(),
            current: HashMap::new(),
            trex_defaults: HashMap::new(),
            movie_timescale: 0,
            file_shift: 0,
            file_length: 0,
            cut_samples: 0,
        }
    }

    /// Every output track, in first-seen order.
    pub fn tracks(&self) -> Vec<Track> {
        self.states.iter().map(|s| s.track.clone()).collect()
    }

    /// Parses one segment file (init, media, or a self-contained progressive MP4).
    pub fn parse_segment(&mut self, path: impl AsRef<Path>, from: i64) {
        let mut raf = File::open(path.as_ref()).expect("open mp4 segment");
        let file_length = raf.metadata().map(|m| m.len() as i64).unwrap_or(0);
        self.file_shift = from;
        self.file_length = file_length;
        self.cut_samples = 0;
        self.walk_top_level(&mut raf, from, file_length);
        if self.cut_samples > 0 {
            eprintln!(
                "MP4: segment cut short, {} samples past its end dropped: {}",
                self.cut_samples,
                path.as_ref().display()
            );
        }
    }

    pub fn finish(&mut self) {}

    // ---- top-level box walk over the file ----

    fn walk_top_level(&mut self, raf: &mut File, from: i64, end: i64) {
        let mut pos = from;
        while pos + 8 <= end {
            raf.seek(SeekFrom::Start(pos as u64)).expect("seek mp4");
            let mut size = read_u32_file(raf);
            let ty = read_4cc_file(raf);
            let mut header_len = 8i64;
            if size == 1 {
                size = read_u64_file(raf);
                header_len = 16;
            } else if size == 0 {
                size = end - pos;
            }
            // Some writers leave a `free` box with a size smaller than its header: skip the header.
            if size < header_len && &ty == b"free" && header_len == 8 {
                size = 8;
            }
            if size < header_len {
                break;
            }
            let content_len = size.min(end - pos) - header_len;
            if content_len >= 0 {
                let content_len = content_len as usize;
                match &ty {
                    b"moov" => {
                        let data = read_box(raf, pos + header_len, content_len);
                        self.parse_moov(&data, raf);
                    }
                    b"moof" => {
                        let data = read_box(raf, pos + header_len, content_len);
                        self.parse_moof(&data, pos, raf);
                    }
                    _ => {}
                }
            }
            pos += size;
        }
    }

    // ---- moov (init or progressive) ----

    fn parse_moov(&mut self, data: &[u8], raf: &mut File) {
        self.current.clear();
        self.trex_defaults.clear();
        self.movie_timescale = 0;
        // mvex (trex defaults) follows the traks, but parse_trak needs it: read it first.
        for_each_box(data, 0, data.len(), |ty, s, e| {
            if ty == b"mvex" {
                for_each_box(data, s, e, |t2, s2, _| {
                    if t2 == b"trex" {
                        self.parse_trex(data, s2);
                    }
                });
            }
            if ty == b"mvhd" {
                let mut p = ParsableByteArray::from_bytes(data);
                let v = data.get(s).copied().unwrap_or(0) as usize;
                p.seek(s + 4 + if v == 1 { 16 } else { 8 });
                self.movie_timescale = p.read_unsigned_int() as i64;
            }
        });
        // Collect ranges first so the closure does not keep a mutable borrow of self.
        let mut traks = Vec::new();
        for_each_box(data, 0, data.len(), |ty, s, e| {
            if ty == b"trak" {
                traks.push((s, e));
            }
        });
        for (s, e) in traks {
            self.parse_trak(data, s, e, raf);
        }
    }

    fn parse_trex(&mut self, data: &[u8], start: usize) {
        let mut p = ParsableByteArray::from_bytes(data);
        p.seek(start + 4); // version/flags
        let track_id = p.read_int();
        let description_index = p.read_unsigned_int() as i64;
        let dur = p.read_unsigned_int() as i64;
        let size = p.read_unsigned_int() as i64;
        let flags = p.read_unsigned_int() as i64;
        self.trex_defaults
            .insert(track_id, [dur, size, flags, description_index]);
    }

    fn parse_trak(&mut self, data: &[u8], start: usize, end: usize, raf: &mut File) {
        let mut track_id = 0i32;
        let mut width = 0i32;
        let mut height = 0i32;
        let mut matrix: Option<[i32; 9]> = None;
        let mut timescale = 0i32;
        let mut handler = String::new();
        let mut sample_entries: Vec<Vec<u8>> = Vec::new();
        let mut stbl_start: i32 = -1;
        let mut stbl_end: i32 = -1;
        let mut elst: Option<Vec<[i64; 2]>> = None;

        for_each_box(data, start, end, |ty, s, e| match ty {
            b"tkhd" => {
                let v = data.get(s).copied().unwrap_or(0) as usize;
                let mut p = ParsableByteArray::from_bytes(data);
                p.seek(s + 4 + if v == 1 { 16 } else { 8 });
                track_id = p.read_int();
                // width/height are the last two 32-bit fields (16.16) of tkhd.
                if e >= 8 && e - 8 + 8 <= data.len() {
                    let w_off = e - 8;
                    width = ((data[w_off] as i32 & 0xFF) << 8) | (data[w_off + 1] as i32 & 0xFF);
                    height =
                        ((data[w_off + 4] as i32 & 0xFF) << 8) | (data[w_off + 5] as i32 & 0xFF);
                    // The display matrix: the nine values just before width and height.
                    if w_off >= 36 && w_off - 36 >= s {
                        let mut m = [0i32; 9];
                        for (i, slot) in m.iter_mut().enumerate() {
                            *slot = read_u32(data, w_off - 36 + i * 4) as i32;
                        }
                        if !DisplayMatrix::is_unity(&m) {
                            matrix = Some(m);
                        }
                    }
                }
            }
            b"edts" => {
                for_each_box(data, s, e, |t2, s2, _| {
                    if t2 == b"elst" {
                        elst = Some(parse_elst(data, s2));
                    }
                });
            }
            b"mdia" => {
                for_each_box(data, s, e, |t2, s2, e2| match t2 {
                    b"mdhd" => {
                        let v = data.get(s2).copied().unwrap_or(0) as usize;
                        let mut p = ParsableByteArray::from_bytes(data);
                        p.seek(s2 + 4 + if v == 1 { 16 } else { 8 });
                        timescale = p.read_int();
                    }
                    b"hdlr" => {
                        if s2 + 8 <= data.len() && s2 + 12 <= data.len() {
                            handler = String::from_utf8_lossy(&data[s2 + 8..s2 + 12]).into_owned();
                        }
                    }
                    b"minf" => {
                        for_each_box(data, s2, e2, |t3, s3, e3| {
                            if t3 == b"stbl" {
                                stbl_start = s3 as i32;
                                stbl_end = e3 as i32;
                                for_each_box(data, s3, e3, |t4, s4, e4| {
                                    if t4 == b"stsd" {
                                        sample_entries = stsd_entries(data, s4, e4);
                                    }
                                });
                            }
                        });
                    }
                    _ => {}
                });
            }
            _ => {}
        });
        if track_id == 0 || sample_entries.is_empty() {
            return;
        }
        // Only audio and video are muxed; subtitle/timed-metadata/hint tracks are skipped.
        if handler != "vide" && handler != "soun" {
            eprintln!(
                "MP4: skipping non-A/V track {} (handler '{}')",
                track_id, handler
            );
            return;
        }
        let is_video = handler == "vide";
        let input_timescale = if timescale > 0 { timescale } else { 90000 };
        let state_idx = match self.continuing_track(track_id, is_video) {
            Some(idx) => {
                let st = &mut self.states[idx];
                st.input_track_id = track_id;
                st.input_timescale = input_timescale;
                // One matrix per output track: the first init segment's is kept.
                if is_video {
                    let old = st.track.matrix.unwrap_or(DisplayMatrix::UNITY);
                    let new = matrix.unwrap_or(DisplayMatrix::UNITY);
                    if old != new {
                        eprintln!(
                            "MP4: track {} changes its display matrix in a later init segment, keeping the first",
                            track_id
                        );
                    }
                }
                idx
            }
            None => {
                let mut track = Track::new(if is_video {
                    Codec::OtherVideo
                } else {
                    Codec::OtherAudio
                });
                track.composition_may_precede_decode = true;
                track.timescale = input_timescale;
                track.width = width;
                track.height = height;
                if is_video {
                    track.matrix = matrix;
                } else if let Some(a) = SampleEntries::audio_info(&sample_entries[0]) {
                    // Channels, rate and sample size for writers that describe the track themselves.
                    track.channel_count = a.channels;
                    track.sample_rate = a.sample_rate;
                    track.audio_bit_depth = a.bits;
                }
                track.sample_entry_box = Some(sample_entries[0].clone());
                let idx = self.states.len();
                self.states.push(TrackState {
                    track,
                    input_track_id: track_id,
                    input_timescale,
                    entry_map: vec![1],
                    default_description_index: 1,
                    default_sample_duration: 0,
                    default_sample_size: 0,
                    default_sample_flags: 0,
                    edit_shift: 0,
                    fragment_end: 0,
                });
                idx
            }
        };
        // Every entry of the stsd, not just the first: samples name theirs by index.
        {
            let st = &mut self.states[state_idx];
            let entry_map: Vec<i32> = sample_entries
                .iter()
                .map(|entry| st.track.description_index_for(entry))
                .collect();
            st.entry_map = entry_map;
            let trex = self.trex_defaults.get(&track_id).copied();
            st.default_sample_duration = trex.map(|t| t[0]).unwrap_or(0);
            st.default_sample_size = trex.map(|t| t[1]).unwrap_or(0);
            st.default_sample_flags = trex.map(|t| t[2]).unwrap_or(0);
            st.default_description_index =
                trex.map(|t| t[3] as i32).filter(|&it| it > 0).unwrap_or(1);
            st.edit_shift = edit_shift(elst.as_deref(), input_timescale, self.movie_timescale);
        }
        self.current.insert(track_id, state_idx);

        // Progressive MP4: samples live in this file's stbl + mdat.
        if stbl_start >= 0 {
            extract_progressive_samples(
                data,
                stbl_start as usize,
                stbl_end as usize,
                &mut self.states[state_idx],
                raf,
                self.file_shift,
                self.file_length,
                self.sink.as_mut(),
                &mut self.cut_samples,
            );
        }
    }

    /// The existing output track a trak from a repeated init segment continues.
    fn continuing_track(&self, track_id: i32, is_video: bool) -> Option<usize> {
        let claimed: HashSet<usize> = self.current.values().copied().collect();
        let free: Vec<usize> = self
            .states
            .iter()
            .enumerate()
            .filter(|(idx, st)| st.track.codec.is_video() == is_video && !claimed.contains(idx))
            .map(|(idx, _)| idx)
            .collect();
        if let Some(&idx) = free
            .iter()
            .find(|&&i| self.states[i].input_track_id == track_id)
        {
            return Some(idx);
        }
        if free.len() == 1 {
            return Some(free[0]);
        }
        None
    }

    // ---- moof / traf / trun (fragmented) ----

    fn parse_moof(&mut self, data: &[u8], moof_file_start: i64, raf: &mut File) {
        // Without base_data_offset/default-base-is-moof, a traf's data starts where the previous
        // traf's ended; the first traf's at the moof (ISO/IEC 14496-12 8.8.7.1).
        let mut trafs = Vec::new();
        for_each_box(data, 0, data.len(), |ty, s, e| {
            if ty == b"traf" {
                trafs.push((s, e));
            }
        });
        let mut previous_data_end = -1i64;
        for (s, e) in trafs {
            previous_data_end =
                self.parse_traf(data, s, e, moof_file_start, previous_data_end, raf);
        }
    }

    /// Returns the file position just past this traf's sample data (or previous_data_end).
    fn parse_traf(
        &mut self,
        data: &[u8],
        start: usize,
        end: usize,
        moof_file_start: i64,
        previous_data_end: i64,
        raf: &mut File,
    ) -> i64 {
        let mut track_id = 0i32;
        let mut base_data_offset = -1i64;
        let mut default_base_is_moof = false;
        let mut def_dur = -1i64;
        let mut def_size = -1i64;
        let mut def_flags = -1i64;
        let mut description_index = -1i32;
        let mut base_media_decode_time = -1i64;
        let mut truns: Vec<(usize, usize)> = Vec::new();

        for_each_box(data, start, end, |ty, s, e| match ty {
            b"tfhd" => {
                let flags = read_u24(data, s + 1);
                let mut p = ParsableByteArray::from_bytes(data);
                p.seek(s + 4);
                track_id = p.read_int();
                default_base_is_moof = flags & 0x020000 != 0;
                if flags & 0x000001 != 0 {
                    base_data_offset =
                        ((p.read_unsigned_int() << 32) | p.read_unsigned_int()) as i64;
                }
                if flags & 0x000002 != 0 {
                    description_index = p.read_int();
                }
                if flags & 0x000008 != 0 {
                    def_dur = p.read_unsigned_int() as i64;
                }
                if flags & 0x000010 != 0 {
                    def_size = p.read_unsigned_int() as i64;
                }
                if flags & 0x000020 != 0 {
                    def_flags = p.read_unsigned_int() as i64;
                }
            }
            b"tfdt" => {
                let v = data.get(s).copied().unwrap_or(0);
                let mut p = ParsableByteArray::from_bytes(data);
                p.seek(s + 4);
                base_media_decode_time = if v == 1 {
                    ((p.read_unsigned_int() << 32) | p.read_unsigned_int()) as i64
                } else {
                    p.read_unsigned_int() as i64
                };
            }
            b"trun" => truns.push((s, e)),
            _ => {}
        });
        let base = if base_data_offset >= 0 {
            base_data_offset + self.file_shift
        } else if default_base_is_moof || previous_data_end < 0 {
            moof_file_start
        } else {
            previous_data_end
        };
        let Some(&state_idx) = self.current.get(&track_id) else {
            // A track we don't mux still occupies data that the next traf may follow.
            let trex_size = self.trex_defaults.get(&track_id).map(|t| t[1]).unwrap_or(0);
            return skip_traf_data(data, &truns, base, def_size, trex_size);
        };
        let (d_dur, d_size, d_flags, default_desc) = {
            let st = &self.states[state_idx];
            (
                if def_dur >= 0 {
                    def_dur
                } else {
                    st.default_sample_duration
                },
                if def_size >= 0 {
                    def_size
                } else {
                    st.default_sample_size
                },
                if def_flags >= 0 {
                    def_flags
                } else {
                    st.default_sample_flags
                },
                st.default_description_index,
            )
        };
        let out_index = self.states[state_idx].output_index(if description_index > 0 {
            description_index
        } else {
            default_desc
        });

        // Without a tfdt the fragment continues where the track's previous one ended.
        let mut running_dts = if base_media_decode_time >= 0 {
            base_media_decode_time
        } else {
            self.states[state_idx].fragment_end
        };
        // A trun without data_offset continues right after the previous run's data.
        let had_truns = !truns.is_empty();
        let mut data_pos = base;
        for (ts, te) in truns {
            let state = &mut self.states[state_idx];
            let (next_dts, next_pos) = parse_trun(
                data,
                ts,
                te,
                base,
                data_pos,
                d_dur,
                d_size,
                d_flags,
                running_dts,
                state,
                out_index,
                raf,
                self.file_length,
                self.sink.as_mut(),
                &mut self.cut_samples,
            );
            running_dts = next_dts;
            data_pos = next_pos;
        }
        self.states[state_idx].fragment_end = running_dts;
        if had_truns {
            data_pos
        } else {
            previous_data_end
        }
    }
}

/// End of a skipped traf's data: the sizes are summed without reading samples.
fn skip_traf_data(
    data: &[u8],
    truns: &[(usize, usize)],
    base: i64,
    tfhd_size: i64,
    trex_size: i64,
) -> i64 {
    let mut pos = base;
    for &(start, _) in truns {
        let flags = read_u24(data, start + 1);
        let mut p = ParsableByteArray::from_bytes(data);
        p.seek(start + 4);
        let n = p.read_int();
        if flags & 0x000001 != 0 {
            pos = base + p.read_int() as i64;
        }
        if flags & 0x000004 != 0 {
            let _ = p.read_int();
        }
        let def_size = if tfhd_size >= 0 { tfhd_size } else { trex_size };
        for _ in 0..n {
            if flags & 0x000100 != 0 {
                let _ = p.read_int();
            }
            pos += if flags & 0x000200 != 0 {
                p.read_unsigned_int() as i64
            } else {
                def_size
            };
            if flags & 0x000400 != 0 {
                let _ = p.read_int();
            }
            if flags & 0x000800 != 0 {
                let _ = p.read_int();
            }
        }
    }
    pos
}

/// Returns [next DTS, file position just past this run's data].
fn parse_trun(
    data: &[u8],
    start: usize,
    _end: usize,
    base: i64,
    continue_at: i64,
    def_dur: i64,
    def_size: i64,
    def_flags: i64,
    start_dts: i64,
    state: &mut TrackState,
    description_index: i32,
    raf: &mut File,
    file_length: i64,
    sink: &mut dyn SampleSink,
    cut_samples: &mut i32,
) -> (i64, i64) {
    let _version = data.get(start).copied().unwrap_or(0);
    let flags = read_u24(data, start + 1);
    let mut p = ParsableByteArray::from_bytes(data);
    p.seek(start + 4);
    let sample_count = p.read_int();
    let mut file_pos = continue_at;
    if flags & 0x000001 != 0 {
        file_pos = base + p.read_int() as i64; // signed, relative to base
    }
    let mut first_sample_flags = -1i64;
    if flags & 0x000004 != 0 {
        first_sample_flags = p.read_unsigned_int() as i64;
    }
    let mut dts = start_dts;
    let mut buf = vec![0u8; 64 * 1024];
    raf.seek(SeekFrom::Start(file_pos.max(0) as u64))
        .expect("seek trun");
    for i in 0..sample_count {
        let dur = if flags & 0x000100 != 0 {
            p.read_unsigned_int() as i64
        } else {
            def_dur
        };
        let size = if flags & 0x000200 != 0 {
            p.read_unsigned_int() as i64
        } else {
            def_size
        };
        let s_flags = if flags & 0x000400 != 0 {
            p.read_unsigned_int() as i64
        } else if i == 0 && first_sample_flags >= 0 {
            first_sample_flags
        } else {
            def_flags
        };
        // Read signed in both versions, as ffmpeg and Media3 do.
        let cto = if flags & 0x000800 != 0 {
            p.read_int() as i64
        } else {
            0
        };
        let sz = size as i32;
        if file_pos + sz as i64 > file_length {
            *cut_samples += sample_count - i;
            break;
        }
        let is_key = (s_flags & 0x0001_0000) == 0;
        let out_offset = copy_sample(raf, sz as usize, &mut buf, sink);
        state.track.samples.add(
            out_offset,
            sz,
            state.scale(dts + cto + state.edit_shift),
            state.scale(dts + state.edit_shift),
            is_key,
            description_index,
        );
        if dur > 0 {
            state.track.samples.set_last_duration(state.scale(dur));
        }
        dts += dur;
        file_pos += sz as i64;
    }
    (dts, file_pos)
}

// ---- progressive stbl sample tables ----

#[allow(clippy::too_many_arguments)]
fn extract_progressive_samples(
    data: &[u8],
    stbl_start: usize,
    stbl_end: usize,
    state: &mut TrackState,
    raf: &mut File,
    file_shift: i64,
    file_length: i64,
    sink: &mut dyn SampleSink,
    cut_samples: &mut i32,
) {
    let mut stts_off = -1i64;
    let mut ctts_off = -1i64;
    let mut stsc_off = -1i64;
    let mut stsz_off = -1i64;
    let mut stco_off = -1i64;
    let mut co64_off = -1i64;
    let mut stss_off = -1i64;
    for_each_box(data, stbl_start, stbl_end, |ty, s, _| match ty {
        b"stts" => stts_off = s as i64,
        b"ctts" => ctts_off = s as i64,
        b"stsc" => stsc_off = s as i64,
        b"stsz" => stsz_off = s as i64,
        b"stco" => stco_off = s as i64,
        b"co64" => co64_off = s as i64,
        b"stss" => stss_off = s as i64,
        _ => {}
    });
    if stsz_off < 0 || stsc_off < 0 || (stco_off < 0 && co64_off < 0) || stts_off < 0 {
        return;
    }

    // Sample sizes.
    let mut p = ParsableByteArray::from_bytes(data);
    p.seek(stsz_off as usize + 4);
    let sample_size_default = p.read_unsigned_int() as i64;
    let sample_count = p.read_int() as usize;
    if sample_count == 0 {
        return;
    }
    let sizes: Vec<i32> = (0..sample_count)
        .map(|_| {
            if sample_size_default != 0 {
                sample_size_default as i32
            } else {
                p.read_int()
            }
        })
        .collect();

    // Chunk offsets.
    let chunk_offsets: Vec<i64> = if co64_off >= 0 {
        let mut p = ParsableByteArray::from_bytes(data);
        p.seek(co64_off as usize + 4);
        let n = p.read_int() as usize;
        (0..n)
            .map(|_| ((p.read_unsigned_int() << 32) | p.read_unsigned_int()) as i64)
            .collect()
    } else {
        let mut p = ParsableByteArray::from_bytes(data);
        p.seek(stco_off as usize + 4);
        let n = p.read_int() as usize;
        (0..n).map(|_| p.read_unsigned_int() as i64).collect()
    };

    // stsc: samples per chunk runs.
    let mut p = ParsableByteArray::from_bytes(data);
    p.seek(stsc_off as usize + 4);
    let stsc_count = p.read_int() as usize;
    let mut first_chunk = Vec::with_capacity(stsc_count);
    let mut samples_per_chunk = Vec::with_capacity(stsc_count);
    let mut chunk_entry = Vec::with_capacity(stsc_count);
    for _ in 0..stsc_count {
        first_chunk.push(p.read_int());
        samples_per_chunk.push(p.read_int());
        chunk_entry.push(p.read_int());
    }

    // stts: durations.
    let mut p = ParsableByteArray::from_bytes(data);
    p.seek(stts_off as usize + 4);
    let stts_count = p.read_int() as usize;
    let mut stts_sample_n = Vec::with_capacity(stts_count);
    let mut stts_delta = Vec::with_capacity(stts_count);
    for _ in 0..stts_count {
        stts_sample_n.push(p.read_int());
        stts_delta.push(p.read_unsigned_int() as i64);
    }

    // ctts: composition offsets (optional).
    let mut ctts_sample_n: Option<Vec<i32>> = None;
    let mut ctts_offset: Option<Vec<i32>> = None;
    if ctts_off >= 0 {
        let mut p = ParsableByteArray::from_bytes(data);
        p.seek(ctts_off as usize + 4);
        let c = p.read_int() as usize;
        let mut counts = Vec::with_capacity(c);
        let mut offsets = Vec::with_capacity(c);
        for _ in 0..c {
            counts.push(p.read_int());
            offsets.push(p.read_int());
        }
        ctts_sample_n = Some(counts);
        ctts_offset = Some(offsets);
    }

    // stss: sync samples (1-based). If absent, all samples are sync.
    let sync_set: Option<HashSet<i32>> = if stss_off >= 0 {
        let mut p = ParsableByteArray::from_bytes(data);
        p.seek(stss_off as usize + 4);
        let c = p.read_int();
        let mut set = HashSet::new();
        for _ in 0..c {
            set.insert(p.read_int());
        }
        Some(set)
    } else {
        None
    };

    // Reconstruct per-sample file offsets (and sample entries) from the chunk table.
    let mut sample_file_offsets = vec![0i64; sample_count];
    let mut sample_entry_index = vec![1i32; sample_count];
    let mut sample_idx = 0usize;
    for (chunk_idx, &chunk_offset) in chunk_offsets.iter().enumerate() {
        let run = stsc_run_for_chunk(chunk_idx as i32 + 1, &first_chunk);
        let spc = if run >= 0 {
            samples_per_chunk[run as usize]
        } else {
            0
        };
        let entry = state.output_index(if run >= 0 {
            chunk_entry[run as usize]
        } else {
            1
        });
        let mut off = chunk_offset + file_shift;
        for _ in 0..spc {
            if sample_idx >= sample_count {
                break;
            }
            sample_file_offsets[sample_idx] = off;
            sample_entry_index[sample_idx] = entry;
            off += sizes[sample_idx] as i64;
            sample_idx += 1;
        }
        if sample_idx >= sample_count {
            break;
        }
    }
    if sample_idx < sample_count {
        eprintln!(
            "MP4: chunk table covers {} of {} samples, track ends there",
            sample_idx, sample_count
        );
    }
    let with_data = sample_idx;

    // Iterate samples, expanding stts/ctts run-length tables.
    let mut dts = 0i64;
    let mut sttsi = 0usize;
    let mut stts_rem = if stts_count > 0 { stts_sample_n[0] } else { 0 };
    let mut cttsi = 0usize;
    let mut ctts_rem = ctts_sample_n
        .as_ref()
        .and_then(|v| v.first())
        .copied()
        .unwrap_or(0);
    let mut buf = vec![0u8; 64 * 1024];
    for i in 0..with_data {
        while stts_rem == 0 && sttsi + 1 < stts_count {
            sttsi += 1;
            stts_rem = stts_sample_n[sttsi];
        }
        let dur = stts_delta.get(sttsi).copied().unwrap_or(0);
        let mut cto = 0i64;
        if let Some(counts) = &ctts_sample_n {
            while ctts_rem == 0 && cttsi + 1 < counts.len() {
                cttsi += 1;
                ctts_rem = counts[cttsi];
            }
            // Signed in both versions (see parse_trun).
            cto = ctts_offset
                .as_ref()
                .and_then(|v| v.get(cttsi))
                .copied()
                .unwrap_or(0) as i64;
            ctts_rem -= 1;
        }
        let is_key = sync_set
            .as_ref()
            .map(|s| s.contains(&(i as i32 + 1)))
            .unwrap_or(true);
        // A cut download: the track ends at the first sample whose data isn't all in the file.
        if sample_file_offsets[i] + sizes[i] as i64 > file_length {
            *cut_samples += (with_data - i) as i32;
            break;
        }
        raf.seek(SeekFrom::Start(sample_file_offsets[i].max(0) as u64))
            .expect("seek sample");
        let out_offset = copy_sample(raf, sizes[i] as usize, &mut buf, sink);
        state.track.samples.add(
            out_offset,
            sizes[i],
            state.scale(dts + cto + state.edit_shift),
            state.scale(dts + state.edit_shift),
            is_key,
            sample_entry_index[i],
        );
        if dur > 0 {
            state.track.samples.set_last_duration(state.scale(dur));
        }
        dts += dur;
        stts_rem -= 1;
    }
}

/// The stsc run that `chunk1_based` falls in; -1 before the first run.
fn stsc_run_for_chunk(chunk1_based: i32, first_chunk: &[i32]) -> i32 {
    let mut run = -1i32;
    for (i, &first) in first_chunk.iter().enumerate() {
        if chunk1_based >= first {
            run = i as i32;
        } else {
            break;
        }
    }
    run
}

// ---- io helpers ----

/// Reads `size` bytes from the current raf position and stages them into the output mdat.
fn copy_sample(
    raf: &mut File,
    size: usize,
    scratch: &mut Vec<u8>,
    sink: &mut dyn SampleSink,
) -> i64 {
    if size <= scratch.len() {
        raf.read_exact(&mut scratch[..size]).expect("read sample");
        sink.write_sample_data(scratch, 0, size)
    } else {
        let mut data = vec![0u8; size];
        raf.read_exact(&mut data).expect("read sample");
        sink.write_sample_data(&data, 0, size)
    }
}

fn read_box(raf: &mut File, offset: i64, length: usize) -> Vec<u8> {
    raf.seek(SeekFrom::Start(offset.max(0) as u64))
        .expect("seek box");
    let mut b = vec![0u8; length];
    raf.read_exact(&mut b).expect("read box");
    b
}

fn read_u32_file(raf: &mut File) -> i64 {
    let mut b = [0u8; 4];
    raf.read_exact(&mut b).expect("read u32");
    ((b[0] as i64 & 0xFF) << 24)
        | ((b[1] as i64 & 0xFF) << 16)
        | ((b[2] as i64 & 0xFF) << 8)
        | (b[3] as i64 & 0xFF)
}

fn read_u64_file(raf: &mut File) -> i64 {
    let mut b = [0u8; 8];
    raf.read_exact(&mut b).expect("read u64");
    let mut v = 0i64;
    for x in b {
        v = (v << 8) | (x as i64 & 0xFF);
    }
    v
}

fn read_4cc_file(raf: &mut File) -> [u8; 4] {
    let mut b = [0u8; 4];
    raf.read_exact(&mut b).expect("read 4cc");
    b
}

fn read_u32(data: &[u8], off: usize) -> i64 {
    ((data[off] as i64 & 0xFF) << 24)
        | ((data[off + 1] as i64 & 0xFF) << 16)
        | ((data[off + 2] as i64 & 0xFF) << 8)
        | (data[off + 3] as i64 & 0xFF)
}

fn read_u24(data: &[u8], off: usize) -> i32 {
    ((data[off] as i32 & 0xFF) << 16)
        | ((data[off + 1] as i32 & 0xFF) << 8)
        | (data[off + 2] as i32 & 0xFF)
}

fn parse_elst(data: &[u8], start: usize) -> Vec<[i64; 2]> {
    let v = data.get(start).copied().unwrap_or(0) as i32;
    let mut p = ParsableByteArray::from_bytes(data);
    p.seek(start + 4);
    let count = p.read_int();
    if count <= 0 {
        return Vec::new();
    }
    let mut out = Vec::with_capacity(count as usize);
    for _ in 0..count {
        let entry = if v == 1 {
            [
                ((p.read_unsigned_int() << 32) | p.read_unsigned_int()) as i64,
                ((p.read_unsigned_int() << 32) | p.read_unsigned_int()) as i64,
            ]
        } else {
            [p.read_unsigned_int() as i64, p.read_int() as i64]
        };
        let _ = p.read_int(); // media_rate
        out.push(entry);
    }
    out
}

/// Maps media time onto the movie timeline per the edit list.
fn edit_shift(elst: Option<&[[i64; 2]]>, media_timescale: i32, movie_timescale: i64) -> i64 {
    let Some(elst) = elst else {
        return 0;
    };
    if elst.is_empty() {
        return 0;
    }
    let mut empty_movie = 0i64;
    for e in elst {
        if e[1] == -1 {
            empty_movie += e[0];
            continue;
        }
        let empty = if movie_timescale > 0 {
            empty_movie * media_timescale as i64 / movie_timescale
        } else {
            0
        };
        return empty - e[1];
    }
    0
}

/// The sample entry boxes (with headers) inside an stsd, in order; stops at the first malformed one.
fn stsd_entries(data: &[u8], stsd_start: usize, stsd_end: usize) -> Vec<Vec<u8>> {
    if stsd_start + 8 > stsd_end {
        return Vec::new();
    }
    let count = read_u32(data, stsd_start + 4);
    let mut out = Vec::new();
    let mut p = stsd_start + 8;
    while (out.len() as i64) < count && p + 8 <= stsd_end && p + 8 <= data.len() {
        let size = read_u32(data, p);
        if size < 8 || p + size as usize > stsd_end {
            break;
        }
        out.push(data[p..p + size as usize].to_vec());
        p += size as usize;
    }
    out
}

/// Iterates child boxes in [data] between [start] and [end], invoking body with content bounds.
fn for_each_box<F: FnMut(&[u8], usize, usize)>(data: &[u8], start: usize, end: usize, mut body: F) {
    let mut p = start;
    while p + 8 <= end && p + 8 <= data.len() {
        let mut size = read_u32(data, p);
        let ty = &data[p + 4..p + 8];
        let mut header_len = 8i64;
        if size == 1 {
            if p + 16 > data.len() {
                break;
            }
            let mut v = 0i64;
            for i in 0..8 {
                v = (v << 8) | (data[p + 8 + i] as i64 & 0xFF);
            }
            size = v;
            header_len = 16;
        } else if size == 0 {
            size = (end - p) as i64;
        }
        if size < header_len || p as i64 + size > end as i64 {
            break;
        }
        body(ty, p + header_len as usize, (p as i64 + size) as usize);
        p += size as usize;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engines::xdm::box_buf::BoxBuf;
    use crate::engines::xdm::container_writer::ContainerWriter;
    use crate::engines::xdm::mp4_writer::Mp4Writer;
    use std::cell::RefCell;
    use std::rc::Rc;

    #[derive(Clone)]
    struct CaptureSink(Rc<RefCell<Vec<u8>>>);

    impl SampleSink for CaptureSink {
        fn write_sample_data(&mut self, data: &[u8], offset: usize, length: usize) -> i64 {
            let at = self.0.borrow().len() as i64;
            self.0
                .borrow_mut()
                .extend_from_slice(&data[offset..offset + length]);
            at
        }
    }

    fn temp_dir(name: &str) -> std::path::PathBuf {
        let dir =
            std::env::temp_dir().join(format!("qw-mp4-demuxer-{}-{}", std::process::id(), name));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn parses_progressive_mp4_written_by_mp4_writer() {
        let dir = temp_dir("progressive");
        let path = dir.join("in.mp4");
        {
            let mut writer = Mp4Writer::new(&path, false);
            let mut t = Track::new(Codec::Aac);
            t.timescale = 48_000;
            t.sample_rate = 48_000;
            t.channel_count = 2;
            t.audio_specific_config = Some(vec![0x12, 0x10]);
            for i in 0..3 {
                let data = vec![i as u8 + 1; 10];
                let at = writer.write_sample_data(&data, 0, data.len());
                t.samples
                    .add(at, 10, i as i64 * 1024, i as i64 * 1024, true, 1);
            }
            assert!(writer.finish(&[t]));
        }
        let bytes = Rc::new(RefCell::new(Vec::new()));
        let mut demuxer = Mp4Demuxer::new(Box::new(CaptureSink(bytes.clone())));
        demuxer.parse_segment(&path, 0);
        let tracks = demuxer.tracks();
        assert_eq!(tracks.len(), 1);
        let track = &tracks[0];
        assert_eq!(track.codec, Codec::OtherAudio);
        assert_eq!(track.timescale, 48_000);
        assert_eq!(track.sample_rate, 48_000);
        assert_eq!(track.channel_count, 2);
        assert_eq!(track.samples.size(), 3);
        assert_eq!(track.samples.pts(0), 0);
        assert_eq!(track.samples.pts(1), 1024);
        assert_eq!(track.samples.pts(2), 2048);
        assert_eq!(track.samples.sample_size(0), 10);
        assert_eq!(bytes.borrow().len(), 30);
        assert_eq!(bytes.borrow()[0], 1);
        assert_eq!(bytes.borrow()[10], 2);
        assert_eq!(bytes.borrow()[20], 3);
        let _ = std::fs::remove_dir_all(dir);
    }

    fn make_init() -> Vec<u8> {
        let mut b = BoxBuf::new();
        b.boxed("ftyp", |b| {
            b.fourcc("isom");
            b.u32(0);
            b.fourcc("isom");
        });
        b.boxed("moov", |b| {
            b.boxed("mvhd", |b| {
                b.full_box_header(0, 0);
                b.u32(0);
                b.u32(0);
                b.u32(1000);
                b.u32(0);
                for _ in 0..80 {
                    b.u32(0);
                }
            });
            b.boxed("mvex", |b| {
                b.boxed("trex", |b| {
                    b.full_box_header(0, 0);
                    b.u32(1);
                    b.u32(1);
                    b.u32(3000);
                    b.u32(4);
                    b.u32(0);
                });
            });
            b.boxed("trak", |b| {
                b.boxed("tkhd", |b| {
                    b.full_box_header(0, 3);
                    b.u32(0);
                    b.u32(0);
                    b.u32(1);
                    b.u32(0);
                    b.u32(0);
                    b.u32(0);
                    b.u32(0);
                    b.u16(0);
                    b.u16(0);
                    b.u16(0);
                    b.u16(0);
                    for v in DisplayMatrix::UNITY {
                        b.u32(v as u32 as i64);
                    }
                    b.u32((320u32 << 16) as i64);
                    b.u32((240u32 << 16) as i64);
                });
                b.boxed("mdia", |b| {
                    b.boxed("mdhd", |b| {
                        b.full_box_header(0, 0);
                        b.u32(0);
                        b.u32(0);
                        b.u32(90000);
                        b.u32(0);
                        b.u16(0x55c4);
                        b.u16(0);
                    });
                    b.boxed("hdlr", |b| {
                        b.full_box_header(0, 0);
                        b.u32(0);
                        b.fourcc("vide");
                        b.u32(0);
                        b.u32(0);
                        b.u32(0);
                        b.fourcc("VideoHandler");
                        b.u8(0);
                    });
                    b.boxed("minf", |b| {
                        b.boxed("stbl", |b| {
                            b.boxed("stsd", |b| {
                                b.full_box_header(0, 0);
                                b.u32(1);
                                b.bytes(&[
                                    0, 0, 0, 16, b'a', b'v', b'c', b'1', 0, 0, 0, 0, 0, 0, 0, 0,
                                ]);
                            });
                        });
                    });
                });
            });
        });
        b.to_byte_array()
    }

    fn make_media(data_offset: usize, sample_count: usize, payload: &[u8]) -> Vec<u8> {
        let build_moof = |offset: usize| {
            let mut b = BoxBuf::new();
            b.boxed("moof", |b| {
                b.boxed("traf", |b| {
                    b.boxed("tfhd", |b| {
                        b.full_box_header(0, 0x020000);
                        b.u32(1);
                    });
                    b.boxed("tfdt", |b| {
                        b.full_box_header(0, 0);
                        b.u32(9000);
                    });
                    b.boxed("trun", |b| {
                        b.full_box_header(0, 0x000001);
                        b.u32(sample_count as i64);
                        b.u32_i(offset as i32);
                    });
                });
            });
            b.to_byte_array()
        };
        let mut moof = build_moof(data_offset);
        let off = moof.len() + 8;
        moof = build_moof(off);
        let mut out = moof;
        out.extend_from_slice(&((8 + payload.len()) as u32).to_be_bytes());
        out.extend_from_slice(b"mdat");
        out.extend_from_slice(payload);
        out
    }

    #[test]
    fn parses_fragmented_init_and_media_with_trex_defaults() {
        let dir = temp_dir("fmp4");
        let init_path = dir.join("init.mp4");
        let media_path = dir.join("media.m4s");
        std::fs::write(&init_path, make_init()).unwrap();
        std::fs::write(&media_path, make_media(0, 2, &[1, 2, 3, 4, 5, 6, 7, 8])).unwrap();
        let sink = Rc::new(RefCell::new(Vec::new()));
        let mut demuxer = Mp4Demuxer::new(Box::new(CaptureSink(sink.clone())));
        demuxer.parse_segment(&init_path, 0);
        let tracks = demuxer.tracks();
        assert_eq!(tracks.len(), 1);
        assert_eq!(tracks[0].codec, Codec::OtherVideo);
        assert_eq!(tracks[0].timescale, 90000);
        assert_eq!(tracks[0].width, 320);
        assert_eq!(tracks[0].height, 240);
        assert!(tracks[0].sample_entry_box.is_some());
        // No samples before media segment.
        assert_eq!(tracks[0].samples.size(), 0);

        demuxer.parse_segment(&media_path, 0);
        let tracks = demuxer.tracks();
        let t = &tracks[0];
        assert_eq!(t.samples.size(), 2);
        assert_eq!(t.samples.pts(0), 9000);
        assert_eq!(t.samples.dts(0), 9000);
        assert_eq!(t.samples.pts(1), 12000);
        assert_eq!(t.samples.raw_duration(0), 3000);
        assert_eq!(t.samples.raw_duration(1), 3000);
        assert!(t.samples.is_keyframe(0));
        assert_eq!(t.samples.file_offset(0), 0);
        assert_eq!(t.samples.file_offset(1), 4);
        assert_eq!(*sink.borrow(), vec![1, 2, 3, 4, 5, 6, 7, 8]);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn drops_samples_past_cut_segment_end() {
        let dir = temp_dir("cut");
        let init_path = dir.join("init.mp4");
        let media_path = dir.join("media.m4s");
        std::fs::write(&init_path, make_init()).unwrap();
        let mut media = make_media(0, 2, &[1, 2, 3, 4, 5, 6, 7, 8]);
        // Cut off the last four payload bytes (keep moof + mdat header + first sample).
        media.truncate(media.len() - 4);
        std::fs::write(&media_path, media).unwrap();
        let sink = Rc::new(RefCell::new(Vec::new()));
        let mut demuxer = Mp4Demuxer::new(Box::new(CaptureSink(sink.clone())));
        demuxer.parse_segment(&init_path, 0);
        demuxer.parse_segment(&media_path, 0);
        let tracks = demuxer.tracks();
        assert_eq!(tracks[0].samples.size(), 1);
        assert_eq!(demuxer.cut_samples, 1);
        assert_eq!(*sink.borrow(), vec![1, 2, 3, 4]);
        let _ = std::fs::remove_dir_all(dir);
    }
}
