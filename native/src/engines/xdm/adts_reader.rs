//! 逐行移植自 XDM `media/muxer/transmux/es/AdtsReader.kt`：
//! ADTS 封装的 AAC 读取器（TS stream_type 0x0F）——每个 ADTS 帧成一个 1024 采样的 MP4 采样，
//! 去掉 ADTS 头并合成 AudioSpecificConfig；跨 PES 的半帧结转；扫描到的同步头须由下一个
//! 相同采样率头确认；配置变化另开 sample entry；channel_config=0 时把 PCE 移入 ASC。
//!
//! 上游：XDM https://github.com/subhra74/xdm
//! Copyright 2026 Subhra Das Gupta
//! SPDX-License-Identifier: GPL-3.0-or-later WITH AdditionRef-XDM-Android-Official-Store-Builds
//! 本项目按 AGPL-3.0-or-later 兼容方式并入，保留上游版权与许可声明。

use super::es_common::{ByteArrayBuilder, ElementaryStreamReader, FrameClock, SampleSink};
use super::sample_codec::Codec;
use super::sample_entries::SampleEntries;
use super::sample_track::Track;
use super::transmux_io::ParsableBitArray;

const SAMPLES_PER_FRAME: i64 = 1024;
const MAX_FRAME: usize = 8191;

pub const ADTS_SAMPLE_RATES: [i32; 16] = [
    96000, 88200, 64000, 48000, 44100, 32000, 24000, 22050, 16000, 12000, 11025, 8000, 7350, 0, 0,
    0,
];
pub const ADTS_CHANNELS: [i32; 8] = [0, 1, 2, 3, 4, 5, 6, 8];

struct Pce {
    bits: Vec<u8>,
    bit_count: usize,
    channels: i32,
    consumed_bytes: i32,
}

struct BitPacker {
    out: Vec<u8>,
    cur: i32,
    n: usize,
}

impl BitPacker {
    fn new() -> Self {
        Self {
            out: Vec::new(),
            cur: 0,
            n: 0,
        }
    }

    fn bit_count(&self) -> usize {
        self.out.len() * 8 + self.n
    }

    fn put(&mut self, v: i32, bits: usize) {
        for k in (0..bits).rev() {
            self.cur = (self.cur << 1) | ((v >> k) & 1);
            self.n += 1;
            if self.n == 8 {
                self.out.push(self.cur as u8);
                self.cur = 0;
                self.n = 0;
            }
        }
    }

    /// 补零使 `offset_bits + bitCount` 为 8 的倍数。
    fn align(&mut self, offset_bits: usize) {
        while (offset_bits + self.bit_count()) % 8 != 0 {
            self.put(0, 1);
        }
    }

    fn to_byte_array(&self) -> Vec<u8> {
        let mut r = self.out.clone();
        if self.n > 0 {
            r.push((self.cur << (8 - self.n)) as u8);
        }
        r
    }
}

/// 上游 `AdtsReader`。
pub struct AdtsReader {
    sink: Box<dyn SampleSink>,
    track: Track,
    clock: FrameClock,
    /// 正在读取的帧的 profile/frequency/channels 键；首帧前为 -1。
    config_key: i32,
    /// 当前配置的采样率（轨道时间刻度保持首个配置的）。
    rate: i32,
    description_index: i32,
    pending: ByteArrayBuilder,
    /// `pending` 是否从已经同步的帧边界开始。
    pending_in_sync: bool,
    /// 结转的半帧开始所在 PES 的 PTS（该帧是它首个帧时）。
    carried_pts: i64,
}

impl AdtsReader {
    pub fn new(sink: Box<dyn SampleSink>) -> Self {
        let track = Track::new(Codec::Aac);
        let clock = FrameClock::new(Some(track.samples.clone()));
        Self {
            sink,
            track,
            clock,
            config_key: -1,
            rate: 0,
            description_index: 1,
            pending: ByteArrayBuilder::new(MAX_FRAME),
            pending_in_sync: false,
            carried_pts: -1,
        }
    }

