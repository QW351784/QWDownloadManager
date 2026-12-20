//! 逐行移植自 XDM `media/muxer/transmux/es/DtsReader.kt`：
//! DTS 读取器（ETSI TS 102 114），用于 TS stream type 0x82/0x85/0x86/0x8A、DTS 描述符或
//! DTS1/2/3 registration。核心帧以 16 位大端同步 0x7FFE8001 开始；跟随核心帧的 DTS-HD
//! 扩展子流（同步 0x64582025）与核心帧属于同一采样（同 ffmpeg DTS parser）。一个采样 =
//! (NBLKS + 1) * 32 个音频采样。
//!
//! 跨 PES 被拆分的帧会结转；PES 的 PTS 属于在该 PES 中开始的第一个核心帧；扫描到的帧头
//! 需要帧后紧跟另一个同步字确认。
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

/// 最大核心帧（FSIZE 为 14 位）加扩展子流。
const MAX_FRAME: usize = 1 << 17;
const SAMPLE_RATES: [i32; 16] = [
    0, 8000, 16000, 32000, 0, 0, 11025, 22050, 44100, 0, 0, 12000, 24000, 48000, 0, 0,
];
/// 按 AMODE 0..15 的声道数。
const CHANNELS: [i32; 16] = [1, 2, 2, 2, 2, 3, 3, 4, 4, 5, 6, 6, 6, 7, 8, 8];

/// 上游 `DtsReader`。
pub struct DtsReader {
    sink: Box<dyn SampleSink>,
    track: Track,
    clock: FrameClock,
    configured: bool,
    rate: i32,
    description_index: i32,
    config_key: i32,
    pending: ByteArrayBuilder,
    pending_in_sync: bool,
    carried_pts: i64,
    /// 正在收集的采样：一个核心帧及其后的 DTS-HD 扩展子流。
    unit: ByteArrayBuilder,
    unit_ts: i64,
    unit_description: i32,
}

impl DtsReader {
    pub fn new(sink: Box<dyn SampleSink>) -> Self {
        let track = Track::new(Codec::Dts);
        let clock = FrameClock::new(Some(track.samples.clone()));
        Self {
            sink,
            track,
            clock,
            configured: false,
            rate: 0,
            description_index: 1,
            config_key: -1,
            pending: ByteArrayBuilder::new(MAX_FRAME),
            pending_in_sync: false,
            carried_pts: -1,
            unit: ByteArrayBuilder::new(MAX_FRAME * 2),
            unit_ts: 0,
            unit_description: 1,
        }
    }

    fn is_core_sync(b: &[u8], i: usize) -> bool {
        i + 4 <= b.len() && b[i] == 0x7F && b[i + 1] == 0xFE && b[i + 2] == 0x80 && b[i + 3] == 0x01
    }

    fn is_ext_sync(b: &[u8], i: usize) -> bool {
        i + 4 <= b.len() && b[i] == 0x64 && b[i + 1] == 0x58 && b[i + 2] == 0x20 && b[i + 3] == 0x25
    }

    /// FSIZE + 1：帧起始后 46 位处的 14 位值。
    fn core_frame_size(b: &[u8], i: usize) -> i32 {
        ((((b[i + 5] as i32 & 0x03) << 12)
            | ((b[i + 6] as i32 & 0xFF) << 4)
            | ((b[i + 7] as i32 & 0xF0) >> 4))
            + 1)
    }

    /// 扩展子流大小（nuExtSSFSIZE + 1），来自同步字后的头部。
    fn ext_frame_size(b: &[u8], i: usize) -> i32 {
        let mut bits = ParsableBitArray::from_bytes(&b[i + 4..std::cmp::min(b.len(), i + 12)]);
        bits.skip_bits(8 + 2); // UserDefinedBits, nExtSSIndex
        if !bits.read_bit() {
            bits.skip_bits(8);
            bits.read_bits(16) as i32 + 1 // nuExtSSHeaderSize(8), nuExtSSFSIZE(16)
        } else {
            bits.skip_bits(12);
            bits.read_bits(20) as i32 + 1 // (12), (20)
        }
    }

    fn emit_unit(&mut self) {
        if self.unit.size == 0 {
            return;
        }
        let at = self
            .sink
            .write_sample_data(&self.unit.buffer, 0, self.unit.size);
        self.track.samples.add(
            at,
            self.unit.size as i32,
            self.unit_ts,
            self.unit_ts,
            true,
            self.unit_description,
        );
        self.unit.reset();
    }

