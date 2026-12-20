//! 逐行移植自 XDM `media/muxer/transmux/es/MpegAudioReader.kt`：
//! MPEG-1/2/2.5 音频（Layer I/II/III）读取器——按帧头切帧，每帧一个采样（Layer I 384 采样，
//! Layer II 与 MPEG-1 Layer III 1152，MPEG-2/2.5 Layer III 576）；帧原样复制；跨 PES 半帧
//! 结转；首个同步头被接受后锁定其 version/layer/采样率，配置变化另开 sample entry。
//!
//! 上游：XDM https://github.com/subhra74/xdm
//! Copyright 2026 Subhra Das Gupta
//! SPDX-License-Identifier: GPL-3.0-or-later WITH AdditionRef-XDM-Android-Official-Store-Builds
//! 本项目按 AGPL-3.0-or-later 兼容方式并入，保留上游版权与许可声明。

use super::es_common::{ByteArrayBuilder, ElementaryStreamReader, FrameClock, SampleSink};
use super::sample_codec::Codec;
use super::sample_entries::SampleEntries;
use super::sample_track::Track;

/// Sync, version, layer and sample-rate bits：整条流恒定。
const HEADER_MASK: u32 = 0xFFFE_0C00;
/// 大于任何合法最大帧（MPEG-2 Layer II, 160 kbps @ 8 kHz = 2881 字节）。
const MAX_CARRY: usize = 4096;

const BITRATE_V1_L1: [u32; 15] = [
    0, 32, 64, 96, 128, 160, 192, 224, 256, 288, 320, 352, 384, 416, 448,
];
const BITRATE_V1_L2: [u32; 15] = [
    0, 32, 48, 56, 64, 80, 96, 112, 128, 160, 192, 224, 256, 320, 384,
];
const BITRATE_V1_L3: [u32; 15] = [
    0, 32, 40, 48, 56, 64, 80, 96, 112, 128, 160, 192, 224, 256, 320,
];
const BITRATE_V2_L1: [u32; 15] = [
    0, 32, 48, 56, 64, 80, 96, 112, 128, 144, 160, 176, 192, 224, 256,
];
const BITRATE_V2_L23: [u32; 15] = [0, 8, 16, 24, 32, 40, 48, 56, 64, 80, 96, 112, 128, 144, 160];
const SAMPLE_RATES_V1: [i32; 3] = [44100, 48000, 32000];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct MpegAudioFrame {
    pub size: usize,
    pub samples: i32,
    pub sample_rate: i32,
    pub channels: i32,
    pub layer: i32,
}

/// 解析 32 位 MPEG 音频帧头；无效返回 None。
pub fn parse_mpeg_audio_header(h: u32) -> Option<MpegAudioFrame> {
    if (h & 0xFFE0_0000) != 0xFFE0_0000 {
        return None;
    }
    let version = (h >> 19) & 3; // 0 = MPEG-2.5, 1 = reserved, 2 = MPEG-2, 3 = MPEG-1
    let layer_bits = (h >> 17) & 3; // 1 = III, 2 = II, 3 = I, 0 = reserved
    let bitrate_index = ((h >> 12) & 0xF) as usize;
    let sample_rate_index = ((h >> 10) & 3) as usize;
    let padding = (h >> 9) & 1;
    let channel_mode = (h >> 6) & 3;
    let emphasis = h & 3;
    // Free-format（bitrate index 0）没有可计算的帧长，不支持。
    if version == 1
        || layer_bits == 0
        || bitrate_index == 0
        || bitrate_index == 15
        || sample_rate_index == 3
        || emphasis == 2
    {
        return None;
    }
    let mpeg1 = version == 3;
    let layer = 4 - layer_bits as i32;
    let sample_rate = SAMPLE_RATES_V1[sample_rate_index]
        / (if mpeg1 {
            1
        } else if version == 2 {
            2
        } else {
            4
        });
    let kbps = if mpeg1 && layer == 1 {
        BITRATE_V1_L1[bitrate_index]
    } else if mpeg1 && layer == 2 {
        BITRATE_V1_L2[bitrate_index]
    } else if mpeg1 {
        BITRATE_V1_L3[bitrate_index]
    } else if layer == 1 {
        BITRATE_V2_L1[bitrate_index]
    } else {
        BITRATE_V2_L23[bitrate_index]
    };
    let bitrate = kbps * 1000;
    let (size, samples) = if layer == 1 {
        ((12 * bitrate / sample_rate as u32 + padding) * 4, 384)
    } else if layer == 2 || mpeg1 {
        (144 * bitrate / sample_rate as u32 + padding, 1152)
    } else {
        (72 * bitrate / sample_rate as u32 + padding, 576)
    };
    if size < 4 {
        return None;
    }
    Some(MpegAudioFrame {
        size: size as usize,
        samples: samples as i32,
        sample_rate,
        channels: if channel_mode == 3 { 1 } else { 2 },
        layer,
    })
}

