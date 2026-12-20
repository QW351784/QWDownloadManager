//! 逐行移植自 XDM `media/muxer/transmux/mp4/CodecBoxes.kt`：
//! stsd sample entry 内嵌编解码配置 box（avcC/hvcC/dOps/esds）构造器与 esds 码率回填。
//!
//! 上游：XDM https://github.com/subhra74/xdm
//! Copyright 2026 Subhra Das Gupta
//! SPDX-License-Identifier: GPL-3.0-or-later WITH AdditionRef-XDM-Android-Official-Store-Builds
//! 本项目按 AGPL-3.0-or-later 兼容方式并入，保留上游版权与许可声明。

use super::box_buf::BoxBuf;
use super::sample_track::Track;
use super::transmux_io::unescape_rbsp;

/// MPEG-4 AAC AudioSpecificConfig 的 object type indication。
pub const OTI_AAC: i32 = 0x40;
/// MPEG-4 Part 2 visual（ISO/IEC 14496-2）。
pub const OTI_MPEG4_VISUAL: i32 = 0x20;
/// MPEG-2 video, Main profile（ISO/IEC 13818-2）；ffmpeg 对任何 MPEG-2 视频写的类型。
pub const OTI_MPEG2_VIDEO: i32 = 0x61;
/// MPEG-1 video（ISO/IEC 11172-2）。
pub const OTI_MPEG1_VIDEO: i32 = 0x6A;
/// DTS（mp4ra.org 注册），ffmpeg 在 MP4 里写为无 ddts box 的 mp4a entry。
pub const OTI_DTS: i32 = 0xA9;
/// MPEG-1 audio（ISO/IEC 11172-3，任意层）。
pub const OTI_MPEG1_AUDIO: i32 = 0x6B;
/// MPEG-2 低采样率音频（ISO/IEC 13818-3：16/22.05/24 kHz 与 MPEG-2.5 速率）。
pub const OTI_MPEG2_AUDIO: i32 = 0x69;

/// stsd sample entry 内编解码配置 box 的写入器。
pub struct CodecBoxes;

impl CodecBoxes {
    pub const OTI_AAC: i32 = OTI_AAC;
    pub const OTI_MPEG4_VISUAL: i32 = OTI_MPEG4_VISUAL;
    pub const OTI_MPEG2_VIDEO: i32 = OTI_MPEG2_VIDEO;
    pub const OTI_MPEG1_VIDEO: i32 = OTI_MPEG1_VIDEO;
    pub const OTI_DTS: i32 = OTI_DTS;
    pub const OTI_MPEG1_AUDIO: i32 = OTI_MPEG1_AUDIO;
    pub const OTI_MPEG2_AUDIO: i32 = OTI_MPEG2_AUDIO;
    fn h264_type(nal: &[u8]) -> u8 {
        nal.first().copied().unwrap_or(0) & 0x1F
    }

    fn h265_type(nal: &[u8]) -> u8 {
        ((nal.first().copied().unwrap_or(0) as i32 >> 1) & 0x3F) as u8
    }

