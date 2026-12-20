//! 逐行移植自 XDM `media/muxer/transmux/es/Ac3Reader.kt`：
//! (Enhanced) AC-3 读取器。帧以 0x0B77 同步字定界；AC-3 帧长来自 frmsizecod 表，E-AC-3 用显式
//! frmsiz。由首帧头合成 dac3/dec3 配置记录；每帧 1536 音频采样（E-AC-3 为 256×块数）。跨 PES
//! 的半帧结转；E-AC-3 的 dependent substream（strmtyp=1）或其它独立子流（substreamid>0）
//! 附属于 substream 0 开启的 access unit，共用时间戳合成一个 MP4 采样。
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

const SAMPLES_PER_FRAME: i64 = 1536;
/// 最大帧：AC-3 1920 个 16 位字，E-AC-3 frmsiz 2048 字。
const MAX_FRAME: usize = 4096;

pub const AC3_SAMPLE_RATES: [i32; 4] = [48000, 44100, 32000, 0];
pub const AC3_SAMPLE_RATES_HALF: [i32; 4] = [24000, 22050, 16000, 0];
pub const AC3_NUM_BLOCKS: [i32; 4] = [1, 2, 3, 6];
/// AC-3 比特率（kbit/s），下标为 bit_rate_code = frmsizecod / 2（A/52 表 5.18）。
pub const AC3_BIT_RATES: [i32; 19] = [
    32, 40, 48, 56, 64, 80, 96, 112, 128, 160, 192, 224, 256, 320, 384, 448, 512, 576, 640,
];
/// 按 acmod 的声道数。
pub const AC3_CHANNELS: [i32; 8] = [2, 1, 2, 3, 3, 4, 4, 5];
/// frmsizecod -> 16 位字数，列 [48k, 44.1k, 32k]（ATSC A/52 表 5.18）。
pub const FRAME_SIZE_TAB: [[i32; 3]; 38] = [
    [64, 69, 96],
    [64, 70, 96],
    [80, 87, 120],
    [80, 88, 120],
    [96, 104, 144],
    [96, 105, 144],
    [112, 121, 168],
    [112, 122, 168],
    [128, 139, 192],
    [128, 140, 192],
    [160, 174, 240],
    [160, 175, 240],
    [192, 208, 288],
    [192, 209, 288],
    [224, 243, 336],
    [224, 244, 336],
    [256, 278, 384],
    [256, 279, 384],
    [320, 348, 480],
    [320, 349, 480],
    [384, 417, 576],
    [384, 418, 576],
    [448, 487, 672],
    [448, 488, 672],
    [512, 557, 768],
    [512, 558, 768],
    [640, 696, 960],
    [640, 697, 960],
    [768, 835, 1152],
    [768, 836, 1152],
    [896, 975, 1344],
    [896, 976, 1344],
    [1024, 1114, 1536],
    [1024, 1115, 1536],
    [1152, 1253, 1728],
    [1152, 1254, 1728],
    [1280, 1393, 1920],
    [1280, 1394, 1920],
];

/// 上游 `Ac3Reader`。
pub struct Ac3Reader {
    sink: Box<dyn SampleSink>,
    track: Track,
    eac3: bool,
    clock: FrameClock,
    configured: bool,
    /// 当前配置的采样率（轨道时间刻度保持首个配置的）。
    rate: i32,
    description_index: i32,
    /// 当前配置的 dac3/dec3 负载 + 采样率，用于识别配置变化。
    config_key: Option<Vec<u8>>,
    /// 正在收集的 access unit：一个 AC-3 帧，或 E-AC-3 独立子流帧及其 dependent 子流（7.1）
    /// 以及后续其它独立子流，它们共用时间戳并合成一个 MP4 采样。
    unit: ByteArrayBuilder,
    unit_ts: i64,
    unit_description: i32,
    pending: ByteArrayBuilder,
    pending_in_sync: bool,
    carried_pts: i64,
}

