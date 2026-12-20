//! 逐行移植自 XDM `media/muxer/transmux/mp4/SampleEntries.kt`：
//! 由基本流轨道配置构造 stsd sample entry（avc1/hvc1/mp4a/ac-3/ec-3/Opus/mp4v...）；
//! 为 MP4 输入的视觉 entry 按其 SPS 与显示尺寸补 colr/pasp；读取音频 entry 布局参数。
//!
//! 上游：XDM https://github.com/subhra74/xdm
//! Copyright 2026 Subhra Das Gupta
//! SPDX-License-Identifier: GPL-3.0-or-later WITH AdditionRef-XDM-Android-Official-Store-Builds
//! 本项目按 AGPL-3.0-or-later 兼容方式并入，保留上游版权与许可声明。

use std::panic::{catch_unwind, AssertUnwindSafe};

use super::box_buf::BoxBuf;
use super::codec_boxes::CodecBoxes;
use super::h264_reader::H264Reader;
use super::h265_reader::H265Reader;
use super::sample_codec::Codec;
use super::sample_track::Track;

/// 上游 `SampleEntries`。
pub struct SampleEntries;

fn u16be(b: &[u8], o: usize) -> i32 {
    ((b[o] as i32 & 0xFF) << 8) | (b[o + 1] as i32 & 0xFF)
}

fn u32be(b: &[u8], o: usize) -> i64 {
    ((u16be(b, o) as i64) << 16) | u16be(b, o + 2) as i64
}

/// Header (8) + VisualSampleEntry fields (78)：子 box 起始位置。
const VISUAL_CHILDREN: usize = 86;

fn gcd_l(mut a: i64, mut b: i64) -> i64 {
    while b != 0 {
        let r = a % b;
        a = b;
        b = r;
    }
    a
}

fn gcd(mut a: i32, mut b: i32) -> i32 {
    while b != 0 {
        let r = a % b;
        a = b;
        b = r;
    }
    a
}

/// 音频 sample entry 布局字段（含头）：ISO/QuickTime v0、QuickTime v1（多 16 字节）、
/// v2（多 36 字节；采样率为 double、LPCM 标志）。ISO `AudioSampleEntryV1` 的 version 1
/// 不带那 16 字节，所以 v1 取有 box（或无子 box）的那个起点。`child_start` 为子 box 起点。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct AudioInfo {
    pub channels: i32,
    pub sample_rate: i32,
    pub bits: i32,
    pub child_start: i32,
    pub lpcm_flags: i32,
}

