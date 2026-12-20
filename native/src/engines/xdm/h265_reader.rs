//! 逐行移植自 XDM `media/muxer/transmux/es/H265Reader.kt`：
//! H.265/HEVC 基本流读取器——两字节 NAL 头（type=(b0>>1)&0x3F），VPS(32)/SPS(33)/PPS(34)
//! 参数集，IRAP NAL（16..23）为关键帧；解析 SPS 尺寸/位深/色度/VUI。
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

pub struct H265Handler;

fn nal_type(buf: &[u8], start: usize) -> u8 {
    ((buf.get(start).copied().unwrap_or(0) as i32 >> 1) & 0x3F) as u8
}

impl AnnexBHandler for H265Handler {
    fn header_size(&self) -> usize {
        2
    }

    /// nuh_layer_id 为 0：增强层（MV-HEVC、SHVC）随基础图像携带，绝不切分图像（同 ffmpeg）。
    fn is_base_layer(&self, buf: &[u8], start: usize) -> bool {
        let b0 = buf.get(start).copied().unwrap_or(0) as i32;
        let b1 = buf.get(start + 1).copied().unwrap_or(0) as i32;
        (((b0 & 1) << 5) | ((b1 & 0xFF) >> 3)) == 0
    }

    fn is_vcl(&self, buf: &[u8], start: usize) -> bool {
        nal_type(buf, start) <= 31
    }

    fn is_keyframe(&self, buf: &[u8], start: usize) -> bool {
        (16..=23).contains(&nal_type(buf, start))
    }

    /// first_slice_segment_in_pic_flag：两字节 NAL 头后的第一位。
    fn is_first_slice_of_picture(&mut self, buf: &[u8], start: usize, end: usize) -> bool {
        start + 2 < end && (buf[start + 2] & 0x80) != 0
    }

    /// VPS/SPS/PPS/AUD、前缀 SEI 与类型 41..44、48..55 开启访问单元（H.265 7.4.2.4.4）。
    fn starts_access_unit(&self, buf: &[u8], start: usize) -> bool {
        let t = nal_type(buf, start);
        (32..=35).contains(&t) || t == 39 || (41..=44).contains(&t) || (48..=55).contains(&t)
    }

    fn keep_nal(&mut self, buf: &[u8], start: usize, end: usize) -> NalDecision {
        let t = nal_type(buf, start);
        let mut parameter_set = None;
        if (32..=34).contains(&t) {
            let nal = &buf[start..end];
            parameter_set = Some((t, Self::parameter_set_id(t, nal)));
        }
        NalDecision {
            keep: t != 35 && t != 38, // AUD / filler
            parameter_set,
        }
    }

    fn parameter_set_type(&self, nal: &[u8]) -> u8 {
        nal_type(nal, 0)
    }

    fn sps_type(&self) -> u8 {
        33
    }

    fn on_parameter_set(&self, nal_type: u8, nal: &[u8], into: &mut Track) {
        if nal_type == 33 {
            H265Reader::parse_sps(nal, into);
        }
    }
}

impl H265Handler {
    /// `vps_video_parameter_set_id`、`sps_seq_parameter_set_id`（profile/tier/level 之后）
    /// 或 `pps_pic_parameter_set_id`。
    fn parameter_set_id(nal_type: u8, nal: &[u8]) -> i32 {
        if nal.len() < 2 {
            return 0;
        }
        let result = catch_unwind(AssertUnwindSafe(|| {
            let len = (nal.len() - 2).min(64);
            let rbsp = unescape_rbsp(nal, 2, len);
            let mut bit = ParsableBitArray::from_bytes(&rbsp);
            match nal_type {
                32 => bit.read_bits(4) as i32,
                33 => {
                    bit.skip_bits(4);
                    let max_sub_layers_minus1 = bit.read_bits(3) as usize;
                    bit.skip_bits(1);
                    H265Reader::skip_profile_tier_level(&mut bit, max_sub_layers_minus1);
                    bit.read_ue()
                }
                _ => bit.read_ue(),
            }
        }));
        result.unwrap_or(0)
    }
}

/// H.265/HEVC 基本流读取器。
pub struct H265Reader {
    pub core: AnnexBReader,
}

impl H265Reader {
    pub fn new(sink: Box<dyn SampleSink>) -> Self {
        Self {
            core: AnnexBReader::new(Box::new(H265Handler), Track::new(Codec::H265), sink),
        }
    }

