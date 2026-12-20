//! 逐行移植自 XDM `media/muxer/transmux/es/H264Reader.kt`：
//! H.264/AVC 基本流读取器——采集 SPS/PPS 供 avcC 配置、标记 IDR 关键帧、识别随机接入点
//! Recovery Point SEI 与图像首切片，让 `AnnexBReader` 切出长度前缀 MP4 采样。
//!
//! 上游：XDM https://github.com/subhra74/xdm
//! Copyright 2026 Subhra Das Gupta
//! SPDX-License-Identifier: GPL-3.0-or-later WITH AdditionRef-XDM-Android-Official-Store-Builds
//! 本项目按 AGPL-3.0-or-later 兼容方式并入，保留上游版权与许可声明。

use std::ops::{Deref, DerefMut};
use std::panic::{catch_unwind, AssertUnwindSafe};

use super::annexb_reader::{AnnexBHandler, AnnexBReader, NalDecision};
use super::es_common::{ElementaryStreamReader, SampleSink, Vui};
use super::sample_codec::Codec;
use super::sample_track::Track;
use super::transmux_io::{unescape_rbsp, ParsableBitArray};

#[derive(Default)]
pub struct H264Handler {
    /// 上一个切片（或数据分区 A）的 first_mb_in_slice，首个之前为 -1。
    last_first_mb: i32,
}

fn nal_type(buf: &[u8], start: usize) -> u8 {
    buf.get(start).copied().unwrap_or(0) & 0x1F
}

impl H264Handler {
    fn first_mb_in_slice(buf: &[u8], from: usize, end: usize) -> i32 {
        let mut zeros = 0i32;
        let mut bits = 0i32;
        let mut value = 0i32;
        let mut leading = -1i32;
        let mut p = from;
        let mut run = 0i32; // 连续零字节数，用于跳过 00 00 03
        while p < end && p < from + 12 {
            let b = buf[p] as i32 & 0xFF;
            if run >= 2 && b == 3 {
                run = 0;
                p += 1;
                continue;
            }
            run = if b == 0 { run + 1 } else { 0 };
            for k in (0..8).rev() {
                let bit = (b >> k) & 1;
                if leading < 0 {
                    if bit == 0 {
                        zeros += 1;
                        if zeros > 31 {
                            return -1;
                        }
                    } else {
                        leading = zeros;
                        if leading == 0 {
                            return 0;
                        }
                    }
                } else {
                    value = (value << 1) | bit;
                    bits += 1;
                    if bits == leading {
                        return (1i32 << leading).wrapping_sub(1).wrapping_add(value);
                    }
                }
            }
            p += 1;
        }
        -1
    }
}

impl AnnexBHandler for H264Handler {
    fn header_size(&self) -> usize {
        1
    }

    fn is_vcl(&self, buf: &[u8], start: usize) -> bool {
        (1..=5).contains(&nal_type(buf, start))
    }

    fn is_keyframe(&self, buf: &[u8], start: usize) -> bool {
        nal_type(buf, start) == 5
    }

    /// 切片的 first_mb_in_slice 为 0 或不超过上一个切片时开始新图像（同 ffmpeg
    /// `h264_find_frame_end`）：首个切片丢失的图像也能得到自己的采样。只有切片与数据分区 A
    /// 携带该字段（B、C 从 slice_id 开始）。
    fn is_first_slice_of_picture(&mut self, buf: &[u8], start: usize, end: usize) -> bool {
        let t = nal_type(buf, start);
        if !matches!(t, 1 | 2 | 5) {
            return false;
        }
        let first_mb = Self::first_mb_in_slice(buf, start + 1, end);
        if first_mb < 0 {
            return false;
        }
        let previous = self.last_first_mb;
        self.last_first_mb = first_mb;
        first_mb == 0 || (previous >= 0 && first_mb <= previous)
    }

    /// Recovery Point SEI（负载类型 6）把其图像标为随机接入点：open-GOP 与 intra-refresh 流
    /// 用它标记可开始解码处（ffmpeg parser 也视作关键帧），否则这类流只会有首个同步采样。
    fn marks_random_access(&self, buf: &[u8], start: usize, end: usize) -> bool {
        if nal_type(buf, start) != 6 {
            return false;
        }
        let rbsp = unescape_rbsp(buf, start + 1, end - start - 1);
        let mut i = 0usize;
        while i < rbsp.len() && rbsp[i] != 0x80 {
            // 0x80: rbsp_trailing_bits
            let mut payload_type = 0i32;
            while i < rbsp.len() && rbsp[i] == 0xFF {
                payload_type += 255;
                i += 1;
            }
            if i >= rbsp.len() {
                return false;
            }
            payload_type += rbsp[i] as i32;
            i += 1;
            let mut size = 0i32;
            while i < rbsp.len() && rbsp[i] == 0xFF {
                size += 255;
                i += 1;
            }
            if i >= rbsp.len() {
                return false;
            }
            size += rbsp[i] as i32;
            i += 1;
            if payload_type == 6 {
                return true;
            }
            i = i.saturating_add(size.max(0) as usize);
        }
        false
    }

