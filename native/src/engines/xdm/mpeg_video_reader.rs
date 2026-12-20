//! 逐行移植自 XDM `media/muxer/transmux/es/MpegVideoReader.kt`：
//! MPEG-1/2 视频（ISO/IEC 11172-2 / 13818-2，TS stream types 0x01/0x02）与 MPEG-4 Part 2
//! visual（ISO/IEC 14496-2，stream type 0x10）基本流读取器。它们是起始码流：
//! `00 00 01 xx`，xx 命名单元。MP4 `mp4v` 采样是一整幅带起始码的图像；首幅图像之前的流头
//! （MPEG-1/2 sequence header + extensions、MPEG-4 VOS/VO/VOL）是 DecoderSpecificInfo，
//! 与 ffmpeg 的 parser 拆分相同。
//!
//! 与 H.264 一样，字节流跨 PES 连续：图像由起始码定界，PES 的 PTS 属于在该 PES 中开始的
//! 首幅图像，没有时间戳的 PES 中的图像使用上一帧间隔外推。
//!
//! 上游：XDM https://github.com/subhra74/xdm
//! Copyright 2026 Subhra Das Gupta
//! SPDX-License-Identifier: GPL-3.0-or-later WITH AdditionRef-XDM-Android-Official-Store-Builds
//! 本项目按 AGPL-3.0-or-later 兼容方式并入，保留上游版权与许可声明。

use super::codec_boxes::{CodecBoxes, OTI_MPEG1_VIDEO, OTI_MPEG2_VIDEO, OTI_MPEG4_VISUAL};
use super::dts_inference::{back_fill_leading, DtsInference};
use super::es_common::{ByteArrayBuilder, ElementaryStreamReader, SampleSink};
use super::sample_codec::Codec;
use super::sample_entries::SampleEntries;
use super::sample_track::Track;
use super::transmux_io::{find_start_code, ParsableBitArray};

const NO_TS: i64 = i64::MIN;
/// MPEG-4 Part 2 的 pixel aspect ratio，对应 aspect_ratio_info 1..5。
const PAR: [(i32, i32); 5] = [(1, 1), (12, 11), (10, 11), (16, 11), (40, 33)];
/// MPEG-1 pel aspect ratio（height/width，1..14，11172-2 2.4.3.2）。
const MPEG1_PEL_ASPECT: [f64; 14] = [
    1.0, 0.6735, 0.7031, 0.7615, 0.8055, 0.8437, 0.8935, 0.9157, 0.9815, 1.0255, 1.0695, 1.0950,
    1.1575, 1.2015,
];

/// 上游 `MpegVideoReader`。
pub struct MpegVideoReader {
    sink: Box<dyn SampleSink>,
    track: Track,
    mpeg4: bool,
    /// 从当前单元的起始码起（含起始码）的字节。
    pending: ByteArrayBuilder,
    synced: bool,
    unit_pts: i64,
    unit_dts: i64,
    pes_pts: i64,
    pes_dts: i64,
    /// PES（单元、图像）是否自带 DTS，而不仅仅是 PTS。
    pes_dts_given: bool,
    unit_dts_given: bool,
    dts_given: bool,
    dts_inference: DtsInference,
    // ---- 正在组装的图像 ----
    picture: ByteArrayBuilder,
    has_picture: bool,
    keyframe: bool,
    /// 目前已有的 section（section_start），当前图像开始的 section，以及最后一个由 I 图像开启的 section。
    section: i32,
    picture_section: i32,
    keyframe_section: i32,
    /// 首个 I 图像之前被丢弃的图像数。
    pub dropped_leading: i32,
    pts: i64,
    dts: i64,
    /// picture 中位于图像/VOP 起始码之前的字节数（流头，若以流头开始）。
    header_bytes: i32,
    last_pts: i64,
    last_dts: i64,
    /// 已写出一幅带 PES 时间戳的图像。
    timed: bool,
    last_interval: i64,
    description_index: i32,
    config: Option<Vec<u8>>,
}

