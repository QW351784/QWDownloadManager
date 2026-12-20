//! 逐行移植自 XDM `media/muxer/transmux/ts/PesAssembler.kt`：
//! 从 TS 负载片段重组一条基本流的 PES 包。PES 从 payload_unit_start_indicator 置位的包开始，
//! 到下一个置位包结束；每个边界解析 PES 头（PTS/DTS）并把负载交给 reader。33 位时间戳经过
//! demuxer 的 clock（所有流共享），避免约 26.5 小时 MPEG 时钟回绕破坏时长。
//!
//! 上游：XDM https://github.com/subhra74/xdm
//! Copyright 2026 Subhra Das Gupta
//! SPDX-License-Identifier: GPL-3.0-or-later WITH AdditionRef-XDM-Android-Official-Store-Builds
//! 本项目按 AGPL-3.0-or-later 兼容方式并入，保留上游版权与许可声明。

use super::es_common::{ByteArrayBuilder, ElementaryStreamReader};
use super::ts_types::TimestampUnwrapper;
use std::cell::RefCell;
use std::rc::Rc;

pub type SharedReader = Rc<RefCell<Box<dyn ElementaryStreamReader>>>;
pub type SharedClock = Rc<RefCell<TimestampUnwrapper>>;

const NO_HEADER_EXTENSION: [u8; 8] = [0xBC, 0xBE, 0xBF, 0xF0, 0xF1, 0xF2, 0xF8, 0xFF];

/// 上游 `PesAssembler`。
pub struct PesAssembler {
    /// 流由内容识别后会替换一次为其真实 reader（见 TsDemuxer）；多 PID 可共享同一 reader。
    pub reader: SharedReader,
    clock: SharedClock,
    buffer: ByteArrayBuilder,
    started: bool,
    /// 最近交给 reader 的 PES stream_id（0xE0-0xEF 视频、0xC0-0xDF 音频、0xBD 私有）。
    pub stream_id: i32,
    /// 该流承载过的 PES 数据字节数：有数据却没有输出帧的流没有被理解。
    pub bytes_seen: i64,
}

impl PesAssembler {
    pub fn new(reader: Box<dyn ElementaryStreamReader>, clock: TimestampUnwrapper) -> Self {
        Self::new_shared(Rc::new(RefCell::new(reader)), Rc::new(RefCell::new(clock)))
    }

    pub fn new_shared(reader: SharedReader, clock: SharedClock) -> Self {
        Self {
            reader,
            clock,
            buffer: ByteArrayBuilder::new(64 * 1024),
            started: false,
            stream_id: -1,
            bytes_seen: 0,
        }
    }

    pub fn consume_packet(&mut self, data: &[u8], start: usize, end: usize, pusi: bool) {
        if pusi {
            self.flush();
            self.buffer.reset();
            self.started = true;
        }
        if self.started {
            self.buffer.write(data, start, end - start);
            self.bytes_seen += (end - start) as i64;
            // 有界 PES（PES_packet_length > 0）完整后立即交出去，同 ffmpeg 的 mpegts_push_data
            // 输出；此后到下一个 start 之前不是负载。哪个 PES 先完成决定回绕基准
            //（TimestampUnwrapper），同 ffmpeg 首个输出包。
            if self.buffer.size >= 6 {
                let b = &self.buffer.buffer;
                let packet_length = ((b[4] as usize & 0xFF) << 8) | (b[5] as usize & 0xFF);
                if packet_length > 0 && self.buffer.size >= 6 + packet_length {
                    self.end_pes();
                }
            }
        }
    }

    /// 立即把正在收集的 PES 交给 reader（不连续点之前的数据是完整的），然后等待下一个 PES
    /// 开始：没有置位的后续包不属于任何后续内容。
    pub fn end_pes(&mut self) {
        self.flush();
        self.buffer.reset();
        self.started = false;
    }

