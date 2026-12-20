//! 逐行移植自 XDM `media/muxer/transmux/es/OpusReader.kt`：
//! MPEG-TS 中的 Opus 读取器（ffmpeg 写出的 opus-codec.org "Opus in MPEG-2 TS" 承载：
//! stream_type 0x06 + "Opus" registration descriptor）。每个 PES 含一个或多个 access unit，
//! 每个 AU 前有 `opus_control_header`：11 位 0x3FF 前缀、trim/extension 标志、0xFF 填充的
//! au_size，以及可选的 start/end trim 与扩展字节。每个 Opus 包在 48 kHz 下成为一个采样，
//! 时长由包 TOC 字节给出；声道布局来自 PMT 的 Opus 扩展描述符（channelConfigCode）；首个
//! AU 的 start trim 成为 pre-skip。
//!
//! 上游：XDM https://github.com/subhra74/xdm
//! Copyright 2026 Subhra Das Gupta
//! SPDX-License-Identifier: GPL-3.0-or-later WITH AdditionRef-XDM-Android-Official-Store-Builds
//! 本项目按 AGPL-3.0-or-later 兼容方式并入，保留上游版权与许可声明。

use super::es_common::{ByteArrayBuilder, ElementaryStreamReader, SampleSink};
use super::sample_codec::Codec;
use super::sample_track::Track;

pub const OPUS_SAMPLE_RATE: i32 = 48000;
/// 结转的半 access unit 上限（120 ms 多流包也远低于此）。
const MAX_CARRY: usize = 64 * 1024;

// 按 channel_config_code 0..8 索引。
const STREAM_COUNT: [i32; 9] = [1, 1, 1, 2, 2, 3, 4, 4, 5];
const COUPLED_COUNT: [i32; 9] = [1, 0, 1, 1, 2, 2, 2, 3, 3];
// Vorbis 声道顺序映射（family 1），按 channels - 1 索引。
const CHANNEL_MAP: [&[u8]; 8] = [
    &[0],
    &[0, 1],
    &[0, 2, 1],
    &[0, 1, 2, 3],
    &[0, 4, 1, 2, 3],
    &[0, 4, 1, 2, 3, 5],
    &[0, 4, 1, 2, 3, 5, 6],
    &[0, 6, 1, 2, 3, 4, 5, 7],
];

/// 上游 `OpusReader.packetSamples`：由 TOC 字节得 Opus 包在 48 kHz 下的采样数（RFC 6716 §3.1）。
pub fn opus_packet_samples(data: &[u8], offset: usize, length: usize) -> i32 {
    if length < 1 {
        return 0;
    }
    let toc = data[offset] as i32 & 0xFF;
    let config = toc >> 3;
    let frame_samples = if config < 12 {
        [480, 960, 1920, 2880][(config & 3) as usize] // SILK: 10/20/40/60 ms
    } else if config < 16 {
        if config & 1 == 0 {
            480
        } else {
            960
        } // Hybrid: 10/20 ms
    } else {
        [120, 240, 480, 960][(config & 3) as usize] // CELT: 2.5/5/10/20 ms
    };
    let frames = match toc & 3 {
        0 => 1,
        1 | 2 => 2,
        _ => {
            if length >= 2 {
                data[offset + 1] as i32 & 0x3F
            } else {
                0
            }
        }
    };
    frame_samples * frames
}

/// 上游 `OpusReader`。
pub struct OpusReader {
    sink: Box<dyn SampleSink>,
    track: Track,
    next_pts_ticks: i64,
    saw_first_au: bool,
    channels: i32,
    mapping_family: i32,
    stream_count: i32,
    coupled_count: i32,
    channel_mapping: Vec<u8>,
    pending: ByteArrayBuilder,
    /// 结转的半帧开始所在 PES 的 PTS（该帧是它首个 AU 时）。
    carried_pts: i64,
}