    /// 由 H.264 SPS/PPS NAL 单元（含 NAL 头字节）写 avcC 负载 + box。
    pub fn write_avc_c(buf: &mut BoxBuf, track: &Track) {
        let sps_list: Vec<&Vec<u8>> = track
            .parameter_sets
            .iter()
            .filter(|nal| Self::h264_type(nal) == 7)
            .collect();
        let pps_list: Vec<&Vec<u8>> = track
            .parameter_sets
            .iter()
            .filter(|nal| Self::h264_type(nal) == 8)
            .collect();
        let fallback_sps = vec![0u8, 0, 0, 0];
        let sps: &[u8] = sps_list
            .first()
            .map(|s| s.as_slice())
            .unwrap_or(&fallback_sps);
        let sps_ext: Vec<&Vec<u8>> = track
            .parameter_sets
            .iter()
            .filter(|nal| Self::h264_type(nal) == 13)
            .collect();
        buf.boxed("avcC", |b| {
            b.u8(1); // configurationVersion
            b.u8(sps[1] as u32); // AVCProfileIndication
            b.u8(sps[2] as u32); // profile_compatibility
            b.u8(sps[3] as u32); // AVCLevelIndication
            b.u8(0xFF); // reserved(6)=1 + lengthSizeMinusOne=3
            b.u8(0xE0 | (sps_list.len() as u32 & 0x1F));
            for s in &sps_list {
                b.u16(s.len() as u32);
                b.bytes(s);
            }
            b.u8(pps_list.len() as u32);
            for p in &pps_list {
                b.u16(p.len() as u32);
                b.bytes(p);
            }
            // ISO/IEC 14496-15 5.3.3.1：除 Baseline/Main/Extended 外的档次都加这些字段（同 ffmpeg）。
            let profile = sps[1] as i32;
            if !matches!(profile, 66 | 77 | 88) {
                b.u8(0xFC | ((track.chroma_format & 3) as u32));
                b.u8(0xF8 | (((track.bit_depth_luma - 8) & 7) as u32));
                b.u8(0xF8 | (((track.bit_depth_chroma - 8) & 7) as u32));
                b.u8(sps_ext.len() as u32); // numOfSequenceParameterSetExt（alpha 平面）
                for e in &sps_ext {
                    b.u16(e.len() as u32);
                    b.bytes(e);
                }
            }
        });
    }

    /// 由 H.265 VPS/SPS/PPS 写 hvcC 负载 + box。General PTL 在 SPS RBSP[1..12] 字节对齐。
    pub fn write_hvc_c(buf: &mut BoxBuf, track: &Track) {
        let vps: Vec<&Vec<u8>> = track
            .parameter_sets
            .iter()
            .filter(|nal| Self::h265_type(nal) == 32)
            .collect();
        let sps: Vec<&Vec<u8>> = track
            .parameter_sets
            .iter()
            .filter(|nal| Self::h265_type(nal) == 33)
            .collect();
        let pps: Vec<&Vec<u8>> = track
            .parameter_sets
            .iter()
            .filter(|nal| Self::h265_type(nal) == 34)
            .collect();
        // 把 VPS 与每个 SPS 的 general profile/tier/level 合并，如 ffmpeg（hvcc_update_ptl）：
        // 取最高 tier 与 profile、最高 tier 的 level，兼容与约束位只保留所有集合都置位的位。
        let mut profile_space = 0u32;
        let mut tier = 0u32;
        let mut profile_idc = 0u32;
        let mut level_idc = 0u32;
        let mut compat = [0xFFu8; 4];
        let mut constraints = [0xFFu8; 6];
        let mut merged = 0;
        for (nal, at) in vps
            .iter()
            .map(|n| (*n, 4usize))
            .chain(sps.iter().map(|n| (*n, 1usize)))
        {
            if nal.len() < 2 {
                continue;
            }
            let rbsp = unescape_rbsp(nal, 2, nal.len() - 2);
            if rbsp.len() < at + 12 {
                continue;
            }
            let b0 = rbsp[at] as u32;
            let t = (b0 >> 5) & 1;
            let level = rbsp[at + 11] as u32;
            profile_space = b0 >> 6;
            level_idc = if tier < t {
                level
            } else {
                level_idc.max(level)
            };
            tier = tier.max(t);
            profile_idc = profile_idc.max(b0 & 0x1F);
            for k in 0..4 {
                compat[k] &= rbsp[at + 1 + k];
            }
            for k in 0..6 {
                constraints[k] &= rbsp[at + 5 + k];
            }
            merged += 1;
        }
        if merged == 0 {
            compat.fill(0);
            constraints.fill(0);
        }
        let profile_byte = (profile_space << 6) | (tier << 5) | profile_idc;
        buf.boxed("hvcC", |b| {
            b.u8(1); // configurationVersion
            b.u8(profile_byte); // profile_space/tier/profile_idc
            b.bytes(&compat); // general_profile_compatibility_flags
            b.bytes(&constraints); // general_constraint_indicator_flags
            b.u8(level_idc); // general_level_idc
            b.u16(0xF000); // min_spatial_segmentation_idc（reserved 1111 + 0）
            b.u8(0xFC); // parallelismType
            b.u8(0xFC | ((track.chroma_format & 3) as u32));
            b.u8(0xF8 | (((track.bit_depth_luma - 8) & 7) as u32));
            b.u8(0xF8 | (((track.bit_depth_chroma - 8) & 7) as u32));
            b.u16(0); // avgFrameRate
                      // constantFrameRate(2)=0, numTemporalLayers(3), temporalIdNested(1), lengthSizeMinusOne(2)=3
            b.u8(((track.temporal_layers as u32 & 7) << 3)
                | ((if track.temporal_id_nested { 1 } else { 0 }) << 2)
                | 3);
            let arrays: Vec<(u32, &Vec<&Vec<u8>>)> = vec![(32, &vps), (33, &sps), (34, &pps)]
                .into_iter()
                .filter(|(_, list)| !list.is_empty())
                .collect();
            b.u8(arrays.len() as u32);
            for (ty, list) in arrays {
                // array_completeness 1，hvc1 要求（ffmpeg -tag:v hvc1 亦如此）：配置的所有集合都在数组里。
                b.u8(0x80 | ty);
                b.u16(list.len() as u32);
                for n in list {
                    b.u16(n.len() as u32);
                    b.bytes(n);
                }
            }
        });
    }

