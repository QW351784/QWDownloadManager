//! 逐行移植自 XDM `media/muxer/transmux/ts/EsProbe.kt`：
//! 从首批 PES 负载识别 TS 流的编解码器，用于 PMT 条目没有说明的流（私有数据、未知 stream type、
//! 根本没有 PMT），同 ffmpeg 的 probing。只有强证据才计入，因为各视频格式的起始码会重叠：
//!  - MPEG-4 Part 2：visual object sequence（B0）或 VOP（B6），两者都不是合法 NAL 头；
//!  - MPEG-1/2 视频：sequence header（00 00 01 B3）或 GOP header（B8），且不是上述
//!    （B3 也是 MPEG-4 的 group_of_vop 代码）；
//!  - HEVC：VPS/SPS/PPS 中两个，或首单元是 access unit delimiter，且两字节 NAL 头合法
//!    （layer 0，temporal id 1-7）；
//!  - H.264：已知 profile 的 SPS 后跟 PPS，或首单元是 access unit delimiter。MPEG-2 slice
//!    起始码覆盖 0x01-0xAF 所有值，因此仅一个像 H.264 的字节不够；AUD 必须开启 PES，
//!    以 `00` 开头的 PES（MPEG 图像或 video object）中完全不计算 NAL 单元。
//! H.264/HEVC NAL 数据中不会出现起始码（防竞争字节），所以负载中的 MPEG 起始码永远不属于
//! NAL 流。
//!
//! 上游：XDM https://github.com/subhra74/xdm
//! Copyright 2026 Subhra Das Gupta
//! SPDX-License-Identifier: GPL-3.0-or-later WITH AdditionRef-XDM-Android-Official-Store-Builds
//! 本项目按 AGPL-3.0-or-later 兼容方式并入，保留上游版权与许可声明。

use super::ts_types::StreamReader;

const H264_PROFILES: [i32; 16] = [
    66, 77, 88, 100, 110, 122, 244, 44, 83, 86, 118, 128, 138, 139, 134, 135,
];

/// 上游 `EsProbe.identify`：从一段 PES 负载得编解码器；streamId 表明是视频（0xE0-0xEF）时
/// 先试视频，否则先试音频。
pub fn identify(data: &[u8], offset: usize, length: usize, stream_id: i32) -> Option<StreamReader> {
    if (0xE0..=0xEF).contains(&stream_id) {
        video(data, offset, length).or_else(|| audio(data, offset, length))
    } else {
        audio(data, offset, length).or_else(|| video(data, offset, length))
    }
}

/// 由 PES 负载起始字节判断音频编解码器；判断不出返回 None。
pub fn audio(data: &[u8], offset: usize, length: usize) -> Option<StreamReader> {
    if length < 6 || offset + 6 > data.len() {
        return None;
    }
    let b0 = data[offset];
    let b1 = data[offset + 1];
    if b0 == 0xFF && (b1 & 0xF6) == 0xF0 {
        Some(StreamReader::Adts) // ADTS：layer 00
    } else if b0 == 0xFF && (b1 & 0xE0) == 0xE0 && (b1 & 0x06) != 0 {
        Some(StreamReader::MpegAudio)
    } else if b0 == 0x56 && (b1 & 0xE0) == 0xE0 {
        Some(StreamReader::Latm) // LOAS sync 0x2B7
    } else if b0 == 0x0B && b1 == 0x77 {
        // AC-3 家族：看 bsid
        if (data[offset + 5] >> 3) > 10 {
            Some(StreamReader::Eac3)
        } else {
            Some(StreamReader::Ac3)
        }
    } else if b0 == 0x7F && b1 == 0xFE && data[offset + 2] == 0x80 && data[offset + 3] == 0x01 {
        Some(StreamReader::Dts)
    } else {
        None
    }
}