    /// 读取一条 SPS NAL（含 2 字节头）进 `track`：尺寸、位深、色度格式、VUI。
    pub fn parse_sps(nal: &[u8], track: &mut Track) {
        if nal.len() < 2 {
            return;
        }
        // 跳过头 2 字节。
        let rbsp = unescape_rbsp(nal, 2, nal.len() - 2);
        let mut bit = ParsableBitArray::from_bytes(&rbsp);
        bit.skip_bits(4); // sps_video_parameter_set_id
        let max_sub_layers_minus1 = bit.read_bits(3) as usize;
        let temporal_id_nesting = bit.read_bit();
        Self::skip_profile_tier_level(&mut bit, max_sub_layers_minus1);
        bit.read_ue(); // sps_seq_parameter_set_id
        let chroma_format_idc = bit.read_ue();
        if chroma_format_idc == 3 {
            bit.skip_bits(1); // separate_colour_plane_flag
        }
        let pic_width = bit.read_ue();
        let pic_height = bit.read_ue();
        let mut left = 0i32;
        let mut right = 0i32;
        let mut top = 0i32;
        let mut bottom = 0i32;
        if bit.read_bit() {
            // conformance_window_flag
            left = bit.read_ue();
            right = bit.read_ue();
            top = bit.read_ue();
            bottom = bit.read_ue();
        }
        let sub_width_c = if chroma_format_idc == 1 || chroma_format_idc == 2 {
            2
        } else {
            1
        };
        let sub_height_c = if chroma_format_idc == 1 { 2 } else { 1 };
        track.width = pic_width - sub_width_c * (left + right);
        track.height = pic_height - sub_height_c * (top + bottom);
        track.chroma_format = chroma_format_idc;
        track.bit_depth_luma = bit.read_ue() + 8;
        track.bit_depth_chroma = bit.read_ue() + 8;
        track.temporal_layers = max_sub_layers_minus1 as i32 + 1;
        track.temporal_id_nested = temporal_id_nesting;

        // 余下 SPS（H.265 7.3.2.2）只为走到 VUI：宽高比与颜色。
        let log2_max_poc_lsb = bit.read_ue() + 4;
        let ordering_all = bit.read_bit(); // sps_sub_layer_ordering_info_present_flag
        let start = if ordering_all {
            0usize
        } else {
            max_sub_layers_minus1
        };
        for _ in start..=max_sub_layers_minus1 {
            bit.read_ue();
            bit.read_ue();
            bit.read_ue();
        }
        for _ in 0..6 {
            bit.read_ue(); // 块大小、变换层级深度
        }
        if bit.read_bit() && bit.read_bit() {
            Self::skip_scaling_list_data(&mut bit); // scaling_list_enabled, data present
        }
        bit.skip_bits(2); // amp, sample_adaptive_offset
        if bit.read_bit() {
            // pcm_enabled_flag
            bit.skip_bits(8);
            bit.read_ue();
            bit.read_ue();
            bit.skip_bits(1);
        }
        Self::skip_short_term_ref_pic_sets(&mut bit);
        if bit.read_bit() {
            // long_term_ref_pics_present_flag
            let count = bit.read_ue();
            for _ in 0..count.max(0) {
                bit.skip_bits((log2_max_poc_lsb + 1) as usize);
            }
        }
        bit.skip_bits(2); // temporal_mvp, strong_intra_smoothing
        if bit.read_bit() {
            Vui::read(&mut bit, track); // vui_parameters_present_flag
        }
    }

    pub fn skip_scaling_list_data(bit: &mut ParsableBitArray) {
        for size_id in 0..4usize {
            let mut matrix_id = 0;
            while matrix_id < 6 {
                if !bit.read_bit() {
                    bit.read_ue(); // scaling_list_pred_matrix_id_delta
                } else {
                    let coef_num = 64usize.min(1usize << (4 + (size_id << 1)));
                    if size_id > 1 {
                        bit.read_se(); // scaling_list_dc_coef_minus8
                    }
                    for _ in 0..coef_num {
                        bit.read_se();
                    }
                }
                matrix_id += if size_id == 3 { 3 } else { 1 };
            }
        }
    }

    /// SPS 中每个集合的 `st_ref_pic_set()`（7.3.7），包含 inter-RPS 预测。
    pub fn skip_short_term_ref_pic_sets(bit: &mut ParsableBitArray) {
        let count = bit.read_ue();
        let mut previous_delta_pocs = 0i32;
        for idx in 0..count.max(0) {
            let mut delta_pocs = 0i32;
            if idx != 0 && bit.read_bit() {
                // inter_ref_pic_set_prediction_flag
                bit.skip_bits(1);
                bit.read_ue(); // delta_rps_sign, abs_delta_rps_minus1
                for _ in 0..=previous_delta_pocs.max(0) {
                    let used = bit.read_bit(); // used_by_curr_pic_flag
                    let use_delta = if !used { bit.read_bit() } else { true };
                    if used || use_delta {
                        delta_pocs += 1;
                    }
                }
            } else {
                let negative = bit.read_ue();
                let positive = bit.read_ue();
                for _ in 0..(negative + positive).max(0) {
                    bit.read_ue();
                    bit.skip_bits(1); // delta_poc_minus1, used
                }
                delta_pocs = negative + positive;
            }
            previous_delta_pocs = delta_pocs;
        }
    }