    fn is_sync(b: &[u8], i: usize) -> bool {
        b[i] == 0xFF && (b[i + 1] & 0xF6) == 0xF0 // sync + layer 00
    }

    fn frame_length(b: &[u8], i: usize) -> usize {
        (((b[i + 3] & 0x03) as usize) << 11)
            | ((b[i + 4] as usize) << 3)
            | ((b[i + 5] & 0xE0) as usize >> 5)
    }

    fn u16(b: &[u8], at: usize) -> usize {
        ((b[at] as usize) << 8) | b[at + 1] as usize
    }

    /// 若 `next` 处开始一个相同采样率的头，或 `next` 离 `end` 太近无法判断，则为 true。
    fn confirmed_by_next_header(b: &[u8], at: usize, next: usize, end: usize) -> bool {
        if next + 3 > end {
            return true;
        }
        Self::is_sync(b, next) && (b[next + 2] & 0x3C) == (b[at + 2] & 0x3C)
    }

    fn read_pce(buf: &[u8], start: usize, end: usize) -> Option<Pce> {
        fn copy(r: &mut ParsableBitArray, w: &mut BitPacker, n: usize) -> i32 {
            let v = r.read_bits(n) as i32;
            w.put(v, n);
            v
        }
        if end < start || end - start < 4 {
            return None;
        }
        let mut r = ParsableBitArray::from_bytes(&buf[start..end]);
        if r.read_bits(3) != 5 {
            return None; // id_syn_ele: ID_PCE
        }
        let mut w = BitPacker::new();
        copy(&mut r, &mut w, 4);
        copy(&mut r, &mut w, 2);
        copy(&mut r, &mut w, 4); // element_instance_tag, object_type, sampling_frequency_index
        let front = copy(&mut r, &mut w, 4);
        let side = copy(&mut r, &mut w, 4);
        let back = copy(&mut r, &mut w, 4);
        let lfe = copy(&mut r, &mut w, 2);
        let assoc = copy(&mut r, &mut w, 3);
        let cc = copy(&mut r, &mut w, 4);
        if copy(&mut r, &mut w, 1) == 1 {
            copy(&mut r, &mut w, 4); // mono_mixdown
        }
        if copy(&mut r, &mut w, 1) == 1 {
            copy(&mut r, &mut w, 4); // stereo_mixdown
        }
        if copy(&mut r, &mut w, 1) == 1 {
            copy(&mut r, &mut w, 3); // matrix_mixdown
        }
        let mut channels = 0i32;
        for _ in 0..(front + side + back).max(0) {
            channels += if copy(&mut r, &mut w, 1) == 1 { 2 } else { 1 };
            copy(&mut r, &mut w, 4); // is_cpe, tag_select
        }
        for _ in 0..lfe.max(0) {
            copy(&mut r, &mut w, 4);
        }
        channels += lfe;
        for _ in 0..assoc.max(0) {
            copy(&mut r, &mut w, 4);
        }
        for _ in 0..cc.max(0) {
            copy(&mut r, &mut w, 5);
        }
        r.set_position((r.position() + 7) & !7); // byte_alignment，源侧
        let asc = 16usize; // 输出侧 16 位 ASC 头之后
        w.align(asc);
        let comment = copy(&mut r, &mut w, 8);
        for _ in 0..comment.max(0) {
            copy(&mut r, &mut w, 8);
        }
        Some(Pce {
            bits: w.to_byte_array(),
            bit_count: w.bit_count(),
            channels,
            consumed_bytes: (r.position() / 8) as i32,
        })
    }

    fn configure(
        track: &mut Track,
        profile: i32,
        freq_index: i32,
        channel_config: i32,
        pce: Option<&Pce>,
    ) {
        let audio_object_type = profile + 1;
        track.sample_rate = ADTS_SAMPLE_RATES[freq_index as usize];
        track.channel_count = match pce {
            Some(p) => p.channels,
            None => {
                if (1..=7).contains(&channel_config) {
                    ADTS_CHANNELS[channel_config as usize]
                } else {
                    channel_config
                }
            }
        };
        // AudioSpecificConfig：AOT(5) | freqIndex(4) | channelConfig(4) | GASpecificConfig(3) = 16 位，
        // channelConfig 为 0 时紧随（字节对齐）PCE。
        let mut asc = vec![0u8; 2];
        if let Some(p) = pce {
            asc.extend_from_slice(&p.bits);
        }
        asc[0] = ((audio_object_type << 3) | (freq_index >> 1)) as u8;
        asc[1] = (((freq_index & 1) << 7) | (channel_config << 3)) as u8;
        track.audio_specific_config = Some(asc);
    }