impl MpegVideoReader {
    pub fn new(sink: Box<dyn SampleSink>, mpeg4: bool) -> Self {
        let track = Track::new(if mpeg4 {
            Codec::Mpeg4Visual
        } else {
            Codec::MpegVideo
        });
        let dts_inference = DtsInference::new(track.samples.clone());
        Self {
            sink,
            track,
            mpeg4,
            pending: ByteArrayBuilder::new(256 * 1024),
            synced: false,
            unit_pts: NO_TS,
            unit_dts: NO_TS,
            pes_pts: NO_TS,
            pes_dts: NO_TS,
            pes_dts_given: false,
            unit_dts_given: false,
            dts_given: false,
            dts_inference,
            picture: ByteArrayBuilder::new(256 * 1024),
            has_picture: false,
            keyframe: false,
            section: 0,
            picture_section: 0,
            keyframe_section: -1,
            dropped_leading: 0,
            pts: NO_TS,
            dts: NO_TS,
            header_bytes: -1,
            last_pts: NO_TS,
            last_dts: NO_TS,
            timed: false,
            last_interval: 0,
            description_index: 1,
            config: None,
        }
    }

    pub fn consume(&mut self, data: &[u8], offset: usize, length: usize, pts: i64, dts: i64) {
        if pts >= 0 {
            self.pes_pts = pts;
            self.pes_dts = if dts >= 0 { dts } else { pts };
            self.pes_dts_given = dts >= 0;
        }
        let scan_from_init = self.pending.size.saturating_sub(3);
        self.pending.write(data, offset, length);
        let end = self.pending.size;
        // 把缓冲临时取出，避免 &mut self 与指向 self.pending.buffer 的切片重叠。
        let buf = std::mem::take(&mut self.pending.buffer);
        let mut scan_from = scan_from_init;
        let mut unit_start: i32 = if self.synced { 0 } else { -1 };
        loop {
            let sc = find_start_code(&buf, scan_from, end);
            if sc >= end || sc + 3 >= end {
                break; // 代码字节也必须已经到达
            }
            if unit_start >= 0 && sc > unit_start as usize {
                self.on_unit(&buf, unit_start as usize, sc);
            }
            self.synced = true;
            unit_start = sc as i32;
            scan_from = sc + 3;
            self.unit_pts = self.pes_pts;
            self.unit_dts = self.pes_dts;
            self.unit_dts_given = self.pes_dts_given;
            self.pes_pts = NO_TS;
            self.pes_dts = NO_TS;
        }
        self.pending.buffer = buf;
        if unit_start < 0 {
            self.pending.compact(end.saturating_sub(3));
        } else {
            self.pending.compact(unit_start as usize);
        }
        self.pes_pts = NO_TS;
        self.pes_dts = NO_TS;
    }

    /// 一个单元，`00 00 01 code ...`，位于 `b[s..e]`。
    fn on_unit(&mut self, b: &[u8], s: usize, e: usize) {
        let code = b[s + 3];
        let is_picture = if self.mpeg4 {
            code == 0xB6
        } else {
            code == 0x00
        };
        // 图像之后的流头（sequence/GOP、VOS/VO/VOL/GOV）开启下一幅图像的单元。
        let is_header = if self.mpeg4 {
            code == 0xB0 || code == 0xB3 || code == 0xB5 || code <= 0x2F
        } else {
            code == 0xB3 || code == 0xB8
        };
        if (is_picture || is_header) && self.has_picture {
            self.emit_picture();
        }
        if self.unit_pts != NO_TS && self.pts == NO_TS {
            self.pts = self.unit_pts;
            self.dts = self.unit_dts;
            self.dts_given = self.unit_dts_given;
        }
        self.unit_pts = NO_TS;
        self.unit_dts = NO_TS;
        if self.picture.size == 0 {
            self.header_bytes = if is_picture { -1 } else { 0 };
        }
        if is_picture {
            if self.header_bytes == 0 {
                self.header_bytes = self.picture.size as i32;
            }
            if !self.has_picture {
                self.picture_section = self.section;
            }
            self.has_picture = true;
            if e - s > 5 {
                self.keyframe = if self.mpeg4 {
                    ((b[s + 4] >> 6) & 3) == 0 // vop_coding_type I
                } else {
                    ((b[s + 5] >> 3) & 7) == 1 // picture_coding_type I
                };
            }
        }
        self.picture.write(b, s, e - s);
    }

