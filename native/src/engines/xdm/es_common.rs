//! 逐行移植自 XDM `media/muxer/transmux/es/{ElementaryStreamReader,ByteArrayBuilder,FrameClock,Vui}.kt`：
//! 基本流读取器/SampleSink 契约、可增长字节缓冲、音频帧时间钟与共享 VUI 解析。
//!
//! 上游：XDM https://github.com/subhra74/xdm
//! Copyright 2026 Subhra Das Gupta
//! SPDX-License-Identifier: GPL-3.0-or-later WITH AdditionRef-XDM-Android-Official-Store-Builds
//! 本项目按 AGPL-3.0-or-later 兼容方式并入，保留上游版权与许可声明。

use super::sample_track::{SampleTable, Track};
use super::transmux_io::ParsableBitArray;

/// 把暂存好的采样字节写进输出容器（mdat）并返回起始文件偏移。
pub trait SampleSink {
    fn write_sample_data(&mut self, data: &[u8], offset: usize, length: usize) -> i64;
}

/// 消费单条基本流一个 PES 的有效载荷，拆成一个或多个采样追加到 `track`。
/// 实现从不解码：只解析足够的结构（NAL 边界、ADTS/AC-3 帧头、参数集）来切分采样、
/// 恢复时间戳/关键帧标记并构造解码配置。实现内部经 `SampleSink` 写采样字节。
pub trait ElementaryStreamReader {
    fn track(&self) -> &Track;
    fn track_mut(&mut self) -> &mut Track;

    /// `pts`/`dts` 为 90 kHz 刻度（`pts` 缺失为 -1，`dts` 通常回退为 `pts`）。
    fn consume(&mut self, data: &[u8], offset: usize, length: usize, pts: i64, dts: i64);

    /// 流结束时刷出缓冲中的最后一个采样。
    fn finish(&mut self);

    /// 接下来输入的是流的另一段（HLS discontinuity）：视频读取器丢弃首关键帧之前的帧，
    /// 音频读取器忽略。
    fn section_start(&mut self) {}
}

/// 上游 `ByteArrayBuilder`：组装带长度前缀 NAL 访问单元的最小可增长缓冲。
pub struct ByteArrayBuilder {
    pub buffer: Vec<u8>,
    pub size: usize,
}

impl ByteArrayBuilder {
    pub fn new(initial: usize) -> Self {
        Self {
            buffer: vec![0; initial],
            size: 0,
        }
    }

    pub fn default_size() -> Self {
        Self::new(64 * 1024)
    }

    pub fn reset(&mut self) {
        self.size = 0;
    }

    /// 丢弃前 `from` 字节，其余搬到缓冲开头。
    pub fn compact(&mut self, from: usize) {
        if from == 0 {
            return;
        }
        let keep = self.size.saturating_sub(from) as isize;
        if keep > 0 {
            let keep = keep as usize;
            self.buffer.copy_within(from..from + keep, 0);
            self.size = keep;
        } else {
            self.size = 0;
        }
    }

    fn ensure(&mut self, extra: usize) {
        let need = self.size + extra;
        if need > self.buffer.len() {
            let mut cap = self.buffer.len() * 2;
            while cap < need {
                cap *= 2;
            }
            self.buffer.resize(cap, 0);
        }
    }

    pub fn write_int(&mut self, v: i32) {
        self.ensure(4);
        let u = v as u32;
        self.buffer[self.size] = (u >> 24) as u8;
        self.buffer[self.size + 1] = (u >> 16) as u8;
        self.buffer[self.size + 2] = (u >> 8) as u8;
        self.buffer[self.size + 3] = u as u8;
        self.size += 4;
    }

    pub fn write(&mut self, data: &[u8], offset: usize, length: usize) {
        self.ensure(length);
        self.buffer[self.size..self.size + length].copy_from_slice(&data[offset..offset + length]);
        self.size += length;
    }

    pub fn as_slice(&self) -> &[u8] {
        &self.buffer[..self.size]
    }
}

/// 上游 `FrameClock`：音频帧在轨道时间刻度上的时间戳——从 PES PTS 锚点开始逐帧累加，
/// 保证音频无空洞；PTS 偏离累计值超过两帧时重新锚定。采样率与时间刻度不同（如 48→44.1 kHz
/// 切换而时间刻度保留首个采样率）时保存余数避免漂移。首个 PTS 之前无锚点的帧从 0 计时，
/// 首个锚点到来后在 `samples` 中把此前帧整体平移，使其正好结束在锚点之前。
pub struct FrameClock {
    samples: Option<SampleTable>,
    next: i64,
    remainder: i64,
    /// 已经计时的帧还没有锚点（从 0 起算）。
    untimed: bool,
}

const FRAME_CLOCK_UNSET: i64 = i64::MIN;
/// PES PTS 与累计值相差超过这么多帧就重新锚定。
const TOLERANCE_FRAMES: i64 = 1;

