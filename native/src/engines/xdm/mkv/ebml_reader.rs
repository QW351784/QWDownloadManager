//! 逐行移植自 XDM `media/muxer/transmux/mkv/EbmlReader.kt`：
//! 基于随机读写文件的极简 EBML 读取器：元素 ID、变长整数（长度/轨道号）及 Matroska 原始叶值。
//!
//! 上游：XDM https://github.com/subhra74/xdm
//! Copyright 2026 Subhra Das Gupta
//! SPDX-License-Identifier: GPL-3.0-or-later WITH AdditionRef-XDM-Android-Official-Store-Builds
//! 本项目按 AGPL-3.0-or-later 兼容方式并入，保留上游版权与许可声明。

use std::fs::File;
use std::io::{Read, Seek, SeekFrom};

/// 上游 `EbmlReader`。
pub struct EbmlReader {
    raf: File,
}

impl EbmlReader {
    pub fn new(raf: File) -> Self {
        Self { raf }
    }

    pub fn position(&mut self) -> i64 {
        self.raf.stream_position().map(|v| v as i64).unwrap_or(0)
    }

    pub fn seek(&mut self, p: i64) {
        self.raf
            .seek(SeekFrom::Start(p.max(0) as u64))
            .expect("ebml seek");
    }

    pub fn length(&self) -> i64 {
        self.raf.metadata().map(|m| m.len() as i64).unwrap_or(0)
    }

    fn read_byte(&mut self) -> Option<u8> {
        let mut b = [0u8; 1];
        match self.raf.read(&mut b) {
            Ok(1) => Some(b[0]),
            _ => None,
        }
    }

    /// Reads an element ID (marker bits kept, so it matches the `Ebml` constants). -1 at EOF.
    pub fn read_id(&mut self) -> i64 {
        let Some(first) = self.read_byte() else {
            return -1;
        };
        let mut len = 1usize;
        let mut mask = 0x80u8;
        while len < 4 && (first & mask) == 0 {
            mask >>= 1;
            len += 1;
        }
        let mut value = first as i64;
        for _ in 1..len {
            let Some(b) = self.read_byte() else {
                return -1;
            };
            value = (value << 8) | (b as i64 & 0xFF);
        }
        value
    }

    /// Reads a size / count vint (marker stripped). Returns -1 for the reserved "unknown size".
    pub fn read_size(&mut self) -> i64 {
        let Some((value, len)) = self.read_vint_with_len() else {
            return -1;
        };
        let all_ones = (1i64 << (7 * len)) - 1;
        if value == all_ones {
            -1
        } else {
            value
        }
    }

    /// Reads a vint, returning `(value (marker stripped), length in bytes)`, or None at EOF.
    pub fn read_vint_with_len(&mut self) -> Option<(i64, i64)> {
        let first = self.read_byte()?;
        let mut len = 1usize;
        let mut mask = 0x80u8;
        while len < 8 && (first & mask) == 0 {
            mask >>= 1;
            len += 1;
        }
        let mut value = (first & (mask - 1)) as i64;
        for _ in 1..len {
            let b = self.read_byte()?;
            value = (value << 8) | (b as i64 & 0xFF);
        }
        Some((value, len as i64))
    }

    pub fn read_uint(&mut self, len: i64) -> i64 {
        let mut v = 0i64;
        for _ in 0..len {
            let b = self.read_byte().unwrap_or(0xFF);
            v = (v << 8) | (b as i64 & 0xFF);
        }
        v
    }

    pub fn read_float(&mut self, len: i64) -> f64 {
        let bits = self.read_uint(len);
        match len {
            4 => f32::from_bits(bits as u32) as f64,
            8 => f64::from_bits(bits as u64),
            _ => 0.0,
        }
    }

    pub fn read_string(&mut self, len: i64) -> String {
        let bytes = self.read_bytes(len);
        String::from_utf8_lossy(&bytes)
            .trim_end_matches('\0')
            .to_string()
    }