    /// 由 Ogg/Matroska `OpusHead` 写 dOps box（ISO-BMFF §4.3.2）：同字段大端且去 magic、version 0。
    pub fn write_dops(buf: &mut BoxBuf, opus_head: &[u8]) {
        fn le16(h: &[u8], o: usize) -> u32 {
            (h[o] as u32) | ((h[o + 1] as u32) << 8)
        }
        let channels = opus_head[9] as u32;
        let family = opus_head[18] as u32;
        buf.boxed("dOps", |b| {
            b.u8(0); // Version
            b.u8(channels); // OutputChannelCount
            b.u16(le16(opus_head, 10)); // PreSkip
            b.u32(le16(opus_head, 12) as i64 | ((le16(opus_head, 14) as i64) << 16)); // InputSampleRate
            b.u16(le16(opus_head, 16)); // OutputGain
            b.u8(family); // ChannelMappingFamily
            if family != 0 && opus_head.len() >= 21 + channels as usize {
                b.bytes(&opus_head[19..21 + channels as usize]); // StreamCount, CoupledCount, ChannelMapping
            }
        });
    }

    /// `write_dops` 的逆操作：从 dOps 内容（box 负载，不是完整 box）重建 `OpusHead`。
    pub fn opus_head_from_dops(dops: &[u8]) -> Option<Vec<u8>> {
        if dops.len() < 11 {
            return None;
        }
        let tail = &dops[10..];
        let mut h = vec![0u8; 18 + tail.len()];
        h[..8].copy_from_slice(b"OpusHead");
        h[8] = 1; // version
        h[9] = dops[1]; // channel count
        h[10] = dops[3];
        h[11] = dops[2]; // pre-skip, BE -> LE
        h[12] = dops[7];
        h[13] = dops[6];
        h[14] = dops[5];
        h[15] = dops[4]; // input sample rate
        h[16] = dops[9];
        h[17] = dops[8]; // output gain
        h[18..].copy_from_slice(tail);
        Some(h)
    }

    /// 带 ES/DecoderConfig/SL 描述符链的 esds box（ISO/IEC 14496-14）；`dsi` 可选（MP3 无）。
    /// 描述符大小用 4 字节可扩展形式，长 DecoderSpecificInfo 仍有效（1 字节大小只到 127）。
    pub fn write_esds(buf: &mut BoxBuf, object_type_indication: i32, dsi: Option<&[u8]>) {
        Self::write_esds_ex(buf, object_type_indication, dsi, false, 0);
    }