    /// SEI、SPS、PPS、AUD 与类型 14..18 只能开启访问单元（H.264 7.4.1.2.3）。
    fn starts_access_unit(&self, buf: &[u8], start: usize) -> bool {
        let t = nal_type(buf, start);
        matches!(t, 6 | 7 | 8 | 9) || (14..=18).contains(&t)
    }

    fn keep_nal(&mut self, buf: &[u8], start: usize, end: usize) -> NalDecision {
        let t = nal_type(buf, start);
        match t {
            // SPS、PPS 与 SPS 扩展（辅助/alpha 平面）：也保留进 avcC。
            7 | 8 | 13 => {
                let nal = &buf[start..end];
                NalDecision::param_set(t, parameter_set_id(nal))
            }
            9 | 12 => NalDecision::keep(false), // AUD / filler
            _ => NalDecision::keep(true),
        }
    }

    fn parameter_set_type(&self, nal: &[u8]) -> u8 {
        nal.first().copied().unwrap_or(0) & 0x1F
    }

    fn sps_type(&self) -> u8 {
        7
    }

    fn on_parameter_set(&self, nal_type: u8, nal: &[u8], into: &mut Track) {
        if nal_type == 7 {
            H264Reader::parse_sps(nal, into); // PPS：没有需要读取的字段
        }
    }
}

/// `seq_parameter_set_id`（在 profile、约束标志、level 之后）或 `pic_parameter_set_id`（首个）。
pub fn parameter_set_id(nal: &[u8]) -> i32 {
    if nal.is_empty() {
        return 0;
    }
    let result = catch_unwind(AssertUnwindSafe(|| {
        let len = (nal.len() - 1).min(16);
        let rbsp = unescape_rbsp(nal, 1, len);
        let mut bit = ParsableBitArray::from_bytes(&rbsp);
        if (nal[0] & 0x1F) == 7 {
            bit.skip_bits(24);
        }
        bit.read_ue()
    }));
    result.unwrap_or(0)
}

/// H.264/AVC 基本流读取器。
pub struct H264Reader {
    pub core: AnnexBReader,
}

impl H264Reader {
    pub fn new(sink: Box<dyn SampleSink>) -> Self {
        Self {
            core: AnnexBReader::new(
                Box::new(H264Handler::default()),
                Track::new(Codec::H264),
                sink,
            ),
        }
    }

