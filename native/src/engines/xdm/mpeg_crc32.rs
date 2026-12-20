//! 逐行移植自 XDM `media/muxer/transmux/ts/MpegCrc32.kt`：
//! MPEG-2 PSI 段的 CRC32（多项式 0x04C11DB7，不反射，初值 0xFFFFFFFF）。
//!
//! 上游：XDM https://github.com/subhra74/xdm
//! Copyright 2026 Subhra Das Gupta
//! SPDX-License-Identifier: GPL-3.0-or-later WITH AdditionRef-XDM-Android-Official-Store-Builds
//! 本项目按 AGPL-3.0-or-later 兼容方式并入，保留上游版权与许可声明。

fn table() -> &'static [u32; 256] {
    use std::sync::OnceLock;
    static TABLE: OnceLock<[u32; 256]> = OnceLock::new();
    TABLE.get_or_init(|| {
        let mut table = [0u32; 256];
        for (n, entry) in table.iter_mut().enumerate() {
            let mut c = (n as u32) << 24;
            for _ in 0..8 {
                c = if c & 0x8000_0000 != 0 {
                    (c << 1) ^ 0x04C1_1DB7
                } else {
                    c << 1
                };
            }
            *entry = c;
        }
        table
    })
}

/// 上游 `MpegCrc32.of(b, from, to)`。
pub fn mpeg_crc32(bytes: &[u8]) -> u32 {
    let table = table();
    let mut crc = 0xFFFF_FFFFu32;
    for &byte in bytes {
        let index = (((crc >> 24) ^ (byte as u32)) & 0xFF) as usize;
        crc = (crc << 8) ^ table[index];
    }
    crc
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn matches_known_mpeg2_psi_crc() {
        assert_eq!(mpeg_crc32(b"123456789"), 0x0376_E6E7);
        assert_eq!(mpeg_crc32(&[]), 0xFFFF_FFFF);
    }
}