/// 由 PES 负载中的起始码判断视频编解码器；没有强证据返回 None。
pub fn video(data: &[u8], offset: usize, length: usize) -> Option<StreamReader> {
    let end = (offset + length).min(data.len());
    let mut first_code: i32 = -1;
    let mut mpeg4 = false;
    let mut mpeg2 = false;
    let mut h264_sps = false;
    let mut h264_pps = false;
    let mut h264_aud = false;
    let mut hevc_params = 0u32;
    let mut hevc_aud = false;
    // MPEG-1/2/4 视频 PES 以起始码开头（之前只有零填充）。更靠后的起始码本身不是证据：
    // 没有防竞争字节的编解码器（AV1）数据里可能恰好出现 00 00 01 B6。
    let mut lead = offset;
    while lead < end && data[lead] == 0 {
        lead += 1;
    }
    let opens_with_start_code = lead - offset >= 2 && lead < end && data[lead] == 1;
    let mut i = offset;
    while i + 3 < end {
        if data[i] != 0 || data[i + 1] != 0 || data[i + 2] != 1 {
            i += 1;
            continue;
        }
        let code = data[i + 3] as i32;
        let next = if i + 4 < end { data[i + 4] as i32 } else { -1 };
        let next2 = if i + 5 < end { data[i + 5] as i32 } else { -1 };
        let first = first_code < 0;
        if first {
            first_code = code;
        }
        if code == 0xB0 || code == 0xB6 {
            // MPEG-4 Part 2：VOS 或 VOP（B3 是其 group_of_vop 码，单独不能决定）。
            if opens_with_start_code {
                mpeg4 = true;
            }
        } else if code == 0xB3 || code == 0xB8 {
            if opens_with_start_code {
                mpeg2 = true;
            }
        } else if first_code != 0x00 && (code & 0x80) == 0 && next >= 0 {
            // NAL 单元：PES 以 00 开头（MPEG-1/2 图像或 MPEG-4 video object）时永不计算，
            // 其 slice 码 01-AF 可能看起来像任意 NAL 头。
            // HEVC：forbidden 0、nuh_layer_id 0、temporal id 1-7。
            let hevc_type = (code >> 1) & 0x3F;
            let hevc_header = (code & 0x01) == 0 && (next & 0xF8) == 0 && (next & 0x07) != 0;
            if hevc_header && (32..=34).contains(&hevc_type) {
                hevc_params |= 1 << (hevc_type - 32);
            }
            if first && hevc_header && hevc_type == 35 && next2 >= 0 && (next2 & 0x1F) == 0x10 {
                hevc_aud = true;
            }
            // H.264：AUD（nal_ref_idc 0、primary_pic_type + stop bit）、已知 profile 的 SPS、PPS。
            match code & 0x1F {
                9 => {
                    if first && code == 0x09 && (next & 0x1F) == 0x10 {
                        h264_aud = true;
                    }
                }
                7 => {
                    if (code & 0x60) != 0 && H264_PROFILES.contains(&next) {
                        h264_sps = true;
                    }
                }
                8 => {
                    if h264_sps && (code & 0x60) != 0 {
                        h264_pps = true;
                    }
                }
                _ => {}
            }
        }
        i += 3;
    }
    if mpeg4 {
        Some(StreamReader::Mpeg4Visual)
    } else if mpeg2 {
        Some(StreamReader::MpegVideo)
    } else if hevc_params.count_ones() >= 2 || hevc_aud {
        Some(StreamReader::H265)
    } else if (h264_sps && h264_pps) || h264_aud {
        Some(StreamReader::H264)
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn h264_aud_payload() -> Vec<u8> {
        vec![0x00, 0x00, 0x01, 0x09, 0x10, 0xAA, 0xBB]
    }

    #[test]
    fn audio_probe_recognises_adts_mpeg_latm_ac3_dts() {
        let adts = [0xFF, 0xF1, 0x4C, 0x80, 0x00, 0x3F];
        assert_eq!(audio(&adts, 0, 6), Some(StreamReader::Adts));
        let mp3 = [0xFF, 0xFB, 0x90, 0x00, 0x00, 0x00];
        assert_eq!(audio(&mp3, 0, 6), Some(StreamReader::MpegAudio));
        let latm = [0x56, 0xE0, 0x00, 0, 0, 0];
        assert_eq!(audio(&latm, 0, 6), Some(StreamReader::Latm));
        let ac3 = [0x0B, 0x77, 0, 0, 0, 8 << 3];
        assert_eq!(audio(&ac3, 0, 6), Some(StreamReader::Ac3));
        let eac3 = [0x0B, 0x77, 0, 0, 0, 16 << 3];
        assert_eq!(audio(&eac3, 0, 6), Some(StreamReader::Eac3));
        let dts = [0x7F, 0xFE, 0x80, 0x01, 0, 0];
        assert_eq!(audio(&dts, 0, 6), Some(StreamReader::Dts));
        assert_eq!(audio(&[0; 6], 0, 6), None);
        assert_eq!(audio(&[0xFF, 0xF1, 0, 0, 0, 0], 0, 4), None);
        // 带偏移
        let mut padded = vec![0u8; 5];
        padded.extend_from_slice(&adts);
        assert_eq!(audio(&padded, 5, 6), Some(StreamReader::Adts));
    }

    #[test]
    fn video_probe_recognises_mpeg_mpeg4_h264_and_hevc() {
        // MPEG-1/2 sequence header 开启 PES
        let m2 = [0x00, 0x00, 0x01, 0xB3, 0x2D, 0x01];
        assert_eq!(video(&m2, 0, 6), Some(StreamReader::MpegVideo));
        // MPEG-4 VOS 开启 PES
        let m4 = [0x00, 0x00, 0x01, 0xB0, 0x01, 0x00];
        assert_eq!(video(&m4, 0, 6), Some(StreamReader::Mpeg4Visual));
        // 同样的 B0 出现在 PES 内部（不开启）不算证据
        let inner = [0x12, 0x34, 0x00, 0x00, 0x01, 0xB0, 0x00];
        assert_eq!(video(&inner, 0, inner.len()), None);
        // H.264 AUD 首单元
        let aud = h264_aud_payload();
        assert_eq!(video(&aud, 0, aud.len()), Some(StreamReader::H264));
        // H.264 SPS + PPS
        let sps_pps = [
            0x00, 0x00, 0x01, 0x67, 0x64, 0x00, 0x1F, 0x00, 0x00, 0x01, 0x68, 0xCE, 0x3C, 0x80,
        ];
        assert_eq!(video(&sps_pps, 0, sps_pps.len()), Some(StreamReader::H264));
        // HEVC VPS + SPS（类型 32、33）
        let hevc = [
            0x00, 0x00, 0x01, 0x40, 0x01, 0x00, 0x00, 0x00, 0x01, 0x42, 0x01,
        ];
        assert_eq!(video(&hevc, 0, hevc.len()), Some(StreamReader::H265));
        // HEVC AUD 首单元（类型 35，next2 & 0x1F == 0x10）
        let hevc_aud = [0x00, 0x00, 0x01, 0x46, 0x01, 0x10, 0x00];
        assert_eq!(
            video(&hevc_aud, 0, hevc_aud.len()),
            Some(StreamReader::H265)
        );
        // 以 00 开头的 PES 里的 NAL 不计入（MPEG 图像/slice 保护）
        let hidden_sps = [
            0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x00, 0x01, 0x67, 0x64, 0x00, 0x00, 0x01, 0x68,
            0xCE,
        ];
        assert_eq!(video(&hidden_sps, 0, hidden_sps.len()), None);
    }

    #[test]
    fn identify_prefers_video_for_video_stream_id_else_audio() {
        let adts = [0xFF, 0xF1, 0x4C, 0x80, 0x00, 0x3F];
        // 视频 stream id 先试视频失败后试音频
        assert_eq!(identify(&adts, 0, 6, 0xE0), Some(StreamReader::Adts));
        // 音频 stream id 先试音频失败后试视频
        let aud = h264_aud_payload();
        assert_eq!(identify(&aud, 0, aud.len(), 0xC0), Some(StreamReader::H264));
        // 视频 stream id 且同时含音频特征时视频优先
        let mut both = vec![0x00, 0x00, 0x01, 0xB3];
        both.extend_from_slice(&adts);
        assert_eq!(
            identify(&both, 0, both.len(), 0xE0),
            Some(StreamReader::MpegVideo)
        );
    }
}