    pub fn skip_profile_tier_level(bit: &mut ParsableBitArray, max_sub_layers_minus1: usize) {
        // general profile/tier/level: 2+1+5 + 32 + 4 + 44 + 8 = 96 bits。
        bit.skip_bits(8); // profile_space(2)+tier(1)+profile_idc(5)
        bit.skip_bits(32); // profile_compatibility_flags
        bit.skip_bits(48); // 4 source flags + 44 reserved/constraint bits
        bit.skip_bits(8); // general_level_idc
        let mut sub_profile_present = vec![false; max_sub_layers_minus1];
        let mut sub_level_present = vec![false; max_sub_layers_minus1];
        for i in 0..max_sub_layers_minus1 {
            sub_profile_present[i] = bit.read_bit();
            sub_level_present[i] = bit.read_bit();
        }
        if max_sub_layers_minus1 > 0 {
            for _ in max_sub_layers_minus1..8 {
                bit.skip_bits(2); // reserved_zero_2bits
            }
        }
        for i in 0..max_sub_layers_minus1 {
            if sub_profile_present[i] {
                bit.skip_bits(88);
            }
            if sub_level_present[i] {
                bit.skip_bits(8);
            }
        }
    }
}

impl Deref for H265Reader {
    type Target = AnnexBReader;
    fn deref(&self) -> &Self::Target {
        &self.core
    }
}

impl DerefMut for H265Reader {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.core
    }
}

