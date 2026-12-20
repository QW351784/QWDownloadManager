//! 逐行移植自 XDM `media/muxer/transmux/mp4/BoxBuf.kt`：
//! 内存 ISO-BMFF box 大端写入器（支持延后写入的大表区域）与 TableOut 大端表输出。
//!
//! 上游：XDM https://github.com/subhra74/xdm
//! Copyright 2026 Subhra Das Gupta
//! SPDX-License-Identifier: GPL-3.0-or-later WITH AdditionRef-XDM-Android-Official-Store-Builds
//! 本项目按 AGPL-3.0-or-later 兼容方式并入，保留上游版权与许可声明。

use std::io::Write;

/// 大端写入器，供 BoxBuf 的延后区域回调在输出时流式写采样表；`count` 为已写字节数。
pub struct TableOut<'a> {
    out: &'a mut dyn Write,
    b: Vec<u8>,
    n: usize,
    pub count: i64,
}

impl<'a> TableOut<'a> {
    pub fn new(out: &'a mut dyn Write) -> Self {
        Self {
            out,
            b: vec![0; 16 * 1024],
            n: 0,
            count: 0,
        }
    }

    pub fn u32(&mut self, v: i64) {
        if self.n + 4 > self.b.len() {
            self.flush();
        }
        let u = v as u32;
        self.b[self.n] = (u >> 24) as u8;
        self.b[self.n + 1] = (u >> 16) as u8;
        self.b[self.n + 2] = (u >> 8) as u8;
        self.b[self.n + 3] = u as u8;
        self.n += 4;
        self.count += 4;
    }

    pub fn u32_i(&mut self, v: i32) {
        self.u32((v as u32) as i64);
    }

    pub fn u64(&mut self, v: i64) {
        self.u32((v as u64 >> 32) as i64);
        self.u32((v as u64 & 0xFFFF_FFFF) as i64);
    }

    pub fn flush(&mut self) {
        if self.n > 0 {
            let _ = self.out.write_all(&self.b[..self.n]);
        }
        self.n = 0;
    }
}

type DeferredWrite = Box<dyn FnMut(&mut TableOut)>;

struct Deferred {
    at: usize,
    length: i64,
    write: DeferredWrite,
}

/// 上游 `BoxBuf`：`box("moov") { ... }` 写 4 字节大小占位 + 类型，跑完 body 再回填大小。
/// 底层是可直接索引的可增长数组，大小回填 O(1)。大表可用 `deferred` 预留已知长度区域，
/// 在 `write_to` 流式输出时由写入回调填充；外层 box 大小会算入这些区域。
pub struct BoxBuf {
    buf: Vec<u8>,
    len: usize,
    deferred: Vec<Deferred>,
}

impl Default for BoxBuf {
    fn default() -> Self {
        Self::new()
    }
}

impl BoxBuf {
    pub fn new() -> Self {
        Self {
            buf: vec![0; 4 * 1024],
            len: 0,
            deferred: Vec::new(),
        }
    }

    fn ensure(&mut self, extra: usize) {
        if self.len + extra > self.buf.len() {
            let mut cap = self.buf.len() * 2;
            while cap < self.len + extra {
                cap *= 2;
            }
            self.buf.resize(cap, 0);
        }
    }

    pub fn u8(&mut self, v: u32) {
        self.ensure(1);
        self.buf[self.len] = v as u8;
        self.len += 1;
    }

    pub fn u16(&mut self, v: u32) {
        self.ensure(2);
        self.buf[self.len] = (v >> 8) as u8;
        self.buf[self.len + 1] = v as u8;
        self.len += 2;
    }

    pub fn u24(&mut self, v: u32) {
        self.ensure(3);
        self.buf[self.len] = (v >> 16) as u8;
        self.buf[self.len + 1] = (v >> 8) as u8;
        self.buf[self.len + 2] = v as u8;
        self.len += 3;
    }

    pub fn u32(&mut self, v: i64) {
        self.ensure(4);
        let u = v as u32;
        self.buf[self.len] = (u >> 24) as u8;
        self.buf[self.len + 1] = (u >> 16) as u8;
        self.buf[self.len + 2] = (u >> 8) as u8;
        self.buf[self.len + 3] = u as u8;
        self.len += 4;
    }

    pub fn u32_i(&mut self, v: i32) {
        self.u32((v as u32) as i64);
    }

    pub fn u64(&mut self, v: i64) {
        self.ensure(8);
        let bytes = (v as u64).to_be_bytes();
        self.buf[self.len..self.len + 8].copy_from_slice(&bytes);
        self.len += 8;
    }

    pub fn bytes(&mut self, b: &[u8]) {
        self.ensure(b.len());
        self.buf[self.len..self.len + b.len()].copy_from_slice(b);
        self.len += b.len();
    }

    pub fn fourcc(&mut self, s: &str) {
        let bytes = s.as_bytes();
        self.ensure(bytes.len());
        self.buf[self.len..self.len + bytes.len()].copy_from_slice(bytes);
        self.len += bytes.len();
    }

    /// 写 version(8) + flags(24) 的 full box 头字。
    pub fn full_box_header(&mut self, version: u8, flags: u32) {
        self.u8(version as u32);
        self.u24(flags);
    }