    fn switch_config(
        &mut self,
        key: i32,
        profile: i32,
        freq_index: i32,
        channel_config: i32,
        buf: &[u8],
        raw_start: usize,
        raw_end: usize,
    ) -> i32 {
        if ADTS_SAMPLE_RATES[freq_index as usize] == 0 {
            return -1;
        }
        let pce = if channel_config == 0 {
            Self::read_pce(buf, raw_start, raw_end)
        } else {
            None
        };
        if self.config_key == -1 {
            Self::configure(
                &mut self.track,
                profile,
                freq_index,
                channel_config,
                pce.as_ref(),
            );
            self.track.timescale = self.track.sample_rate;
        } else {
            let mut target = Track::new(Codec::Aac);
            Self::configure(
                &mut target,
                profile,
                freq_index,
                channel_config,
                pce.as_ref(),
            );
            if self.track.sample_entry_box.is_none() {
                self.track.sample_entry_box = SampleEntries::build(&self.track);
            }
            if let Some(entry) = SampleEntries::build(&target) {
                self.description_index = self.track.description_index_for(&entry);
            }
        }
        self.config_key = key;
        self.rate = ADTS_SAMPLE_RATES[freq_index as usize];
        pce.as_ref().map(|p| p.consumed_bytes).unwrap_or(0)
    }

