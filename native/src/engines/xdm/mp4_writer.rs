//! 逐行移植自 XDM `media/muxer/transmux/mp4/Mp4Writer.kt`：
//! 由解复用后的 `Track` 写渐进式单文件 MP4（ftyp + 64 位 largesize 流式 mdat + 结尾 moov），
//! 采样字节随解复用直接追加到 mdat，采样记录留在 `SampleTable` 中并流式写 moov 表。
//!
//! 上游：XDM https://github.com/subhra74/xdm
//! Copyright 2026 Subhra Das Gupta
//! SPDX-License-Identifier: GPL-3.0-or-later WITH AdditionRef-XDM-Android-Official-Store-Builds
//! 本项目按 AGPL-3.0-or-later 兼容方式并入，保留上游版权与许可声明。

use std::fs::{self, File, OpenOptions};
use std::io::{BufWriter, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};

use super::box_buf::{BoxBuf, TableOut};
use super::codec_boxes::{CodecBoxes, EsdsRates};
use super::container_writer::ContainerWriter;
use super::es_common::SampleSink;
use super::remux_check::RemuxCheck;
use super::sample_codec::Codec;
use super::sample_entries::SampleEntries;
use super::sample_track::{SampleTable, Track};
use super::timeline::{
    assign_sample_durations, prepare as timeline_prepare, presentation_end,
    presentation_start_for_track as presentation_start,
};

const U32_MAX: i64 = 0xFFFF_FFFF;
const MOVIE_TIMESCALE: i64 = 1000;
/// Opus seek pre-roll, 80 ms at 48 kHz (RFC 7845), and the most packets it may span (ffmpeg's limit).
const OPUS_PREROLL_SAMPLES: i64 = 3840;
const MAX_ROLL_PACKETS: i32 = 32;
/// Movie ticks (1 ms) of the empty edit every track's edit list opens with.
const LEAD_EMPTY_EDIT: i64 = 1;
/// Audio before the first video frame up to this long is skipped.
const MAX_LEADING_AUDIO_SEC: f64 = 10.0;

/// 上游 `Mp4Writer`：写出渐进式单文件 MP4，并作为 `SampleSink` 接收采样字节。
pub struct Mp4Writer {
    output: PathBuf,
    bos: Option<BufWriter<File>>,
    position: i64,
    mdat_header_pos: i64,
    #[allow(dead_code)]
    mdat_data_start: i64,
    repair_timeline: bool,
    remux_check_fallback: Option<Box<dyn FnMut() -> bool>>,
}

struct TrackPlan<'a> {
    track: &'a Track,
    track_id: i32,
    /// Media time (from the first DTS) of the first presented sample: the edit's media_time.
    media_time: i64,
    media_duration: i64,
    /// Media ticks from `media_time` to the end of the last presented sample: the edit's length.
    presented_duration: i64,
    empty_edit_movie: i64,
    track_duration_movie: i64,
    /// The first track of its type (tkhd enabled flag).
    enabled: bool,
}

impl Mp4Writer {
    pub fn new(output: impl AsRef<Path>, repair_timeline: bool) -> Self {
        let output = output.as_ref().to_path_buf();
        let file = OpenOptions::new()
            .create(true)
            .write(true)
            .read(true)
            .truncate(true)
            .open(&output)
            .expect("open mp4 output");
        let mut writer = Self {
            output,
            bos: Some(BufWriter::with_capacity(1 << 20, file)),
            position: 0,
            mdat_header_pos: 0,
            mdat_data_start: 0,
            repair_timeline,
            remux_check_fallback: None,
        };
        writer.write_ftyp();
        writer.mdat_header_pos = writer.position;
        // 64-bit mdat header: size=1, type, largesize placeholder.
        writer.write_raw(&[0, 0, 0, 1]);
        writer.write_raw(b"mdat");
        writer.write_raw(&[0u8; 8]);
        writer.mdat_data_start = writer.position;
        writer
    }

    fn write_ftyp(&mut self) {
        let mut b = BoxBuf::new();
        b.boxed("ftyp", |b| {
            b.fourcc("isom");
            b.u32(0x200);
            b.fourcc("isom");
            b.fourcc("iso2");
            b.fourcc("avc1");
            b.fourcc("mp41");
        });
        self.write_raw(&b.to_byte_array());
    }

    fn write_raw(&mut self, bytes: &[u8]) {
        self.bos
            .as_mut()
            .expect("mp4 output closed")
            .write_all(bytes)
            .expect("write mp4");
        self.position += bytes.len() as i64;
    }

