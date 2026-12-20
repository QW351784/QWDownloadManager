//! 逐行移植自 XDM `media/muxer/transmux/io/{ParsableByteArray,ParsableBitArray,NalUnitUtil}.kt`：
//! 大端可增长字节缓冲、位读取器（含 Exp-Golomb）与 Annex-B 起始码/去防竞争字节工具。
//!
//! 上游：XDM https://github.com/subhra74/xdm
//! Copyright 2026 Subhra Das Gupta
//! SPDX-License-Identifier: GPL-3.0-or-later WITH AdditionRef-XDM-Android-Official-Store-Builds
//! 本项目按 AGPL-3.0-or-later 兼容方式并入，保留上游版权与许可声明。

/// 上游 `ParsableByteArray`：带读游标和 limit 的大端字节缓冲。
#[derive(Clone, Debug)]
pub struct ParsableByteArray {
    pub data: Vec<u8>,
    pub position: usize,
    pub limit: usize,
}

impl Default for ParsableByteArray {
    fn default() -> Self {
        Self::new(64)
    }
}

impl ParsableByteArray {
    pub fn new(initial_capacity: usize) -> Self {
        Self {
            data: vec![0u8; initial_capacity],
            position: 0,
            limit: 0,
        }
    }

    pub fn from_bytes(bytes: &[u8]) -> Self {
        Self {
            data: bytes.to_vec(),
            position: 0,
            limit: bytes.len(),
        }
    }

    pub fn from_bytes_len(bytes: &[u8], length: usize) -> Self {
        Self {
            data: bytes.to_vec(),
            position: 0,
            limit: length,
        }
    }

    /// 重置游标和 limit，容量足够时复用底层数组。
    pub fn reset(&mut self, length: usize) {
        self.ensure_capacity(length);
        self.limit = length;
        self.position = 0;
    }

    pub fn reset_bytes(&mut self, bytes: &[u8], length: usize) {
        self.data = bytes.to_vec();
        self.limit = length;
        self.position = 0;
    }

    pub fn bytes_left(&self) -> i64 {
        self.limit as i64 - self.position as i64
    }

    pub fn seek(&mut self, position: usize) {
        assert!(
            position <= self.limit,
            "position out of range: {position} (limit={})",
            self.limit
        );
        self.position = position;
    }

    pub fn skip_bytes(&mut self, n: i64) {
        let target = self.position as i64 + n;
        assert!(target >= 0, "negative position");
        self.seek(target as usize);
    }

    fn ensure_capacity(&mut self, length: usize) {
        if length > self.data.len() {
            let new_len = length.max(self.data.len().saturating_mul(2));
            self.data.resize(new_len, 0);
        }
    }

    pub fn read_unsigned_byte(&mut self) -> u8 {
        let value = self.data[self.position];
        self.position += 1;
        value
    }

    pub fn read_unsigned_short(&mut self) -> u16 {
        let hi = self.read_unsigned_byte() as u16;
        let lo = self.read_unsigned_byte() as u16;
        (hi << 8) | lo
    }

    pub fn read_unsigned_int24(&mut self) -> u32 {
        ((self.read_unsigned_byte() as u32) << 16)
            | ((self.read_unsigned_byte() as u32) << 8)
            | self.read_unsigned_byte() as u32
    }

    pub fn read_unsigned_int(&mut self) -> u64 {
        ((self.read_unsigned_byte() as u64) << 24)
            | ((self.read_unsigned_byte() as u64) << 16)
            | ((self.read_unsigned_byte() as u64) << 8)
            | self.read_unsigned_byte() as u64
    }

    pub fn read_int(&mut self) -> i32 {
        self.read_unsigned_int() as i32
    }

    pub fn read_bytes(&mut self, length: usize) -> Vec<u8> {
        let out = self.data[self.position..self.position + length].to_vec();
        self.position += length;
        out
    }

    pub fn read_bytes_into(&mut self, dest: &mut [u8], offset: usize, length: usize) {
        dest[offset..offset + length]
            .copy_from_slice(&self.data[self.position..self.position + length]);
        self.position += length;
    }

    pub fn peek_unsigned_byte(&self, ahead_bytes: usize) -> u8 {
        self.data[self.position + ahead_bytes]
    }
}

/// 上游 `ParsableBitArray`：大端位读取器，附带无符号/有符号 Exp-Golomb。
#[derive(Clone, Debug, Default)]
pub struct ParsableBitArray {
    data: Vec<u8>,
    byte_limit: usize,
    byte_offset: usize,
    bit_offset: usize,
}

impl ParsableBitArray {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn from_bytes(bytes: &[u8]) -> Self {
        Self {
            data: bytes.to_vec(),
            byte_limit: bytes.len(),
            byte_offset: 0,
            bit_offset: 0,
        }
    }

    pub fn from_bytes_limit(bytes: &[u8], limit: usize) -> Self {
        Self {
            data: bytes.to_vec(),
            byte_limit: limit,
            byte_offset: 0,
            bit_offset: 0,
        }
    }