    /// 读取一条 SPS NAL（含头字节）进 `track`：尺寸、位深、色度格式、VUI。
    pub fn parse_sps(nal: &[u8], track: &mut Track) {
        if nal.len() < 2 {
            return;
        }
        // nal[0] 是 NAL 头；RBSP 从下标 1 开始。
        let rbsp = unescape_rbsp(nal, 1, nal.len() - 1);
        let mut bit = ParsableBitArray::from_bytes(&rbsp);
        let profile_idc = bit.read_bits(8);
        bit.skip_bits(8); // 约束标志 + 保留
        bit.skip_bits(8); // level_idc
        bit.read_ue(); // seq_parameter_set_id

        let mut chroma_format_idc = 1i32;
        if matches!(
            profile_idc,
            100 | 110 | 122 | 244 | 44 | 83 | 86 | 118 | 128 | 138 | 139 | 134 | 135
        ) {
            chroma_format_idc = bit.read_ue();
            if chroma_format_idc == 3 {
                bit.skip_bits(1); // separate_colour_plane_flag
            }
            track.bit_depth_luma = bit.read_ue() + 8;
            track.bit_depth_chroma = bit.read_ue() + 8;
            bit.skip_bits(1); // qpprime_y_zero_transform_bypass_flag
            if bit.read_bit() {
                // seq_scaling_matrix_present_flag
                let count = if chroma_format_idc != 3 { 8 } else { 12 };
                for i in 0..count {
                    if bit.read_bit() {
                        Self::skip_scaling_list(&mut bit, if i < 6 { 16 } else { 64 });
                    }
                }
            }
        }
        bit.read_ue(); // log2_max_frame_num_minus4
        let pic_order_cnt_type = bit.read_ue();
        if pic_order_cnt_type == 0 {
            bit.read_ue(); // log2_max_pic_order_cnt_lsb_minus4
        } else if pic_order_cnt_type == 1 {
            bit.skip_bits(1); // delta_pic_order_always_zero_flag
            bit.read_se(); // offset_for_non_ref_pic
            bit.read_se(); // offset_for_top_to_bottom_field
            let n = bit.read_ue();
            for _ in 0..n.max(0) {
                bit.read_se();
            }
        }
        bit.read_ue(); // max_num_ref_frames
        bit.skip_bits(1); // gaps_in_frame_num_value_allowed_flag
        let pic_width_in_mbs = bit.read_ue() + 1;
        let pic_height_in_map_units = bit.read_ue() + 1;
        let frame_mbs_only = bit.read_bit();
        if !frame_mbs_only {
            bit.skip_bits(1); // mb_adaptive_frame_field_flag
        }
        bit.skip_bits(1); // direct_8x8_inference_flag

        let mut crop_left = 0i32;
        let mut crop_right = 0i32;
        let mut crop_top = 0i32;
        let mut crop_bottom = 0i32;
        if bit.read_bit() {
            // frame_cropping_flag
            crop_left = bit.read_ue();
            crop_right = bit.read_ue();
            crop_top = bit.read_ue();
            crop_bottom = bit.read_ue();
        }

        let width = pic_width_in_mbs * 16;
        let height = pic_height_in_map_units * 16 * (if frame_mbs_only { 1 } else { 2 });
        // 裁剪单位的色度子采样。
        let sub_width_c = if chroma_format_idc == 1 || chroma_format_idc == 2 {
            2
        } else {
            1
        };
        let sub_height_c = if chroma_format_idc == 1 { 2 } else { 1 };
        let crop_unit_x = if chroma_format_idc == 0 {
            1
        } else {
            sub_width_c
        };
        let crop_unit_y = (if chroma_format_idc == 0 {
            1
        } else {
            sub_height_c
        }) * (if frame_mbs_only { 1 } else { 2 });
        track.width = width - crop_unit_x * (crop_left + crop_right);
        track.height = height - crop_unit_y * (crop_top + crop_bottom);
        track.chroma_format = chroma_format_idc;
        if bit.read_bit() {
            Vui::read(&mut bit, track); // vui_parameters_present_flag
        }
    }

    /// 跳过一个 H.264/H.265 缩放矩阵（`size` 个系数）。
    pub fn skip_scaling_list(bit: &mut ParsableBitArray, size: usize) {
        let mut last_scale = 8i32;
        let mut next_scale = 8i32;
        for _ in 0..size {
            if next_scale != 0 {
                let delta_scale = bit.read_se();
                next_scale = (last_scale + delta_scale + 256) % 256;
            }
            last_scale = if next_scale == 0 {
                last_scale
            } else {
                next_scale
            };
        }
    }
}

impl Deref for H264Reader {
    type Target = AnnexBReader;
    fn deref(&self) -> &Self::Target {
        &self.core
    }
}

impl DerefMut for H264Reader {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.core
    }
}