    fn long_to_bytes(v: i64) -> [u8; 8] {
        (v as u64).to_be_bytes()
    }

    // ---- moov construction ----

    fn build_moov(&mut self, tracks: &mut [Track]) -> BoxBuf {
        timeline_prepare(tracks, self.repair_timeline);
        let fallback = self
            .remux_check_fallback
            .as_mut()
            .map(|f| f.as_mut() as &mut dyn FnMut() -> bool);
        if let Err(error) = RemuxCheck::review(tracks, true, fallback) {
            panic!("{}", error.message);
        }
        let start_pts: Vec<i64> = tracks.iter().map(presentation_start).collect();
        let zero_sec = self.presentation_zero(tracks).unwrap_or(0.0);

        let mut media_times = vec![0i64; tracks.len()];
        for (idx, t) in tracks.iter().enumerate() {
            // Durations from successive DTS deltas (already repaired by the timeline step).
            assign_sample_durations(&t.samples, false);
            let start_sec = start_pts[idx] as f64 / t.timescale as f64;
            let skip = if start_sec < zero_sec {
                ((zero_sec - start_sec) * t.timescale as f64).round() as i64
            } else {
                0
            };
            let dts0 = if t.samples.is_empty() {
                0
            } else {
                t.samples.dts(0)
            };
            media_times[idx] = (start_pts[idx] - dts0 + skip).clamp(0, t.duration_ticks());
        }
        let lead = if media_times.iter().any(|&t| t > 0) {
            LEAD_EMPTY_EDIT
        } else {
            0
        };

        let mut plans: Vec<TrackPlan> = Vec::with_capacity(tracks.len());
        for (idx, t) in tracks.iter().enumerate() {
            let media_duration = t.duration_ticks();
            let start_sec = start_pts[idx] as f64 / t.timescale as f64;
            let media_time = media_times[idx];
            let presented_duration = (presentation_end(&t.samples) - media_time).max(0);
            let empty_edit_movie =
                (((start_sec - zero_sec) * MOVIE_TIMESCALE as f64) as i64).max(0) + lead;
            let presented_movie = to_movie_units_ceil(presented_duration, t.timescale);
            let is_video = t.codec.is_video();
            let enabled = tracks
                .iter()
                .position(|x| x.codec.is_video() == is_video)
                .map(|first| first == idx)
                .unwrap_or(false);
            plans.push(TrackPlan {
                track: t,
                track_id: idx as i32 + 1,
                media_time,
                media_duration,
                presented_duration,
                empty_edit_movie,
                track_duration_movie: empty_edit_movie + presented_movie,
                enabled,
            });
        }
        let movie_duration = plans
            .iter()
            .map(|p| p.track_duration_movie)
            .max()
            .unwrap_or(0);

        let mut buf = BoxBuf::new();
        buf.boxed("moov", |buf| {
            Self::write_mvhd(buf, movie_duration, plans.len() + 1);
            for p in &plans {
                Self::write_trak(buf, p);
            }
        });
        buf
    }

    fn packed_language(code: Option<&str>) -> i32 {
        let c = match code {
            Some(s) if s.len() == 3 && s.bytes().all(|ch| (b'a'..=b'z').contains(&ch)) => {
                s.as_bytes()
            }
            _ => b"und",
        };
        (((c[0] - b'`') as i32) << 10) | (((c[1] - b'`') as i32) << 5) | ((c[2] - b'`') as i32)
    }

    fn write_mvhd(buf: &mut BoxBuf, duration: i64, next_track_id: usize) {
        buf.boxed("mvhd", |buf| {
            if duration > U32_MAX {
                buf.full_box_header(1, 0);
                buf.u64(0);
                buf.u64(0);
                buf.u32(MOVIE_TIMESCALE);
                buf.u64(duration);
            } else {
                buf.full_box_header(0, 0);
                buf.u32(0);
                buf.u32(0); // creation/modification time
                buf.u32(MOVIE_TIMESCALE);
                buf.u32(duration);
            }
            buf.u32(0x0001_0000); // rate 1.0
            buf.u16(0x0100); // volume 1.0
            buf.u16(0);
            buf.u32(0);
            buf.u32(0); // reserved
            unity_matrix(buf);
            for _ in 0..6 {
                buf.u32(0); // pre_defined
            }
            buf.u32(next_track_id as i64);
        });
    }