    pub fn reset(&mut self, bytes: &[u8], limit: usize) {
        self.data = bytes.to_vec();
        self.byte_offset = 0;
        self.bit_offset = 0;
        self.byte_limit = limit;
    }

    pub fn bits_left(&self) -> i64 {
        (self.byte_limit as i64 - self.byte_offset as i64) * 8 - self.bit_offset as i64
    }

    pub fn position(&self) -> usize {
        self.byte_offset * 8 + self.bit_offset
    }

    pub fn set_position(&mut self, bits: usize) {
        self.byte_offset = bits / 8;
        self.bit_offset = bits % 8;
    }

    pub fn skip_bits(&mut self, num_bits: usize) {
        let total = self.bit_offset + num_bits;
        self.byte_offset += total >> 3;
        self.bit_offset = total & 0x7;
    }

    pub fn read_bit(&mut self) -> bool {
        self.read_bits(1) == 1
    }

    /// 读取最多 32 位，MSB 在前，结果右对齐。
    pub fn read_bits(&mut self, num_bits: usize) -> u32 {
        if num_bits == 0 {
            return 0;
        }
        let mut result: u32 = 0;
        let mut remaining = num_bits;
        let mut bits_available = 8 - self.bit_offset;
        let mut b = self.data[self.byte_offset] as u32;
        while remaining > 0 {
            if bits_available == 0 {
                self.byte_offset += 1;
                b = self.data[self.byte_offset] as u32;
                bits_available = 8;
            }
            let take = remaining.min(bits_available);
            let shift = bits_available - take;
            let mask = (1u32 << take) - 1;
            result = (result << take) | ((b >> shift) & mask);
            bits_available -= take;
            remaining -= take;
        }
        self.bit_offset = 8 - bits_available;
        if self.bit_offset == 8 {
            self.bit_offset = 0;
            self.byte_offset += 1;
        }
        result
    }

    /// 读取最多 33 位并返回 u64（时间戳用）。
    pub fn read_bits_long(&mut self, num_bits: usize) -> u64 {
        let mut result: u64 = 0;
        let mut remaining = num_bits;
        while remaining > 24 {
            result = (result << 24) | (self.read_bits(24) as u64 & 0xFF_FFFF);
            remaining -= 24;
        }
        result =
            (result << remaining) | (self.read_bits(remaining) as u64 & ((1u64 << remaining) - 1));
        result
    }

    /// 无符号 Exp-Golomb（ue(v)）。
    pub fn read_ue(&mut self) -> i32 {
        let mut leading_zeros = 0usize;
        while !self.read_bit() {
            leading_zeros += 1;
        }
        if leading_zeros == 0 {
            return 0;
        }
        ((1i32 << leading_zeros) - 1) + self.read_bits(leading_zeros) as i32
    }

    /// 有符号 Exp-Golomb（se(v)）。
    pub fn read_se(&mut self) -> i32 {
        let code_num = self.read_ue();
        let sign = if code_num & 1 == 1 { 1 } else { -1 };
        sign * ((code_num + 1) / 2)
    }

    pub fn can_read_bits(&self, num_bits: usize) -> bool {
        self.bits_left() >= num_bits as i64
    }
}

/// 上游 `NalUnitUtil`：Annex-B 起始码与 RBSP 去防竞争字节。
pub fn find_start_code(data: &[u8], start: usize, end: usize) -> usize {
    let mut i = start;
    while i + 2 < end {
        if data[i + 2] as i32 > 1 {
            // 第三个字节不可能是 00 00 01 的一部分，跳过 3 字节。
            i += 3;
        } else if data[i] == 0 && data[i + 1] == 0 && data[i + 2] == 1 {
            return i;
        } else {
            i += 1;
        }
    }
    end
}