    pub fn write_esds_ex(
        buf: &mut BoxBuf,
        object_type_indication: i32,
        dsi: Option<&[u8]>,
        video: bool,
        es_id: i32,
    ) {
        fn descriptor(b: &mut BoxBuf, tag: u8, size: usize) {
            b.u8(tag as u32);
            for i in (1..=3).rev() {
                b.u8((((size >> (7 * i)) & 0x7F) | 0x80) as u32);
            }
            b.u8((size & 0x7F) as u32);
        }
        buf.boxed("esds", |b| {
            b.full_box_header(0, 0);
            let dsi_len = dsi.map(|d| 5 + d.len()).unwrap_or(0);
            descriptor(b, 0x03, 3 + 5 + 13 + dsi_len + 5 + 1); // ES_Descriptor
            b.u16(es_id as u32);
            b.u8(0); // stream priority/flags
            descriptor(b, 0x04, 13 + dsi_len); // DecoderConfigDescriptor
            b.u8(object_type_indication as u32);
            b.u8(if video { 0x11 } else { 0x15 }); // streamType visual(4)/audio(5)<<2 | upstream 0 | reserved 1
            b.u24(0); // bufferSizeDB
            b.u32(0); // maxBitrate
            b.u32(0); // avgBitrate
            if let Some(dsi) = dsi {
                descriptor(b, 0x05, dsi.len());
                b.bytes(dsi);
            }
            descriptor(b, 0x06, 1); // SLConfigDescriptor
            b.u8(0x02);
        });
    }

    /// `entry` 的 esds 中 DecoderConfigDescriptor 的 bufferSizeDB 偏移，没有则 -1。
    fn esds_rates_at(entry: &[u8]) -> i32 {
        fn descriptor(entry: &[u8], p: &mut usize, tag: u8) -> bool {
            if *p >= entry.len() || entry[*p] != tag {
                return false;
            }
            *p += 1;
            let mut n = 0;
            while n < 4 && *p < entry.len() {
                let b = entry[*p];
                *p += 1;
                n += 1;
                if b & 0x80 == 0 {
                    break;
                }
            }
            true
        }
        let mut e: isize = -1;
        if entry.len() > 8 {
            for k in 4..entry.len() - 4 {
                if &entry[k..k + 4] == b"esds" {
                    e = k as isize;
                    break;
                }
            }
        }
        if e < 0 {
            return -1;
        }
        let mut p = e as usize + 8; // fourcc, version/flags
        if !descriptor(entry, &mut p, 0x03) {
            return -1;
        }
        if p + 3 > entry.len() {
            return -1;
        }
        let flags = entry[p + 2];
        p += 3;
        if flags & 0x80 != 0 {
            p += 2;
        }
        if flags & 0x40 != 0 && p < entry.len() {
            p += 1 + entry[p] as usize;
        }
        if flags & 0x20 != 0 {
            p += 2;
        }
        if !descriptor(entry, &mut p, 0x04) {
            return -1;
        }
        let at = p + 2; // objectTypeIndication, streamType
        if at + 11 <= entry.len() {
            at as i32
        } else {
            -1
        }
    }

    /// `entry` 的 esds 是否带 bufferSizeDB、maxBitrate、avgBitrate 且全为 0。
    pub fn esds_rates_unset(entry: &[u8]) -> bool {
        let at = Self::esds_rates_at(entry);
        at >= 0 && entry[at as usize..at as usize + 11].iter().all(|&b| b == 0)
    }

    /// esds 存在且码率全 0 时把 `rates` 填进去；否则原样返回。
    pub fn with_esds_rates(entry: &[u8], rates: &EsdsRates) -> Vec<u8> {
        if !Self::esds_rates_unset(entry) {
            return entry.to_vec();
        }
        let at = Self::esds_rates_at(entry) as usize;
        let mut out = entry.to_vec();
        fn put(out: &mut [u8], v: i64, n: usize, o: usize) {
            for k in 0..n {
                out[o + k] = (v >> (8 * (n - 1 - k))) as u8;
            }
        }
        put(&mut out, rates.buffer_size.min(0xFFFFFF), 3, at);
        put(&mut out, rates.max.min(0xFFFFFFFF), 4, at + 3);
        put(&mut out, rates.avg.min(0xFFFFFFFF), 4, at + 7);
        out
    }
}