    /// 与 H.264/H.265 相同：目前为止送入的单元与图像属于上一 section，现在写出。
    pub fn section_start(&mut self) {
        if self.synced && self.pending.size > 4 {
            let tail = self.pending.buffer[..self.pending.size].to_vec();
            self.on_unit(&tail, 0, tail.len());
        }
        self.pending.reset();
        self.emit_picture();
        self.section += 1;
    }

    fn emit_picture(&mut self) {
        if !self.has_picture {
            self.picture.reset();
            return;
        }
        if self.header_bytes > 0 {
            let headers = self.picture.buffer[..self.header_bytes as usize].to_vec();
            self.update_config(&headers);
        }
        // 各自 section 首个 I 图像之前的图像会被丢弃，与 ffmpeg 的 stream copy 在流开始时丢弃
        // 非关键帧一致。
        let opened = self.picture_section == self.keyframe_section;
        if self.config.is_some() && !opened && !self.keyframe {
            self.dropped_leading += 1;
        }
        if self.config.is_some() && (opened || self.keyframe) {
            self.keyframe_section = self.picture_section;
            let mut p = self.pts;
            let mut d = self.dts;
            let real = p != NO_TS;
            if p == NO_TS {
                let step = if self.last_interval > 0 {
                    self.last_interval
                } else {
                    3600
                };
                d = if self.last_dts != NO_TS {
                    self.last_dts + step
                } else {
                    0
                };
                p = if self.last_pts != NO_TS {
                    d + (self.last_pts - self.last_dts)
                } else {
                    d
                };
            }
            if real && !self.timed && self.track.samples.size() > 0 {
                // 流首个时间戳之前的图像：排到它之前。
                back_fill_leading(&self.track.samples, self.track.samples.size(), d, 3600);
            } else if self.last_dts != NO_TS && d > self.last_dts {
                self.last_interval = d - self.last_dts;
            }
            if real {
                self.timed = true;
            }
            self.last_pts = p;
            self.last_dts = d;
            let at = self
                .sink
                .write_sample_data(&self.picture.buffer, 0, self.picture.size);
            self.track.samples.add(
                at,
                self.picture.size as i32,
                p,
                d,
                self.keyframe,
                self.description_index,
            );
            if real {
                self.dts_inference.added(
                    self.track.samples.size() - 1,
                    p,
                    d,
                    self.dts_given,
                    self.picture_section,
                );
            } else {
                self.track.guessed_timestamps += 1;
                self.dts_inference.interrupted();
            }
        }
        // 首个流头之前的图像无法解码：丢弃。
        self.picture.reset();
        self.has_picture = false;
        self.keyframe = false;
        self.pts = NO_TS;
        self.dts = NO_TS;
        self.dts_given = false;
        self.header_bytes = -1;
    }