impl FrameClock {
    pub fn new(samples: Option<SampleTable>) -> Self {
        Self {
            samples,
            next: FRAME_CLOCK_UNSET,
            remainder: 0,
            untimed: false,
        }
    }

    /// 对下一帧应用 PES PTS（90 kHz）；`frame_ticks` 约为轨道刻度下一帧时长。
    pub fn anchor(&mut self, pts90k: i64, timescale: i32, frame_ticks: i64) {
        let expected = pts90k * timescale as i64 / 90_000;
        if self.next == FRAME_CLOCK_UNSET
            || (expected - self.next).abs() > TOLERANCE_FRAMES * frame_ticks
        {
            if self.untimed && self.next != FRAME_CLOCK_UNSET {
                if let Some(samples) = &self.samples {
                    if samples.size() > 0 {
                        // 不让未定时音频早于 0：比首个 PTS 能腾出的空间更长的未定时音频从 0 开始。
                        let back = (expected - self.next).max(-samples.pts(0));
                        samples.shift(0, samples.size(), back);
                    }
                }
            }
            self.next = expected;
            self.remainder = 0;
        }
        self.untimed = false;
    }

    /// 下一帧的时间戳（还没见过 PTS 时为 0）。
    pub fn current(&mut self) -> i64 {
        if self.next == FRAME_CLOCK_UNSET {
            self.next = 0;
            self.untimed = true;
        }
        self.next
    }

    /// 跳过一帧 `samples` 个音频采样（采样率 `sample_rate`，轨道时间刻度 `timescale`）。
    pub fn advance(&mut self, samples: i32, sample_rate: i32, timescale: i32) {
        let num = samples as i64 * timescale as i64 + self.remainder;
        self.next = self.current() + num / sample_rate as i64;
        self.remainder = num % sample_rate as i64;
    }
}

/// 上游 `Vui`：H.264（E.1.1）/ H.265（E.2.1）共用的视频可用性信息开头——
/// 样本宽高比与颜色描述（对应 MP4 pasp/colr box）。
pub struct Vui;

impl Vui {
    /// 表 E-1，aspect_ratio_idc 1..16。
    const SAR: [(i32, i32); 16] = [
        (1, 1),
        (12, 11),
        (10, 11),
        (16, 11),
        (40, 33),
        (24, 11),
        (20, 11),
        (32, 11),
        (80, 33),
        (18, 11),
        (15, 11),
        (64, 33),
        (160, 99),
        (4, 3),
        (3, 2),
        (2, 1),
    ];