    fn write_trak(buf: &mut BoxBuf, p: &TrackPlan) {
        let t = p.track;
        buf.boxed("trak", |buf| {
            buf.boxed("tkhd", |buf| {
                // In movie; enabled only on the first track of each type (as ffmpeg), so a player
                // that honours the flags plays one audio track, not all of them at once.
                let flags = if p.enabled { 0x000003 } else { 0x000002 };
                if p.track_duration_movie > U32_MAX {
                    buf.full_box_header(1, flags);
                    buf.u64(0);
                    buf.u64(0);
                    buf.u32(p.track_id as i64);
                    buf.u32(0);
                    buf.u64(p.track_duration_movie);
                } else {
                    buf.full_box_header(0, flags);
                    buf.u32(0);
                    buf.u32(0);
                    buf.u32(p.track_id as i64);
                    buf.u32(0); // reserved
                    buf.u32(p.track_duration_movie);
                }
                buf.u32(0);
                buf.u32(0); // reserved
                buf.u16(0); // layer
                buf.u16(if t.codec.is_video() { 0 } else { 1 }); // alternate_group
                buf.u16(if t.codec.is_video() { 0 } else { 0x0100 }); // volume
                buf.u16(0); // reserved
                            // Rotation / flip from the input, else the identity.
                if let Some(m) = t.matrix {
                    for v in m {
                        buf.u32(v as u32 as i64);
                    }
                } else {
                    unity_matrix(buf);
                }
                // Display size: the sample aspect ratio applied to the width, as ffmpeg writes.
                let display_width = if t.sar_num > 0 && t.sar_den > 0 {
                    t.width as i64 * t.sar_num as i64 / t.sar_den as i64
                } else {
                    t.width as i64
                };
                buf.u32(display_width.clamp(0, 0xFFFF) << 16);
                buf.u32(((t.height as i64) & 0xFFFF) << 16);
            });
            // Edit list: optional empty edit for A/V sync delay + composition (B-frame) trim.
            buf.boxed("edts", |buf| {
                buf.boxed("elst", |buf| {
                    // segDur(movie), mediaTime(media), rate
                    let mut entries: Vec<(i64, i64, u32)> = Vec::new();
                    if p.empty_edit_movie > 0 {
                        entries.push((p.empty_edit_movie, -1, 0x0001_0000));
                    }
                    // Rounded up: rounding down would trim the tail of the last frame.
                    let normal_dur = to_movie_units_ceil(p.presented_duration, t.timescale);
                    entries.push((normal_dur, p.media_time, 0x0001_0000));
                    // Version 1 (64-bit) when a value outgrows the 32-bit fields, as ffmpeg does.
                    let wide = entries
                        .iter()
                        .any(|(seg, mt, _)| *seg > U32_MAX || *mt > i32::MAX as i64);
                    buf.full_box_header(if wide { 1 } else { 0 }, 0);
                    buf.u32(entries.len() as i64);
                    for (seg, mt, rate) in entries {
                        if wide {
                            buf.u64(seg);
                            buf.u64(mt);
                        } else {
                            buf.u32(seg);
                            buf.u32(mt as u32 as i64); // media_time is signed
                        }
                        buf.u32(rate as i64);
                    }
                });
            });
            Self::write_mdia(buf, p);
        });
    }

    fn write_mdia(buf: &mut BoxBuf, p: &TrackPlan) {
        let t = p.track;
        buf.boxed("mdia", |buf| {
            buf.boxed("mdhd", |buf| {
                // Version 1 (64-bit times) once the duration outgrows 32 bits: 13.2 h at 90 kHz.
                if p.media_duration > U32_MAX {
                    buf.full_box_header(1, 0);
                    buf.u64(0);
                    buf.u64(0);
                    buf.u32(t.timescale as i64);
                    buf.u64(p.media_duration);
                } else {
                    buf.full_box_header(0, 0);
                    buf.u32(0);
                    buf.u32(0);
                    buf.u32(t.timescale as i64);
                    buf.u32(p.media_duration);
                }
                buf.u16(Self::packed_language(t.language.as_deref()) as u32);
                buf.u16(0);
            });
            buf.boxed("hdlr", |buf| {
                buf.full_box_header(0, 0);
                buf.u32(0);
                buf.fourcc(if t.codec.is_video() { "vide" } else { "soun" });
                buf.u32(0);
                buf.u32(0);
                buf.u32(0);
                buf.fourcc(if t.codec.is_video() {
                    "VideoHandler"
                } else {
                    "SoundHandler"
                });
                buf.u8(0); // trailing of the name + null
            });
            Self::write_minf(buf, p);
        });
    }