    /// 图像之前出现的流头：首组配置初始化轨道；变化了的配置增加一个 sample entry。
    fn update_config(&mut self, headers: &[u8]) {
        let dsi = if self.mpeg4 {
            Self::mpeg4_headers(headers)
        } else {
            Self::mpeg12_headers(headers)
        };
        if self.config.as_deref() == Some(dsi.as_slice()) {
            return;
        }
        let mut probe = Track::new(self.track.codec);
        let ok = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            if self.mpeg4 {
                Self::parse_vol(&dsi, &mut probe)
            } else {
                Self::parse_sequence(&dsi, &mut probe)
            }
        }))
        .unwrap_or(false);
        if !ok {
            return;
        }
        probe.decoder_config_record = Some(dsi.clone());
        if self.config.is_none() {
            self.track.width = probe.width;
            self.track.height = probe.height;
            self.track.object_type_indication = probe.object_type_indication;
            self.track.sar_num = probe.sar_num;
            self.track.sar_den = probe.sar_den;
            self.track.decoder_config_record = Some(dsi.clone());
        } else {
            if self.track.sample_entry_box.is_none() {
                self.track.sample_entry_box = SampleEntries::build(&self.track);
            }
            if let Some(entry) = SampleEntries::build(&probe) {
                self.description_index = self.track.description_index_for(&entry);
            }
            eprintln!(
                "{} stream headers changed to {}x{} (sample entry {})",
                self.track.codec, probe.width, probe.height, self.description_index
            );
        }
        self.config = Some(dsi);
    }

    /// 直到 GOV 头（含之前）的 VOS/VO/VOL（与 user data），同 ffmpeg MPEG-4 parser 的拆分。
    fn mpeg4_headers(h: &[u8]) -> Vec<u8> {
        let mut i = 0usize;
        loop {
            let sc = find_start_code(h, i, h.len());
            if sc >= h.len() || sc + 3 >= h.len() {
                return h.to_vec();
            }
            if h[sc + 3] == 0xB3 {
                return h[..sc].to_vec();
            }
            i = sc + 3;
        }
    }

    /// sequence header 及其 extensions，不含后面的 GOP header 或 user data。
    fn mpeg12_headers(h: &[u8]) -> Vec<u8> {
        let mut i = 0usize;
        let mut end = h.len();
        loop {
            let sc = find_start_code(h, i + 1, h.len());
            if sc >= h.len() || sc + 3 >= h.len() {
                break;
            }
            let code = h[sc + 3];
            if code != 0xB5 {
                end = sc;
                break;
            }
            i = sc;
        }
        h[..end].to_vec()
    }

    /// MPEG-1/2 sequence header（MPEG-2 另加 sequence extension）：画面尺寸与 object type。
    fn parse_sequence(h: &[u8], t: &mut Track) -> bool {
        if h.len() < 12 || h[3] != 0xB3 {
            return false;
        }
        let mut bits = ParsableBitArray::from_bytes(&h[4..]);
        let mut width = bits.read_bits(12) as i32;
        let mut height = bits.read_bits(12) as i32;
        let aspect_code = bits.read_bits(4) as i32;
        let mut mpeg2 = false;
        // sequence extension（extension_start_code_identifier 1）使其成为 MPEG-2。
        let mut i = 4usize;
        loop {
            let sc = find_start_code(h, i, h.len());
            if sc >= h.len() || sc + 6 > h.len() {
                break;
            }
            if h[sc + 3] == 0xB5 && ((h[sc + 4] >> 4) & 0xF) == 1 {
                mpeg2 = true;
                let mut ext = ParsableBitArray::from_bytes(&h[sc + 4..]);
                ext.skip_bits(4 + 8 + 1 + 2); // id, profile_and_level, progressive, chroma_format
                width |= (ext.read_bits(2) as i32) << 12;
                height |= (ext.read_bits(2) as i32) << 12;
                break;
            }
            i = sc + 3;
        }
        if width == 0 || height == 0 {
            return false;
        }
        t.width = width;
        t.height = height;
        t.object_type_indication = if mpeg2 {
            CodecBoxes::OTI_MPEG2_VIDEO
        } else {
            CodecBoxes::OTI_MPEG1_VIDEO
        };
        // MPEG-2 编码显示宽高比（13818-2 表 6-3）；sample aspect 由尺寸导出。
        if mpeg2 {
            let dar = match aspect_code {
                1 => Some((0, 0)),
                2 => Some((4, 3)),
                3 => Some((16, 9)),
                4 => Some((221, 100)),
                _ => None,
            };
            if let Some((a, b)) = dar {
                if a == 0 {
                    Self::set_sar(t, 1, 1);
                } else {
                    Self::set_sar(t, a * height, b * width);
                }
            }
        } else if (1..=14).contains(&aspect_code) {
            // MPEG-1 编码 pel aspect ratio（height/width，11172-2 2.4.3.2）；与 ffmpeg 相同：
            // 1/ratio，分子分母 <= 255。
            let (n, d) = Self::rational(1.0 / MPEG1_PEL_ASPECT[(aspect_code - 1) as usize], 255);
            Self::set_sar(t, n, d);
        }
        true
    }

    /// MPEG-4 Part 2：画面尺寸来自 video_object_layer 头（ISO/IEC 14496-2 6.2.3）。
    fn parse_vol(h: &[u8], t: &mut Track) -> bool {
        let mut i = 0usize;
        loop {
            let sc = find_start_code(h, i, h.len());
            if sc >= h.len() || sc + 4 >= h.len() {
                return false;
            }
            let code = h[sc + 3];
            if (0x20..=0x2F).contains(&code) {
                let mut b = ParsableBitArray::from_bytes(&h[sc + 4..]);
                b.skip_bits(1); // random_accessible_vol
                b.skip_bits(8); // video_object_type_indication
                if b.read_bit() {
                    b.skip_bits(4 + 3); // is_object_layer_identifier: verid, priority
                }
                let aspect = b.read_bits(4); // aspect_ratio_info（14496-2 表 6-12）
                match aspect {
                    0xF => {
                        let n = b.read_bits(8) as i32;
                        let d = b.read_bits(8) as i32;
                        Self::set_sar(t, n, d);
                    }
                    1..=5 => {
                        let (n, d) = PAR[(aspect - 1) as usize];
                        Self::set_sar(t, n, d);
                    }
                    _ => {}
                }
                if b.read_bit() {
                    // vol_control_parameters
                    b.skip_bits(2 + 1); // chroma_format, low_delay
                    if b.read_bit() {
                        b.skip_bits(15 + 1 + 15 + 1 + 15 + 1 + 3 + 11 + 1 + 15 + 1);
                        // vbv_parameters
                    }
                }
                if b.read_bits(2) != 0 {
                    return false; // video_object_layer_shape：仅矩形
                }
                b.skip_bits(1); // marker
                let resolution = b.read_bits(16); // vop_time_increment_resolution
                b.skip_bits(1); // marker
                if b.read_bit() {
                    // fixed_vop_rate
                    let mut n = 0usize;
                    let mut r = resolution as i64 - 1;
                    while r > 0 {
                        n += 1;
                        r >>= 1;
                    }
                    b.skip_bits(std::cmp::max(1, n)); // fixed_vop_time_increment
                }
                b.skip_bits(1);
                let width = b.read_bits(13) as i32;
                b.skip_bits(1);
                let height = b.read_bits(13) as i32;
                if width == 0 || height == 0 {
                    return false;
                }
                t.width = width;
                t.height = height;
                t.object_type_indication = CodecBoxes::OTI_MPEG4_VISUAL;
                return true;
            }
            i = sc + 3;
        }
    }

    /// 最接近 `x` 且分子分母均不超过 `max` 的分数（连分数）。
    fn rational(x: f64, max: i32) -> (i32, i32) {
        let mut best_n = (x + 0.5).floor() as i32;
        best_n = best_n.clamp(1, max);
        let mut best_d = 1;
        let mut h0 = 0i64;
        let mut h1 = 1i64;
        let mut k0 = 1i64;
        let mut k1 = 0i64;
        let mut v = x;
        for _ in 0..20 {
            let a = v.floor() as i64;
            let h2 = a * h1 + h0;
            let k2 = a * k1 + k0;
            if h2 > max as i64 || k2 > max as i64 {
                return (best_n, best_d);
            }
            best_n = h2 as i32;
            best_d = k2 as i32;
            h0 = h1;
            h1 = h2;
            k0 = k1;
            k1 = k2;
            let frac = v - a as f64;
            if frac < 1e-9 {
                return (best_n, best_d);
            }
            v = 1.0 / frac;
        }
        (best_n, best_d)
    }

    fn set_sar(t: &mut Track, num: i32, den: i32) {
        if num <= 0 || den <= 0 {
            return;
        }
        let mut a = num;
        let mut b = den;
        while b != 0 {
            let r = a % b;
            a = b;
            b = r;
        }
        t.sar_num = num / a;
        t.sar_den = den / a;
    }
}