    fn write_blocks(
        &mut self,
        buf: &[u8],
        frame: usize,
        first: usize,
        end: usize,
        blocks: usize,
        pce_bytes: usize,
    ) {
        let timescale = self.track.timescale;
        for b in 0..blocks {
            let start = if b == 0 {
                first
            } else {
                first + Self::u16(buf, frame + 7 + 2 * (b - 1))
            };
            let next = if b == blocks - 1 {
                end
            } else {
                first + Self::u16(buf, frame + 7 + 2 * b)
            };
            let from = start + if b == 0 { pce_bytes } else { 0 };
            let to = next.saturating_sub(2);
            if start < first || next > end || to <= from {
                // 块位置表放不下：整帧作为一个采样（同旧行为）。
                let len = end.saturating_sub(first + pce_bytes);
                let file_offset = self.sink.write_sample_data(buf, first + pce_bytes, len);
                let ts = self.clock.current();
                self.track.samples.add(
                    file_offset,
                    len as i32,
                    ts,
                    ts,
                    true,
                    self.description_index,
                );
                self.clock.advance(
                    (SAMPLES_PER_FRAME as i32) * (blocks - b) as i32,
                    self.rate,
                    timescale,
                );
                return;
            }
            let file_offset = self.sink.write_sample_data(buf, from, to - from);
            let ts = self.clock.current();
            self.track.samples.add(
                file_offset,
                (to - from) as i32,
                ts,
                ts,
                true,
                self.description_index,
            );
            self.clock
                .advance(SAMPLES_PER_FRAME as i32, self.rate, timescale);
        }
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
        // 从该下标起开始的帧属于当前 PES。
        let pes_start = i + carried;
        let mut pes_anchor = pts;
        let mut carry_anchor = self.carried_pts;
        self.carried_pts = -1;
        let mut in_sync = carried > 0 && self.pending_in_sync;

        while i + 7 <= end {
            if !Self::is_sync(buf, i) {
                i += 1;
                in_sync = false;
                continue;
            }
            let frame_length = Self::frame_length(buf, i);
            if frame_length < 7 {
                i += 1;
                in_sync = false;
                continue;
            }
            if i + frame_length > end {
                break; // 不完整：结转到下面
            }
            if !in_sync && !Self::confirmed_by_next_header(buf, i, i + frame_length, end) {
                i += 1;
                continue;
            }
            let protection_absent = buf[i + 1] & 0x01;
            let profile = ((buf[i + 2] & 0xC0) >> 6) as i32; // audioObjectType - 1
            let freq_index = ((buf[i + 2] & 0x3C) >> 2) as i32;
            let channel_config = (((buf[i + 2] & 0x01) << 2) | ((buf[i + 3] & 0xC0) >> 6)) as i32;
            let key = (profile << 8) | (freq_index << 4) | channel_config;
            // number_of_raw_data_blocks_in_frame：一帧最多 4 个 1024 采样块。
            let blocks = (buf[i + 6] & 3) as usize + 1;
            // 带 CRC 且多块时，头里还存块位置表（每块 16 位）。
            let header_len = if protection_absent == 1 {
                7
            } else {
                9 + 2 * (blocks - 1)
            };
            if header_len >= frame_length {
                i += 1;
                in_sync = false;
                continue;
            }
            let mut pce_bytes = 0i32;
            if key != self.config_key {
                pce_bytes = self.switch_config(
                    key,
                    profile,
                    freq_index,
                    channel_config,
                    buf,
                    i + header_len,
                    i + frame_length,
                );
                if pce_bytes < 0 {
                    i += 1;
                    in_sync = false;
                    continue;
                }
            }
            let timescale = self.track.timescale;
            let frame_ticks = SAMPLES_PER_FRAME * timescale as i64 / self.rate as i64;
            let anchor = if i < pes_start {
                carry_anchor
            } else {
                pes_anchor
            };
            if anchor >= 0 {
                self.clock.anchor(anchor, timescale, frame_ticks);
                if i < pes_start {
                    carry_anchor = -1;
                } else {
                    pes_anchor = -1; // 只属于在该 PES 开始的首帧
                }
            }
            // 移入 AudioSpecificConfig 的 PCE 从帧中移除（同 ffmpeg）。
            let pce_bytes = pce_bytes as usize;
            let raw_start = i + header_len + pce_bytes;
            let raw_len = frame_length - header_len - pce_bytes;
            let samples = SAMPLES_PER_FRAME as i32 * blocks as i32;
            if protection_absent == 0 && blocks > 1 {
                self.write_blocks(buf, i, i + header_len, i + frame_length, blocks, pce_bytes);
            } else if raw_len > 0 {
                let file_offset = self.sink.write_sample_data(buf, raw_start, raw_len);
                let ts = self.clock.current();
                self.track.samples.add(
                    file_offset,
                    raw_len as i32,
                    ts,
                    ts,
                    true,
                    self.description_index,
                );
                self.clock.advance(samples, self.rate, timescale);
            }
            i += frame_length;
            in_sync = true;
        }
        let tail = end.saturating_sub(i);
        if (1..=MAX_FRAME).contains(&tail) {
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

impl ElementaryStreamReader for AdtsReader {
    fn track(&self) -> &Track {
        &self.track
    }
    fn track_mut(&mut self) -> &mut Track {
        &mut self.track
    }
    fn consume(&mut self, data: &[u8], offset: usize, length: usize, pts: i64, dts: i64) {
        AdtsReader::consume(self, data, offset, length, pts, dts);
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

    /// 构造一个无 CRC、单块 ADTS 帧：AAC-LC(profile 1), 48 kHz(freq 3), 2 声道, 给定负载。
    fn adts_frame(payload: &[u8]) -> Vec<u8> {
        let frame_len = 7 + payload.len();
        let mut f = vec![0u8; 7];
        f[0] = 0xFF;
        f[1] = 0xF1; // MPEG-4, layer 00, protection_absent=1
        f[2] = 0x40 | (3 << 2); // profile 1 << 6, freq 3 << 2, channel high bit 0
        f[3] = (2 << 6) as u8 | (((frame_len >> 11) & 3) as u8);
        f[4] = ((frame_len >> 3) & 0xFF) as u8;
        f[5] = (((frame_len & 7) << 5) | 0x1F) as u8;
        f[6] = 0xFC; // blocks_minus1=0, buffer fullness bits
        f.extend_from_slice(payload);
        f
    }

    #[test]
    fn adts_frames_become_raw_samples_with_asc() {
        let sink = Rc::new(RefCell::new(Vec::new()));
        let mut reader = AdtsReader::new(Box::new(SharedSink(sink.clone())));
        let p1: Vec<u8> = (0..10).map(|i| 0x20 + i).collect();
        let p2: Vec<u8> = (0..12).map(|i| 0x40 + i).collect();
        let mut stream = vec![0x77]; // 前导垃圾字节被跳过
        stream.extend_from_slice(&adts_frame(&p1));
        stream.extend_from_slice(&adts_frame(&p2));
        reader.consume(&stream, 0, stream.len(), 90_000, -1);
        let track = reader.track();
        assert_eq!(track.sample_rate, 48_000);
        assert_eq!(track.channel_count, 2);
        assert_eq!(track.timescale, 48_000);
        assert_eq!(track.audio_specific_config, Some(vec![0x11, 0x90]));
        assert_eq!(track.samples.size(), 2);
        // PTS 锚点 90kHz 90000 -> 轨道刻度 48000，逐帧 1024
        assert_eq!(track.samples.pts(0), 48_000);
        assert_eq!(track.samples.dts(0), 48_000);
        assert_eq!(track.samples.pts(1), 49_024);
        assert!(track.samples.is_keyframe(0) && track.samples.is_keyframe(1));
        assert_eq!(track.samples.sample_size(0) as usize, p1.len());
        assert_eq!(track.samples.sample_size(1) as usize, p2.len());
        let mut expected = p1.clone();
        expected.extend_from_slice(&p2);
        assert_eq!(*sink.borrow(), expected);
    }

    #[test]
    fn split_frame_carried_across_pes_and_anchors() {
        let sink = Rc::new(RefCell::new(Vec::new()));
        let mut reader = AdtsReader::new(Box::new(SharedSink(sink.clone())));
        let p1 = vec![1u8, 2, 3, 4, 5, 6, 7, 8, 9, 10];
        let p2 = vec![9u8; 10];
        let frame1 = adts_frame(&p1);
        let frame2 = adts_frame(&p2);
        // 第一 PES 只有 frame1 的前 10 字节（头 + 3 负载字节）
        reader.consume(&frame1[..10], 0, 10, 90_000, -1);
        // 第二 PES 完成 frame1 并包含完整 frame2，带新 PTS 96000
        let mut rest = frame1[10..].to_vec();
        rest.extend_from_slice(&frame2);
        reader.consume(&rest, 0, rest.len(), 96_000, -1);
        let track = reader.track();
        assert_eq!(track.samples.size(), 2);
        // 跨 PES 的 frame1 沿用首个 PES 的 PTS 90000 -> 48000
        assert_eq!(track.samples.pts(0), 48_000);
        // frame2 带 PTS 96000 -> 51200 并重新锚定（与累计 49024 相差超过一帧）
        assert_eq!(track.samples.pts(1), 51_200);
        assert_eq!(track.samples.pts(1), track.samples.dts(1));
    }

    #[test]
    fn malformed_header_and_sync_scan_are_rejected() {
        let sink = Rc::new(RefCell::new(Vec::new()));
        let mut reader = AdtsReader::new(Box::new(SharedSink(sink.clone())));
        let p = vec![0xABu8; 6];
        let f = adts_frame(&p);
        // 虚假 0xFFF 同步：长度指向一个没有同频下一头的区域，应跳过，仅第二个真帧被读。
        let mut stream = vec![0xFF, 0xF1, 0x4C, 0x80, 0x00, 0x2F, 0xFC];
        stream.extend_from_slice(&f);
        stream.extend_from_slice(&f);
        reader.consume(&stream, 0, stream.len(), 0, -1);
        let track = reader.track();
        assert_eq!(track.samples.size(), 2);
        assert_eq!(track.samples.sample_size(0) as usize, p.len());
        assert_eq!(sink.borrow().len(), p.len() * 2);
    }
}