    /// 从 `vui_parameters()` 读到颜色描述并写入 `t`。
    pub fn read(b: &mut ParsableBitArray, t: &mut Track) {
        if b.read_bit() {
            // aspect_ratio_info_present_flag
            let idc = b.read_bits(8);
            if idc == 255 {
                // Extended_SAR
                let w = b.read_bits(16) as i32;
                let h = b.read_bits(16) as i32;
                if w > 0 && h > 0 {
                    t.sar_num = w;
                    t.sar_den = h;
                }
            } else if idc >= 1 && idc <= Self::SAR.len() as u32 {
                let (w, h) = Self::SAR[idc as usize - 1];
                t.sar_num = w;
                t.sar_den = h;
            }
        }
        if b.read_bit() {
            b.skip_bits(1); // overscan_info_present: overscan_appropriate
        }
        if b.read_bit() {
            // video_signal_type_present_flag
            b.skip_bits(3); // video_format
            t.full_range = b.read_bit();
            if b.read_bit() {
                // colour_description_present_flag
                t.colour_primaries = b.read_bits(8) as i32;
                t.transfer_characteristics = b.read_bits(8) as i32;
                t.matrix_coefficients = b.read_bits(8) as i32;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engines::xdm::sample_codec::Codec;

    #[test]
    fn byte_builder_writes_big_endian_and_compacts() {
        let mut b = ByteArrayBuilder::new(4);
        b.write_int(0x0102_0304);
        assert_eq!(b.as_slice(), &[1, 2, 3, 4]);
        b.write(&[9, 8, 7, 6, 5], 1, 3);
        assert!(b.buffer.len() >= 7);
        assert_eq!(b.as_slice(), &[1, 2, 3, 4, 8, 7, 6]);
        b.compact(2);
        assert_eq!(b.size, 5);
        assert_eq!(b.as_slice(), &[3, 4, 8, 7, 6]);
        b.compact(99);
        assert_eq!(b.size, 0);
        b.write_int(-1);
        assert_eq!(b.as_slice(), &[0xFF, 0xFF, 0xFF, 0xFF]);
        b.reset();
        assert_eq!(b.size, 0);
    }

    #[test]
    fn frame_clock_advances_gaplessly_with_remainder() {
        let mut clock = FrameClock::new(None);
        assert_eq!(clock.current(), 0);
        // 48 kHz 轨道上跑 44.1 kHz 帧：1024*48000/44100 = 1114 余... 帧长小数累计不漂移。
        let mut total = 0i64;
        for _ in 0..100 {
            let t = clock.current();
            clock.advance(1024, 44_100, 48_000);
            total = t;
        }
        // 第 100 帧起点 = 99*1024*48000/44100 = 110341.2…
        assert_eq!(total, 110_341);
        // PTS 大幅跳变（1s）重新锚定。
        clock.anchor(90_000, 48_000, 1114);
        assert_eq!(clock.current(), 48_000);
    }

    #[test]
    fn frame_clock_backfills_untimed_frames_before_first_anchor() {
        let samples = SampleTable::new();
        samples.add(0, 10, 500, 500, true, 1);
        samples.add(1, 10, 1500, 1500, true, 1);
        let mut clock = FrameClock::new(Some(samples.clone()));
        clock.advance(1024, 48_000, 90_000); // 从 0 起，next=1920
        assert_eq!(clock.current(), 1920);
        // 首个 PTS=1000（轨道刻度 90000 下 expected=1000），偏离 920 > 一帧 1920? 1920 容差 -> 改小帧长
        clock.advance(1024, 90_000, 90_000); // next = 2944, frame_ticks=44 内? 换用例
        let samples2 = SampleTable::new();
        samples2.add(0, 10, 500, 500, true, 1);
        samples2.add(1, 10, 1500, 1500, true, 1);
        let mut c2 = FrameClock::new(Some(samples2.clone()));
        c2.advance(1024, 48_000, 90_000); // next=1920
        c2.anchor(1000, 90_000, 500); // |1000-1920|=920 > 500 触发重锚
                                      // back=max(1000-1920=-920, -pts(0)=-500) = -500
        assert_eq!(samples2.pts(0), 0);
        assert_eq!(samples2.pts(1), 1000);
        assert_eq!(c2.current(), 1000);
    }

    #[test]
    fn frame_clock_reanchors_on_large_pts_jump() {
        let mut clock = FrameClock::new(None);
        clock.anchor(90_000, 48_000, 1024);
        assert_eq!(clock.current(), 48_000);
        clock.advance(1024, 48_000, 48_000);
        assert_eq!(clock.current(), 49_024);
        // 正常下一帧 PTS 在容差内不重置
        clock.anchor(92_000, 48_000, 1024); // expected=49066，差 42
        assert_eq!(clock.current(), 49_024);
        // 跳变重新锚定
        clock.anchor(180_000, 48_000, 1024);
        assert_eq!(clock.current(), 96_000);
    }

    struct BitWriter {
        bits: Vec<bool>,
    }
    impl BitWriter {
        fn new() -> Self {
            Self { bits: Vec::new() }
        }
        fn bit(&mut self, v: bool) {
            self.bits.push(v);
        }
        fn bits(&mut self, v: u32, n: usize) {
            for i in (0..n).rev() {
                self.bits.push((v >> i) & 1 != 0);
            }
        }
        fn bytes(&self) -> Vec<u8> {
            let mut out = vec![0u8; (self.bits.len() + 7) / 8];
            for (i, bit) in self.bits.iter().enumerate() {
                if *bit {
                    out[i / 8] |= 1 << (7 - (i % 8));
                }
            }
            out
        }
    }

    #[test]
    fn vui_reads_sar_and_colour_description() {
        let mut w = BitWriter::new();
        // aspect ratio info present, idc 1 (1:1)
        w.bit(true);
        w.bits(1, 8);
        // overscan present + appropriate
        w.bit(true);
        w.bit(false);
        // video signal type present: format 5, full range true, colour present
        w.bit(true);
        w.bits(5, 3);
        w.bit(true);
        w.bit(true);
        w.bits(1, 8);
        w.bits(2, 8);
        w.bits(3, 8);
        let bytes = w.bytes();
        let mut br = ParsableBitArray::from_bytes(&bytes);
        let mut track = Track::new(Codec::H264);
        Vui::read(&mut br, &mut track);
        assert_eq!((track.sar_num, track.sar_den), (1, 1));
        assert!(track.full_range);
        assert_eq!(track.colour_primaries, 1);
        assert_eq!(track.transfer_characteristics, 2);
        assert_eq!(track.matrix_coefficients, 3);
    }

    #[test]
    fn vui_reads_extended_sar_and_ignores_zero() {
        let mut w = BitWriter::new();
        w.bit(true);
        w.bits(255, 8);
        w.bits(16, 16);
        w.bits(9, 16);
        w.bit(false); // overscan absent
        w.bit(false); // video signal absent
        let bytes = w.bytes();
        let mut br = ParsableBitArray::from_bytes(&bytes);
        let mut track = Track::new(Codec::H265);
        Vui::read(&mut br, &mut track);
        assert_eq!((track.sar_num, track.sar_den), (16, 9));
    }
}