/// 轨道的 esds 码率：时长平均、解码时间每个整秒内最多位数、最大采样字节数（bufferSizeDB）。
/// 单遍采样表，无每采样状态。
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub struct EsdsRates {
    pub avg: i64,
    pub max: i64,
    pub buffer_size: i64,
}

impl EsdsRates {
    pub fn of(t: &Track) -> Self {
        let s = &t.samples;
        if s.size() == 0 || t.timescale <= 0 {
            return Self::default();
        }
        let mut total = 0i64;
        let mut duration = 0i64;
        let mut largest = 0i64;
        let mut bucket = i64::MIN;
        let mut bucket_bytes = 0i64;
        let mut max_bytes = 0i64;
        for i in 0..s.size() {
            let size = s.sample_size(i) as i64;
            total += size;
            duration += s.duration(i);
            largest = largest.max(size);
            let b = s.dts(i).div_euclid(t.timescale as i64);
            if b != bucket {
                max_bytes = max_bytes.max(bucket_bytes);
                bucket = b;
                bucket_bytes = 0;
            }
            bucket_bytes += size;
        }
        max_bytes = max_bytes.max(bucket_bytes);
        let avg = if duration > 0 {
            total * 8 * t.timescale as i64 / duration
        } else {
            0
        };
        // 不足一秒的流：唯一桶不是完整一秒的量。
        let max = avg.max(if duration >= t.timescale as i64 {
            max_bytes * 8
        } else {
            avg
        });
        Self {
            avg,
            max,
            buffer_size: largest,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engines::xdm::sample_codec::Codec;

    fn be32(b: &[u8], o: usize) -> u32 {
        u32::from_be_bytes(b[o..o + 4].try_into().unwrap())
    }

    #[test]
    fn avcc_box_from_sps_and_pps() {
        let mut track = Track::new(Codec::H264);
        let sps = vec![0x67, 100, 0, 40, 0xAA];
        let pps = vec![0x68, 0xEE, 0x3C, 0x80];
        track.parameter_sets = vec![sps.clone(), pps.clone()];
        track.chroma_format = 1;
        track.bit_depth_luma = 10;
        track.bit_depth_chroma = 10;
        let mut buf = BoxBuf::new();
        CodecBoxes::write_avc_c(&mut buf, &track);
        let bytes = buf.to_byte_array();
        let size = be32(&bytes, 0) as usize;
        assert_eq!(size, bytes.len());
        assert_eq!(&bytes[4..8], b"avcC");
        assert_eq!(&bytes[8..14], &[1, 100, 0, 40, 0xFF, 0xE1]);
        assert_eq!(&bytes[14..16], &[0, 5]);
        assert_eq!(&bytes[16..21], sps.as_slice());
        assert_eq!(bytes[21], 1);
        assert_eq!(&bytes[22..24], &[0, 4]);
        assert_eq!(&bytes[24..28], pps.as_slice());
        // 0xFC | 1 = 0xFD, 0xF8 | 2 = 0xFA, num SPS ext 0
        assert_eq!(&bytes[28..32], &[0xFD, 0xFA, 0xFA, 0]);
        assert_eq!(bytes.len(), 32);
    }

    #[test]
    fn avcc_baseline_omits_extension_fields() {
        let mut track = Track::new(Codec::H264);
        track.parameter_sets = vec![vec![0x67, 66, 0, 31, 1], vec![0x68, 1]];
        let mut buf = BoxBuf::new();
        CodecBoxes::write_avc_c(&mut buf, &track);
        let bytes = buf.to_byte_array();
        assert_eq!(&bytes[8..14], &[1, 66, 0, 31, 0xFF, 0xE1]);
        assert_eq!(&bytes[14..16], &[0, 5]);
        assert_eq!(bytes[21], 1);
        assert_eq!(&bytes[22..24], &[0, 2]);
        assert_eq!(bytes.len(), 26);
    }

    #[test]
    fn hvcc_merges_profile_tier_level_and_lists_arrays() {
        let mut track = Track::new(Codec::H265);
        // 两个 SPS：tier 0 profile 1 level 93；tier 1 profile 2 level 120 -> 合并 tier1, profile2, level120
        let mut sps1 = vec![0x42u8, 0x01];
        let mut rbsp1 = vec![0u8; 13];
        rbsp1[1] = 0x01; // space 0, tier 0, profile 1
        rbsp1[2..6].fill(0x0F);
        rbsp1[6..12].fill(0xAA);
        rbsp1[12] = 93;
        sps1.extend_from_slice(&rbsp1);
        let mut sps2 = vec![0x42u8, 0x01];
        let mut rbsp2 = vec![0u8; 13];
        rbsp2[1] = 0x22; // space 0, tier 1, profile 2
        rbsp2[2..6].fill(0x33);
        rbsp2[6..12].fill(0xFC);
        rbsp2[12] = 120;
        sps2.extend_from_slice(&rbsp2);
        track.parameter_sets = vec![sps1, sps2];
        track.temporal_layers = 2;
        track.temporal_id_nested = true;
        track.chroma_format = 1;
        let mut buf = BoxBuf::new();
        CodecBoxes::write_hvc_c(&mut buf, &track);
        let bytes = buf.to_byte_array();
        assert_eq!(&bytes[4..8], b"hvcC");
        assert_eq!(bytes[8], 1);
        assert_eq!(bytes[9], 0x22); // profile space 0, tier 1, profile 2
        assert_eq!(&bytes[10..14], &[0x03, 0x03, 0x03, 0x03]); // compat AND
        assert_eq!(&bytes[14..20], &[0xA8, 0xA8, 0xA8, 0xA8, 0xA8, 0xA8]); // constraints AND
        assert_eq!(bytes[20], 120); // level of highest tier
        assert_eq!(&bytes[21..23], &[0xF0, 0x00]);
        assert_eq!(&bytes[23..30], &[0xFC, 0xFD, 0xF8, 0xF8, 0, 0, 0x17]);
        // numTemporalLayers 2 << 3 = 0x10, nested 1<<2 = 4, lengthSize 3 => 0x17
        assert_eq!(bytes[30], 1); // one array (SPS only)
        assert_eq!(bytes[31], 0x80 | 33);
        assert_eq!(&bytes[32..34], &[0, 2]);
        let mut p = 34;
        for sps in &track.parameter_sets {
            let len = u16::from_be_bytes(bytes[p..p + 2].try_into().unwrap()) as usize;
            assert_eq!(&bytes[p + 2..p + 2 + len], sps.as_slice());
            p += 2 + len;
        }
        assert_eq!(p, bytes.len());
    }

    #[test]
    fn dops_and_opus_head_roundtrip() {
        let mut head = Vec::new();
        head.extend_from_slice(b"OpusHead");
        head.push(1);
        head.push(2); // channels
        head.extend_from_slice(&312u16.to_le_bytes()); // preskip
        head.extend_from_slice(&48000u32.to_le_bytes()); // rate
        head.extend_from_slice(&0u16.to_le_bytes()); // gain
        head.push(0); // family 0 -> no mapping
        let mut buf = BoxBuf::new();
        CodecBoxes::write_dops(&mut buf, &head);
        let full = buf.to_byte_array();
        assert_eq!(&full[4..8], b"dOps");
        assert_eq!(full.len(), 8 + 11);
        let payload = &full[8..];
        assert_eq!(payload[0], 0);
        assert_eq!(payload[1], 2);
        assert_eq!(&payload[2..4], &312u16.to_be_bytes());
        assert_eq!(be32(payload, 4), 48000);
        assert_eq!(&payload[8..11], &[0, 0, 0]);
        let rebuilt = CodecBoxes::opus_head_from_dops(payload).unwrap();
        assert_eq!(rebuilt, head);
        assert!(CodecBoxes::opus_head_from_dops(&payload[..10]).is_none());

        // 多声道映射（family 1）：StreamCount/CoupledCount/Mapping 尾随
        let mut head2 = head.clone();
        head2[18] = 1;
        head2.extend_from_slice(&[1, 1, 0, 1]);
        let mut buf2 = BoxBuf::new();
        CodecBoxes::write_dops(&mut buf2, &head2);
        let full2 = buf2.to_byte_array();
        assert_eq!(full2.len(), 8 + 11 + 4);
        assert_eq!(CodecBoxes::opus_head_from_dops(&full2[8..]).unwrap(), head2);
    }

    #[test]
    fn esds_rates_are_filled_once() {
        let mut buf = BoxBuf::new();
        CodecBoxes::write_esds(&mut buf, OTI_AAC, Some(&[0x11, 0x90]));
        let entry = buf.to_byte_array();
        assert_eq!(&entry[4..8], b"esds");
        assert!(CodecBoxes::esds_rates_unset(&entry));
        let at = CodecBoxes::esds_rates_at(&entry) as usize;
        let rates = EsdsRates {
            avg: 128000,
            max: 0x1_0000_0000, // 超过 u32 上限被钳位
            buffer_size: 0x12_3456,
        };
        let filled = CodecBoxes::with_esds_rates(&entry, &rates);
        assert!(!CodecBoxes::esds_rates_unset(&filled));
        assert_eq!(&filled[at..at + 3], &[0x12, 0x34, 0x56]);
        assert_eq!(be32(&filled, at + 3), 0xFFFF_FFFF);
        assert_eq!(be32(&filled, at + 7), 128000);
        // 已填过的不再修改
        assert_eq!(CodecBoxes::with_esds_rates(&filled, &rates), filled);
        // 无 esds 的原样返回
        let plain = vec![1, 2, 3, 4, 5, 6, 7, 8];
        assert!(!CodecBoxes::esds_rates_unset(&plain));
        assert_eq!(CodecBoxes::with_esds_rates(&plain, &rates), plain);

        // MP3 无 DSI
        let mut b2 = BoxBuf::new();
        CodecBoxes::write_esds(&mut b2, OTI_MPEG1_AUDIO, None);
        let e2 = b2.to_byte_array();
        assert!(CodecBoxes::esds_rates_unset(&e2));
        let at2 = CodecBoxes::esds_rates_at(&e2);
        assert!(at2 > 8, "must find nested DecoderConfigDescriptor");
    }

    #[test]
    fn esds_rates_computed_from_sample_table() {
        let mut track = Track::new(Codec::Aac);
        track.timescale = 1000;
        for i in 0..4i64 {
            track.samples.add(i * 10, 4, i * 500, i * 500, true, 1);
        }
        track.samples.set_last_duration(500);
        track.samples.derive_durations();
        let rates = EsdsRates::of(&track);
        assert_eq!(rates.buffer_size, 4);
        assert_eq!(rates.avg, 64);
        assert_eq!(rates.max, 64);

        let mut burst = Track::new(Codec::Aac);
        burst.timescale = 1000;
        burst.samples.add(0, 100, 0, 0, true, 1);
        burst.samples.add(100, 10, 500, 500, true, 1);
        burst.samples.add(110, 20, 1000, 1000, true, 1);
        burst.samples.set_last_duration(500);
        burst.samples.derive_durations();
        let r = EsdsRates::of(&burst);
        // total 130 bytes over 1.5s -> avg = 130*8*1000/1500 = 693
        assert_eq!(r.avg, 693);
        // second 0 bytes 110 -> 880 bits/s > avg
        assert_eq!(r.max, 880);
        assert_eq!(r.buffer_size, 100);

        let empty = Track::new(Codec::Aac);
        assert_eq!(EsdsRates::of(&empty), EsdsRates::default());
    }
}