impl ElementaryStreamReader for H265Reader {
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
        w.bits(0, 4); // sps_video_parameter_set_id
        w.bits(0, 3); // max_sub_layers_minus1
        w.bit(true); // temporal_id_nesting
        w.bits(0, 8); // PTL profile_space/tier/profile_idc
        w.bits(0, 32); // compat
        w.bits(0, 32); // constraints high
        w.bits(0, 16); // constraints low
        w.bits(93, 8); // level
        w.ue(0); // sps id
        w.ue(1); // chroma_format_idc
        w.ue(1280); // width
        w.ue(720); // height
        w.bit(false); // conformance_window
        w.ue(2); // bit_depth_luma_minus8 -> 10
        w.ue(2); // bit_depth_chroma_minus8 -> 10
        w.ue(0); // log2_max_pic_order_cnt_lsb_minus4
        w.bit(false); // ordering_all: only highest layer
        for _ in 0..3 {
            w.ue(0);
        }
        for _ in 0..6 {
            w.ue(0);
        }
        w.bit(false); // scaling_list_enabled_flag
        w.bits(0, 2); // amp, sample_adaptive_offset
        w.bit(false); // pcm_enabled_flag
        w.ue(0); // num_short_term_ref_pic_sets
        w.bit(false); // long_term_ref_pics_present_flag
        w.bits(0, 2); // temporal_mvp, strong_intra_smoothing
        w.bit(true); // vui_parameters_present_flag
        w.bit(true); // aspect_ratio_info_present
        w.bits(1, 8); // 1:1
        w.bit(false); // overscan
        w.bit(true); // video_signal_type_present
        w.bits(5, 3);
        w.bit(false); // full range
        w.bit(true); // colour present
        w.bits(9, 8);
        w.bits(16, 8);
        w.bits(9, 8);
        let mut nal = vec![0x42, 0x01];
        nal.extend_from_slice(&w.bytes());
        nal
    }

    fn push_start_code(out: &mut Vec<u8>) {
        out.extend_from_slice(&[0, 0, 0, 1]);
    }

    #[test]
    fn parse_sps_reads_size_bitdepth_and_vui() {
        let mut track = Track::new(Codec::H265);
        H265Reader::parse_sps(&test_sps(), &mut track);
        assert_eq!((track.width, track.height), (1280, 720));
        assert_eq!(track.bit_depth_luma, 10);
        assert_eq!(track.bit_depth_chroma, 10);
        assert_eq!(track.chroma_format, 1);
        assert_eq!(track.temporal_layers, 1);
        assert!(track.temporal_id_nested);
        assert_eq!(track.colour_primaries, 9);
        assert_eq!(track.transfer_characteristics, 16);
        assert_eq!(track.matrix_coefficients, 9);
        assert_eq!((track.sar_num, track.sar_den), (1, 1));
    }

    #[test]
    fn h265_reader_splits_access_units() {
        let sink_data = Rc::new(RefCell::new(Vec::new()));
        let mut reader = H265Reader::new(Box::new(SharedSink(sink_data.clone())));
        let sps = test_sps();
        let vps = vec![0x40, 0x01, 0x0C, 0x01, 0xFF, 0xFF];
        let pps = vec![0x44, 0x01, 0xC0, 0x80];
        let idr = vec![0x26, 0x01, 0x80, 0xAA];
        let traili = vec![0x02, 0x01, 0x80, 0xBB];
        let mut stream = Vec::new();
        push_start_code(&mut stream);
        stream.extend_from_slice(&vps);
        push_start_code(&mut stream);
        stream.extend_from_slice(&sps);
        push_start_code(&mut stream);
        stream.extend_from_slice(&pps);
        push_start_code(&mut stream);
        stream.extend_from_slice(&idr);
        push_start_code(&mut stream);
        stream.extend_from_slice(&traili);
        reader.consume(&stream, 0, stream.len(), 180_000, 180_000);
        reader.finish();
        let track = reader.track();
        assert_eq!((track.width, track.height), (1280, 720));
        assert_eq!(track.samples.size(), 2);
        assert!(track.samples.is_keyframe(0));
        assert!(!track.samples.is_keyframe(1));
        assert_eq!(track.samples.pts(0), 180_000);
        let data = sink_data.borrow();
        let size0 = track.samples.sample_size(0) as usize;
        assert_eq!(
            size0,
            4 + vps.len() + 4 + sps.len() + 4 + pps.len() + 4 + idr.len()
        );
        assert_eq!(track.samples.sample_size(1) as usize, 4 + traili.len());
        assert_eq!(data.len(), size0 + 4 + traili.len());
        // 第一个 NAL 的长度前缀应是 VPS 长度
        assert_eq!(&data[0..4], &(vps.len() as u32).to_be_bytes());
    }

    #[test]
    fn enhancement_layer_nal_travels_with_base_picture() {
        let sink_data = Rc::new(RefCell::new(Vec::new()));
        let mut reader = H265Reader::new(Box::new(SharedSink(sink_data.clone())));
        let sps = test_sps();
        let idr = vec![0x26, 0x01, 0x80, 0xAA];
        // 同图像的增强层 NAL：layer_id=1 -> 首字节最低位 1，次字节低 3 位 layer id 高 3 位为 0。
        let enh = vec![0x27, 0x01, 0x55, 0x66];
        let mut stream = Vec::new();
        push_start_code(&mut stream);
        stream.extend_from_slice(&sps);
        push_start_code(&mut stream);
        stream.extend_from_slice(&idr);
        push_start_code(&mut stream);
        stream.extend_from_slice(&enh);
        reader.consume(&stream, 0, stream.len(), 0, -1);
        reader.finish();
        let track = reader.track();
        assert_eq!(track.samples.size(), 1);
        let data = sink_data.borrow();
        // 增强层随基础图像一起写入同一 AU（同样带 4 字节长度前缀，不切分图像）
        assert_eq!(
            track.samples.sample_size(0) as usize,
            4 + sps.len() + 4 + idr.len() + 4 + enh.len()
        );
        assert_eq!(
            &data[data.len() - 4 - enh.len()..data.len() - enh.len()],
            &(enh.len() as u32).to_be_bytes()
        );
        assert_eq!(&data[data.len() - enh.len()..], enh.as_slice());
    }

    #[test]
    fn profile_tier_level_merge_fields_and_nal_types() {
        let mut handler = H265Handler;
        assert!(handler.is_vcl(&[0x00, 0x01], 0));
        assert!(!handler.is_vcl(&[0x40, 0x01], 0));
        assert!(handler.is_keyframe(&[0x26, 0x01], 0)); // type 19
        assert!(!handler.is_keyframe(&[0x02, 0x01], 0)); // type 1
        assert!(handler.starts_access_unit(&[0x40, 0x01], 0)); // VPS 32
        assert!(handler.starts_access_unit(&[0x4E, 0x01], 0)); // 39 prefix SEI
        assert!(!handler.starts_access_unit(&[0x4C, 0x01], 0)); // 38 filler
        assert!(handler.is_base_layer(&[0x26, 0x01], 0));
        assert!(!handler.is_base_layer(&[0x27, 0x01], 0));
        let d = handler.keep_nal(&[0x4C, 0x01], 0, 2);
        assert!(!d.keep); // filler
        let d = handler.keep_nal(&[0x44, 0x01, 0x80], 0, 3);
        assert!(d.keep);
        assert_eq!(d.parameter_set.map(|x| x.0), Some(34));
    }
}