    pub fn flush(&mut self) {
        if !self.started || self.buffer.size < 9 {
            return;
        }
        let b = &self.buffer.buffer;
        // packet_start_code_prefix 00 00 01
        if b[0] != 0 || b[1] != 0 || b[2] != 1 {
            return;
        }
        let stream_id = b[3];
        self.stream_id = stream_id as i32;
        // 没有 PES 头扩展的 stream id（program_stream_map、padding、private_stream_2、ECM、
        // EMM、DSMCC、H.222.1 type E、directory）：负载从第 6 字节开始，且都不是音视频。
        if NO_HEADER_EXTENSION.contains(&stream_id) {
            return;
        }
        let pts_dts_flags = (b[7] & 0xC0) >> 6;
        let header_data_length = b[8] as usize;
        let mut pts = -1i64;
        let mut dts = -1i64;
        if pts_dts_flags == 2 || pts_dts_flags == 3 {
            pts = Self::read_timestamp(b, 9);
            if pts_dts_flags == 3 {
                dts = Self::read_timestamp(b, 14);
            }
        }
        // 先展开 DTS：ffmpeg 优先取一个包的 DTS，否则取其 PTS 作为回绕基准。
        {
            let mut clock = self.clock.borrow_mut();
            dts = clock.unwrap(dts);
            pts = clock.unwrap(pts);
        }
        // 有界 PES（PES_packet_length > 0）在那里结束，同 ffmpeg：之后的内容不是负载。
        let packet_length = ((b[4] as usize & 0xFF) << 8) | (b[5] as usize & 0xFF);
        let end = if packet_length > 0 {
            std::cmp::min(self.buffer.size, 6 + packet_length)
        } else {
            self.buffer.size
        };
        let payload_offset = 9 + header_data_length;
        if payload_offset >= end {
            return;
        }
        // dts -1：PES 只有 PTS（按规范 DTS=PTS；有帧重排时视频读取器按 DtsInference 推断）。
        self.reader
            .borrow_mut()
            .consume(b, payload_offset, end - payload_offset, pts, dts);
    }