impl SampleEntries {
    /// 从 MP4 输入原样复制的视觉 entry（avc1/avc3/hvc1/hev1；av01 仅 `pasp`）补 `colr`/`pasp`，
    /// 如 ffmpeg stream copy（movenc.c mov_write_video_tag）：primaries/transfer/matrix 都指定
    /// 时写 `colr`，有 SAR 时写 `pasp`。颜色取自 entry 自身 SPS（它自己的 avcC/hvcC），SAR 取
    /// 容器 `pasp`，否则用 tkhd 显示尺寸 `display_width` x `display_height` 与 entry 编码尺寸
    /// 比较，否则用 SPS。其他 entry 原样返回。
    pub fn with_vui_boxes(entry: &[u8], display_width: i32, display_height: i32) -> Vec<u8> {
        if entry.len() < VISUAL_CHILDREN {
            return entry.to_vec();
        }
        let entry_type = &entry[4..8];
        let hevc = entry_type == b"hvc1" || entry_type == b"hev1";
        let av1 = entry_type == b"av01";
        if !hevc && !av1 && entry_type != b"avc1" && entry_type != b"avc3" {
            return entry.to_vec();
        }
        let mut config: Option<(usize, usize)> = None;
        let mut has_colr = false;
        let mut has_pasp = false;
        let mut o = VISUAL_CHILDREN;
        while o + 8 <= entry.len() {
            let size = u32be(entry, o) as i32;
            if size < 8 || o + size as usize > entry.len() {
                break;
            }
            match &entry[o + 4..o + 8] {
                b"avcC" | b"hvcC" => config = Some((o + 8, o + size as usize)),
                b"colr" => has_colr = true,
                b"pasp" => has_pasp = true,
                _ => {}
            }
            o += size as usize;
        }
        if has_colr && has_pasp {
            return entry.to_vec();
        }
        if entry.len() < 36 {
            return entry.to_vec();
        }
        if av1 {
            return if has_pasp {
                entry.to_vec()
            } else {
                Self::append_boxes(
                    entry,
                    o,
                    &Self::pasp_box(entry, display_width, display_height, 1, 1),
                )
            };
        }
        let Some((from, to)) = config else {
            return entry.to_vec();
        };
        let sps = if hevc {
            Self::first_hvcc_sps(entry, from, to)
        } else {
            Self::first_avcc_sps(entry, from, to)
        };
        let Some(sps) = sps else {
            return entry.to_vec();
        };
        let mut t = Track::new(if hevc { Codec::H265 } else { Codec::H264 });
        let parsed = catch_unwind(AssertUnwindSafe(|| {
            if hevc {
                H265Reader::parse_sps(&sps, &mut t);
            } else {
                H264Reader::parse_sps(&sps, &mut t);
            }
        }))
        .is_ok();
        if !parsed {
            return entry.to_vec();
        }
        let mut extra = BoxBuf::new();
        if !has_colr
            && !matches!(t.colour_primaries, -1 | 2)
            && !matches!(t.transfer_characteristics, -1 | 2)
            && !matches!(t.matrix_coefficients, -1 | 2)
        {
            extra.boxed("colr", |b| {
                b.fourcc("nclx");
                b.u16(t.colour_primaries as u32);
                b.u16(t.transfer_characteristics as u32);
                b.u16(t.matrix_coefficients as u32);
                b.u8(if t.full_range { 0x80 } else { 0 });
            });
        }
        let mut add = extra.to_byte_array();
        if !has_pasp {
            add.extend_from_slice(&Self::pasp_box(
                entry,
                display_width,
                display_height,
                t.sar_num,
                t.sar_den,
            ));
        }
        Self::append_boxes(entry, o, &add)
    }

    fn pasp_box(
        entry: &[u8],
        display_width: i32,
        display_height: i32,
        num0: i32,
        den0: i32,
    ) -> Vec<u8> {
        let coded_width = u16be(entry, 32);
        let coded_height = u16be(entry, 34);
        let mut num = num0 as i64;
        let mut den = den0 as i64;
        if coded_width > 0
            && coded_height > 0
            && display_width > 0
            && display_height > 0
            && (coded_width != display_width || coded_height != display_height)
        {
            num = coded_height as i64 * display_width as i64;
            den = coded_width as i64 * display_height as i64;
        }
        if num <= 0 || den <= 0 {
            return Vec::new();
        }
        let g = gcd_l(num, den);
        let mut b = BoxBuf::new();
        b.boxed("pasp", |b| {
            b.u32(num / g);
            b.u32(den / g);
        });
        b.to_byte_array()
    }

    /// `entry` 截到最后一个完整子 box（`end`）后追加 `add` 并更新总大小。
    fn append_boxes(entry: &[u8], end: usize, add: &[u8]) -> Vec<u8> {
        if add.is_empty() {
            return entry.to_vec();
        }
        let mut out = entry[..end].to_vec();
        out.extend_from_slice(add);
        let n = out.len() as u32;
        out[0..4].copy_from_slice(&n.to_be_bytes());
        out
    }

    fn first_avcc_sps(e: &[u8], from: usize, to: usize) -> Option<Vec<u8>> {
        if to - from < 8 || (e[from + 5] & 0x1F) == 0 {
            return None;
        }
        let len = u16be(e, from + 6) as usize;
        if from + 8 + len <= to && len > 0 {
            Some(e[from + 8..from + 8 + len].to_vec())
        } else {
            None
        }
    }