/// 上游 `MpegAudioReader`。
pub struct MpegAudioReader {
    sink: Box<dyn SampleSink>,
    track: Track,
    /// 正在读取帧的 `header & HEADER_MASK`；首个被接受前为 0。
    locked_header: u32,
    clock: FrameClock,
    /// 当前帧的采样率（轨道时间刻度保持首个的）。
    rate: i32,
    description_index: i32,
    pending: ByteArrayBuilder,
    pending_in_sync: bool,
    carried_pts: i64,
}

impl MpegAudioReader {
    pub fn new(sink: Box<dyn SampleSink>) -> Self {
        let track = Track::new(Codec::Mp3);
        let clock = FrameClock::new(Some(track.samples.clone()));
        Self {
            sink,
            track,
            locked_header: 0,
            clock,
            rate: 0,
            description_index: 1,
            pending: ByteArrayBuilder::new(MAX_CARRY),
            pending_in_sync: false,
            carried_pts: -1,
        }
    }

    fn read_int(b: &[u8], i: usize) -> u32 {
        ((b[i] as u32) << 24)
            | ((b[i + 1] as u32) << 16)
            | ((b[i + 2] as u32) << 8)
            | b[i + 3] as u32
    }

    /// 若 `next` 处开始匹配的帧头，或 `next` 离 `end` 太近无法判断（`strict` 时不算），则为 true。
    fn confirmed_by_next_header(
        buf: &[u8],
        next: usize,
        end: usize,
        header: u32,
        strict: bool,
    ) -> bool {
        if next + 4 > end {
            return !strict;
        }
        let next_header = Self::read_int(buf, next);
        parse_mpeg_audio_header(next_header).is_some()
            && (next_header & HEADER_MASK) == (header & HEADER_MASK)
    }

    pub fn consume(&mut self, data: &[u8], offset: usize, length: usize, pts: i64, _dts: i64) {
        let carried = self.pending.size;
        let combined: Vec<u8>;
        let buf: &[u8];
        let mut i: usize;
        let end: usize;
        if carried > 0 {
            let mut c = vec![0u8; carried + length];
            c[..carried].copy_from_slice(&self.pending.buffer[..carried]);
            c[carried..].copy_from_slice(&data[offset..offset + length]);
            i = 0;
            end = c.len();
            self.pending.reset();
            combined = c;
            buf = &combined;
        } else {
            buf = &data[..];
            i = offset;
            end = offset + length;
        }
        // 从该下标起开始的帧属于当前 PES，当前 PES 的 PTS 属于它们。
        let pes_start = i + carried;
        let mut pes_anchor = pts;
        let mut carry_anchor = self.carried_pts;
        self.carried_pts = -1;
        let mut in_sync = carried > 0 && self.pending_in_sync;

        while i + 4 <= end {
            let header = Self::read_int(buf, i);
            let Some(frame) = parse_mpeg_audio_header(header) else {
                i += 1;
                in_sync = false;
                continue;
            };
            let changed = self.locked_header != 0 && (header & HEADER_MASK) != self.locked_header;
            if i + frame.size > end {
                break; // 不完整：结转到下面
            }
            // 其它 version/layer/采样率的头只有在下一帧确认后才算配置变化（同步模式也会出现在
            // 帧数据里）。
            if changed && i + frame.size + 4 > end {
                break; // 等下一 PES 到来再确认
            }
            if changed && !Self::confirmed_by_next_header(buf, i + frame.size, end, header, true) {
                i += 1;
                in_sync = false;
                continue;
            }
            if !in_sync && !Self::confirmed_by_next_header(buf, i + frame.size, end, header, false)
            {
                i += 1;
                continue;
            }

            if self.locked_header == 0 {
                self.track.sample_rate = frame.sample_rate;
                self.track.channel_count = frame.channels;
                self.track.timescale = frame.sample_rate;
                self.track.mpeg_audio_layer = frame.layer;
            } else if changed {
                // 例如不同采样率的广告：冻结首个 entry，给这些帧自己的 entry。
                if self.track.sample_entry_box.is_none() {
                    self.track.sample_entry_box = SampleEntries::build(&self.track);
                }
                let mut next = Track::new(Codec::Mp3);
                next.sample_rate = frame.sample_rate;
                next.channel_count = frame.channels;
                next.mpeg_audio_layer = frame.layer;
                if let Some(entry) = SampleEntries::build(&next) {
                    self.description_index = self.track.description_index_for(&entry);
                }
            }
            self.locked_header = header & HEADER_MASK;
            self.rate = frame.sample_rate;
            let timescale = self.track.timescale;
            let anchor = if i < pes_start {
                carry_anchor
            } else {
                pes_anchor
            };
            if anchor >= 0 {
                self.clock.anchor(
                    anchor,
                    timescale,
                    frame.samples as i64 * timescale as i64 / self.rate as i64,
                );
                if i < pes_start {
                    carry_anchor = -1;
                } else {
                    pes_anchor = -1;
                }
            }

            let file_offset = self.sink.write_sample_data(buf, i, frame.size);
            let ts = self.clock.current();
            self.track.samples.add(
                file_offset,
                frame.size as i32,
                ts,
                ts,
                true,
                self.description_index,
            );
            self.clock.advance(frame.samples, self.rate, timescale);
            i += frame.size;
            in_sync = true;
        }
        let tail = end.saturating_sub(i);
        if (1..=MAX_CARRY).contains(&tail) {
            self.pending.write(buf, i, tail);
            self.carried_pts = if i < pes_start {
                carry_anchor
            } else {
                pes_anchor
            };
        }
        self.pending_in_sync = in_sync;
    }
}