    fn read_timestamp(b: &[u8], o: usize) -> i64 {
        if o + 4 >= b.len() {
            return -1;
        }
        (((b[o] as i64 & 0x0E) << 29)
            | ((b[o + 1] as i64 & 0xFF) << 22)
            | ((b[o + 2] as i64 & 0xFE) << 14)
            | ((b[o + 3] as i64 & 0xFF) << 7)
            | ((b[o + 4] as i64 & 0xFE) >> 1))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engines::xdm::sample_codec::Codec;
    use crate::engines::xdm::sample_track::Track;
    use std::cell::RefCell;
    use std::rc::Rc;

    /// 只记录每次 reader.consume 调用的接收者。
    struct Recording {
        track: Track,
        calls: Rc<RefCell<Vec<(i64, i64, Vec<u8>)>>>,
    }
    impl Recording {
        fn new(calls: Rc<RefCell<Vec<(i64, i64, Vec<u8>)>>>) -> Self {
            Self {
                track: Track::new(Codec::H264),
                calls,
            }
        }
    }
    impl ElementaryStreamReader for Recording {
        fn track(&self) -> &Track {
            &self.track
        }
        fn track_mut(&mut self) -> &mut Track {
            &mut self.track
        }
        fn consume(&mut self, data: &[u8], offset: usize, length: usize, pts: i64, dts: i64) {
            self.calls
                .borrow_mut()
                .push((pts, dts, data[offset..offset + length].to_vec()));
        }
        fn finish(&mut self) {}
    }
    fn make_pes(
        stream_id: u8,
        bounded: bool,
        pts: Option<u64>,
        dts: Option<u64>,
        payload: &[u8],
    ) -> Vec<u8> {
        let mut flags = 0u8;
        let mut ext = Vec::new();
        if pts.is_some() {
            flags = 0x80;
            ext.extend_from_slice(&encode_ts(pts.unwrap()));
        }
        if dts.is_some() {
            flags = 0xC0;
            ext.extend_from_slice(&encode_ts(dts.unwrap()));
        }
        let body_len = 3 + ext.len() + payload.len();
        let len = if bounded { body_len } else { 0 };
        let mut v = vec![0x00, 0x00, 0x01, stream_id];
        v.push((len >> 8) as u8);
        v.push(len as u8);
        v.push(0x80); // '10' marker bits
        v.push(flags);
        v.push(ext.len() as u8); // header_data_length = PTS/DTS 字节数
        v.extend_from_slice(&ext);
        v.extend_from_slice(payload);
        v
    }

    /// 编码 5 字节 33 位 PTS/DTS（'0010'/'0001' 前缀按最高 4 位选择）。
    fn encode_ts(t: u64) -> [u8; 5] {
        let mut v = [0u8; 5];
        v[0] = (((t >> 30) & 0x07) as u8) << 1 | 0x21; // 0010 + t[32..30] + marker
        v[1] = ((t >> 22) & 0xFF) as u8;
        v[2] = ((((t >> 15) & 0x7F) as u8) << 1) | 0x01;
        v[3] = ((t >> 7) & 0xFF) as u8;
        v[4] = (((t & 0x7F) as u8) << 1) | 0x01;
        v
    }

    #[test]
    fn pes_assembler_handles_split_packets_and_timestamps() {
        let calls = Rc::new(RefCell::new(Vec::new()));
        let reader = Box::new(Recording::new(calls.clone()));
        let mut asm = PesAssembler::new(reader, TimestampUnwrapper::new());
        let payload = vec![1u8, 2, 3, 4, 5];
        // PES_packet_length = 0（无界），带 PTS 90000 和 DTS 87000（33 位），负载 5 字节
        let pes = make_pes(0xE0, false, Some(90_000), Some(87_000), &payload);
        // 拆成两个 TS 负载：前 12 字节，然后余下
        asm.consume_packet(&pes[..12], 0, 12, true);
        assert!(calls.borrow().is_empty());
        asm.consume_packet(&pes[12..], 0, pes.len() - 12, false);
        assert!(calls.borrow().is_empty()); // 无界 PES 等下一个 pusi
        asm.end_pes();
        let got = calls.borrow();
        assert_eq!(got.len(), 1);
        assert_eq!(got[0].0, 90_000);
        assert_eq!(got[0].1, 87_000);
        assert_eq!(got[0].2, payload);
        assert_eq!(asm.stream_id, 0xE0);
        assert_eq!(asm.bytes_seen, pes.len() as i64);
    }

    #[test]
    fn bounded_pes_ends_on_complete_and_next_pusi_flushes_previous() {
        let calls = Rc::new(RefCell::new(Vec::new()));
        let reader = Box::new(Recording::new(calls.clone()));
        let mut asm = PesAssembler::new(reader, TimestampUnwrapper::new());
        let p1 = make_pes(0xC0, true, Some(1000), None, &[9, 8, 7]);
        assert_eq!(p1.len(), 17);
        asm.consume_packet(&p1, 0, p1.len(), true);
        // 有界且已完整：立即输出
        {
            let got = calls.borrow();
            assert_eq!(got.len(), 1);
            assert_eq!(got[0].0, 1000);
            assert_eq!(got[0].1, -1);
            assert_eq!(got[0].2, vec![9, 8, 7]);
        }
        // 后续没有 pusi 的包被忽略（started=false）
        asm.consume_packet(&[1, 2, 3], 0, 3, false);
        let p2 = make_pes(0xC1, true, None, None, &[4, 5, 6]);
        asm.consume_packet(&p2, 0, p2.len(), true);
        let got = calls.borrow();
        assert_eq!(got.len(), 2);
        assert_eq!(got[1].0, -1);
        assert_eq!(got[1].2, vec![4, 5, 6]);
        // 无头扩展的 stream id 不交给 reader
        let p3 = make_pes(0xBE, true, None, None, &[7, 7]);
        asm.consume_packet(&p3, 0, p3.len(), true);
        assert_eq!(calls.borrow().len(), 2);
    }
}