impl Ac3Reader {
    pub fn new(sink: Box<dyn SampleSink>, eac3: bool) -> Self {
        let track = Track::new(if eac3 { Codec::Eac3 } else { Codec::Ac3 });
        let clock = FrameClock::new(Some(track.samples.clone()));
        Self {
            sink,
            track,
            eac3,
            clock,
            configured: false,
            rate: 0,
            description_index: 1,
            config_key: None,
            unit: ByteArrayBuilder::new(MAX_FRAME * 2),
            unit_ts: 0,
            unit_description: 1,
            pending: ByteArrayBuilder::new(MAX_FRAME),
            pending_in_sync: false,
            carried_pts: -1,
        }
    }

    fn is_sync(b: &[u8], i: usize) -> bool {
        b[i] == 0x0B && b[i + 1] == 0x77
    }

    fn ac3_frame_size(data: &[u8], i: usize) -> i32 {
        let fscod = ((data[i + 4] >> 6) & 3) as usize;
        let frmsizecod = (data[i + 4] & 0x3F) as usize;
        if fscod >= 3 || frmsizecod >= FRAME_SIZE_TAB.len() {
            return -1;
        }
        FRAME_SIZE_TAB[frmsizecod][fscod] * 2
    }

    fn eac3_frame_size(data: &[u8], i: usize) -> i32 {
        let frmsiz = ((data[i + 2] & 0x07) as i32) << 8 | (data[i + 3] as i32 & 0xFF);
        (frmsiz + 1) * 2
    }

    fn eac3_samples(b: &[u8], i: usize) -> i32 {
        let fscod = (b[i + 4] >> 6) & 3;
        let blocks = if fscod == 3 {
            6
        } else {
            AC3_NUM_BLOCKS[((b[i + 4] >> 4) & 3) as usize]
        };
        blocks * 256
    }

    fn configure(track: &mut Track, data: &[u8], i: usize) -> bool {
        if i + 8 > data.len() {
            return false;
        }
        if ((data[i + 5] >> 3) & 0x1F) > 10 {
            Self::configure_eac3(track, data, i)
        } else {
            Self::configure_ac3(track, data, i)
        }
    }

    fn configure_ac3(track: &mut Track, data: &[u8], i: usize) -> bool {
        let mut bit = ParsableBitArray::from_bytes(&data[i + 4..std::cmp::min(i + 8, data.len())]);
        let fscod = bit.read_bits(2) as usize;
        let frmsizecod = bit.read_bits(6) as i32;
        let bsid = bit.read_bits(5) as i32;
        let bsmod = bit.read_bits(3) as i32;
        let acmod = bit.read_bits(3) as usize;
        if (acmod & 0x1) != 0 && acmod != 0x1 {
            bit.skip_bits(2); // cmixlev
        }
        if (acmod & 0x4) != 0 {
            bit.skip_bits(2); // surmixlev
        }
        if acmod == 0x2 {
            bit.skip_bits(2); // dsurmod
        }
        let lfeon = if bit.read_bit() { 1 } else { 0 };
        let bit_rate_code = (frmsizecod >> 1) as usize;
        // bsid 9 与 10 是半采样率、四分之一采样率变体（A/52 附录）。
        let shift = std::cmp::max(0, bsid - 8) as u32;
        track.sample_rate = if fscod < AC3_SAMPLE_RATES.len() {
            AC3_SAMPLE_RATES[fscod] >> shift
        } else {
            0
        };
        track.channel_count = AC3_CHANNELS.get(acmod).copied().unwrap_or(0) + lfeon;
        if track.codec == Codec::Eac3 {
            // E-AC-3 流的 AC-3 核心：轨道是 ec-3，所以核心描述进 dec3（data_rate 由比特率码
            // 得来，bsid 9/10 时随采样率减半/四分之一，与 ffmpeg 一致）。
            let kbps = AC3_BIT_RATES.get(bit_rate_code).copied().unwrap_or(0) >> shift;
            track.decoder_config_record = Some(Self::dec3(
                fscod as i32,
                bsid,
                bsmod,
                acmod as i32,
                lfeon,
                kbps,
            ));
            return true;
        }
        // dac3: fscod(2) bsid(5) bsmod(3) acmod(3) lfeon(1) bit_rate_code(5) reserved(5)
        let mut v = 0i32;
        v = (v << 2) | fscod as i32;
        v = (v << 5) | bsid;
        v = (v << 3) | bsmod;
        v = (v << 3) | acmod as i32;
        v = (v << 1) | lfeon;
        v = (v << 5) | bit_rate_code as i32;
        v <<= 5; // reserved
        track.decoder_config_record = Some(vec![(v >> 16) as u8, (v >> 8) as u8, v as u8]);
        true
    }