impl OpusReader {
    pub fn new(sink: Box<dyn SampleSink>, channel_config_code: Option<i32>) -> Self {
        // channel_config_code 0x00..0x08（表同 ffmpeg mpegts demuxer）；其它或缺失描述符
        // 回退为普通立体声。
        let code = channel_config_code.filter(|c| (0..=8).contains(c));
        let channels = if code.is_none() || code == Some(0) {
            2
        } else {
            code.unwrap()
        };
        let mapping_family = if code.is_none() {
            0
        } else if code == Some(0) {
            255
        } else if channels > 2 {
            1
        } else {
            0
        };
        let stream_count = code.map(|c| STREAM_COUNT[c as usize]).unwrap_or(1);
        let coupled_count = code.map(|c| COUPLED_COUNT[c as usize]).unwrap_or(1);
        let channel_mapping = CHANNEL_MAP[(channels - 1) as usize].to_vec();
        let record = Self::build_opus_head(
            mapping_family,
            channels,
            stream_count,
            coupled_count,
            &channel_mapping,
            0,
        );
        let mut track = Track::new(Codec::Opus);
        track.sample_rate = OPUS_SAMPLE_RATE;
        track.timescale = OPUS_SAMPLE_RATE;
        track.channel_count = channels;
        track.decoder_config_record = Some(record);
        Self {
            sink,
            track,
            next_pts_ticks: i64::MIN,
            saw_first_au: false,
            channels,
            mapping_family,
            stream_count,
            coupled_count,
            channel_mapping,
            pending: ByteArrayBuilder::new(MAX_CARRY),
            carried_pts: -1,
        }
    }

    /// 构造 `OpusHead`（RFC 7845 §5.1，小端）：Opus 配置的 Ogg/Matroska 形式。
    fn build_opus_head(
        mapping_family: i32,
        channels: i32,
        stream_count: i32,
        coupled_count: i32,
        channel_mapping: &[u8],
        pre_skip: i32,
    ) -> Vec<u8> {
        let size = 19 + if mapping_family != 0 { 2 + channels } else { 0 } as usize;
        let mut h = vec![0u8; size];
        h[..8].copy_from_slice(b"OpusHead");
        h[8] = 1; // version
        h[9] = channels as u8;
        h[10] = pre_skip as u8;
        h[11] = (pre_skip >> 8) as u8;
        h[12] = OPUS_SAMPLE_RATE as u8;
        h[13] = (OPUS_SAMPLE_RATE >> 8) as u8;
        h[14] = (OPUS_SAMPLE_RATE >> 16) as u8;
        h[15] = (OPUS_SAMPLE_RATE >> 24) as u8;
        // h[16..17] output gain = 0
        h[18] = mapping_family as u8;
        if mapping_family != 0 {
            h[19] = stream_count as u8;
            h[20] = coupled_count as u8;
            h[21..21 + channels as usize].copy_from_slice(&channel_mapping[..channels as usize]);
        }
        h
    }

    fn opus_head(&self, pre_skip: i32) -> Vec<u8> {
        Self::build_opus_head(
            self.mapping_family,
            self.channels,
            self.stream_count,
            self.coupled_count,
            &self.channel_mapping,
            pre_skip,
        )
    }