impl ElementaryStreamReader for MpegVideoReader {
    fn track(&self) -> &Track {
        &self.track
    }
    fn track_mut(&mut self) -> &mut Track {
        &mut self.track
    }
    fn consume(&mut self, data: &[u8], offset: usize, length: usize, pts: i64, dts: i64) {
        MpegVideoReader::consume(self, data, offset, length, pts, dts);
    }
    fn finish(&mut self) {
        if self.synced && self.pending.size > 4 {
            let tail = self.pending.buffer[..self.pending.size].to_vec();
            self.on_unit(&tail, 0, tail.len());
        }
        self.pending.reset();
        self.emit_picture();
        self.dts_inference.finish();
        if self.dts_inference.inferred > 0 {
            eprintln!(
                "{}: decode times inferred for {} pictures (PES without a usable DTS)",
                self.track.codec, self.dts_inference.inferred
            );
        }
    }
    fn section_start(&mut self) {
        MpegVideoReader::section_start(self);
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
        fn finish(mut self) -> Vec<u8> {
            if self.n > 0 {
                self.bytes.push(self.cur << (8 - self.n));
            }
            self.bytes
        }
    }

    /// MPEG-2 720x480 4:3 sequence header（12 字节）+ sequence extension（7 字节）。
    fn mpeg2_headers() -> Vec<u8> {
        let mut h = vec![0x00, 0x00, 0x01, 0xB3];
        let mut b = BitWriter::new();
        b.put(720, 12);
        b.put(480, 12);
        b.put(2, 4); // 4:3
        let payload = b.finish();
        h.extend_from_slice(&payload);
        // sequence header 最少 12 字节
        h.resize(12, 0);
        h.extend_from_slice(&[0x00, 0x00, 0x01, 0xB5]);
        let mut e = BitWriter::new();
        e.put(1, 4); // extension_start_code_identifier = 1
        e.put(0x48, 8); // profile_and_level
        e.put(1, 1); // progressive
        e.put(1, 2); // chroma_format
        e.put(0, 2); // horizontal_size_extension
        e.put(0, 2); // vertical_size_extension
        h.extend_from_slice(&e.finish());
        h
    }