    fn update_config(&mut self, sample_rate: i32, channels: i32) {
        let key = sample_rate * 16 + channels;
        if key == self.config_key {
            return;
        }
        if !self.configured {
            self.track.sample_rate = sample_rate;
            self.track.channel_count = channels;
            self.track.timescale = sample_rate;
            self.configured = true;
        } else {
            if self.track.sample_entry_box.is_none() {
                self.track.sample_entry_box = SampleEntries::build(&self.track);
            }
            let mut next = Track::new(Codec::Dts);
            next.sample_rate = sample_rate;
            next.channel_count = channels;
            if let Some(entry) = SampleEntries::build(&next) {
                self.description_index = self.track.description_index_for(&entry);
            }
            eprintln!(
                "DTS config changed to {} Hz, {} ch (sample entry {})",
                sample_rate, channels, self.description_index
            );
        }
        self.config_key = key;
        self.rate = sample_rate;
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
        let pes_start = i + carried;
        let mut pes_anchor = pts;
        let mut carry_anchor = self.carried_pts;
        self.carried_pts = -1;
        let mut in_sync = carried > 0 && self.pending_in_sync;

        while i + 16 <= end {
            let core = Self::is_core_sync(buf, i);
            let ext = !core && Self::is_ext_sync(buf, i);
            if !core && !ext {
                i += 1;
                in_sync = false;
                continue;
            }
            let size = if core {
                Self::core_frame_size(buf, i)
            } else {
                Self::ext_frame_size(buf, i)
            };
            if size < 16 {
                i += 1;
                in_sync = false;
                continue;
            }
            let size = size as usize;
            if i + size > end {
                break; // 不完整：在下面结转
            }
            if !in_sync
                && i + size + 4 <= end
                && !Self::is_core_sync(buf, i + size)
                && !Self::is_ext_sync(buf, i + size)
            {
                i += 1;
                continue;
            }
            if ext {
                // DTS-HD 扩展子流：属于当前核心帧的采样。
                if self.unit.size > 0 {
                    self.unit.write(buf, i, size);
                }
                i += size;
                in_sync = true;
                continue;
            }
            self.emit_unit();
            let mut header = ParsableBitArray::from_bytes(&buf[i + 4..i + 16]);
            header.skip_bits(1 + 5 + 1); // FTYPE, SHORT, CPF
            let samples = (header.read_bits(7) as i32 + 1) * 32; // NBLKS
            header.skip_bits(14); // FSIZE
            let amode = header.read_bits(6) as usize;
            let sample_rate_index = header.read_bits(4) as usize;
            let sample_rate = SAMPLE_RATES.get(sample_rate_index).copied().unwrap_or(0);
            header.skip_bits(5 + 1 + 1 + 1 + 1 + 1 + 3 + 1 + 1); // RATE .. ASPF
            let lfe = if header.read_bits(2) != 0 { 1 } else { 0 };
            if sample_rate == 0 {
                i += 1;
                in_sync = false;
                continue;
            }
            let base_channels = if amode < CHANNELS.len() {
                CHANNELS[amode]
            } else {
                2
            };
            self.update_config(sample_rate, base_channels + lfe);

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
                    samples as i64 * timescale as i64 / self.rate as i64,
                );
                if i < pes_start {
                    carry_anchor = -1;
                } else {
                    pes_anchor = -1;
                }
            }
            self.unit_ts = self.clock.current();
            self.unit_description = self.description_index;
            self.unit.write(buf, i, size);
            self.clock.advance(samples, self.rate, timescale);
            i += size;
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

impl ElementaryStreamReader for DtsReader {
    fn track(&self) -> &Track {
        &self.track
    }
    fn track_mut(&mut self) -> &mut Track {
        &mut self.track
    }
    fn consume(&mut self, data: &[u8], offset: usize, length: usize, pts: i64, dts: i64) {
        DtsReader::consume(self, data, offset, length, pts, dts);
    }
    fn finish(&mut self) {
        self.emit_unit();
    }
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

    struct BitWriter {
        bytes: Vec<u8>,
        cur: u8,
        n: u32,
    }
    impl BitWriter {
        fn new() -> Self {
            Self {
                bytes: Vec::new(),
                cur: 0,
                n: 0,
            }
        }
        fn put(&mut self, v: u32, bits: u32) {
            for k in (0..bits).rev() {
                self.cur = (self.cur << 1) | (((v >> k) & 1) as u8);
                self.n += 1;
                if self.n == 8 {
                    self.bytes.push(self.cur);
                    self.cur = 0;
                    self.n = 0;
                }
            }
        }
        fn align(mut self) -> Vec<u8> {
            if self.n > 0 {
                self.bytes.push(self.cur << (8 - self.n));
            }
            self.bytes
        }
    }

    /// 32 字节的 DTS 核心帧：NBLKS 由 `nblks` 给定，AMODE、SFREQ 由参数给定。
    fn dts_core_frame(nblks: u32, amode: u32, sfreq_index: u32, fill: u8) -> Vec<u8> {
        let frame_size = 32usize;
        let mut f = vec![fill; frame_size];
        f[..4].copy_from_slice(&[0x7F, 0xFE, 0x80, 0x01]);
        let mut b = BitWriter::new();
        b.put(1, 1); // FTYPE
        b.put(0, 5); // SHORT
        b.put(0, 1); // CPF
        b.put(nblks, 7);
        b.put((frame_size - 1) as u32, 14); // FSIZE = size - 1
        b.put(amode, 6);
        b.put(sfreq_index, 4);
        b.put(0, 15); // RATE .. ASPF
        b.put(0, 2); // LFF
        let hdr = b.align();
        f[4..4 + hdr.len()].copy_from_slice(&hdr);
        f
    }