    pub fn consume(&mut self, pes_data: &[u8], offset: usize, length: usize, pts: i64, _dts: i64) {
        // 跨 PES 的 access unit 在这里结转并补全。
        let carried = self.pending.size;
        let combined: Vec<u8>;
        let data: &[u8];
        let mut i: usize;
        let end: usize;
        if carried > 0 {
            let mut c = vec![0u8; carried + length];
            c[..carried].copy_from_slice(&self.pending.buffer[..carried]);
            c[carried..].copy_from_slice(&pes_data[offset..offset + length]);
            i = 0;
            end = c.len();
            self.pending.reset();
            combined = c;
            data = &combined;
        } else {
            data = &pes_data[..];
            i = offset;
            end = offset + length;
        }
        // 当前 PES 的 PTS 属于其中开始的第一个 access unit。
        let pes_start = i + carried;
        let mut pes_anchor = pts;
        let mut carry_anchor = self.carried_pts;
        self.carried_pts = -1;
        let mut incomplete = false;

        while i + 2 <= end {
            // opus_control_header_prefix：前 16 位中的 11 个 1（0x7FE0）。
            if data[i] != 0x7F || (data[i + 1] & 0xE0) != 0xE0 {
                break;
            }
            let flags = data[i + 1] as i32;
            let mut p = i + 2;
            let mut au_size: usize = 0;
            let mut size_done = false;
            while p < end {
                let b = data[p] as usize;
                p += 1;
                au_size += b;
                if b != 0xFF {
                    size_done = true;
                    break;
                }
            }
            if !size_done {
                incomplete = true;
                break;
            }
            let mut start_trim = 0i32;
            if flags & 0x10 != 0 {
                if p + 2 > end {
                    incomplete = true;
                    break;
                }
                start_trim =
                    ((((data[p] as i32) & 0xFF) << 8) | ((data[p + 1] as i32) & 0xFF)) & 0x1FFF;
                p += 2;
            }
            if flags & 0x08 != 0 {
                p = p.saturating_add(2); // end_trim：不应用
            }
            if flags & 0x04 != 0 {
                if p >= end {
                    incomplete = true;
                    break;
                }
                p = p.saturating_add(1 + (data[p] as usize & 0xFF));
            }
            if au_size == 0 {
                break;
            }
            if p.saturating_add(au_size) > end {
                incomplete = true;
                break;
            }

            if !self.saw_first_au {
                self.saw_first_au = true;
                if start_trim > 0 {
                    self.track.decoder_config_record = Some(self.opus_head(start_trim));
                }
            }
            let samples = opus_packet_samples(data, p, au_size);
            let anchor = if i < pes_start {
                carry_anchor
            } else {
                pes_anchor
            };
            if anchor >= 0 {
                let expected = anchor * OPUS_SAMPLE_RATE as i64 / 90000;
                if self.next_pts_ticks == i64::MIN
                    || (expected - self.next_pts_ticks).abs()
                        > 2 * std::cmp::max(samples, 960) as i64
                {
                    self.next_pts_ticks = expected;
                }
                if i < pes_start {
                    carry_anchor = -1;
                } else {
                    pes_anchor = -1;
                }
            }
            if self.next_pts_ticks == i64::MIN {
                self.next_pts_ticks = 0;
            }

            let file_offset = self.sink.write_sample_data(data, p, au_size);
            self.track.samples.add(
                file_offset,
                au_size as i32,
                self.next_pts_ticks,
                self.next_pts_ticks,
                true,
                1,
            );
            self.next_pts_ticks += samples as i64;
            i = p + au_size;
        }
        if (incomplete || (i < end && end - i < 2)) && end >= i && end - i <= MAX_CARRY {
            self.pending.write(data, i, end - i);
            self.carried_pts = if i < pes_start {
                carry_anchor
            } else {
                pes_anchor
            };
        }
    }
}