    fn mpeg2_picture(is_i: bool) -> Vec<u8> {
        // 00 00 01 00, temporal_reference 10 位 + picture_coding_type 3 位：位于字节 s+4/s+5
        let mut p = vec![0x00, 0x00, 0x01, 0x00, 0x00, 0x00];
        if is_i {
            p[5] = 1 << 3;
        } else {
            p[5] = 2 << 3;
        }
        p
    }

    /// MPEG-4 Part 2 320x240 VOL（12 字节）。
    fn mpeg4_vol() -> Vec<u8> {
        let mut h = vec![0x00, 0x00, 0x01, 0x20];
        let mut b = BitWriter::new();
        b.put(0, 1); // random_accessible_vol
        b.put(0, 8); // video_object_type_indication
        b.put(0, 1); // is_object_layer_identifier
        b.put(1, 4); // aspect_ratio_info = 1:1
        b.put(0, 1); // vol_control_parameters
        b.put(0, 2); // shape = rectangular
        b.put(1, 1); // marker
        b.put(1000, 16); // vop_time_increment_resolution
        b.put(1, 1); // marker
        b.put(0, 1); // fixed_vop_rate
        b.put(0, 1); // interlaced
        b.put(320, 13); // width
        b.put(1, 1); // marker
        b.put(240, 13); // height
        h.extend_from_slice(&b.finish());
        h
    }

    fn mpeg4_vop(is_i: bool) -> Vec<u8> {
        let mut v = vec![0x00, 0x00, 0x01, 0xB6, 0x00, 0x00];
        if !is_i {
            v[4] = 1 << 6; // vop_coding_type P = 1
        }
        v
    }