impl ElementaryStreamReader for MpegAudioReader {
    fn track(&self) -> &Track {
        &self.track
    }
    fn track_mut(&mut self) -> &mut Track {
        &mut self.track
    }
    fn consume(&mut self, data: &[u8], offset: usize, length: usize, pts: i64, dts: i64) {
        MpegAudioReader::consume(self, data, offset, length, pts, dts);
    }
    fn finish(&mut self) {}
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;
    use std::rc::Rc;

    struct SharedSink(Rc<RefCell<Vec<u8>>>);
    impl SampleSink for SharedSink {
        fn write_sample_data(&mut self, data: &[u8], offset: usize, length: usize) -> i64 {
            let mut out = self.0.borrow_mut();
            let start = out.len() as i64;
            out.extend_from_slice(&data[offset..offset + length]);
            start
        }
    }

    fn mp3_frame(header: u32, fill: u8) -> Vec<u8> {
        let frame = parse_mpeg_audio_header(header).unwrap();
        let mut v = Vec::with_capacity(frame.size);
        v.extend_from_slice(&header.to_be_bytes());
        v.resize(frame.size, fill);
        v
    }

    #[test]
    fn parses_mpeg_audio_frame_headers() {
        // MPEG-1 Layer III 128 kbps 44.1 kHz stereo
        let h1 = 0xFFFB_9000;
        let f1 = parse_mpeg_audio_header(h1).unwrap();
        assert_eq!(
            f1,
            MpegAudioFrame {
                size: 417,
                samples: 1152,
                sample_rate: 44100,
                channels: 2,
                layer: 3
            }
        );
        // MPEG-2 Layer III 64 kbps 22.05 kHz mono
        let h2 = 0xFFF3_80C0;
        let f2 = parse_mpeg_audio_header(h2).unwrap();
        assert_eq!(f2.size, 208);
        assert_eq!(f2.samples, 576);
        assert_eq!(f2.sample_rate, 22050);
        assert_eq!(f2.channels, 1);
        assert_eq!(f2.layer, 3);
        // Layer I MPEG-1 128 kbps 44.1 kHz: (12*128000/44100)*4 = 136? (34)*4=136
        // 用位段明确构造：sync | version3 | layer_bits=3 | protection1 | bitrate index 5 (128) | sr 0
        let h3 = 0xFFE0_0000u32 | (3 << 19) | (3 << 17) | (1 << 16) | (4 << 12);
        let f3 = parse_mpeg_audio_header(h3).unwrap();
        assert_eq!(f3.layer, 1);
        assert_eq!(f3.samples, 384);
        assert_eq!(f3.size, ((12 * 128000 / 44100) + 0) * 4);
        let _ = h3;
        // 无效：free format、保留版本、保留层、错误强调
        assert!(parse_mpeg_audio_header(0xFFFB_0000).is_none());
        assert!(parse_mpeg_audio_header(0xFFFB_9002).is_none());
        assert!(parse_mpeg_audio_header(0xFFEB_9000).is_none());
        assert!(parse_mpeg_audio_header(0xFFFB_9000 & !0xFFE0_0000).is_none());
        assert!(parse_mpeg_audio_header(0xFFFB_9C00).is_none()); // sample rate index 3
    }