impl ElementaryStreamReader for OpusReader {
    fn track(&self) -> &Track {
        &self.track
    }
    fn track_mut(&mut self) -> &mut Track {
        &mut self.track
    }
    fn consume(&mut self, data: &[u8], offset: usize, length: usize, pts: i64, dts: i64) {
        OpusReader::consume(self, data, offset, length, pts, dts);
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

    /// 构造一个 AU：控制头 + 可选 start trim（`flags` 的 0x10 位）+ 负载。
    fn opus_au(flags: u8, start_trim: Option<u16>, payload: &[u8]) -> Vec<u8> {
        let mut v = vec![0x7F, 0xE0 | flags];
        let mut n = payload.len();
        while n >= 255 {
            v.push(0xFF);
            n -= 255;
        }
        v.push(n as u8);
        if flags & 0x10 != 0 {
            let t = start_trim.unwrap_or(0);
            v.push((t >> 8) as u8);
            v.push(t as u8);
        }
        v.extend_from_slice(payload);
        v
    }

    #[test]
    fn packet_samples_follows_toc_semantics() {
        // SILK 10ms 单帧：config 0, code 0
        assert_eq!(opus_packet_samples(&[0x00], 0, 1), 480);
        // SILK 60ms 单帧：config 3, code 0
        assert_eq!(opus_packet_samples(&[(3 << 3) as u8], 0, 1), 2880);
        // Hybrid 10ms config 12, code 1 -> 2 帧
        assert_eq!(opus_packet_samples(&[(12 << 3) as u8 | 1], 0, 1), 960);
        // Hybrid 20ms config 13, code 2 -> 2 帧
        assert_eq!(opus_packet_samples(&[(13 << 3) as u8 | 2], 0, 1), 1920);
        // CELT 2.5ms config 16, code 0
        assert_eq!(opus_packet_samples(&[(16 << 3) as u8], 0, 1), 120);
        // CELT 20ms config 19, code 3：帧数来自第二字节低 6 位
        assert_eq!(opus_packet_samples(&[(19 << 3) as u8 | 3, 5], 0, 2), 4800);
        assert_eq!(opus_packet_samples(&[0x83], 0, 1), 0); // code 3 但不够 2 字节
        assert_eq!(opus_packet_samples(&[], 0, 0), 0);
    }

    #[test]
    fn opus_aus_become_samples_and_default_opushead() {
        let sink = Rc::new(RefCell::new(Vec::new()));
        let mut reader = OpusReader::new(Box::new(SharedSink(sink.clone())), None);
        // 第一 AU：TOC config1 20ms 单帧 -> 960 采样；第二 AU：TOC config0 10ms -> 480
        let p1 = vec![(1 << 3) | 0, 0xAA, 0xBB];
        let p2 = vec![0x00, 0xCC];
        let mut pes = Vec::new();
        pes.extend_from_slice(&opus_au(0x00, None, &p1));
        pes.extend_from_slice(&opus_au(0x00, None, &p2));
        reader.consume(&pes, 0, pes.len(), 90_000, -1);
        let track = reader.track();
        assert_eq!(track.codec, Codec::Opus);
        assert_eq!(track.sample_rate, 48_000);
        assert_eq!(track.timescale, 48_000);
        assert_eq!(track.channel_count, 2);
        let head = track.decoder_config_record.as_ref().unwrap();
        assert_eq!(head.len(), 19);
        assert_eq!(&head[..8], b"OpusHead");
        assert_eq!(head[8], 1);
        assert_eq!(head[9], 2);
        assert_eq!(&head[10..12], &[0, 0]);
        assert_eq!(&head[12..16], &[0x80, 0xBB, 0x00, 0x00]);
        assert_eq!(head[18], 0);
        assert_eq!(track.samples.size(), 2);
        assert_eq!(track.samples.pts(0), 48_000);
        assert_eq!(track.samples.pts(1), 48_960);
        assert_eq!(track.samples.sample_size(0) as usize, 3);
        assert_eq!(track.samples.sample_size(1) as usize, 2);
        let mut expected = p1.clone();
        expected.extend_from_slice(&p2);
        assert_eq!(*sink.borrow(), expected);
    }

    #[test]
    fn channel_config_layout_and_start_trim_preskip() {
        let sink = Rc::new(RefCell::new(Vec::new()));
        let mut reader = OpusReader::new(Box::new(SharedSink(sink.clone())), Some(6));
        let p = vec![0x08, 0x01, 0x02];
        let pes = opus_au(0x10, Some(0x0123), &p); // start_trim & 0x1FFF = 0x0123 = 291
        reader.consume(&pes, 0, pes.len(), 0, -1);
        let track = reader.track();
        assert_eq!(track.channel_count, 6);
        let head = track.decoder_config_record.as_ref().unwrap();
        assert_eq!(head.len(), 19 + 2 + 6);
        assert_eq!(head[9], 6);
        // pre-skip 291 = 0x0123 小端
        assert_eq!(&head[10..12], &[0x23, 0x01]);
        assert_eq!(head[18], 1); // mapping family 1
        assert_eq!(head[19], 4); // stream_count
        assert_eq!(head[20], 2); // coupled_count
        assert_eq!(&head[21..27], &[0, 4, 1, 2, 3, 5]);
        assert_eq!(track.samples.size(), 1);
    }

    #[test]
    fn au_split_across_pes_uses_original_pts_and_reanchors() {
        let sink = Rc::new(RefCell::new(Vec::new()));
        let mut reader = OpusReader::new(Box::new(SharedSink(sink.clone())), None);
        let p1 = vec![0x08, 1, 2, 3, 4]; // 960 采样
        let p2 = vec![0x08, 5, 6, 7, 8]; // 960 采样
        let au1 = opus_au(0x00, None, &p1);
        let au2 = opus_au(0x00, None, &p2);
        let split = 4; // 头 3 字节 + 1 字节负载在第一 PES
        reader.consume(&au1[..split], 0, split, 90_000, -1);
        let mut rest = au1[split..].to_vec();
        rest.extend_from_slice(&au2);
        reader.consume(&rest, 0, rest.len(), 96_000, -1);
        let track = reader.track();
        assert_eq!(track.samples.size(), 2);
        assert_eq!(track.samples.pts(0), 48_000);
        // 96000 -> 51200，与累计 48960 差 2240 > 2*960 -> 重锚定
        assert_eq!(track.samples.pts(1), 51_200);
        let mut expected = p1.clone();
        expected.extend_from_slice(&p2);
        assert_eq!(*sink.borrow(), expected);
    }
}