    pub fn read_bytes(&mut self, len: i64) -> Vec<u8> {
        let mut b = vec![0u8; len.max(0) as usize];
        self.raf.read_exact(&mut b).expect("ebml read bytes");
        b
    }

    /// Reads up to `len` bytes into `dst` at `off`; returns the number read (-1 at EOF).
    pub fn read_bytes_into(&mut self, dst: &mut [u8], off: usize, len: usize) -> i32 {
        if off + len > dst.len() {
            return -1;
        }
        match self.raf.read(&mut dst[off..off + len]) {
            Ok(0) | Err(_) => -1,
            Ok(n) => n as i32,
        }
    }

    /// Reads a signed 16-bit big-endian value (SimpleBlock/Block relative timecode).
    pub fn read_s16(&mut self) -> i32 {
        let hi = self.read_byte().unwrap_or(0xFF);
        let lo = self.read_byte().unwrap_or(0xFF);
        let v = ((hi as i32 & 0xFF) << 8) | (lo as i32 & 0xFF);
        if v >= 0x8000 {
            v - 0x10000
        } else {
            v
        }
    }

    pub fn skip(&mut self, bytes: i64) {
        let p = self.position() + bytes;
        self.seek(p);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;
    use std::path::PathBuf;

    fn temp(name: &str, bytes: &[u8]) -> PathBuf {
        let dir =
            std::env::temp_dir().join(format!("qw-ebml-reader-{}-{}", std::process::id(), name));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("in.bin");
        let mut f = File::create(&path).unwrap();
        f.write_all(bytes).unwrap();
        path
    }

    #[test]
    fn reads_ids_vints_and_primitives() {
        // EBML id 0x1A45DFA3, 2-byte size vint 0x40 0x7F -> 127, uint 2 bytes 0x01 0x02,
        // 4-byte float 1.5, string "ab\0", s16 -2.
        let bytes = [
            0x1A, 0x45, 0xDF, 0xA3, 0x40, 0x7F, 0x01, 0x02, 0x3F, 0xC0, 0x00, 0x00, b'a', b'b', 0,
            0xFF, 0xFE,
        ];
        let path = temp("prims", &bytes);
        let mut r = EbmlReader::new(File::open(&path).unwrap());
        assert_eq!(r.length(), bytes.len() as i64);
        assert_eq!(r.read_id(), 0x1A45_DFA3);
        assert_eq!(r.read_size(), 0x7F);
        assert_eq!(r.read_uint(2), 0x0102);
        assert_eq!(r.read_float(4), 1.5);
        assert_eq!(r.read_string(3), "ab");
        assert_eq!(r.read_s16(), -2);
        assert_eq!(r.position(), 17);
        assert_eq!(r.read_id(), -1);
        let _ = std::fs::remove_dir_all(path.parent().unwrap());
    }

    #[test]
    fn unknown_size_and_skip_and_bytes_into() {
        // 1-byte unknown size 0xFF, then 2-byte vint 0x01 0x02 (marker stripped -> 0x0102? 2-byte vint first 0x01? no 2-byte marker is 0x40; use 0x41 0x02 -> 0x102)
        let bytes = [0xFF, 0x41, 0x02, 1, 2, 3, 4];
        let path = temp("vint", &bytes);
        let mut r = EbmlReader::new(File::open(&path).unwrap());
        assert_eq!(r.read_size(), -1);
        assert_eq!(r.read_vint_with_len(), Some((0x102, 2)));
        let mut dst = [0u8; 4];
        assert_eq!(r.read_bytes_into(&mut dst, 1, 2), 2);
        assert_eq!(&dst[1..3], &[1, 2]);
        r.skip(1);
        assert_eq!(r.read_uint(1), 4);
        let _ = std::fs::remove_dir_all(path.parent().unwrap());
    }
}
