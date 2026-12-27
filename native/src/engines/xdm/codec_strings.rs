//! 逐行移植自 XDM `media/preview/CodecStrings.kt`：
//! 由 MP4 sample entry 的配置盒体（盒头之后字节）生成 WebCodecs / RFC 6381 codec 字符串。
//!
//! 上游：XDM https://github.com/subhra74/xdm
//! Copyright 2026 Subhra Das Gupta
//! SPDX-License-Identifier: GPL-3.0-or-later WITH AdditionRef-XDM-Android-Official-Store-Builds
//! 本项目按 AGPL-3.0-or-later 兼容方式并入，保留上游版权与许可声明。

use super::mp4_keyframe_locator::read_u32;

/// 上游 `CodecStrings.avc`：`avc1.PPCCLL`，profile、constraint flags、level 直接取 `avcC`。
pub fn avc(format: &str, avc_c: &[u8]) -> Option<String> {
    if avc_c.len() < 4 {
        return None;
    }
    Some(format!(
        "{}.{:02x}{:02x}{:02x}",
        format, avc_c[1], avc_c[2], avc_c[3]
    ))
}

/// 上游 `CodecStrings.hevc`：
/// `hvc1.<space><profile>.<compat, bit-reversed hex>.<tier><level>[.<constraint bytes>]`
/// （ISO/IEC 14496-15 E.3）。
pub fn hevc(format: &str, hvc_c: &[u8]) -> Option<String> {
    if hvc_c.len() < 13 {
        return None;
    }
    let b1 = hvc_c[1] as u32;
    let space = match b1 >> 6 {
        1 => "A",
        2 => "B",
        3 => "C",
        _ => "",
    };
    let tier = if b1 & 0x20 != 0 { "H" } else { "L" };
    let profile = b1 & 0x1F;
    let compat = read_u32(hvc_c, 2)?;
    let compat = compat.reverse_bits() as u64;
    let constraints: Vec<u8> = hvc_c[6..12]
        .iter()
        .copied()
        .collect::<Vec<_>>()
        .into_iter()
        .rev()
        .skip_while(|b| *b == 0)
        .collect::<Vec<_>>()
        .into_iter()
        .rev()
        .collect();
    let level = hvc_c[12] as u32;
    let mut out = String::new();
    out.push_str(format);
    out.push('.');
    out.push_str(space);
    out.push_str(&profile.to_string());
    out.push('.');
    out.push_str(&format!("{:X}", compat));
    out.push('.');
    out.push_str(tier);
    out.push_str(&level.to_string());
    for value in constraints {
        out.push('.');
        out.push_str(&format!("{:X}", value));
    }
    Some(out)
}

/// 上游 `CodecStrings.av1`：`av01.P.LLT.DD`，profile、level、tier、bit depth 取 `av1C`。
pub fn av1(av1_c: &[u8]) -> Option<String> {
    if av1_c.len() < 3 {
        return None;
    }
    let b1 = av1_c[1] as u32;
    let b2 = av1_c[2] as u32;
    let profile = b1 >> 5;
    let level = b1 & 0x1F;
    let tier = if b2 & 0x80 != 0 { "H" } else { "M" };
    let high_bit_depth = b2 & 0x40 != 0;
    let twelve_bit = b2 & 0x20 != 0;
    let depth = if !high_bit_depth {
        8
    } else if profile == 2 && twelve_bit {
        12
    } else {
        10
    };
    Some(format!(
        "av01.{}.{}{}.{}",
        profile,
        pad2(level),
        tier,
        pad2(depth)
    ))
}

/// 上游 `CodecStrings.vp9`：`vp09.PP.LL.DD`，profile、level、bit depth 取 `vpcC`（完整盒：先 version/flags）。
pub fn vp9(vpc_c: &[u8]) -> Option<String> {
    if vpc_c.len() < 7 {
        return None;
    }
    let profile = vpc_c[4] as u32;
    let level = vpc_c[5] as u32;
    let depth = (vpc_c[6] as u32) >> 4;
    Some(format!(
        "vp09.{}.{}.{}",
        pad2(profile),
        pad2(level),
        pad2(depth)
    ))
}

fn pad2(v: u32) -> String {
    if v < 10 {
        format!("0{}", v)
    } else {
        v.to_string()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn avc_codec_string_reads_profile_constraints_and_level() {
        assert_eq!(
            avc("avc1", &[1, 0x64, 0x00, 0x1f]).as_deref(),
            Some("avc1.64001f")
        );
        assert_eq!(
            avc("avc3", &[1, 0x42, 0xe0, 0x1e]).as_deref(),
            Some("avc3.42e01e")
        );
        assert_eq!(avc("avc1", &[1, 0x64, 0x00]), None);
    }

    #[test]
    fn hevc_codec_string_reverses_compatibility_bits_and_trims_constraints() {
        let mut hvc_c = vec![0u8; 13];
        hvc_c[1] = 0x81; // space B, tier L, profile 1
        hvc_c[2..6].copy_from_slice(&0x6000_0000u32.to_be_bytes());
        hvc_c[6] = 0x01;
        hvc_c[7] = 0x02;
        hvc_c[12] = 93;
        assert_eq!(hevc("hvc1", &hvc_c).as_deref(), Some("hvc1.B1.6.L93.1.2"));
        assert_eq!(hevc("hvc1", &[0u8; 12]), None);
    }

    #[test]
    fn av1_and_vp9_match_upstream_shapes() {
        assert_eq!(av1(&[0x81, 0x04, 0x0c]).as_deref(), Some("av01.0.04M.08"));
        assert_eq!(av1(&[0x81, 0x45, 0x60]).as_deref(), Some("av01.2.05M.12"));
        assert_eq!(
            vp9(&[0, 0, 0, 0, 0, 31, 0x80]).as_deref(),
            Some("vp09.00.31.08")
        );
        assert_eq!(vp9(&[0, 0, 0, 0, 0, 10]), None);
    }
}