    fn configure_eac3(track: &mut Track, data: &[u8], i: usize) -> bool {
        // 只解析 dec3 所需的 E-AC-3 BSI。
        let mut bit = ParsableBitArray::from_bytes(&data[i + 2..std::cmp::min(i + 8, data.len())]);
        bit.skip_bits(2); // strmtyp
        bit.skip_bits(3); // substreamid
        bit.skip_bits(11); // frmsiz
        let fscod = bit.read_bits(2) as usize;
        let sr: i32;
        let numblkscod: usize;
        if fscod == 3 {
            let fscod2 = bit.read_bits(2) as usize;
            sr = AC3_SAMPLE_RATES_HALF.get(fscod2).copied().unwrap_or(0);
            numblkscod = 3;
        } else {
            sr = AC3_SAMPLE_RATES.get(fscod).copied().unwrap_or(0);
            numblkscod = bit.read_bits(2) as usize;
        }
        let acmod = bit.read_bits(3) as usize;
        let lfeon = if bit.read_bit() { 1 } else { 0 };
        let bsid = bit.read_bits(5) as i32;
        track.sample_rate = sr;
        track.channel_count = AC3_CHANNELS.get(acmod).copied().unwrap_or(0) + lfeon;
        let samples = (if fscod == 3 {
            6
        } else {
            AC3_NUM_BLOCKS.get(numblkscod).copied().unwrap_or(0)
        }) * 256;
        // data_rate 按 ffmpeg 的写法：该帧的比特率（kbit/s）。
        let kbps = if samples > 0 {
            (Self::eac3_frame_size(data, i) as i64 * 8 * sr as i64 / samples as i64 / 1000) as i32
        } else {
            0
        };
        track.decoder_config_record =
            Some(Self::dec3(fscod as i32, bsid, 0, acmod as i32, lfeon, kbps));
        true
    }

    /// 单独立子流的 dec3（ETSI TS 102 366 F.6）：data_rate(13) num_ind_sub(3) = 0，
    /// 然后 fscod(2) bsid(5) reserved(1) asvc(1) bsmod(3) acmod(3) lfeon(1) reserved(3)
    /// num_dep_sub(4) reserved(1)。
    fn dec3(
        fscod: i32,
        bsid: i32,
        bsmod: i32,
        acmod: i32,
        lfeon: i32,
        data_rate_kbps: i32,
    ) -> Vec<u8> {
        let data_rate = data_rate_kbps.clamp(0, 0x1FFF);
        let b0 = ((data_rate >> 5) & 0xFF) as u8;
        let b1 = (((data_rate & 0x1F) << 3) | 0) as u8; // num_ind_sub - 1 = 0
        let mut s = 0i32;
        s = (s << 2) | fscod;
        s = (s << 5) | bsid;
        s = s << 1; // reserved
        s = s << 1; // asvc
        s = (s << 3) | bsmod;
        s = (s << 3) | acmod;
        s = (s << 1) | lfeon;
        s <<= 3; // reserved
                 // s 为 19 位；num_dep_sub(4)+reserved(1)=0 补成 24 位。
        s <<= 5;
        vec![b0, b1, (s >> 16) as u8, (s >> 8) as u8, s as u8]
    }