    #[test]
    fn mp3_frames_are_copied_verbatim_with_anchored_timestamps() {
        let sink = Rc::new(RefCell::new(Vec::new()));
        let mut reader = MpegAudioReader::new(Box::new(SharedSink(sink.clone())));
        let f1 = mp3_frame(0xFFFB_9000, 0x11);
        let f2 = mp3_frame(0xFFFB_9000, 0x22);
        let mut stream = vec![0x55]; // 前导垃圾
        stream.extend_from_slice(&f1);
        stream.extend_from_slice(&f2);
        reader.consume(&stream, 0, stream.len(), 90_000, -1);
        let track = reader.track();
        assert_eq!(track.sample_rate, 44100);
        assert_eq!(track.channel_count, 2);
        assert_eq!(track.timescale, 44100);
        assert_eq!(track.mpeg_audio_layer, 3);
        assert_eq!(track.samples.size(), 2);
        assert_eq!(track.samples.pts(0), 44_100);
        assert_eq!(track.samples.pts(1), 45_252);
        assert_eq!(track.samples.sample_size(0) as usize, 417);
        let mut expected = f1.clone();
        expected.extend_from_slice(&f2);
        assert_eq!(*sink.borrow(), expected);
    }

    #[test]
    fn frame_split_across_pes_is_carried_and_uses_original_pts() {
        let sink = Rc::new(RefCell::new(Vec::new()));
        let mut reader = MpegAudioReader::new(Box::new(SharedSink(sink.clone())));
        let f1 = mp3_frame(0xFFFB_9000, 0x33);
        let f2 = mp3_frame(0xFFFB_9000, 0x44);
        reader.consume(&f1[..100], 0, 100, 90_000, -1);
        let mut rest = f1[100..].to_vec();
        rest.extend_from_slice(&f2);
        reader.consume(&rest, 0, rest.len(), 96_000, -1);
        let track = reader.track();
        assert_eq!(track.samples.size(), 2);
        assert_eq!(track.samples.pts(0), 44_100);
        // PTS 96000 -> 47040，偏离上一累计 45252 超过一帧 1152 -> 重新锚定
        assert_eq!(track.samples.pts(1), 47_040);
        assert_eq!(*sink.borrow(), [f1, f2].concat());
    }

    #[test]
    fn config_change_creates_second_sample_entry() {
        let sink = Rc::new(RefCell::new(Vec::new()));
        let mut reader = MpegAudioReader::new(Box::new(SharedSink(sink.clone())));
        let v1 = 0xFFFB_9000u32; // MPEG-1 L3 128k 44.1k stereo
                                 // MPEG-2 L3 64k 22.05k mono，确保 bitrate 字段放得下；使用 0xFFF3_80C0
        let v2 = 0xFFF3_80C0u32;
        let a1 = mp3_frame(v1, 0x01);
        let a2 = mp3_frame(v1, 0x02);
        let mut b1 = mp3_frame(v2, 0x03);
        let mut b2 = mp3_frame(v2, 0x04);
        let mut stream = Vec::new();
        stream.extend_from_slice(&a1);
        stream.extend_from_slice(&a2);
        stream.extend_from_slice(&b1);
        stream.extend_from_slice(&b2);
        reader.consume(&stream, 0, stream.len(), 0, -1);
        let track = reader.track();
        assert_eq!(track.samples.size(), 4);
        assert_eq!(track.samples.description_index(0), 1);
        assert_eq!(track.samples.description_index(3), 2);
        assert_eq!(track.additional_sample_entries.len(), 1);
        assert!(track.sample_entry_box.is_some());
        // 轨道自身配置保持首个流配置
        assert_eq!(track.sample_rate, 44100);
        let _ = (&mut b1, &mut b2);
    }
}