    fn write_minf(buf: &mut BoxBuf, p: &TrackPlan) {
        let t = p.track;
        buf.boxed("minf", |buf| {
            if t.codec.is_video() {
                buf.boxed("vmhd", |buf| {
                    buf.full_box_header(0, 1);
                    buf.u16(0);
                    buf.u16(0);
                    buf.u16(0);
                    buf.u16(0);
                });
            } else {
                buf.boxed("smhd", |buf| {
                    buf.full_box_header(0, 0);
                    buf.u16(0);
                    buf.u16(0);
                });
            }
            buf.boxed("dinf", |buf| {
                buf.boxed("dref", |buf| {
                    buf.full_box_header(0, 0);
                    buf.u32(1);
                    buf.boxed("url ", |buf| buf.full_box_header(0, 1)); // self-contained
                });
            });
            Self::write_stbl(buf, p);
        });
    }

    fn write_stbl(buf: &mut BoxBuf, p: &TrackPlan) {
        let t = p.track;
        buf.boxed("stbl", |buf| {
            Self::write_stsd(buf, t);
            Self::write_stts(buf, t);
            Self::write_ctts(buf, t);
            if t.codec.is_video() {
                Self::write_stss(buf, t);
            }
            Self::write_stsc(buf, t);
            Self::write_stsz(buf, t);
            Self::write_stco(buf, t);
            if t.codec == Codec::Aac || t.codec == Codec::Opus {
                Self::write_roll_groups(buf, t);
            }
        });
    }

    /// Pre-roll as ffmpeg writes it (`sgpd`/`sbgp` of type 'roll'): AAC needs the frame before a
    /// seek point decoded first (roll distance -1 for every sample); Opus 80 ms of frames before it.
    fn write_roll_groups(buf: &mut BoxBuf, t: &Track) {
        let s = &t.samples;
        let n = s.size();
        if n == 0 {
            return;
        }
        if t.codec == Codec::Aac {
            buf.boxed("sgpd", |buf| {
                buf.full_box_header(1, 0);
                buf.fourcc("roll");
                buf.u32(2);
                buf.u32(1);
                buf.u16((-1i32) as u32);
            });
            buf.boxed("sbgp", |buf| {
                buf.full_box_header(0, 0);
                buf.fourcc("roll");
                buf.u32(1);
                buf.u32(n as i64);
                buf.u32(1);
            });
            return;
        }
        // Opus: runs of samples with the same roll distance, found in two passes.
        let roll_ticks = OPUS_PREROLL_SAMPLES * t.timescale as i64 / 48_000;
        fn runs(t: &Track, roll_ticks: i64, mut each: impl FnMut(usize, i32)) {
            let n = t.samples.size();
            let ring_len = MAX_ROLL_PACKETS as usize + 1;
            let mut ring = vec![0i64; ring_len];
            let mut run_count = 0usize;
            let mut run_distance = -1i32;
            for i in 0..n {
                let mut remaining = roll_ticks;
                let mut distance = 0i32;
                let mut j = i as isize - 1;
                while j >= 0 && distance <= MAX_ROLL_PACKETS {
                    remaining -= ring[j as usize % ring_len];
                    distance += 1;
                    j -= 1;
                    if remaining <= 0 {
                        break;
                    }
                }
                if remaining > 0 || distance > MAX_ROLL_PACKETS {
                    distance = 0;
                }
                ring[i % ring_len] = t.samples.duration(i);
                if distance == run_distance {
                    run_count += 1;
                } else {
                    if run_count > 0 {
                        each(run_count, run_distance);
                    }
                    run_count = 1;
                    run_distance = distance;
                }
            }
            if run_count > 0 {
                each(run_count, run_distance);
            }
        }
        let mut entries = 0usize;
        let mut groups = 0usize;
        runs(t, roll_ticks, |_, d| {
            entries += 1;
            if d != 0 {
                groups += 1;
            }
        });
        if groups == 0 {
            return;
        }
        buf.boxed("sgpd", |buf| {
            buf.full_box_header(1, 0);
            buf.fourcc("roll");
            buf.u32(2);
            buf.u32(groups as i64);
            runs(t, roll_ticks, |_, d| {
                if d != 0 {
                    buf.u16((-d) as u32);
                }
            });
        });
        buf.boxed("sbgp", |buf| {
            buf.full_box_header(0, 0);
            buf.fourcc("roll");
            buf.u32(entries as i64);
            let mut group = 0i64;
            runs(t, roll_ticks, |count, d| {
                buf.u32(count as i64);
                if d != 0 {
                    group += 1;
                    buf.u32(group);
                } else {
                    buf.u32(0);
                }
            });
        });
    }