    /// 16 字节扩展子流帧，nuExtSSFSIZE = 15（大小 16），nExtSSIndex=0，无扩展头部标志。
    fn dts_ext_frame(fill: u8) -> Vec<u8> {
        let mut f = vec![fill; 16];
        f[..4].copy_from_slice(&[0x64, 0x58, 0x20, 0x25]);
        let mut b = BitWriter::new();
        b.put(0, 8); // UserDefinedBits
        b.put(0, 2); // nExtSSIndex
        b.put(0, 1); // nuExtSSHeaderSize 存在标志 = 0
        b.put(0, 8); // nuExtSSHeaderSize
        b.put(15, 16); // nuExtSSFSIZE = 15 -> 大小 16
        let hdr = b.align();
        f[4..4 + hdr.len()].copy_from_slice(&hdr);
        f
    }

    #[test]
    fn dts_core_frames_emit_with_clock_and_track() {
        let sink = Rc::new(RefCell::new(Vec::new()));
        let mut reader = DtsReader::new(Box::new(SharedSink(sink.clone())));
        let f1 = dts_core_frame(0, 2, 13, 0x11); // 32 采样，stereo，48 kHz
        let f2 = dts_core_frame(0, 2, 13, 0x22);
        reader.consume(&[f1.clone(), f2.clone()].concat(), 0, 64, 90_000, -1);
        reader.finish();
        let track = reader.track();
        assert_eq!(track.codec, Codec::Dts);
        assert_eq!(track.sample_rate, 48_000);
        assert_eq!(track.channel_count, 2);
        assert_eq!(track.timescale, 48_000);
        assert_eq!(track.samples.size(), 2);
        assert_eq!(track.samples.pts(0), 48_000);
        assert_eq!(track.samples.pts(1), 48_032);
        assert_eq!(*sink.borrow(), [f1, f2].concat());
    }

    #[test]
    fn dts_hd_extension_joins_the_core_sample() {
        let sink = Rc::new(RefCell::new(Vec::new()));
        let mut reader = DtsReader::new(Box::new(SharedSink(sink.clone())));
        let c1 = dts_core_frame(0, 2, 13, 0x31);
        let e1 = dts_ext_frame(0xE1);
        let c2 = dts_core_frame(0, 2, 13, 0x32);
        let e2 = dts_ext_frame(0xE2);
        let stream = [c1.clone(), e1.clone(), c2.clone(), e2.clone()].concat();
        reader.consume(&stream, 0, stream.len(), 0, -1);
        reader.finish();
        let track = reader.track();
        assert_eq!(track.samples.size(), 2);
        assert_eq!(track.samples.sample_size(0) as usize, 48); // 核心 + 扩展
        assert_eq!(track.samples.sample_size(1) as usize, 48);
        assert_eq!(track.samples.pts(0), 0);
        assert_eq!(track.samples.pts(1), 32);
        assert_eq!(*sink.borrow(), stream);
    }

    #[test]
    fn dts_split_frame_and_config_change() {
        let sink = Rc::new(RefCell::new(Vec::new()));
        let mut reader = DtsReader::new(Box::new(SharedSink(sink.clone())));
        let f1 = dts_core_frame(0, 2, 13, 0x41); // 48k stereo
        let f2 = dts_core_frame(1, 1, 8, 0x42); // NBLKS=1 -> 64 采样，amon 1 单声道？CHANNELS[1]=2? amode 1 -> 2 声道? 见下
                                                // 用 amode=0 单声道更明确；此处第二配置取 44.1 kHz + amode 0 + lfe 0 -> 1 声道
        let f2 = dts_core_frame(1, 0, 8, 0x42);
        reader.consume(&f1[..12], 0, 12, 90_000, -1);
        let mut rest = f1[12..].to_vec();
        rest.extend_from_slice(&f2);
        reader.consume(&rest, 0, rest.len(), 96_000, -1);
        reader.finish();
        let track = reader.track();
        assert_eq!(track.samples.size(), 2);
        assert_eq!(track.samples.pts(0), 48_000);
        // 第二帧 PTS 96000 -> 51200，偏离累计 48032 超过两帧 64 -> 重锚定
        assert_eq!(track.samples.pts(1), 51_200);
        assert_eq!(track.samples.description_index(0), 1);
        assert_eq!(track.samples.description_index(1), 2);
        assert_eq!(track.additional_sample_entries.len(), 1);
        // 轨道保持首个配置
        assert_eq!(track.sample_rate, 48_000);
        assert_eq!(track.channel_count, 2);
        // 第二帧 64 采样，在 44.1 kHz 下以首配置时间刻度 48000 推进 = 69.66 -> 69 取整
        let _ = f2;
    }
}