    fn emit_unit(&mut self) {
        if self.unit.size == 0 {
            return;
        }
        let file_offset = self
            .sink
            .write_sample_data(&self.unit.buffer, 0, self.unit.size);
        self.track.samples.add(
            file_offset,
            self.unit.size as i32,
            self.unit_ts,
            self.unit_ts,
            true,
            self.unit_description,
        );
        self.unit.reset();
    }

    /// 读取 `i` 处帧的配置。首个配置初始化轨道；之后不同的配置（另一采样率或声道布局的广告）
    /// 冻结首配置的 sample entry，并让后续采样指向自己的 entry。请帧头不可用返回 false。
    fn update_config(&mut self, buf: &[u8], i: usize, end: usize) -> bool {
        if i + 8 > end {
            return self.configured;
        }
        let mut probe = Track::new(self.track.codec);
        if !Self::configure(&mut probe, buf, i) {
            return false;
        }
        if probe.sample_rate <= 0 {
            return false;
        }
        // dec3 的 data_rate（前 13 位）只是提示：其它大小的帧不算另一个配置。
        let record = probe.decoder_config_record.clone().unwrap_or_default();
        let described: Vec<u8> = if self.eac3 && record.len() > 2 {
            record[2..].to_vec()
        } else {
            record
        };
        let mut key = described;
        key.push((probe.sample_rate >> 8) as u8);
        key.push(probe.sample_rate as u8);
        if self.config_key.as_deref() == Some(key.as_slice()) {
            return true;
        }
        if !self.configured {
            Self::configure(&mut self.track, buf, i);
            self.track.timescale = self.track.sample_rate;
            self.configured = true;
        } else {
            if self.track.sample_entry_box.is_none() {
                self.track.sample_entry_box = SampleEntries::build(&self.track);
            }
            if let Some(entry) = SampleEntries::build(&probe) {
                self.description_index = self.track.description_index_for(&entry);
            }
            eprintln!(
                "XDM {} config changed to {} Hz, {} ch (sample entry {})",
                self.track.codec, probe.sample_rate, probe.channel_count, self.description_index
            );
        }
        self.config_key = Some(key);
        self.rate = probe.sample_rate;
        true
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

        while i + 6 <= end {
            if !Self::is_sync(buf, i) {
                i += 1;
                in_sync = false;
                continue;
            }
            // AC-3 还是 E-AC-3 按每帧的 bsid 决定，与 ffmpeg 相同：E-AC-3 流可带 AC-3 核心
            // （Blu-ray 7.1：AC-3 帧 + E-AC-3 dependent substream）。
            let bsid = ((buf[i + 5] >> 3) & 0x1F) as i32;
            let is_eac3 = bsid > 10;
            if bsid > 16 || (is_eac3 && ((buf[i + 2] >> 6) & 3) == 3) {
                i += 1;
                in_sync = false;
                continue;
            }
            let frame_size = if is_eac3 {
                Self::eac3_frame_size(buf, i)
            } else {
                Self::ac3_frame_size(buf, i)
            };
            if frame_size <= 0 {
                i += 1;
                in_sync = false;
                continue;
            }
            let frame_size = frame_size as usize;
            if i + frame_size > end {
                break; // 不完整：在下面结转
            }
            // 0x0B77 也会出现在帧数据里：扫描到的头需要后继确认。
            if !in_sync && i + frame_size + 2 <= end && !Self::is_sync(buf, i + frame_size) {
                i += 1;
                continue;
            }

            // E-AC-3：dependent substream（strmtyp 1）或另一独立子流（substreamid > 0）
            // 属于 substream 0 已开启的 access unit。
            let part_of_unit =
                is_eac3 && (((buf[i + 2] >> 6) & 3) == 1 || ((buf[i + 2] >> 3) & 7) != 0);
            if part_of_unit {
                if self.unit.size > 0 {
                    self.unit.write(buf, i, frame_size);
                }
                i += frame_size;
                in_sync = true;
                continue;
            }
            self.emit_unit();
            if !self.update_config(buf, i, end) {
                i += 1;
                in_sync = false;
                continue;
            }
            let timescale = self.track.timescale;
            let samples = if is_eac3 {
                Self::eac3_samples(buf, i)
            } else {
                SAMPLES_PER_FRAME as i32
            };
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
            self.unit.write(buf, i, frame_size);
            self.clock.advance(samples, self.rate, timescale);
            i += frame_size;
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

impl ElementaryStreamReader for Ac3Reader {
    fn track(&self) -> &Track {
        &self.track
    }
    fn track_mut(&mut self) -> &mut Track {
        &mut self.track
    }
    fn consume(&mut self, data: &[u8], offset: usize, length: usize, pts: i64, dts: i64) {
        Ac3Reader::consume(self, data, offset, length, pts, dts);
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

    /// 最小 AC-3 帧：48 kHz、frmsizecod=0（128 字节）、bsid=8、stereo acmod=2、lfe=0。
    fn ac3_frame(fill: u8) -> Vec<u8> {
        let mut f = vec![fill; 128];
        f[0] = 0x0B;
        f[1] = 0x77;
        f[2] = 0;
        f[3] = 0;
        f[4] = 0; // fscod=0, frmsizecod=0
        f[5] = 8 << 3; // bsid=8, bsmod=0
        f[6] = 2 << 5; // acmod=2, skip dsurmod(2), lfeon=0
        f
    }

    /// 最小 E-AC-3 帧：64 字节，strmtyp/substreamid 由参数给定，48 kHz、1 块（256 采样）、
    /// acmod=2 + lfeon=1、bsid=16。
    fn eac3_frame(strmtyp: u8, substreamid: u8, fill: u8) -> Vec<u8> {
        let mut f = vec![fill; 64];
        let frmsiz = 64 / 2 - 1; // 31 = 0x01F
        f[0] = 0x0B;
        f[1] = 0x77;
        f[2] = (strmtyp << 6) | (substreamid << 3) | ((frmsiz >> 8) as u8 & 0x07);
        f[3] = (frmsiz & 0xFF) as u8;
        // fscod=0, numblkscod=0, acmod=2, lfeon=1
        f[4] = (2 << 1) | 1;
        f[5] = 16 << 3; // bsid=16
        f
    }

    #[test]
    fn ac3_frames_emit_with_dac3_and_clock() {
        let sink = Rc::new(RefCell::new(Vec::new()));
        let mut reader = Ac3Reader::new(Box::new(SharedSink(sink.clone())), false);
        let f1 = ac3_frame(0x11);
        let f2 = ac3_frame(0x22);
        let mut stream = vec![0x99];
        stream.extend_from_slice(&f1);
        stream.extend_from_slice(&f2);
        reader.consume(&stream, 0, stream.len(), 90_000, -1);
        reader.finish();
        let track = reader.track();
        assert_eq!(track.codec, Codec::Ac3);
        assert_eq!(track.sample_rate, 48_000);
        assert_eq!(track.channel_count, 2);
        assert_eq!(track.timescale, 48_000);
        assert_eq!(
            track.decoder_config_record.as_deref(),
            Some(&[0x10, 0x10, 0x00][..])
        );
        assert_eq!(track.samples.size(), 2);
        assert_eq!(track.samples.pts(0), 48_000);
        assert_eq!(track.samples.pts(1), 49_536);
        assert_eq!(track.samples.sample_size(0) as usize, 128);
        assert_eq!(*sink.borrow(), [f1, f2].concat());
    }

    #[test]
    fn eac3_groups_dependent_substream_into_one_unit() {
        let sink = Rc::new(RefCell::new(Vec::new()));
        let mut reader = Ac3Reader::new(Box::new(SharedSink(sink.clone())), true);
        let ind1 = eac3_frame(0, 0, 0xA1);
        let dep1 = eac3_frame(1, 0, 0xB1);
        let ind2 = eac3_frame(0, 0, 0xA2);
        let dep2 = eac3_frame(1, 0, 0xB2);
        // 多来一个独立的第二子流（substreamid=1），也应并入同一 unit 而不单独出样。
        let sub = eac3_frame(0, 1, 0xC2);
        let mut stream = Vec::new();
        for f in [&ind1, &dep1, &ind2, &dep2, &sub] {
            stream.extend_from_slice(f);
        }
        reader.consume(&stream, 0, stream.len(), 0, -1);
        reader.finish();
        let track = reader.track();
        assert_eq!(track.codec, Codec::Eac3);
        assert_eq!(track.sample_rate, 48_000);
        assert_eq!(track.channel_count, 3);
        assert_eq!(track.timescale, 48_000);
        // data_rate = 64*8*48000/256/1000 = 96 kbps -> b0=3,b1=0；dec3 其余位由参数决定。
        assert_eq!(
            track.decoder_config_record.as_deref(),
            Some(&[0x03, 0x00, 0x20, 0x05, 0x00][..])
        );
        assert_eq!(track.samples.size(), 2);
        assert_eq!(track.samples.sample_size(0) as usize, 128);
        assert_eq!(track.samples.sample_size(1) as usize, 192);
        assert_eq!(track.samples.pts(0), 0);
        assert_eq!(track.samples.pts(1), 256);
        let mut expected = Vec::new();
        for f in [&ind1, &dep1, &ind2, &dep2, &sub] {
            expected.extend_from_slice(f);
        }
        assert_eq!(*sink.borrow(), expected);
        // 注意 dep2 与 ind2 的时间戳相同（同属一个 unit），第二个 unit 的 PTS 在 256 采样后。
    }

    #[test]
    fn ac3_frame_split_across_pes_and_finish_flushes_unit() {
        let sink = Rc::new(RefCell::new(Vec::new()));
        let mut reader = Ac3Reader::new(Box::new(SharedSink(sink.clone())), false);
        let f1 = ac3_frame(0x51);
        let f2 = ac3_frame(0x52);
        reader.consume(&f1[..50], 0, 50, 90_000, -1);
        let mut rest = f1[50..].to_vec();
        rest.extend_from_slice(&f2);
        reader.consume(&rest, 0, rest.len(), 96_000, -1);
        // 最后一帧仍在 unit 中，finish 才写出。
        assert_eq!(sink.borrow().len(), 128);
        reader.finish();
        let track = reader.track();
        assert_eq!(track.samples.size(), 2);
        assert_eq!(track.samples.pts(0), 48_000);
        // 第二帧 PTS 96000 -> 51200，偏离累计 49536 超过两帧之一？按 FrameClock 重锚定。
        assert_eq!(track.samples.pts(1), 51_200);
        assert_eq!(*sink.borrow(), [f1, f2].concat());
    }

    #[test]
    fn eac3_config_change_gets_second_description() {
        let sink = Rc::new(RefCell::new(Vec::new()));
        let mut reader = Ac3Reader::new(Box::new(SharedSink(sink.clone())), true);
        let a1 = eac3_frame(0, 0, 0x01);
        let a2 = eac3_frame(1, 0, 0x02);
        // 第二配置：44.1 kHz 的 E-AC-3 帧，fscod=1、同样 64 字节；
        // 这里只验证不同采样率触发新 sample entry。
        let mut b1 = eac3_frame(0, 0, 0x03);
        b1[4] = (1 << 6) | (2 << 1) | 1;
        let mut b2 = eac3_frame(1, 0, 0x04);
        b2[4] = (1 << 6) | (2 << 1) | 1;
        let mut stream = Vec::new();
        for f in [&a1, &a2, &b1, &b2] {
            stream.extend_from_slice(f);
        }
        reader.consume(&stream, 0, stream.len(), 0, -1);
        reader.finish();
        let track = reader.track();
        assert_eq!(track.samples.size(), 2);
        assert_eq!(track.samples.description_index(0), 1);
        assert_eq!(track.samples.description_index(1), 2);
        assert_eq!(track.additional_sample_entries.len(), 1);
        // 轨道自身保持首个配置
        assert_eq!(track.sample_rate, 48_000);
    }
}