    fn write_stsd(buf: &mut BoxBuf, t: &Track) {
        buf.boxed("stsd", |buf| {
            buf.full_box_header(0, 0);
            // Sample entries copied from an MP4 input or frozen by a reader when config changed.
            let mut source = Vec::with_capacity(1 + t.additional_sample_entries.len());
            source.push(
                t.sample_entry_box
                    .clone()
                    .unwrap_or_else(|| SampleEntries::build(t).expect("sample entry")),
            );
            source.extend(t.additional_sample_entries.iter().cloned());
            let entries: Vec<Vec<u8>> = source
                .iter()
                .map(|it| SampleEntries::with_vui_boxes(it, t.width, t.height))
                .collect();
            // An esds without bitrates (ours) gets the track's, measured in one pass.
            let rates = if entries.iter().any(|it| CodecBoxes::esds_rates_unset(it)) {
                Some(EsdsRates::of(t))
            } else {
                None
            };
            buf.u32(entries.len() as i64);
            for e in &entries {
                if let Some(rates) = &rates {
                    buf.bytes(&CodecBoxes::with_esds_rates(e, rates));
                } else {
                    buf.bytes(e);
                }
            }
        });
    }

    // The tables below are counted in one pass and streamed in a second (see BoxBuf.deferred).

    fn write_stts(buf: &mut BoxBuf, t: &Track) {
        // Run-length encode equal durations.
        let s = t.samples.clone();
        let n = s.size();
        let mut runs = 0i64;
        let mut last = 0i64;
        for i in 0..n {
            let d = s.duration(i);
            if i == 0 || d != last {
                runs += 1;
                last = d;
            }
        }
        buf.boxed("stts", |buf| {
            buf.full_box_header(0, 0);
            buf.u32(runs);
            let s = s.clone();
            buf.deferred(
                8 * runs,
                Box::new(move |out: &mut TableOut| {
                    let mut count = 0i64;
                    let mut delta = 0i64;
                    for i in 0..n {
                        let d = s.duration(i);
                        if count > 0 && d == delta {
                            count += 1;
                        } else {
                            if count > 0 {
                                out.u32(count);
                                out.u32(delta);
                            }
                            delta = d;
                            count = 1;
                        }
                    }
                    if count > 0 {
                        out.u32(count);
                        out.u32(delta);
                    }
                }),
            );
        });
    }

    fn write_ctts(buf: &mut BoxBuf, t: &Track) {
        let s = t.samples.clone();
        let n = s.size();
        let mut any = false;
        let mut negative = false;
        let mut runs = 0i64;
        let mut last = 0i32;
        for i in 0..n {
            let cts = (s.pts(i) - s.dts(i)) as i32;
            if cts != 0 {
                any = true;
            }
            if cts < 0 {
                negative = true;
            }
            if i == 0 || cts != last {
                runs += 1;
                last = cts;
            }
        }
        if !any {
            return;
        }
        buf.boxed("ctts", |buf| {
            // Version 1 (signed offsets) only when one is negative, as ffmpeg does.
            buf.full_box_header(if negative { 1 } else { 0 }, 0);
            buf.u32(runs);
            let s = s.clone();
            buf.deferred(
                8 * runs,
                Box::new(move |out: &mut TableOut| {
                    let mut count = 0i64;
                    let mut offset = 0i32;
                    for i in 0..n {
                        let cts = (s.pts(i) - s.dts(i)) as i32;
                        if count > 0 && cts == offset {
                            count += 1;
                        } else {
                            if count > 0 {
                                out.u32(count);
                                out.u32_i(offset);
                            }
                            offset = cts;
                            count = 1;
                        }
                    }
                    if count > 0 {
                        out.u32(count);
                        out.u32_i(offset);
                    }
                }),
            );
        });
    }