impl ElementaryStreamReader for H264Reader {
    fn track(&self) -> &Track {
        self.core.track()
    }
    fn track_mut(&mut self) -> &mut Track {
        self.core.track_mut()
    }
    fn consume(&mut self, data: &[u8], offset: usize, length: usize, pts: i64, dts: i64) {
        self.core.consume(data, offset, length, pts, dts);
    }
    fn finish(&mut self) {
        self.core.finish();
    }
    fn section_start(&mut self) {
        self.core.section_start();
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
        fn ue(&mut self, v: u32) {
            let code = v + 1;
            let len = 32 - code.leading_zeros();
            for _ in 0..(len - 1) {
                self.bits.push(false);
            }
            self.bits(code, len as usize);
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

    fn test_sps() -> Vec<u8> {
        let mut w = BitWriter::new();
        w.bits(66, 8);
        w.bits(0, 8);
        w.bits(31, 8);
        w.ue(0);
        w.ue(0);
        w.ue(0);
        w.ue(0);
        w.ue(1);
        w.bit(false);
        w.ue(79); // 1280
        w.ue(44); // 720
        w.bit(true);
        w.bit(true);
        w.bit(false);
        w.bit(true); // vui
        w.bit(true);
        w.bits(1, 8);
        w.bit(false);
        w.bit(true);
        w.bits(5, 3);
        w.bit(true);
        w.bit(true);
        w.bits(1, 8);
        w.bits(1, 8);
        w.bits(1, 8);
        let mut nal = vec![0x67];
        nal.extend_from_slice(&w.bytes());
        nal
    }

    fn push_start_code(out: &mut Vec<u8>, four: bool) {
        if four {
            out.extend_from_slice(&[0, 0, 0, 1]);
        } else {
            out.extend_from_slice(&[0, 0, 1]);
        }
    }

    #[test]
    fn parse_sps_reads_size_bitdepth_and_vui() {
        let mut track = Track::new(Codec::H264);
        H264Reader::parse_sps(&test_sps(), &mut track);
        assert_eq!((track.width, track.height), (1280, 720));
        assert_eq!(track.bit_depth_luma, 8);
        assert_eq!(track.chroma_format, 1);
        assert_eq!((track.sar_num, track.sar_den), (1, 1));
        assert_eq!(track.colour_primaries, 1);
        assert!(track.full_range);
    }

    #[test]
    fn h264_reader_splits_access_units_and_keeps_parameter_sets() {
        let sink_data = Rc::new(RefCell::new(Vec::new()));
        let mut reader = H264Reader::new(Box::new(SharedSink(sink_data.clone())));
        let sps = test_sps();
        let pps = vec![0x68, 0xCE, 0x3C, 0x80];
        let idr = vec![0x65, 0x88, 0x84, 0x21];
        let non_idr = vec![0x41, 0x9A, 0x22, 0x11];
        // PES1: SPS, PPS, IDR, non-IDR（下一幅图首切片 first_mb=0 -> ue(0)=1 -> 0x9A 最高位 1）
        let mut pes1 = Vec::new();
        push_start_code(&mut pes1, true);
        pes1.extend_from_slice(&sps);
        push_start_code(&mut pes1, false);
        pes1.extend_from_slice(&pps);
        push_start_code(&mut pes1, false);
        pes1.extend_from_slice(&idr);
        push_start_code(&mut pes1, false);
        pes1.extend_from_slice(&non_idr);
        reader.consume(&pes1, 0, pes1.len(), 90_000, -1);
        // PES2: 新的 IDR（其起始码先结束 non-IDR NAL，再开始带 PTS 的 IDR）
        let idr2 = vec![0x65, 0x88, 0x11, 0x22];
        let mut pes2 = Vec::new();
        push_start_code(&mut pes2, false);
        pes2.extend_from_slice(&idr2);
        reader.consume(&pes2, 0, pes2.len(), 96_000, -1);
        reader.finish();

        let track = reader.track();
        assert_eq!((track.width, track.height), (1280, 720));
        assert_eq!(track.parameter_sets.len(), 2);
        assert_eq!(track.samples.size(), 3);
        assert!(track.samples.is_keyframe(0));
        assert!(!track.samples.is_keyframe(1));
        assert!(track.samples.is_keyframe(2));
        assert_eq!(track.samples.pts(0), 90_000);
        // 第二幅图在 PES1 内开始无 PTS，用默认 3000 外推；第三个真实 PTS 到来后保持/铺开。
        assert_eq!(track.samples.dts(0), 90_000);
        assert!(track.samples.dts(1) >= 90_000);
        assert_eq!(track.samples.pts(2), 96_000);
        assert_eq!(track.samples.dts(2), 96_000);
        assert_eq!(track.guessed_timestamps, 1);

        // 采样内容：首 AU 为 [4+len(SPS)] + [4+len(PPS)] + [4+len(IDR)]，无起始码。
        let size0 = track.samples.sample_size(0) as usize;
        assert_eq!(size0, 4 + sps.len() + 4 + pps.len() + 4 + idr.len());
        let data = sink_data.borrow();
        let first_len = u32::from_be_bytes(data[0..4].try_into().unwrap()) as usize;
        assert_eq!(first_len, sps.len());
        assert_eq!(&data[4..4 + first_len], sps.as_slice());
        // 第二 AU 只有 non-IDR，第三 AU 只有 idr2
        assert_eq!(track.samples.sample_size(1) as usize, 4 + non_idr.len());
        assert_eq!(track.samples.sample_size(2) as usize, 4 + idr2.len());
        let off2 = track.samples.file_offset(2) as usize;
        assert_eq!(&data[off2..off2 + 4], &(idr2.len() as u32).to_be_bytes());
        assert_eq!(&data[off2 + 4..off2 + 4 + idr2.len()], idr2.as_slice());
        assert_eq!(data.len(), size0 + (4 + non_idr.len()) + (4 + idr2.len()));
    }

    #[test]
    fn h264_reader_drops_frames_before_first_keyframe_and_aud() {
        let sink_data = Rc::new(RefCell::new(Vec::new()));
        let mut reader = H264Reader::new(Box::new(SharedSink(sink_data.clone())));
        let sps = test_sps();
        let pps = vec![0x68, 1];
        let non_key = vec![0x41, 0x80, 0x11];
        let idr = vec![0x65, 0x88, 0x22];
        let aud = vec![0x09, 0xF0];
        let mut stream = Vec::new();
        push_start_code(&mut stream, true);
        stream.extend_from_slice(&sps);
        push_start_code(&mut stream, false);
        stream.extend_from_slice(&pps);
        push_start_code(&mut stream, false);
        stream.extend_from_slice(&non_key);
        push_start_code(&mut stream, false);
        stream.extend_from_slice(&idr);
        push_start_code(&mut stream, false);
        stream.extend_from_slice(&aud);
        reader.consume(&stream, 0, stream.len(), 1000, -1);
        reader.finish();
        let track = reader.track();
        assert_eq!(track.samples.size(), 1);
        assert!(track.samples.is_keyframe(0));
        assert_eq!(reader.dropped_leading, 1);
        // 非关键 AU 连同它携带的 SPS/PPS 一起被丢弃；首个写出的 AU 里只有 IDR（无 AUD），
        // 而解码配置仍由流中最新 SPS/PPS 冻结。
        assert_eq!(track.parameter_sets.len(), 2);
        assert_eq!(track.samples.sample_size(0) as usize, 4 + idr.len());
        let data = sink_data.borrow();
        assert_eq!(&data[0..4], &(idr.len() as u32).to_be_bytes());
        assert_eq!(&data[4..], idr.as_slice());
        let _ = (&sps, &pps);
    }

    #[test]
    fn start_codes_split_across_pes_boundaries_and_4byte_zero_prefix() {
        let sink_data = Rc::new(RefCell::new(Vec::new()));
        let mut reader = H264Reader::new(Box::new(SharedSink(sink_data.clone())));
        let sps = test_sps();
        let idr = vec![0x65, 0x88, 0x22];
        let mut stream = Vec::new();
        stream.extend_from_slice(&[0, 0, 0, 1]);
        stream.extend_from_slice(&sps);
        stream.extend_from_slice(&[0, 0, 0, 1]);
        stream.extend_from_slice(&idr);
        // 在起始码中间切开：第一个 PES 以 00 00 结尾，之后的 PES 以 01 开头。
        let cut = 4 + sps.len() + 2;
        reader.consume(&stream[..cut], 0, cut, 4500, 4500);
        let rest = &stream[cut..];
        reader.consume(rest, 0, rest.len(), 4500, 4500);
        reader.finish();
        let track = reader.track();
        assert_eq!(track.samples.size(), 1);
        assert!(track.samples.is_keyframe(0));
        // IDR 的 4 字节起始码前导零被剥离，长度前缀里只有 NAL 字节。
        let data = sink_data.borrow();
        let mut p = 0usize;
        let mut types = Vec::new();
        while p < data.len() {
            let len = u32::from_be_bytes(data[p..p + 4].try_into().unwrap()) as usize;
            types.push(data[p + 4] & 0x1F);
            p += 4 + len;
        }
        assert_eq!(types, vec![7, 5]);
    }

    #[test]
    fn recovery_point_sei_marks_random_access() {
        let handler = H264Handler::default();
        // type 6, payload type 6, size 1, byte 0x80 (rbsp stop)
        let buf = [0x06u8, 0x06, 0x01, 0x55, 0x80];
        assert!(handler.marks_random_access(&buf, 0, buf.len()));
        let other = [0x06u8, 0x05, 0x01, 0x55, 0x80];
        assert!(!handler.marks_random_access(&other, 0, other.len()));
        // 00 00 03 模拟防竞争字节：payload byte 0x00 被转义
        let escaped = [0x06u8, 0x06, 0x02, 0x00, 0x00, 0x03, 0x00, 0x80];
        assert!(handler.marks_random_access(&escaped, 0, escaped.len()));
        let not_sei = [0x65u8, 0x88];
        assert!(!handler.marks_random_access(&not_sei, 0, not_sei.len()));
    }
}