    fn first_hvcc_sps(e: &[u8], from: usize, to: usize) -> Option<Vec<u8>> {
        if to - from < 23 {
            return None;
        }
        let mut p = from + 23;
        let arrays = e[from + 22];
        for _ in 0..arrays {
            if p + 3 > to {
                return None;
            }
            let nal_type = e[p] & 0x3F;
            let count = u16be(e, p + 1) as usize;
            p += 3;
            for _ in 0..count {
                if p + 2 > to {
                    return None;
                }
                let len = u16be(e, p) as usize;
                if p + 2 + len > to {
                    return None;
                }
                if nal_type == 33 && len > 0 {
                    return Some(e[p + 2..p + 2 + len].to_vec());
                }
                p += 2 + len;
            }
        }
        None
    }

    pub fn audio_info(entry: &[u8]) -> Option<AudioInfo> {
        if entry.len() < 36 {
            return None;
        }
        Some(match u16be(entry, 16) {
            2 => {
                if entry.len() < 72 {
                    return None;
                }
                let rate_bits = ((u32be(entry, 40) as u64) << 32) | u32be(entry, 44) as u64;
                let rate = f64::from_bits(rate_bits);
                AudioInfo {
                    channels: u32be(entry, 48) as i32,
                    sample_rate: rate as i32,
                    bits: u32be(entry, 56) as i32,
                    child_start: 72,
                    lpcm_flags: u32be(entry, 60) as i32,
                }
            }
            1 => AudioInfo {
                channels: u16be(entry, 24),
                sample_rate: u16be(entry, 32),
                bits: u16be(entry, 26),
                child_start: if Self::box_at(entry, 52) { 52 } else { 36 },
                lpcm_flags: 0,
            },
            _ => AudioInfo {
                channels: u16be(entry, 24),
                sample_rate: u16be(entry, 32),
                bits: u16be(entry, 26),
                child_start: 36,
                lpcm_flags: 0,
            },
        })
    }

    /// `p` 处是否像 box 头（或已经是 entry 末尾，后面无子 box）。
    fn box_at(e: &[u8], p: usize) -> bool {
        if p == e.len() {
            return true;
        }
        if p + 8 > e.len() {
            return false;
        }
        let size = ((e[p] as i64) << 24)
            | ((e[p + 1] as i64) << 16)
            | ((e[p + 2] as i64) << 8)
            | e[p + 3] as i64;
        size >= 8
            && p as i64 + size <= e.len() as i64
            && (4..8).all(|it| (0x20..=0x7E).contains(&e[p + it]))
    }

    /// `t` 当前配置的完整 sample entry box；编码器无对应 entry 时 None。
    pub fn build(t: &Track) -> Option<Vec<u8>> {
        let mut b = BoxBuf::new();
        Self::write(&mut b, t);
        if b.size() == 0 {
            None
        } else {
            Some(b.to_byte_array())
        }
    }