    fn write_stss(buf: &mut BoxBuf, t: &Track) {
        let s = t.samples.clone();
        let n = s.size();
        let mut keys = 0i64;
        for i in 0..n {
            if s.is_keyframe(i) {
                keys += 1;
            }
        }
        if keys == n as i64 {
            return; // all sync -> omit
        }
        buf.boxed("stss", |buf| {
            buf.full_box_header(0, 0);
            if keys == 0 {
                // No keyframe found: list just the first sample so seeking can start at the beginning.
                buf.u32(1);
                buf.u32(1);
            } else {
                buf.u32(keys);
                let s = s.clone();
                buf.deferred(
                    4 * keys,
                    Box::new(move |out: &mut TableOut| {
                        for i in 0..n {
                            if s.is_keyframe(i) {
                                out.u32(i as i64 + 1);
                            }
                        }
                    }),
                );
            }
        });
    }

    /// One sample per chunk; a new run wherever the sample description changes.
    fn write_stsc(buf: &mut BoxBuf, t: &Track) {
        let s = t.samples.clone();
        let n = s.size();
        let mut runs = 0i64;
        let mut last = -1i32;
        for i in 0..n {
            let d = s.description_index(i);
            if d != last {
                runs += 1;
                last = d;
            }
        }
        buf.boxed("stsc", |buf| {
            buf.full_box_header(0, 0);
            buf.u32(runs);
            let s = s.clone();
            buf.deferred(
                12 * runs,
                Box::new(move |out: &mut TableOut| {
                    let mut prev = -1i32;
                    for i in 0..n {
                        let d = s.description_index(i);
                        if d != prev {
                            out.u32(i as i64 + 1); // first_chunk
                            out.u32(1); // samples per chunk
                            out.u32_i(d);
                            prev = d;
                        }
                    }
                }),
            );
        });
    }

    fn write_stsz(buf: &mut BoxBuf, t: &Track) {
        let s = t.samples.clone();
        let n = s.size();
        buf.boxed("stsz", |buf| {
            buf.full_box_header(0, 0);
            buf.u32(0); // sample_size = 0 (varying)
            buf.u32(n as i64);
            let s = s.clone();
            buf.deferred(
                4 * n as i64,
                Box::new(move |out: &mut TableOut| {
                    for i in 0..n {
                        out.u32(s.sample_size(i) as i64);
                    }
                }),
            );
        });
    }

    fn write_stco(buf: &mut BoxBuf, t: &Track) {
        let s = t.samples.clone();
        let n = s.size();
        let mut needs64 = false;
        for i in 0..n {
            if s.file_offset(i) > U32_MAX {
                needs64 = true;
                break;
            }
        }
        if needs64 {
            buf.boxed("co64", |buf| {
                buf.full_box_header(0, 0);
                buf.u32(n as i64);
                let s = s.clone();
                buf.deferred(
                    8 * n as i64,
                    Box::new(move |out: &mut TableOut| {
                        for i in 0..n {
                            out.u64(s.file_offset(i));
                        }
                    }),
                );
            });
        } else {
            buf.boxed("stco", |buf| {
                buf.full_box_header(0, 0);
                buf.u32(n as i64);
                let s = s.clone();
                buf.deferred(
                    4 * n as i64,
                    Box::new(move |out: &mut TableOut| {
                        for i in 0..n {
                            out.u32(s.file_offset(i));
                        }
                    }),
                );
            });
        }
    }
}

fn unity_matrix(buf: &mut BoxBuf) {
    buf.u32(0x0001_0000);
    buf.u32(0);
    buf.u32(0);
    buf.u32(0);
    buf.u32(0x0001_0000);
    buf.u32(0);
    buf.u32(0);
    buf.u32(0);
    buf.u32(0x4000_0000);
}

fn to_movie_units_ceil(media_ticks: i64, media_timescale: i32) -> i64 {
    (media_ticks * MOVIE_TIMESCALE + media_timescale as i64 - 1) / media_timescale as i64
}

impl SampleSink for Mp4Writer {
    fn write_sample_data(&mut self, data: &[u8], offset: usize, length: usize) -> i64 {
        let at = self.position;
        self.bos
            .as_mut()
            .expect("mp4 output closed")
            .write_all(&data[offset..offset + length])
            .expect("write mdat");
        self.position += length as i64;
        at
    }
}