/// 去掉 NAL 单元中的防竞争字节（0x00 0x00 0x03 后的 0x03），得到 RBSP。
pub fn unescape_rbsp(data: &[u8], offset: usize, length: usize) -> Vec<u8> {
    let mut out = vec![0u8; length];
    let mut out_len = 0usize;
    let mut i = offset;
    let end = offset + length;
    let mut zeros = 0usize;
    while i < end {
        let b = data[i];
        if zeros >= 2 && b == 0x03 && i + 1 < end && data[i + 1] <= 0x03 {
            zeros = 0;
            i += 1;
            continue;
        }
        out[out_len] = data[i];
        out_len += 1;
        zeros = if b == 0 { zeros + 1 } else { 0 };
        i += 1;
    }
    out.truncate(out_len);
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn byte_array_reads_big_endian_and_resets() {
        let mut array = ParsableByteArray::default();
        array.reset(4);
        array.data[..4].copy_from_slice(&[0x12, 0x34, 0x56, 0x78]);
        assert_eq!(array.bytes_left(), 4);
        assert_eq!(array.read_unsigned_short(), 0x1234);
        assert_eq!(array.read_unsigned_byte(), 0x56);
        assert_eq!(array.read_unsigned_byte(), 0x78);
        assert_eq!(array.bytes_left(), 0);
        let mut array = ParsableByteArray::from_bytes(&[0x01, 0x02, 0x03]);
        assert_eq!(array.read_unsigned_int24(), 0x010203);
        let mut array = ParsableByteArray::from_bytes(&[0xFF, 0xEE, 0xDD, 0xCC]);
        assert_eq!(array.read_int(), -0x0011_2234);
        assert_eq!(array.position, 4);
    }

    #[test]
    fn byte_array_peek_seek_skip_and_grow() {
        let mut array = ParsableByteArray::from_bytes(&[1, 2, 3, 4, 5]);
        assert_eq!(array.peek_unsigned_byte(2), 3);
        array.seek(2);
        array.skip_bytes(2);
        assert_eq!(array.read_unsigned_byte(), 5);
        assert!(std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let mut array = ParsableByteArray::from_bytes(&[1, 2]);
            array.seek(3);
        }))
        .is_err());
        array.reset(100);
        assert_eq!(array.data.len(), 100);
        assert_eq!(array.limit, 100);
        assert_eq!(array.position, 0);
    }

    #[test]
    fn bit_array_reads_unaligned_and_exp_golomb() {
        // 0b1011_0010, 0b0100_0000
        let mut bits = ParsableBitArray::from_bytes(&[0xB2, 0x40]);
        assert_eq!(bits.bits_left(), 16);
        assert!(bits.read_bit());
        assert_eq!(bits.read_bits(3), 0b011);
        assert_eq!(bits.read_bits(4), 0b0010);
        assert_eq!(bits.position(), 8);
        assert_eq!(bits.read_bits(4), 0b0100);
        assert_eq!(bits.position(), 12);
        // ue(v)：1 -> 0；010 -> 1；011 -> 2；00100 -> 3
        let mut bits = ParsableBitArray::from_bytes(&[0b1010_0110, 0b0100_0000]);
        assert_eq!(bits.read_ue(), 0);
        assert_eq!(bits.read_ue(), 1);
        assert_eq!(bits.read_ue(), 2);
        assert_eq!(bits.read_ue(), 3);
    }

    #[test]
    fn bit_array_signed_exp_golomb_and_long_reads() {
        // se(v): codeNum 1..4 对应符号 +1、-1、+2、-2；ue 码为 010、011、00100、00101。
        let mut bits = ParsableBitArray::from_bytes(&[0x4C, 0x85]);
        assert_eq!(bits.read_se(), 1);
        assert_eq!(bits.read_se(), -1);
        assert_eq!(bits.read_se(), 2);
        assert_eq!(bits.read_se(), -2);
        // 33 位跨 24+9 读取：取 5 字节流最前面的 33 位。
        let mut bits = ParsableBitArray::from_bytes(&[0x12, 0x34, 0x56, 0x78, 0x9A]);
        let expected = (0x12_3456_789Au64 >> 7) & 0x1_FFFF_FFFF;
        assert_eq!(bits.read_bits_long(33), expected);
        assert_eq!(bits.position(), 33);
    }

    #[test]
    fn bit_array_skip_and_position() {
        let mut bits = ParsableBitArray::from_bytes(&[0xFF, 0x00]);
        bits.skip_bits(12);
        assert_eq!(bits.position(), 12);
        assert_eq!(bits.bits_left(), 4);
        assert_eq!(bits.read_bits(4), 0);
        assert!(!bits.can_read_bits(1));
        bits.set_position(8);
        assert_eq!(bits.read_bit(), false);
        assert!(bits.can_read_bits(7));
    }

    #[test]
    fn start_code_search_and_rbsp_unescape() {
        let data = [0x00, 0x00, 0x00, 0x01, 0x67, 0x00, 0x00, 0x01];
        // 00 00 00 01 命中的是第二个 00 起的 00 00 01。
        assert_eq!(find_start_code(&data, 0, data.len()), 1);
        assert_eq!(find_start_code(&data, 1, data.len()), 1);
        assert_eq!(find_start_code(&data, 2, data.len()), 5);
        assert_eq!(find_start_code(&data, 5, data.len()), 5);
        assert_eq!(find_start_code(&[1, 2, 3], 0, 3), 3);
        let nal = [0x65, 0x00, 0x00, 0x03, 0x01, 0x00, 0x00, 0x03];
        let rbsp = unescape_rbsp(&nal, 0, nal.len());
        assert_eq!(rbsp, vec![0x65, 0x00, 0x00, 0x01, 0x00, 0x00, 0x03]);
        let rbsp = unescape_rbsp(&[0x00, 0x00, 0x03, 0x04], 0, 4);
        assert_eq!(rbsp, vec![0x00, 0x00, 0x03, 0x04]);
    }
}