    /// 在此处预留 `length` 字节，输出到 `write_to` 时由 `write` 填充。写入回调必须恰好写
    /// `length` 字节，否则 `write_to` 会 panic。
    pub fn deferred(&mut self, length: i64, write: Box<dyn FnMut(&mut TableOut)>) {
        self.deferred.push(Deferred {
            at: self.len,
            length,
            write,
        });
    }

    /// 写一个完整 box：大小占位 + 类型 + body + 回填大小。
    pub fn boxed<F: FnOnce(&mut BoxBuf)>(&mut self, ty: &str, body: F) {
        let start = self.mark();
        self.u32(0);
        self.fourcc(ty);
        body(self);
        self.patch_size(start);
    }

    pub fn mark(&self) -> usize {
        self.len
    }

    pub fn patch_size(&mut self, start: usize) {
        let mut size = (self.len - start) as i64;
        // box 内（头之后，严格在 start 之后）预留的区域。
        for d in &self.deferred {
            if d.at > start {
                size += d.length;
            }
        }
        let u = size as u32;
        self.buf[start] = (u >> 24) as u8;
        self.buf[start + 1] = (u >> 16) as u8;
        self.buf[start + 2] = (u >> 8) as u8;
        self.buf[start + 3] = u as u8;
    }

    /// 已构建的字节；仅用于没有 deferred 区域的缓冲。
    pub fn to_byte_array(&self) -> Vec<u8> {
        assert!(
            self.deferred.is_empty(),
            "box has deferred tables: use writeTo"
        );
        self.buf[..self.len].to_vec()
    }

    /// 内存中持有的字节数（不含 deferred 区域）。
    pub fn size(&self) -> usize {
        self.len
    }

    /// 完整写出后的总长度（包含 deferred 区域）。
    pub fn total_size(&self) -> i64 {
        self.len as i64 + self.deferred.iter().map(|d| d.length).sum::<i64>()
    }

    /// 把 box 流式写到 `out`，在各自位置运行 deferred 写入回调。
    pub fn write_to(&mut self, out: &mut dyn Write) {
        let mut from = 0usize;
        for d in &mut self.deferred {
            out.write_all(&self.buf[from..d.at]).expect("write box");
            from = d.at;
            let mut table = TableOut::new(out);
            let before = table.count;
            (d.write)(&mut table);
            table.flush();
            assert!(
                table.count - before == d.length,
                "table wrote {} bytes, reserved {}",
                table.count - before,
                d.length
            );
            drop(table);
        }
        out.write_all(&self.buf[from..self.len]).expect("write box");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn writes_big_endian_primitives_and_patches_box_size() {
        let mut b = BoxBuf::new();
        b.boxed("moov", |b| {
            b.boxed("mvhd", |b| {
                b.full_box_header(0, 0);
                b.u8(1);
                b.u16(0x0203);
                b.u24(0x040506);
                b.u32(0x0708_090A);
                b.u64(0x0102_0304_0506_0708);
                b.fourcc("ftyp");
            });
        });
        let bytes = b.to_byte_array();
        assert_eq!(b.size(), bytes.len());
        assert_eq!(bytes.len(), 42);
        assert_eq!(&bytes[0..4], &[0, 0, 0, 42]);
        assert_eq!(&bytes[4..8], b"moov");
        assert_eq!(&bytes[8..12], &[0, 0, 0, 34]);
        assert_eq!(&bytes[12..16], b"mvhd");
        assert_eq!(&bytes[16..20], &[0, 0, 0, 0]);
        assert_eq!(
            &bytes[20..],
            &[1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 1, 2, 3, 4, 5, 6, 7, 8, b'f', b't', b'y', b'p']
        );
    }

    #[test]
    fn deferred_region_is_counted_in_box_size_and_streamed_in_place() {
        let mut b = BoxBuf::new();
        b.boxed("stbl", |b| {
            b.u32(0xAAAA);
            b.deferred(
                8,
                Box::new(|t| {
                    t.u32(0x0102_0304);
                    t.u32_i(-1);
                }),
            );
            b.u32(0xBBBB);
        });
        assert_eq!(b.size(), 16);
        assert_eq!(b.total_size(), 24);
        let mut out = Vec::new();
        b.write_to(&mut out);
        let expected: Vec<u8> = vec![
            0, 0, 0, 24, b's', b't', b'b', b'l', 0, 0, 0xAA, 0xAA, 1, 2, 3, 4, 0xFF, 0xFF, 0xFF,
            0xFF, 0, 0, 0xBB, 0xBB,
        ];
        assert_eq!(out, expected);
    }

    #[test]
    #[should_panic]
    fn to_byte_array_rejects_deferred_tables() {
        let mut b = BoxBuf::new();
        b.deferred(4, Box::new(|t| t.u32(0)));
        let _ = b.to_byte_array();
    }

    #[test]
    fn table_out_buffers_large_tables_and_counts_bytes() {
        let mut sink = Vec::new();
        {
            let mut t = TableOut::new(&mut sink);
            for i in 0..5000i64 {
                t.u32(i);
            }
            t.u64(0x1122_3344_5566_7788);
            t.flush();
            assert_eq!(t.count, 5000 * 4 + 8);
        }
        assert_eq!(sink.len() as i64, 5000 * 4 + 8);
        assert_eq!(&sink[0..4], &[0, 0, 0, 0]);
        assert_eq!(&sink[4..8], &[0, 0, 0, 1]);
        assert_eq!(
            &sink[20000..20008],
            &[0x11, 0x22, 0x33, 0x44, 0x55, 0x66, 0x77, 0x88]
        );
    }
}