    pub fn write(buf: &mut BoxBuf, t: &Track) {
        match t.codec {
            Codec::H264 => {
                Self::visual_sample_entry(buf, "avc1", t, |b, t| CodecBoxes::write_avc_c(b, t))
            }
            // hvc1 而非 hev1：AVFoundation 拒绝 hev1；参数集同时保留在带内（同 ffmpeg -tag:v hvc1）。
            Codec::H265 => {
                Self::visual_sample_entry(buf, "hvc1", t, |b, t| CodecBoxes::write_hvc_c(b, t))
            }
            Codec::Aac => Self::audio_sample_entry(buf, "mp4a", t, |b, t| {
                CodecBoxes::write_esds(b, CodecBoxes::OTI_AAC, t.audio_specific_config.as_deref())
            }),
            Codec::Mp3 => Self::audio_sample_entry(buf, "mp4a", t, |b, t| {
                let oti = if t.sample_rate >= 32000 {
                    CodecBoxes::OTI_MPEG1_AUDIO
                } else {
                    CodecBoxes::OTI_MPEG2_AUDIO
                };
                CodecBoxes::write_esds(b, oti, None)
            }),
            Codec::Ac3 => Self::audio_sample_entry(buf, "ac-3", t, |b, t| {
                let record = t.decoder_config_record.as_deref().unwrap_or(&[0u8; 3]);
                b.boxed("dac3", |b| b.bytes(record));
            }),
            Codec::Eac3 => Self::audio_sample_entry(buf, "ec-3", t, |b, t| {
                let record = t.decoder_config_record.as_deref().unwrap_or(&[0u8; 5]);
                b.boxed("dec3", |b| b.bytes(record));
            }),
            Codec::Opus => {
                if let Some(head) = t.decoder_config_record.as_deref() {
                    Self::audio_sample_entry(buf, "Opus", t, |b, _t| {
                        CodecBoxes::write_dops(b, head)
                    });
                }
            }
            // MPEG-1/2 与 MPEG-4 Part 2 视频：mp4v，sequence header / VOL 作 DecoderSpecificInfo。
            Codec::MpegVideo => Self::visual_sample_entry(buf, "mp4v", t, |b, t| {
                CodecBoxes::write_esds_ex(
                    b,
                    t.object_type_indication,
                    t.decoder_config_record.as_deref(),
                    true,
                    0,
                )
            }),
            Codec::Mpeg4Visual => Self::visual_sample_entry(buf, "mp4v", t, |b, t| {
                CodecBoxes::write_esds_ex(
                    b,
                    CodecBoxes::OTI_MPEG4_VISUAL,
                    t.decoder_config_record.as_deref(),
                    true,
                    0,
                )
            }),
            Codec::Dts => Self::audio_sample_entry(buf, "mp4a", t, |b, _t| {
                CodecBoxes::write_esds(b, CodecBoxes::OTI_DTS, None)
            }),
            _ => {}
        }
    }

    /// 由 `type` 视觉 sample entry 与负载 `config` 构造 `config_type` box。
    pub fn visual_entry(entry_type: &str, t: &Track, config_type: &str, config: &[u8]) -> Vec<u8> {
        let mut b = BoxBuf::new();
        Self::visual_sample_entry(&mut b, entry_type, t, |b, _t| {
            b.boxed(config_type, |b| b.bytes(config));
        });
        b.to_byte_array()
    }

    fn visual_sample_entry<F: FnOnce(&mut BoxBuf, &Track)>(
        buf: &mut BoxBuf,
        entry_type: &str,
        t: &Track,
        config: F,
    ) {
        buf.boxed(entry_type, |b| {
            for _ in 0..6 {
                b.u8(0); // reserved
            }
            b.u16(1); // data_reference_index
            b.u16(0);
            b.u16(0); // pre_defined, reserved
            b.u32(0);
            b.u32(0);
            b.u32(0); // pre_defined
            b.u16(t.width as u32);
            b.u16(t.height as u32);
            b.u32(0x0048_0000);
            b.u32(0x0048_0000); // resolution 72dpi
            b.u32(0);
            b.u16(1); // frame_count
            for _ in 0..32 {
                b.u8(0); // compressorname
            }
            b.u16(0x0018); // depth
            b.u16(0xFFFF); // pre_defined
            config(b, t);
            // 同 ffmpeg：位流描述颜色时写 colr（HDR10 需要它才按 HDR 显示），给出 SAR 时写 pasp。
            if !matches!(t.colour_primaries, -1 | 2)
                && !matches!(t.transfer_characteristics, -1 | 2)
                && !matches!(t.matrix_coefficients, -1 | 2)
            {
                b.boxed("colr", |b| {
                    b.fourcc("nclx");
                    b.u16(t.colour_primaries as u32);
                    b.u16(t.transfer_characteristics as u32);
                    b.u16(t.matrix_coefficients as u32);
                    b.u8(if t.full_range { 0x80 } else { 0 });
                });
            }
            if t.sar_num > 0 && t.sar_den > 0 {
                // 约简后写入（1024:1024 -> 1:1），同 ffmpeg。
                let g = gcd(t.sar_num, t.sar_den);
                b.boxed("pasp", |b| {
                    b.u32((t.sar_num / g) as i64);
                    b.u32((t.sar_den / g) as i64);
                });
            }
        });
    }