    #[test]
    fn mpeg2_sequence_and_pictures_assemble_into_samples() {
        let sink = Rc::new(RefCell::new(Vec::new()));
        let mut reader = MpegVideoReader::new(Box::new(SharedSink(sink.clone())), false);
        let headers = mpeg2_headers();
        let pic1 = mpeg2_picture(true);
        let pic2 = mpeg2_picture(false);
        let mut stream = Vec::new();
        stream.extend_from_slice(&headers);
        stream.extend_from_slice(&pic1);
        stream.extend_from_slice(&pic2);
        reader.consume(&stream, 0, stream.len(), 90_000, -1);
        reader.finish();
        let track = reader.track();
        assert_eq!(track.codec, Codec::MpegVideo);
        assert_eq!(track.width, 720);
        assert_eq!(track.height, 480);
        assert_eq!(track.object_type_indication, OTI_MPEG2_VIDEO);
        // MPEG-2 4:3 720x480 -> SAR = 4*480 : 3*720 = 1920:2160 = 8:9
        assert_eq!((track.sar_num, track.sar_den), (8, 9));
        assert_eq!(
            track.decoder_config_record.as_deref(),
            Some(headers.as_slice())
        );
        assert_eq!(track.samples.size(), 2);
        // 第一幅采样含流头（上游 picture 缓冲行为），第二幅仅图像单元。
        assert_eq!(
            track.samples.sample_size(0) as usize,
            headers.len() + pic1.len()
        );
        assert_eq!(track.samples.sample_size(1) as usize, pic2.len());
        assert_eq!(track.samples.pts(0), 90_000);
        // 首帧带 PTS 但 PES 未给 DTS：DtsInference 推断 dts = pts。
        assert_eq!(track.samples.dts(0), 90_000);
        assert_eq!(track.samples.pts(1), 93_600);
        assert_eq!(track.samples.dts(1), 93_600);
        assert_eq!(track.guessed_timestamps, 1);
        assert!(track.samples.is_keyframe(0));
        assert!(!track.samples.is_keyframe(1));
    }

    #[test]
    fn mpeg4_vol_and_vop_form_one_description() {
        let sink = Rc::new(RefCell::new(Vec::new()));
        let mut reader = MpegVideoReader::new(Box::new(SharedSink(sink.clone())), true);
        let headers = mpeg4_vol();
        let vop1 = mpeg4_vop(true);
        let vop2 = mpeg4_vop(false);
        let mut stream = Vec::new();
        stream.extend_from_slice(&headers);
        stream.extend_from_slice(&vop1);
        stream.extend_from_slice(&vop2);
        // 带明确 DTS（87000 < PTS 90000）验证直接传入
        reader.consume(&stream, 0, stream.len(), 90_000, 87_000);
        reader.finish();
        let track = reader.track();
        assert_eq!(track.codec, Codec::Mpeg4Visual);
        assert_eq!((track.width, track.height), (320, 240));
        assert_eq!(track.object_type_indication, OTI_MPEG4_VISUAL);
        assert_eq!((track.sar_num, track.sar_den), (1, 1));
        assert_eq!(track.samples.size(), 2);
        assert_eq!(
            track.samples.sample_size(0) as usize,
            headers.len() + vop1.len()
        );
        assert_eq!(track.samples.pts(0), 90_000);
        assert_eq!(track.samples.dts(0), 87_000);
        assert_eq!(track.samples.pts(1), 93_600);
        assert_eq!(track.samples.dts(1), 90_600);
    }

    #[test]
    fn mpeg2_split_pes_and_non_keyframe_section_start_dropped() {
        let sink = Rc::new(RefCell::new(Vec::new()));
        let mut reader = MpegVideoReader::new(Box::new(SharedSink(sink.clone())), false);
        let headers = mpeg2_headers();
        let pic1 = mpeg2_picture(true);
        let pic2 = mpeg2_picture(true);
        let mut first = headers.clone();
        first.extend_from_slice(&pic1);
        // 把首个单元的流拆跨两个 PES，第二 PES 带新 PTS 并完成 pic1 + 开始 pic2
        reader.consume(&first[..10], 0, 10, 90_000, -1);
        let mut rest = first[10..].to_vec();
        rest.extend_from_slice(&pic2);
        reader.consume(&rest, 0, rest.len(), 99_000, -1);
        reader.finish();
        let track = reader.track();
        assert_eq!(track.samples.size(), 2);
        assert_eq!(track.samples.pts(0), 90_000);
        // 第二幅没有自己 PTS（同一 PES 首单元已被第一幅占用），外推 3600
        assert_eq!(track.samples.pts(1), 93_600);
    }
}