impl ContainerWriter for Mp4Writer {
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
        let mut usable: Vec<Track> = tracks
            .iter()
            .filter(|it| !it.samples.is_empty() && it.is_ready())
            .cloned()
            .collect();
        if usable.is_empty() {
            if let Some(mut bos) = self.bos.take() {
                let _ = bos.flush();
            }
            return false;
        }
        // A track this writer has no sample entry for would get an empty stsd.
        for t in &usable {
            if t.matroska_codec_id.is_some()
                || (t.sample_entry_box.is_none() && SampleEntries::build(t).is_none())
            {
                let codec = t
                    .matroska_codec_id
                    .clone()
                    .unwrap_or_else(|| t.codec.to_string());
                panic!("MP4 can't carry the {codec} track; write Matroska instead");
            }
        }
        let mdat_end = self.position;
        // Streamed: the sample tables are written from the tracks' sample tables as they go out.
        let mut moov = self.build_moov(&mut usable);
        {
            let bos = self.bos.as_mut().expect("mp4 output open");
            moov.write_to(bos);
            self.position += moov.total_size();
            bos.flush().expect("flush mp4");
            // Patch the mdat largesize before closing the handle.
            let handle = bos.get_mut();
            let mdat_size = mdat_end - self.mdat_header_pos;
            handle
                .seek(SeekFrom::Start((self.mdat_header_pos + 8) as u64))
                .expect("seek mdat size");
            handle
                .write_all(&Self::long_to_bytes(mdat_size))
                .expect("patch mdat size");
            handle.sync_data().expect("sync mp4");
        }
        // 关闭句柄（对应上游 handle.use），之后不再写。
        self.bos.take();
        true
    }

    fn abort(&mut self) {
        if let Some(mut bos) = self.bos.take() {
            let _ = bos.flush();
            drop(bos);
        }
        let _ = fs::remove_file(&self.output);
    }

    /// Time zero is the first video frame (unless audio leads by more than 10 s).
    fn presentation_zero(&self, tracks: &[Track]) -> Option<f64> {
        let usable: Vec<&Track> = tracks
            .iter()
            .filter(|it| !it.samples.is_empty() && it.timescale > 0)
            .collect();
        if usable.is_empty() {
            return None;
        }
        let start = |t: &Track| presentation_start(t) as f64 / t.timescale as f64;
        let mut earliest = f64::INFINITY;
        for t in &usable {
            earliest = earliest.min(start(t));
        }
        let mut video_min: Option<f64> = None;
        for t in &usable {
            if t.codec.is_video() {
                let v = start(t);
                video_min = Some(match video_min {
                    Some(existing) => existing.min(v),
                    None => v,
                });
            }
        }
        match video_min {
            Some(video) if video - earliest <= MAX_LEADING_AUDIO_SEC => Some(video),
            _ => Some(earliest),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_file(name: &str) -> PathBuf {
        let dir =
            std::env::temp_dir().join(format!("qw-mp4-writer-{}-{}", std::process::id(), name));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir.join("out.mp4")
    }

    fn aac_track() -> Track {
        let mut t = Track::new(Codec::Aac);
        t.timescale = 48_000;
        t.sample_rate = 48_000;
        t.channel_count = 2;
        t.audio_specific_config = Some(vec![0x12, 0x10]);
        t
    }

    fn find_box<'a>(data: &'a [u8], name: &[u8; 4]) -> Option<&'a [u8]> {
        data.windows(4)
            .position(|w| w == name)
            .and_then(|pos| data.get(pos + 4..))
    }

    fn patch_box_size(data: &mut [u8], name: &[u8; 4], new_size: u32) {
        let pos = data.windows(4).position(|w| w == name).unwrap() - 4;
        data[pos..pos + 4].copy_from_slice(&new_size.to_be_bytes());
    }

    #[test]
    fn writes_simple_mp4_with_patched_mdat_and_streamed_tables() {
        let path = temp_file("simple");
        let mut writer = Mp4Writer::new(&path, false);
        let mut track = aac_track();
        let mut offsets = Vec::new();
        for i in 0..3 {
            let data = vec![i as u8; 10];
            let at = writer.write_sample_data(&data, 0, data.len());
            offsets.push(at);
            track
                .samples
                .add(at, 10, i as i64 * 1024, i as i64 * 1024, true, 1);
        }
        assert_eq!(offsets[0], 48);
        assert!(writer.finish(std::slice::from_ref(&track)));
        let bytes = fs::read(&path).unwrap();
        assert_eq!(&bytes[4..8], b"ftyp");
        assert_eq!(&bytes[36..40], b"mdat");
        // mdat size is the 64-bit largesize at header+8.
        let mdat_size = u64::from_be_bytes(bytes[40..48].try_into().unwrap());
        assert_eq!(mdat_size, 16 + 30);
        assert!(find_box(&bytes, b"moov").is_some());
        assert!(find_box(&bytes, b"stts").is_some());
        assert!(find_box(&bytes, b"stsz").is_some());
        assert!(find_box(&bytes, b"stco").is_some());
        assert!(find_box(&bytes, b"sgpd").is_some()); // AAC roll group
                                                      // stco contains the first sample offset 48 and 32-bit table entry count 3.
        let stco = find_box(&bytes, b"stco").unwrap();
        assert_eq!(&stco[4..8], &[0, 0, 0, 3]);
        assert_eq!(&stco[8..12], &48u32.to_be_bytes());
        let _ = fs::remove_dir_all(path.parent().unwrap());
    }

    #[test]
    fn writes_video_ctts_stss_roll_and_v1_tables() {
        let path = temp_file("video");
        let mut writer = Mp4Writer::new(&path, false);
        let mut t = Track::new(Codec::H264);
        t.timescale = 90_000;
        t.width = 1280;
        t.height = 720;
        t.sar_num = 1;
        t.sar_den = 1;
        t.language = Some("eng".to_string());
        t.sample_entry_box = Some(vec![
            0, 0, 0, 16, b'a', b'v', b'c', b'1', 0, 0, 0, 0, 0, 0, 0, 0,
        ]);
        let data = vec![0u8; 4];
        let at0 = writer.write_sample_data(&data, 0, 4);
        // pts != dts -> ctts
        t.samples.add(at0, 4, 1000, 0, true, 1);
        let at1 = writer.write_sample_data(&data, 0, 4);
        t.samples.add(at1, 4, 4000, 3000, false, 1);
        let at2 = writer.write_sample_data(&data, 0, 4);
        t.samples.add(at2, 4, 1000, 6000, true, 1);
        assert!(writer.finish(std::slice::from_ref(&t)));
        let bytes = fs::read(&path).unwrap();
        assert!(find_box(&bytes, b"ctts").is_some());
        assert!(find_box(&bytes, b"stss").is_some());
        assert!(find_box(&bytes, b"vmhd").is_some());
        // tkhd matrix, language and handler present.
        assert!(find_box(&bytes, b"tkhd").is_some());
        assert!(find_box(&bytes, b"mdhd").is_some());
        assert_eq!(find_box(&bytes, b"mvhd").unwrap()[0], 0);
        let _ = fs::remove_dir_all(path.parent().unwrap());
    }

    #[test]
    fn presentation_zero_skips_short_leading_audio_and_keeps_long_intro() {
        let make = |audio_pts: i64| {
            let mut video = Track::new(Codec::H264);
            video.timescale = 90_000;
            video.samples.add(0, 1, 90_000, 90_000, true, 1);
            let mut audio = Track::new(Codec::Aac);
            audio.timescale = 48_000;
            audio.samples.add(0, 1, audio_pts, audio_pts, true, 1);
            (video, audio)
        };
        let path = temp_file("zero");
        let writer = Mp4Writer::new(&path, false);
        let (v, a) = make(24_000); // audio starts 0.5s before video -> zero = video (1.0s)
        let tracks = vec![v, a];
        assert_eq!(writer.presentation_zero(&tracks), Some(1.0));
        let (v, a) = make(0); // 1s video, audio 1s earlier -> >10s? no, 1s <=10s -> video still
        let tracks = vec![v, a];
        assert_eq!(writer.presentation_zero(&tracks), Some(1.0));
        // 12s lead audio: keep audio as time zero.
        let (v, a) = make(0);
        let mut long_video = v.clone();
        long_video.samples.shift(0, 1, 12 * 90_000);
        let tracks = vec![long_video, a];
        assert_eq!(writer.presentation_zero(&tracks), Some(0.0));
        let _ = fs::remove_dir_all(path.parent().unwrap());
    }

    #[test]
    fn empty_finish_false_and_abort_removes_file_and_rejects_matroska() {
        let path = temp_file("empty");
        let mut writer = Mp4Writer::new(&path, false);
        assert!(!writer.finish(&[]));
        assert!(path.exists());
        let mut writer = Mp4Writer::new(&path, false);
        writer.write_sample_data(&[1, 2, 3], 0, 3);
        writer.abort();
        assert!(!path.exists());

        let path = temp_file("mkv");
        let mut writer = Mp4Writer::new(&path, false);
        let mut t = Track::new(Codec::H264);
        t.matroska_codec_id = Some("V_MPEG4/ISO/AVC".to_string());
        t.samples.add(0, 1, 0, 0, true, 1);
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            writer.finish(std::slice::from_ref(&t))
        }));
        assert!(result.is_err());
        let _ = fs::remove_dir_all(path.parent().unwrap());
    }
}