    fn audio_sample_entry<F: FnOnce(&mut BoxBuf, &Track)>(
        buf: &mut BoxBuf,
        entry_type: &str,
        t: &Track,
        config: F,
    ) {
        buf.boxed(entry_type, |b| {
            for _ in 0..6 {
                b.u8(0); // reserved
            }
            b.u16(1); // data_reference_index
            b.u32(0);
            b.u32(0); // version/revision/vendor
            b.u16(if t.channel_count > 0 {
                t.channel_count as u32
            } else {
                2
            });
            b.u16(16); // samplesize
            b.u16(0);
            b.u16(0); // pre_defined, reserved
                      // 16.16 定点：超过 65535 的采样率不断减半直到放下（96000 -> 48000），同 ffmpeg；
                      // 解码器从配置（ASC、dac3…）读取真实采样率。
            let mut rate = t.sample_rate as i64;
            while rate > 0xFFFF {
                rate /= 2;
            }
            b.u32(rate << 16);
            config(b, t);
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engines::xdm::sample_codec::Codec;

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

    /// 1280x720 Baseline SPS，带 1:1 SAR、limited 色彩（primaries 1/transfer 1/matrix 1）。
    fn test_sps() -> Vec<u8> {
        let mut w = BitWriter::new();
        w.bits(66, 8); // profile_idc baseline
        w.bits(0, 8);
        w.bits(31, 8);
        w.ue(0); // sps id
        w.ue(0); // log2_max_frame_num_minus4
        w.ue(0); // pic_order_cnt_type
        w.ue(0); // log2_max_pic_order_cnt_lsb_minus4
        w.ue(1); // max_num_ref_frames
        w.bit(false); // gaps
        w.ue(79); // pic_width_in_mbs_minus1 -> 80*16 = 1280
        w.ue(44); // pic_height_in_map_units_minus1 -> 45*16 = 720
        w.bit(true); // frame_mbs_only_flag
        w.bit(true); // direct_8x8_inference_flag
        w.bit(false); // frame_cropping_flag
        w.bit(true); // vui_parameters_present_flag
                     // VUI
        w.bit(true); // aspect_ratio_info_present
        w.bits(1, 8); // 1:1
        w.bit(false); // overscan
        w.bit(true); // video_signal_type_present
        w.bits(5, 3); // video_format
        w.bit(true); // full_range
        w.bit(true); // colour_description_present
        w.bits(1, 8);
        w.bits(1, 8);
        w.bits(1, 8);
        let mut nal = vec![0x67];
        nal.extend_from_slice(&w.bytes());
        nal
    }

    #[test]
    fn parse_sps_and_build_avc1_entry() {
        let sps = test_sps();
        let mut track = Track::new(Codec::H264);
        H264Reader::parse_sps(&sps, &mut track);
        assert_eq!((track.width, track.height), (1280, 720));
        assert_eq!((track.sar_num, track.sar_den), (1, 1));
        assert_eq!(track.colour_primaries, 1);
        assert_eq!(track.transfer_characteristics, 1);
        assert_eq!(track.matrix_coefficients, 1);
        assert!(track.full_range);
        track.parameter_sets = vec![sps, vec![0x68, 0xCE, 0x3C, 0x80]];
        let entry = SampleEntries::build(&track).unwrap();
        assert_eq!(&entry[4..8], b"avc1");
        assert_eq!(u16be(&entry, 32), 1280);
        assert_eq!(u16be(&entry, 34), 720);
        // 子 box：avcC, colr, pasp 顺序
        let mut o = 86usize;
        let mut types = Vec::new();
        while o + 8 <= entry.len() {
            let size = u32be(&entry, o) as usize;
            types.push(String::from_utf8_lossy(&entry[o + 4..o + 8]).to_string());
            o += size;
        }
        assert_eq!(types, vec!["avcC", "colr", "pasp"]);
        assert_eq!(o, entry.len());
        // pasp 约简为 1:1
        let pasp_at = entry.windows(4).position(|w| w == b"pasp").unwrap() - 4;
        assert_eq!(u32be(&entry, pasp_at + 8), 1);
        assert_eq!(u32be(&entry, pasp_at + 12), 1);
    }

    #[test]
    fn build_audio_and_opus_entries() {
        let mut aac = Track::new(Codec::Aac);
        aac.sample_rate = 96000;
        aac.channel_count = 6;
        aac.audio_specific_config = Some(vec![0x11, 0x90]);
        let entry = SampleEntries::build(&aac).unwrap();
        assert_eq!(&entry[4..8], b"mp4a");
        assert_eq!(u16be(&entry, 24), 6);
        // 96000 -> 48000，16.16 定点
        assert_eq!(u32be(&entry, 32), 48000i64 << 16);
        assert!(entry.windows(4).any(|w| w == b"esds"));

        let mut ac3 = Track::new(Codec::Ac3);
        ac3.sample_rate = 48000;
        ac3.channel_count = 6;
        ac3.decoder_config_record = Some(vec![0x50, 0x11, 0x40]);
        let entry = SampleEntries::build(&ac3).unwrap();
        assert_eq!(&entry[4..8], b"ac-3");
        assert!(entry.windows(4).any(|w| w == b"dac3"));
        assert_eq!(
            &entry[entry.len() - 11..entry.len() - 3],
            &[0, 0, 0, 11, b'd', b'a', b'c', b'3']
        );
        assert_eq!(&entry[entry.len() - 3..], &[0x50, 0x11, 0x40]);

        let mut opus = Track::new(Codec::Opus);
        opus.sample_rate = 48000;
        opus.channel_count = 2;
        opus.decoder_config_record = Some({
            let mut h = b"OpusHead".to_vec();
            h.extend_from_slice(&[1, 2, 0x38, 0x01, 0x80, 0xBB, 0, 0, 0, 0, 0]);
            h
        });
        let entry = SampleEntries::build(&opus).unwrap();
        assert_eq!(&entry[4..8], b"Opus");
        assert!(entry.windows(4).any(|w| w == b"dOps"));

        let mut hp = Track::new(Codec::Opus);
        hp.decoder_config_record = None;
        assert!(SampleEntries::build(&hp).is_none());

        let mut unknown = Track::new(Codec::Unknown);
        unknown.sample_rate = 48000;
        assert!(SampleEntries::build(&unknown).is_none());
    }

    #[test]
    fn visual_entry_helper_contains_config_box() {
        let track = Track::new(Codec::H264);
        let entry = SampleEntries::visual_entry("avc1", &track, "avcC", &[1, 2, 3]);
        assert_eq!(&entry[4..8], b"avc1");
        assert_eq!(
            &entry[86..],
            &[0, 0, 0, 11, b'a', b'v', b'c', b'C', 1, 2, 3]
        );
    }

    #[test]
    fn with_vui_boxes_adds_missing_colr_and_pasp_from_sps() {
        let mut entry = vec![0u8; 86];
        entry[4..8].copy_from_slice(b"avc1");
        entry[32..34].copy_from_slice(&(1280u16).to_be_bytes());
        entry[34..36].copy_from_slice(&(720u16).to_be_bytes());
        let mut config = super::super::box_buf::BoxBuf::new();
        let sps = test_sps();
        CodecBoxes::write_avc_c(&mut config, &{
            let mut t = Track::new(Codec::H264);
            t.parameter_sets = vec![sps.clone(), vec![0x68, 1]];
            t
        });
        let avcc = config.to_byte_array();
        let size = (entry.len() + avcc.len()) as u32;
        entry[0..4].copy_from_slice(&size.to_be_bytes());
        entry.extend_from_slice(&avcc);

        // 无显示尺寸覆盖：pasp 取 SPS 的 1:1；colr 从 SPS 解析。
        let out = SampleEntries::with_vui_boxes(&entry, 0, 0);
        assert!(out.len() > entry.len());
        assert_eq!(u32be(&out, 0) as usize, out.len());
        assert!(out.windows(4).any(|w| w == b"colr"));
        assert!(out.windows(4).any(|w| w == b"pasp"));

        // 已有 colr/pasp 时原样返回。
        let again = SampleEntries::with_vui_boxes(&out, 0, 0);
        assert_eq!(again, out);

        // 显示宽高与编码尺寸不同：pasp 取 720*640 : 1280*720 = 1:2。
        let out2 = SampleEntries::with_vui_boxes(&entry, 640, 720);
        let pasp_at = out2.windows(4).position(|w| w == b"pasp").unwrap() - 4;
        assert_eq!(u32be(&out2, pasp_at + 8), 1);
        assert_eq!(u32be(&out2, pasp_at + 12), 2);

        // 非视觉 entry 原样返回。
        let other = vec![0u8; 90];
        assert_eq!(SampleEntries::with_vui_boxes(&other, 0, 0), other);
    }

    #[test]
    fn audio_info_versions() {
        let mut v0 = vec![0u8; 40];
        v0[16..18].copy_from_slice(&0u16.to_be_bytes());
        v0[24..26].copy_from_slice(&2u16.to_be_bytes());
        v0[26..28].copy_from_slice(&16u16.to_be_bytes());
        v0[32..34].copy_from_slice(&(48000u16).to_be_bytes());
        assert_eq!(
            SampleEntries::audio_info(&v0),
            Some(AudioInfo {
                channels: 2,
                sample_rate: 48000,
                bits: 16,
                child_start: 36,
                lpcm_flags: 0
            })
        );

        // QuickTime v1 with children at 52
        let mut v1 = vec![0u8; 68];
        v1[16..18].copy_from_slice(&1u16.to_be_bytes());
        v1[24..26].copy_from_slice(&6u16.to_be_bytes());
        v1[26..28].copy_from_slice(&16u16.to_be_bytes());
        v1[32..34].copy_from_slice(&(44100u16).to_be_bytes());
        v1[52..56].copy_from_slice(&16u32.to_be_bytes());
        v1[56..60].copy_from_slice(b"esds");
        assert_eq!(
            SampleEntries::audio_info(&v1),
            Some(AudioInfo {
                channels: 6,
                sample_rate: 44100,
                bits: 16,
                child_start: 52,
                lpcm_flags: 0
            })
        );
        // ISO v1 without extra fields (entry too short for fields at 52): child start 36
        let mut iso_v1 = vec![0u8; 40];
        iso_v1[16..18].copy_from_slice(&1u16.to_be_bytes());
        iso_v1[24..26].copy_from_slice(&2u16.to_be_bytes());
        assert_eq!(SampleEntries::audio_info(&iso_v1).unwrap().child_start, 36);

        // QuickTime v2
        let mut v2 = vec![0u8; 80];
        v2[16..18].copy_from_slice(&2u16.to_be_bytes());
        v2[40..48].copy_from_slice(&48000.0f64.to_bits().to_be_bytes());
        v2[48..52].copy_from_slice(&8u32.to_be_bytes());
        v2[56..60].copy_from_slice(&24u32.to_be_bytes());
        v2[60..64].copy_from_slice(&3u32.to_be_bytes());
        let info = SampleEntries::audio_info(&v2).unwrap();
        assert_eq!(info.channels, 8);
        assert_eq!(info.sample_rate, 48000);
        assert_eq!(info.bits, 24);
        assert_eq!(info.child_start, 72);
        assert_eq!(info.lpcm_flags, 3);
        assert!(SampleEntries::audio_info(&[0u8; 35]).is_none());
    }
}
