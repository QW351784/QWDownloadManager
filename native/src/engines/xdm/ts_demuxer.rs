//! 逐行移植自 XDM `media/muxer/transmux/ts/TsDemuxer.kt`：
//! MPEG-2 Transport Stream 解复用器。输入原始 TS 字节（一个或多个 HLS 分片，按顺序），
//! 解析 PAT/PMT 发现基本流，重组 PES 包并分发给各编解码器的 ElementaryStreamReader。
//! 状态（PMT、PES 缓冲、读取器、时间线）跨 feed 调用保持，因此拼接的 HLS 分片形成一条连续输出。
//!
//! HLS discontinuity 之后的分片常来自另一编码器、有不同 PID（且表版本相同），因此每当 PAT/PMT
//! 内容变化就重新读取：新 PID 上的同编解码器流延续已有轨道，只有真正新增的流才追加轨道。
//! 支持 188（TS）、192（M2TS：每个 sync 字节前 4 字节时间戳头）与 204 字节（TS+FEC）包。
//!
//! 上游：XDM https://github.com/subhra74/xdm
//! Copyright 2026 Subhra Das Gupta
//! SPDX-License-Identifier: GPL-3.0-or-later WITH AdditionRef-XDM-Android-Official-Store-Builds
//! 本项目按 AGPL-3.0-or-later 兼容方式并入，保留上游版权与许可声明。

use super::ac3_reader::Ac3Reader;
use super::adts_reader::AdtsReader;
use super::dts_reader::DtsReader;
use super::es_common::{ByteArrayBuilder, ElementaryStreamReader, SampleSink};
use super::es_probe;
use super::h264_reader::H264Reader;
use super::h265_reader::H265Reader;
use super::latm_reader::LatmReader;
use super::mpeg_audio_reader::MpegAudioReader;
use super::mpeg_crc32::mpeg_crc32;
use super::mpeg_video_reader::MpegVideoReader;
use super::opus_reader::OpusReader;
use super::pes_assembler::{PesAssembler, SharedClock, SharedReader};
use super::sample_codec::Codec;
use super::sample_track::Track;
use super::ts_types::{StreamMapping, StreamReader, StreamType, TimestampUnwrapper};
use std::cell::RefCell;
use std::collections::{HashMap, HashSet, VecDeque};
use std::rc::Rc;

const SYNC_CONFIRMATIONS: usize = 3;
const PROBE_PES: i32 = 4;
const PROBE_PES_VIDEO: i32 = 64;
const LOST_MIN_BYTES: i64 = 16 * 1024;
const AUTO_GUESS_PACKETS: usize = 2000;
const DETECT_WINDOW: usize = 8 * 1024;
const DETECT_SPAN: usize = 204 * (SYNC_CONFIRMATIONS + 1) + 4;
const VIDEO_READERS: [StreamReader; 4] = [
    StreamReader::H264,
    StreamReader::H265,
    StreamReader::MpegVideo,
    StreamReader::Mpeg4Visual,
];
const NON_AV_DESCRIPTORS: [u8; 7] = [0x45, 0x46, 0x56, 0x59, 0x66, 0x6F, 0xFD];

/// 把一个 `Box<dyn SampleSink>` 共享给多个读取器。
struct SharedSampleSink(Rc<RefCell<Box<dyn SampleSink>>>);

impl SampleSink for SharedSampleSink {
    fn write_sample_data(&mut self, data: &[u8], offset: usize, length: usize) -> i64 {
        self.0.borrow_mut().write_sample_data(data, offset, length)
    }
}

struct ProbeRequest {
    pid: i32,
    data: Vec<u8>,
    pts: i64,
    dts: i64,
}

/// 站在代探针读取器位置：把每次 consume 排入队列，由 TsDemuxer 在同步点识别。
struct ProbeReader {
    pid: i32,
    track: Track,
    queue: Rc<RefCell<VecDeque<ProbeRequest>>>,
}

impl ProbeReader {
    fn new(pid: i32, queue: Rc<RefCell<VecDeque<ProbeRequest>>>) -> Self {
        Self {
            pid,
            track: Track::new(Codec::Unknown),
            queue,
        }
    }
}

impl ElementaryStreamReader for ProbeReader {
    fn track(&self) -> &Track {
        &self.track
    }
    fn track_mut(&mut self) -> &mut Track {
        &mut self.track
    }
    fn consume(&mut self, data: &[u8], offset: usize, length: usize, pts: i64, dts: i64) {
        self.queue.borrow_mut().push_back(ProbeRequest {
            pid: self.pid,
            data: data[offset..offset + length].to_vec(),
            pts,
            dts,
        });
    }
    fn finish(&mut self) {}
}

/// 上游 `SectionAssembler`：重组可能跨多个 TS 包的 PSI section（PAT、PMT），同 ffmpeg。
struct SectionAssembler {
    buf: ByteArrayBuilder,
    collecting: bool,
}

impl SectionAssembler {
    fn new() -> Self {
        Self {
            buf: ByteArrayBuilder::new(1024),
            collecting: false,
        }
    }

    fn append_collect(
        buf: &mut ByteArrayBuilder,
        collecting: &mut bool,
        data: &[u8],
        from: usize,
        to: usize,
        out: &mut Vec<Vec<u8>>,
    ) {
        if from >= to || from >= data.len() {
            return;
        }
        let to = to.min(data.len());
        buf.write(data, from, to - from);
        while buf.size >= 3 {
            if buf.buffer[0] == 0xFF {
                buf.reset();
                *collecting = false;
                return;
            }
            let length =
                3 + (((buf.buffer[1] as usize & 0x0F) << 8) | (buf.buffer[2] as usize & 0xFF));
            if buf.size < length {
                return;
            }
            out.push(buf.buffer[..length].to_vec());
            buf.compact(length);
        }
    }

    fn feed(&mut self, data: &[u8], start: usize, end: usize, pusi: bool) -> Vec<Vec<u8>> {
        let mut out = Vec::new();
        let mut p = start;
        if pusi {
            if p >= end || p >= data.len() {
                return out;
            }
            let pointer = data[p] as usize;
            p += 1;
            if self.collecting && pointer > 0 {
                let to = p.saturating_add(pointer).min(end);
                Self::append_collect(&mut self.buf, &mut self.collecting, data, p, to, &mut out);
            }
            p = p.saturating_add(pointer);
            self.buf.reset();
            self.collecting = true;
        } else if !self.collecting {
            return out;
        }
        Self::append_collect(&mut self.buf, &mut self.collecting, data, p, end, &mut out);
        out
    }
}

/// 上游 `EsDescriptors`：描述符环中我们使用的字段。
#[derive(Clone, Debug, Default)]
struct EsDescriptors {
    registration: Option<i32>,
    opus_channel_config: Option<i32>,
    dvb_audio: Option<StreamReader>,
    /// 非音视频流的描述符：VBI 0x45/0x46、teletext 0x56、subtitling 0x59、data 0x66、AIT 0x6F。
    non_av: bool,
    /// DVB AC-4 描述符（扩展描述符 0x7F，扩展标签 0x15）。
    ac4: bool,
    /// ISO_639_language_descriptor（tag 0x0A）：首个语言代码，小写。
    language: Option<String>,
}

/// 上游 `TsDemuxer`。
pub struct TsDemuxer {
    sink: Rc<RefCell<Box<dyn SampleSink>>>,
    packet_size: usize,
    /// 每个包中 0x47 sync 字节之前的字节数（M2TS 为 4）。
    sync_offset: usize,
    packet_size_resolved: bool,
    pmt_pid: i32,
    /// 当前生效 PMT 的 ES loop 字节，用于发现新 PMT 是否不同。
    pmt_es_loop: Option<Vec<u8>>,
    readers_by_pid: HashMap<i32, PesAssembler>,
    kind_by_pid: HashMap<i32, StreamReader>,
    /// 创建过的所有读取器，按创建顺序；每个输出轨道一个。
    readers: Vec<(StreamReader, SharedReader)>,
    /// 已报告过跳过的 PID。
    logged_pids: HashSet<i32>,
    /// 正在应用的 PMT 的 Opus channel_config_code（用于新的 Opus 读取器）。
    opus_channel_config: Option<i32>,
    /// 音频或视频流被遗漏（没有读取器的编解码器，或音视频 stream_id 上未识别的流）：
    /// 调用方可以回退以免丢失。字幕、数据与 3D 的第二视角（MVC）不计入。
    pub lost_streams: Vec<String>,
    carry: ByteArrayBuilder,
    /// 所有流共用的 33 位展开器，跨 PMT 变化保留（见 TimestampUnwrapper）。
    clock: SharedClock,
    pat_section: SectionAssembler,
    pmt_section: SectionAssembler,
    /// PAT 中各 program 的 PMT PID，按 PAT 顺序。
    programs: Vec<i32>,
    /// 每个 PSI PID 的 CRC 有效性（同 ffmpeg：好 CRC 后 100，每个坏 CRC 减一，直到 -10）。
    crc_validity: HashMap<i32, i32>,
    /// 尚未被任何 PMT 描述的 PID 的包（从 sync 字节起复制），供 autoGuess 或首个 PMT 使用。
    held: Vec<Vec<u8>>,
    auto_guessed: bool,
    /// 当前生效 PMT 中每个 PID 的 ISO 639 语言。
    language_by_pid: HashMap<i32, String>,
    /// 每个音视频 PID 在首个列出它的 PMT 中的位置（之后的 PID 排在更早的后面）。
    pid_order: HashMap<i32, usize>,
    /// 轨道顺序：`(pid_order key, readers 数组下标)`，按插入后的声明顺序排列。
    track_order: Vec<(usize, usize)>,
    probe_queue: Rc<RefCell<VecDeque<ProbeRequest>>>,
    probe_pids: HashSet<i32>,
    probe_fallback: HashMap<i32, Option<StreamReader>>,
    probe_attempts: HashMap<i32, i32>,
}

impl TsDemuxer {
    pub fn new(sink: Box<dyn SampleSink>) -> Self {
        Self {
            sink: Rc::new(RefCell::new(sink)),
            packet_size: 188,
            sync_offset: 0,
            packet_size_resolved: false,
            pmt_pid: -1,
            pmt_es_loop: None,
            readers_by_pid: HashMap::new(),
            kind_by_pid: HashMap::new(),
            readers: Vec::new(),
            logged_pids: HashSet::new(),
            opus_channel_config: None,
            lost_streams: Vec::new(),
            carry: ByteArrayBuilder::new(256 * 1024),
            clock: Rc::new(RefCell::new(TimestampUnwrapper::new())),
            pat_section: SectionAssembler::new(),
            pmt_section: SectionAssembler::new(),
            programs: Vec::new(),
            crc_validity: HashMap::new(),
            held: Vec::new(),
            auto_guessed: false,
            language_by_pid: HashMap::new(),
            pid_order: HashMap::new(),
            track_order: Vec::new(),
            probe_queue: Rc::new(RefCell::new(VecDeque::new())),
            probe_pids: HashSet::new(),
            probe_fallback: HashMap::new(),
            probe_attempts: HashMap::new(),
        }
    }

    /// 按 PMT 声明顺序返回轨道（克隆共享采样表句柄的当前快照）。
    pub fn tracks(&self) -> Vec<Track> {
        self.track_order
            .iter()
            .map(|(_, index)| self.readers[*index].1.borrow().track().clone())
            .collect()
    }

    fn add_lost(&mut self, what: String) {
        if !self.lost_streams.contains(&what) {
            self.lost_streams.push(what);
        }
    }

    /// 送入一段 TS 字节。末尾不完整的包缓冲到下次 feed。
    pub fn feed(&mut self, input: &[u8], length: usize) {
        let length = length.min(input.len());
        let data: Vec<u8>;
        let total: usize;
        if self.carry.size > 0 {
            self.carry.write(input, 0, length);
            total = self.carry.size;
            data = self.carry.buffer[..total].to_vec();
        } else {
            data = input[..length].to_vec();
            total = length;
        }

        // 包从哪里开始：通常为 0，只有包长搜索不得不跳过字节时才会移动。
        let mut from = 0usize;
        if !self.packet_size_resolved {
            // 搜索每次看 DETECT_WINDOW 个起点，数据超过后滑动，因此不能作为流起点的字节会被丢弃，
            // 而不是留在 carry 里（否则非 TS 输入会一直堆积到结尾）。
            let mut size;
            loop {
                size = self.detect_packet_size(&data, from, total);
                if size.is_some() || total.saturating_sub(from) < DETECT_WINDOW + DETECT_SPAN {
                    break;
                }
                from += DETECT_WINDOW;
            }
            let Some(size) = size else {
                let rem = total.saturating_sub(from);
                self.stash(&data, from, rem);
                return; // 数据还不足以判断
            };
            self.packet_size = size;
            self.sync_offset = if size == 192 { 4 } else { 0 };
            self.packet_size_resolved = true;
        }

        // pos 是包起点；其 sync 字节在 pos + sync_offset。
        let mut pos = self
            .resync(&data, from + self.sync_offset, total)
            .saturating_sub(self.sync_offset);
        while pos + self.packet_size <= total {
            if data[pos + self.sync_offset] != 0x47 {
                pos = self
                    .resync(&data, pos + self.sync_offset + 1, total)
                    .saturating_sub(self.sync_offset);
                continue;
            }
            self.parse_packet(&data, pos + self.sync_offset);
            pos += self.packet_size;
        }
        let remaining = total.saturating_sub(pos);
        self.carry.reset();
        if remaining > 0 {
            self.stash(&data, pos, remaining);
        }
    }

    /// 接下来送入的是流的另一段（HLS discontinuity）：每个视频读取器丢弃该段首个关键帧之前的帧。
    /// 此前送入的字节属于上一段。
    pub fn section_start(&mut self) {
        // PES 只在下一个 PES 开始时结束：每个流的最后一个 PES 属于上一段。
        let pids: Vec<i32> = self.readers_by_pid.keys().copied().collect();
        for pid in pids {
            if let Some(asm) = self.readers_by_pid.get_mut(&pid) {
                asm.end_pes();
            }
        }
        self.drain_probe_requests();
        // 另一段可能来自另一编码器、自己的时钟：由 Timeline 来摆放。
        self.clock.borrow_mut().reset();
        let readers: Vec<SharedReader> = self.readers.iter().map(|(_, r)| r.clone()).collect();
        for reader in readers {
            let mut r = reader.borrow_mut();
            r.section_start();
            // 每个轨道的下一个采样开启新 section；视频在丢弃前导帧之后。
            let t = r.track_mut();
            let at = t.samples.size();
            if at > 0 && t.section_breaks.last().copied() != Some(at) {
                t.section_breaks.push(at);
            }
        }
    }

    /// 刷出缓冲的 PES 并让各读取器输出尾随采样。最后一次 feed 后调用一次。
    pub fn finish(&mut self) {
        if self.pmt_es_loop.is_none() && !self.auto_guessed && !self.held.is_empty() {
            self.auto_guess();
        }
        let pids: Vec<i32> = self.readers_by_pid.keys().copied().collect();
        for pid in pids {
            if let Some(asm) = self.readers_by_pid.get_mut(&pid) {
                asm.flush();
            }
        }
        self.drain_probe_requests();
        let readers: Vec<SharedReader> = self.readers.iter().map(|(_, r)| r.clone()).collect();
        for reader in readers {
            reader.borrow_mut().finish();
        }
        // 承载过数据却没有输出帧的音视频流没有被理解（编解码器认错，或探针一直没有确定）：
        // remux 会静默遗漏它。
        let pids: Vec<i32> = self.readers_by_pid.keys().copied().collect();
        for pid in pids {
            let (bytes_seen, stream_id, has_samples) = {
                let asm = &self.readers_by_pid[&pid];
                let has = !asm.reader.borrow().track().samples.is_empty();
                (asm.bytes_seen, asm.stream_id, has)
            };
            if bytes_seen < LOST_MIN_BYTES || has_samples {
                continue;
            }
            let av = (0xC0..=0xEF).contains(&stream_id) || stream_id == 0xBD || stream_id == 0xFD;
            let is_probe = self.probe_pids.contains(&pid);
            if is_probe && !av {
                continue;
            }
            let what = if is_probe {
                "unidentified stream".to_string()
            } else {
                format!(
                    "{} with no frames",
                    self.kind_by_pid
                        .get(&pid)
                        .map(|k| k.name())
                        .unwrap_or("stream")
                )
            };
            self.add_lost(format!(
                "{} (pid {}, stream_id 0x{:x})",
                what, pid, stream_id
            ));
        }
    }

    fn stash(&mut self, data: &[u8], offset: usize, length: usize) {
        self.carry.reset();
        if length > 0 && offset < data.len() {
            let len = length.min(data.len() - offset);
            self.carry.write(data, offset, len);
        }
    }

    /// 在 `from` 及之后找到下一个 0x47，且其后一个包的 sync 字节也确认它（这样其它字节里
    /// 的 0x47——分片前的图像/填充、损坏的包——不会被当成包起点）。太靠近 `end` 来不及确认的
    /// 也接受；没有则返回 `end`。
    fn resync(&self, data: &[u8], from: usize, end: usize) -> usize {
        let mut i = from;
        while i < end && i < data.len() {
            if data[i] == 0x47 {
                let next = i + self.packet_size;
                if next >= end || (next < data.len() && data[next] == 0x47) {
                    return i;
                }
            }
            i += 1;
        }
        end
    }

    /// 尝试 188/192/204：检查 sync 字节是否按候选步长重复出现（至少 SYNC_CONFIRMATIONS 次），
    /// 起点在 `from` 开始的 DETECT_WINDOW 字节内。数据不足以判断时返回 None。
    fn detect_packet_size(&self, data: &[u8], from: usize, total: usize) -> Option<usize> {
        let candidates = [188usize, 192, 204];
        let scan_end = std::cmp::min(total, from + DETECT_WINDOW);
        let mut start = from;
        while start < scan_end && start < data.len() {
            if data[start] != 0x47 {
                start += 1;
                continue;
            }
            for size in candidates {
                // M2TS：包从 sync 字节前 4 字节开始。
                if size == 192 && start < from + 4 {
                    continue;
                }
                let mut count = 0usize;
                let mut p = start + size;
                while p < total && count < SYNC_CONFIRMATIONS && p < data.len() && data[p] == 0x47 {
                    p += size;
                    count += 1;
                }
                if count >= SYNC_CONFIRMATIONS {
                    return Some(size);
                }
            }
            start += 1;
        }
        None
    }

    fn parse_packet(&mut self, data: &[u8], off: usize) {
        if off + 188 > data.len() || data[off] != 0x47 {
            return;
        }
        let payload_unit_start = (data[off + 1] & 0x40) != 0;
        let pid = (((data[off + 1] as i32 & 0x1F) << 8) | (data[off + 2] as i32 & 0xFF));
        let adaptation_control = (data[off + 3] & 0x30) >> 4;
        let has_adaptation = adaptation_control == 2 || adaptation_control == 3;
        let has_payload = adaptation_control == 1 || adaptation_control == 3;

        let mut p = off + 4;
        if has_adaptation {
            if p >= off + 188 {
                return;
            }
            let adaptation_len = data[p] as usize;
            p += 1 + adaptation_len;
        }
        if !has_payload {
            return;
        }
        let payload_end = off + 188;
        if p >= payload_end {
            return;
        }

        // PMT 说明 PID 身份之前，它们的包先扣住；前 AUTO_GUESS_PACKETS 个仍无 PMT（或到结尾）
        // 时按 PES 头猜流。
        if self.pmt_es_loop.is_none()
            && !self.auto_guessed
            && pid != 0
            && pid != self.pmt_pid
            && !self.readers_by_pid.contains_key(&pid)
        {
            if self.held.len() < AUTO_GUESS_PACKETS {
                self.held.push(data[off..off + 188].to_vec());
                return;
            }
            self.auto_guess();
        }
        if pid == 0 {
            let sections = self
                .pat_section
                .feed(data, p, payload_end, payload_unit_start);
            for section in sections {
                self.parse_pat(&section);
            }
        } else if pid == self.pmt_pid {
            let sections = self
                .pmt_section
                .feed(data, p, payload_end, payload_unit_start);
            for section in sections {
                self.parse_pmt(&section);
            }
        } else if let Some(asm) = self.readers_by_pid.get_mut(&pid) {
            asm.consume_packet(data, p, payload_end, payload_unit_start);
        }
        self.drain_probe_requests();
    }

    /// `s` 是从 table_id 开始的完整 section。
    fn parse_pat(&mut self, s: &[u8]) {
        if s.len() < 12 || s[0] != 0x00 {
            return;
        }
        if !self.crc_accepted(0, s) {
            return;
        }
        if (s[5] & 0x01) == 0 {
            return; // current_next_indicator：尚不适用
        }
        let mut loop_pos = 8usize;
        let section_end = s.len() - 4; // 减去 CRC32
        let mut pmts: Vec<i32> = Vec::new();
        while loop_pos + 4 <= section_end {
            let program_number = ((s[loop_pos] as i32) << 8) | (s[loop_pos + 1] as i32 & 0xFF);
            let pid = (((s[loop_pos + 2] as i32 & 0x1F) << 8) | (s[loop_pos + 3] as i32 & 0xFF));
            if program_number != 0 && !pmts.contains(&pid) {
                pmts.push(pid);
            }
            loop_pos += 4;
        }
        if pmts.is_empty() {
            return;
        }
        self.programs = pmts;
        // 正在使用的 program 只要 PAT 仍列出它就保持（它可能是首个之外的一个，见 parse_pmt）。
        if self.programs.contains(&self.pmt_pid) {
            return;
        }
        let pid = self.programs[0];
        if self.pmt_pid >= 0 {
            eprintln!("TS: PMT moved from pid={} to pid={}", self.pmt_pid, pid);
        }
        self.pmt_pid = pid;
        self.pmt_es_loop = None;
    }

    /// 一条 PMT 条目是否为音频或视频流（我们读取、探测或报告丢失的）。
    fn is_av(stream_type: i32, program_registration: Option<i32>, info: &EsDescriptors) -> bool {
        match StreamType::map(
            stream_type,
            program_registration,
            info.registration,
            info.dvb_audio,
            info.non_av,
            info.ac4,
        ) {
            StreamMapping::Skip(unsupported) => unsupported.is_some(),
            _ => true,
        }
    }

    fn crc_accepted(&mut self, pid: i32, s: &[u8]) -> bool {
        let v = *self.crc_validity.get(&pid).unwrap_or(&0);
        if mpeg_crc32(s) == 0 {
            self.crc_validity.insert(pid, 100);
            return true;
        }
        if v > -10 {
            self.crc_validity.insert(pid, v - 1);
            if v == 0 {
                eprintln!("TS: section with a bad CRC on pid={pid}; dropped");
            }
            return false;
        }
        if v == -10 {
            self.crc_validity.insert(pid, -11);
            eprintln!("TS: pid={pid} only has bad CRCs; believing its sections");
        }
        true
    }

    /// 尚无 PAT/PMT（或前 AUTO_GUESS_PACKETS 个包内没有）：同 ffmpeg，每个以音频、视频或私有流
    /// PES 包头开始的 PID 建一个探针（EsProbe），音频 stream_id 以 MPEG 音频为回退；然后把扣住的包
    /// 重新送入。稍后到来的 PMT 仍可接管（映射到同类的流保留读取器）。
    fn auto_guess(&mut self) {
        self.auto_guessed = true;
        let mut guessed: Vec<(i32, i32)> = Vec::new();
        for pkt in &self.held {
            if pkt.len() < 188 || (pkt[1] & 0x40) == 0 {
                continue;
            }
            let pid = (((pkt[1] as i32 & 0x1F) << 8) | (pkt[2] as i32 & 0xFF));
            if pid < 0x20 || pid == 0x1FFF || guessed.iter().any(|(p, _)| *p == pid) {
                continue;
            }
            let control = (pkt[3] & 0x30) >> 4;
            let mut p = 4usize;
            if control == 2 || control == 3 {
                if p >= pkt.len() {
                    continue;
                }
                p += 1 + (pkt[p] as usize & 0xFF);
            }
            if control == 2 || p + 4 > 188 {
                continue;
            }
            if pkt[p] != 0 || pkt[p + 1] != 0 || pkt[p + 2] != 1 {
                continue;
            }
            let stream_id = pkt[p + 3] as i32;
            if (0xC0..=0xEF).contains(&stream_id)
                || stream_id == 0xBD
                || stream_id == 0xFA
                || stream_id == 0xFD
            {
                guessed.push((pid, stream_id));
            }
        }
        eprintln!(
            "TS: no PMT in the first {} packets; guessing {} streams from their PES headers",
            self.held.len(),
            guessed.len()
        );
        for (pid, stream_id) in guessed {
            let fallback = if (0xC0..=0xDF).contains(&stream_id) {
                Some(StreamReader::MpegAudio)
            } else {
                None
            };
            let probe = ProbeReader::new(pid, self.probe_queue.clone());
            let shared: SharedReader = Rc::new(RefCell::new(
                Box::new(probe) as Box<dyn ElementaryStreamReader>
            ));
            self.probe_pids.insert(pid);
            self.probe_fallback.insert(pid, fallback);
            self.probe_attempts.insert(pid, 0);
            self.readers_by_pid
                .insert(pid, PesAssembler::new_shared(shared, self.clock.clone()));
        }
        let replay = std::mem::take(&mut self.held);
        for pkt in replay {
            self.parse_packet(&pkt, 0);
        }
    }

    fn parse_pmt(&mut self, s: &[u8]) {
        if s.len() < 16 || s[0] != 0x02 {
            return;
        }
        if !self.crc_accepted(self.pmt_pid, s) {
            return;
        }
        if (s[5] & 0x01) == 0 {
            return; // current_next_indicator
        }
        let section_end = s.len() - 4;
        let program_info_length = (((s[10] as usize & 0x0F) << 8) | (s[11] as usize & 0xFF));
        let loop_start = 12 + program_info_length;
        if loop_start > section_end {
            return;
        }
        // PMT 在每个分段重复：只有变化了的 program 才需要处理。
        let program = s[10..section_end].to_vec();
        if self.pmt_es_loop.as_deref() == Some(program.as_slice()) {
            return;
        }
        let first_pmt = self.pmt_es_loop.is_none() && self.readers.is_empty();
        // program 级 registration（Blu-ray 的 HDMV/HDPR）会改变部分 stream type 的含义。
        let program_registration = Self::read_es_descriptors(s, 12, loop_start).registration;

        let mut streams: Vec<(i32, i32, EsDescriptors)> = Vec::new();
        let mut es_loop_pos = loop_start;
        while es_loop_pos + 5 <= section_end {
            let stream_type = s[es_loop_pos] as i32;
            let es_pid =
                (((s[es_loop_pos + 1] as i32 & 0x1F) << 8) | (s[es_loop_pos + 2] as i32 & 0xFF));
            let es_info_length = (((s[es_loop_pos + 3] as usize & 0x0F) << 8)
                | (s[es_loop_pos + 4] as usize & 0xFF));
            let info = Self::read_es_descriptors(
                s,
                es_loop_pos + 5,
                std::cmp::min(es_loop_pos + 5 + es_info_length, section_end),
            );
            streams.push((stream_type, es_pid, info));
            es_loop_pos += 5 + es_info_length;
        }
        if first_pmt
            && self.programs.len() > 1
            && !streams
                .iter()
                .any(|(ty, _, info)| Self::is_av(*ty, program_registration, info))
        {
            // 多 program 流中没有音频或视频的 program（数据或 EPG 服务）：改读 PAT 的下一个 program，
            // 直到遇到有音视频的为止。
            let next = self
                .programs
                .iter()
                .position(|p| *p == self.pmt_pid)
                .map(|i| i + 1)
                .unwrap_or(0);
            if next >= 1 && next < self.programs.len() {
                eprintln!(
                    "TS: program on pmt pid={} has no audio or video; trying pid={}",
                    self.pmt_pid, self.programs[next]
                );
                self.pmt_pid = self.programs[next];
                return;
            }
        }
        self.pmt_es_loop = Some(program);
        // 首个 PMT 之前到来的包在下面为它映射的 PID 重新送入，同 ffmpeg 保留早到包。
        let early = if self.held.is_empty() {
            None
        } else {
            Some(std::mem::take(&mut self.held))
        };
        if !first_pmt {
            eprintln!("TS: PMT changed; remapping {} streams", streams.len());
        }
        self.apply_pmt(&streams, program_registration);
        if let Some(early) = early {
            let mut replayed = 0;
            for pkt in early {
                if pkt.len() < 188 {
                    continue;
                }
                let pid = (((pkt[1] as i32 & 0x1F) << 8) | (pkt[2] as i32 & 0xFF));
                if self.readers_by_pid.contains_key(&pid) {
                    self.parse_packet(&pkt, 0);
                    replayed += 1;
                }
            }
            if replayed > 0 {
                eprintln!("TS: {replayed} packets came before the first PMT; kept");
            }
        }
    }

    /// 把新 PMT 的每个 PID 指向一个读取器。若某 PID 的类别未变则保留其读取器；否则该流延续
    /// 第一个未被本 PMT 其它 PID 认领的同类已有读取器；只有不存在时才新建读取器（与轨道）。
    fn apply_pmt(
        &mut self,
        streams: &[(i32, i32, EsDescriptors)],
        program_registration: Option<i32>,
    ) {
        let mut old_by_pid = std::mem::take(&mut self.readers_by_pid);
        let old_kind = std::mem::take(&mut self.kind_by_pid);
        let mut new_by_pid: HashMap<i32, PesAssembler> = HashMap::new();
        let mut new_kind_by_pid: HashMap<i32, StreamReader> = HashMap::new();
        let mut claimed: Vec<SharedReader> = Vec::new();
        // (pid, reader kind, Opus channel config)
        let mut pending: Vec<(i32, StreamReader, Option<i32>)> = Vec::new();
        for (stream_type, pid, info) in streams {
            let pid = *pid;
            if let Some(lang) = &info.language {
                self.language_by_pid.insert(pid, lang.clone());
            } else {
                self.language_by_pid.remove(&pid);
            }
            let mapping = StreamType::map(
                *stream_type,
                program_registration,
                info.registration,
                info.dvb_audio,
                info.non_av,
                info.ac4,
            );
            match mapping {
                StreamMapping::Skip(unsupported) => {
                    self.probe_pids.remove(&pid);
                    self.probe_fallback.remove(&pid);
                    self.probe_attempts.remove(&pid);
                    if !self.logged_pids.contains(&pid) {
                        self.logged_pids.insert(pid);
                        if let Some(u) = unsupported {
                            if !u.contains("MVC") {
                                self.add_lost(format!("{} (pid {})", u, pid));
                            }
                            eprintln!(
                                "TS: {} (pid={}, stream_type=0x{:x}) can't be muxed; leaving it out",
                                u, pid, stream_type
                            );
                        } else {
                            eprintln!(
                                "TS: skipping non-A/V stream pid={} stream_type=0x{:x}",
                                pid, stream_type
                            );
                        }
                    }
                }
                StreamMapping::Probe(fallback) => {
                    if !self.pid_order.contains_key(&pid) {
                        let n = self.pid_order.len();
                        self.pid_order.insert(pid, n);
                    }
                    let probe = ProbeReader::new(pid, self.probe_queue.clone());
                    let shared: SharedReader = Rc::new(RefCell::new(
                        Box::new(probe) as Box<dyn ElementaryStreamReader>
                    ));
                    self.probe_pids.insert(pid);
                    self.probe_fallback.insert(pid, fallback);
                    self.probe_attempts.insert(pid, 0);
                    new_by_pid.insert(pid, PesAssembler::new_shared(shared, self.clock.clone()));
                }
                StreamMapping::Read(kind) => {
                    if !self.pid_order.contains_key(&pid) {
                        let n = self.pid_order.len();
                        self.pid_order.insert(pid, n);
                    }
                    let can_reuse = old_by_pid.get(&pid).map_or(false, |asm| {
                        old_kind.get(&pid) == Some(&kind)
                            && !claimed.iter().any(|c| Rc::ptr_eq(c, &asm.reader))
                    });
                    if can_reuse {
                        let asm = old_by_pid.remove(&pid).unwrap();
                        claimed.push(asm.reader.clone());
                        new_by_pid.insert(pid, asm);
                        new_kind_by_pid.insert(pid, kind);
                        self.probe_pids.remove(&pid);
                        self.probe_fallback.remove(&pid);
                        self.probe_attempts.remove(&pid);
                    } else {
                        pending.push((pid, kind, info.opus_channel_config));
                    }
                }
            }
        }
        for (pid, kind, opus_config) in pending {
            self.opus_channel_config = opus_config;
            let reader = self.reader_for(kind, &claimed, pid);
            claimed.push(reader.clone());
            new_by_pid.insert(pid, PesAssembler::new_shared(reader, self.clock.clone()));
            new_kind_by_pid.insert(pid, kind);
            self.probe_pids.remove(&pid);
            self.probe_fallback.remove(&pid);
            self.probe_attempts.remove(&pid);
        }
        // 干净交接：被丢弃或改指的 PID 仍缓冲的内容属于旧流。
        for (_pid, mut asm) in old_by_pid {
            asm.flush();
        }
        // 旧探针在 apply 期间 flush 出的迟到请求不属于任何新流。
        self.probe_queue.borrow_mut().clear();
        self.readers_by_pid = new_by_pid;
        self.kind_by_pid = new_kind_by_pid;
        let labels: Vec<(i32, SharedReader)> = self
            .readers_by_pid
            .iter()
            .map(|(p, a)| (*p, a.reader.clone()))
            .collect();
        for (pid, reader) in labels {
            self.label_track(pid, reader);
        }
    }

    /// 轨道的语言是 PMT 第一次赋予其流的那一个。
    fn label_track(&mut self, pid: i32, reader: SharedReader) {
        if self.probe_pids.contains(&pid) {
            return;
        }
        let lang = self.language_by_pid.get(&pid).cloned();
        if let Some(lang) = lang {
            let mut r = reader.borrow_mut();
            if r.track().language.is_none() {
                r.track_mut().language = Some(lang);
            }
        }
    }

    /// 第一个不在 `claimed` 中的同类已有读取器；否则新建一个（与轨道）。新轨道放在 `pid`
    /// 在 PMT 声明顺序中的位置，同 ffmpeg 读 PMT 时创建流（mpegts.c pmt_cb）而 probing 只补
    /// 编解码器：在音频首个 PES 之后才识别的探测视频流，若 PMT 排在前仍排在前面。
    fn reader_for(
        &mut self,
        kind: StreamReader,
        claimed: &[SharedReader],
        pid: i32,
    ) -> SharedReader {
        if let Some((_, reader)) = self
            .readers
            .iter()
            .find(|(k, r)| *k == kind && !claimed.iter().any(|c| Rc::ptr_eq(c, r)))
        {
            return reader.clone();
        }
        let reader = self.create_reader(kind);
        let reader_index = self.readers.len();
        self.readers.push((kind, reader.clone()));
        let key = self.pid_order.get(&pid).copied().unwrap_or(usize::MAX);
        let at = self
            .track_order
            .iter()
            .position(|(k, _)| *k > key)
            .unwrap_or(self.track_order.len());
        self.track_order.insert(at, (key, reader_index));
        reader
    }

    fn create_reader(&self, kind: StreamReader) -> SharedReader {
        let sink: Box<dyn SampleSink> = Box::new(SharedSampleSink(self.sink.clone()));
        let opus_channel_config = self.opus_channel_config;
        let reader: Box<dyn ElementaryStreamReader> = match kind {
            StreamReader::H264 => Box::new(H264Reader::new(sink)),
            StreamReader::H265 => Box::new(H265Reader::new(sink)),
            StreamReader::Adts => Box::new(AdtsReader::new(sink)),
            StreamReader::Latm => Box::new(LatmReader::new(sink)),
            StreamReader::Ac3 => Box::new(Ac3Reader::new(sink, false)),
            StreamReader::Eac3 => Box::new(Ac3Reader::new(sink, true)),
            StreamReader::MpegAudio => Box::new(MpegAudioReader::new(sink)),
            StreamReader::Opus => Box::new(OpusReader::new(sink, opus_channel_config)),
            StreamReader::MpegVideo => Box::new(MpegVideoReader::new(sink, false)),
            StreamReader::Mpeg4Visual => Box::new(MpegVideoReader::new(sink, true)),
            StreamReader::Dts => Box::new(DtsReader::new(sink)),
        };
        Rc::new(RefCell::new(reader))
    }

    /// 扫描描述符环，找 registration_descriptor（tag 0x05）format id、Opus channel_config_code
    ///（扩展描述符 0x7F/0x80）、DVB AC-3/E-AC-3/DTS 描述符与 ISO 639 语言。
    fn read_es_descriptors(data: &[u8], start: usize, end: usize) -> EsDescriptors {
        let mut out = EsDescriptors::default();
        let mut d = start;
        while d + 2 <= end && d + 2 <= data.len() {
            let tag = data[d];
            let len = data[d + 1] as usize;
            if d + 2 + len > end || d + 2 + len > data.len() {
                break;
            }
            if tag == 0x05 && len >= 4 && out.registration.is_none() {
                out.registration = Some(
                    ((data[d + 2] as i32 & 0xFF) << 24)
                        | ((data[d + 3] as i32 & 0xFF) << 16)
                        | ((data[d + 4] as i32 & 0xFF) << 8)
                        | (data[d + 5] as i32 & 0xFF),
                );
            } else if tag == 0x7F && len >= 2 && data[d + 2] == 0x80 {
                out.opus_channel_config = Some(data[d + 3] as i32 & 0xFF);
            } else if tag == 0x7F && len >= 1 && data[d + 2] == 0x15 {
                out.ac4 = true;
            } else if tag == 0x6A {
                out.dvb_audio = Some(StreamReader::Ac3); // DVB AC-3_descriptor
            } else if tag == 0x7A {
                out.dvb_audio = Some(StreamReader::Eac3); // DVB enhanced_AC-3_descriptor
            } else if tag == 0x7B {
                out.dvb_audio = Some(StreamReader::Dts); // DVB DTS_descriptor
            } else if NON_AV_DESCRIPTORS.contains(&tag) {
                out.non_av = true;
            } else if tag == 0x0A && len >= 4 && out.language.is_none() {
                let code: Vec<u8> = data[d + 2..d + 5]
                    .iter()
                    .map(|b| b.to_ascii_lowercase())
                    .collect();
                if code.iter().all(|b| b.is_ascii_lowercase()) && code != b"und" {
                    out.language = Some(String::from_utf8_lossy(&code).into_owned());
                }
            }
            d += 2 + len;
        }
        out
    }

    fn drain_probe_requests(&mut self) {
        loop {
            let req = self.probe_queue.borrow_mut().pop_front();
            let Some(req) = req else {
                break;
            };
            if !self.probe_pids.contains(&req.pid) {
                continue;
            }
            self.identify(req.pid, &req.data, 0, req.data.len(), req.pts, req.dts);
        }
    }

    fn identify(
        &mut self,
        pid: i32,
        data: &[u8],
        offset: usize,
        length: usize,
        pts: i64,
        dts: i64,
    ) {
        if !self.readers_by_pid.contains_key(&pid) || !self.probe_pids.contains(&pid) {
            return;
        }
        let stream_id = self.readers_by_pid[&pid].stream_id;
        let fallback = self.probe_fallback.get(&pid).copied().flatten();
        let attempts = *self.probe_attempts.get(&pid).unwrap_or(&0) + 1;
        self.probe_attempts.insert(pid, attempts);
        // 一个 PES 可能从帧中间开始，视频可能从 GOP 中间开始（参数集要等下一个关键帧）：
        // 给探针几个 PES（音频）或许多个（视频，或无回退）再回退。
        let audio_type = fallback.map_or(false, |f| !VIDEO_READERS.contains(&f));
        let video = !audio_type
            && ((0xE0..=0xEF).contains(&stream_id)
                || fallback.is_none()
                || fallback.map_or(false, |f| VIDEO_READERS.contains(&f)));
        // 声明为音频的 stream type（0x04、0x0F、0x11）只检查音频 syncword。
        let detected = if audio_type {
            es_probe::audio(data, offset, length)
        } else {
            es_probe::identify(data, offset, length, stream_id)
        };
        let kind = match detected {
            Some(k) => Some(k),
            None => {
                if attempts < if video { PROBE_PES_VIDEO } else { PROBE_PES } {
                    return;
                }
                fallback
            }
        };
        match kind {
            None => {
                // 音视频 stream_id，以及 private_stream_1 / extended（BD / FD：AC-3、LPCM、
                // TrueHD、DTS-HD、VC-1）：其中的字幕与数据流已按描述符跳过，不会到这里。
                if (0xC0..=0xEF).contains(&stream_id) || stream_id == 0xBD || stream_id == 0xFD {
                    self.add_lost(format!(
                        "unidentified stream (pid {}, stream_id 0x{:x})",
                        pid, stream_id
                    ));
                }
                eprintln!("TS: skipping unidentified private stream pid={pid}");
                self.probe_pids.remove(&pid);
                self.probe_fallback.remove(&pid);
                self.probe_attempts.remove(&pid);
                self.readers_by_pid.remove(&pid);
                self.kind_by_pid.remove(&pid);
            }
            Some(kind) => {
                eprintln!("TS: stream pid={pid} identified as {}", kind.name());
                let claimed: Vec<SharedReader> = self
                    .readers_by_pid
                    .values()
                    .map(|a| a.reader.clone())
                    .collect();
                let reader = self.reader_for(kind, &claimed, pid);
                if let Some(asm) = self.readers_by_pid.get_mut(&pid) {
                    asm.reader = reader.clone();
                }
                self.kind_by_pid.insert(pid, kind);
                self.probe_pids.remove(&pid);
                self.probe_fallback.remove(&pid);
                self.probe_attempts.remove(&pid);
                self.label_track(pid, reader.clone());
                reader.borrow_mut().consume(data, offset, length, pts, dts);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engines::xdm::es_common::SampleSink;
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

    /// CRC-32/MPEG-2 计算（用于构造带合法 CRC 的 PSI section；与 mpeg_crc32 同多项式）。
    fn crc32_mpeg2(data: &[u8]) -> u32 {
        let mut crc = 0xFFFF_FFFFu32;
        for &byte in data {
            crc ^= (byte as u32) << 24;
            for _ in 0..8 {
                if crc & 0x8000_0000 != 0 {
                    crc = (crc << 1) ^ 0x04C1_1DB7;
                } else {
                    crc <<= 1;
                }
            }
        }
        crc
    }

    fn psi_section(table_id: u8, body_after_len: &[u8]) -> Vec<u8> {
        let section_length = body_after_len.len() + 4; // bytes after section_length field incl CRC
        let mut s = vec![
            table_id,
            (0xB0 | ((section_length >> 8) as u8 & 0x0F)),
            (section_length & 0xFF) as u8,
        ];
        s.extend_from_slice(body_after_len);
        let crc = crc32_mpeg2(&s);
        s.extend_from_slice(&crc.to_be_bytes());
        s
    }

    /// 单段 PSI 段打包成一个 TS 包（无 adaptation，payload 从包字节4开始，pointer=0）。
    fn psi_packet(pid: u16, section: &[u8], cc: u8) -> Vec<u8> {
        let mut pkt = vec![0xFFu8; 188];
        pkt[0] = 0x47;
        pkt[1] = 0x40 | ((pid >> 8) as u8 & 0x1F); // PUSI=1
        pkt[2] = (pid & 0xFF) as u8;
        pkt[3] = 0x10 | (cc & 0x0F); // payload only
        pkt[4] = 0; // pointer field
        let n = section.len().min(183);
        pkt[5..5 + n].copy_from_slice(&section[..n]);
        pkt
    }

    fn pat_section(pmt_pid: u16) -> Vec<u8> {
        let body = [
            0x00,
            0x00, // transport_stream_id
            0xC1, // reserved | version 0 | current_next=1
            0x00,
            0x00, // section_number, last_section_number
            0x00,
            0x01, // program_number = 1
            (0xE0 | ((pmt_pid >> 8) as u8 & 0x1F)),
            (pmt_pid & 0xFF) as u8,
        ];
        psi_section(0x00, &body)
    }

    /// PMT with one H.264 stream (stream_type 0x1B, pid) and one ADTS (0x0F, pid).
    fn pmt_section(program_registration: Option<[u8; 4]>, entries: &[(u8, u16)]) -> Vec<u8> {
        let mut body = Vec::new();
        body.extend_from_slice(&[0x00, 0x01]); // program_number
        body.extend_from_slice(&[0xC1, 0x00, 0x00]); // version, section_number, last
        body.extend_from_slice(&[0xE1, 0x00]); // PCR_PID
        let mut prog_info = Vec::new();
        if let Some(reg) = program_registration {
            prog_info.push(0x05);
            prog_info.push(4);
            prog_info.extend_from_slice(&reg);
        }
        body.push(0xE0 | ((prog_info.len() >> 8) as u8 & 0x0F));
        body.push((prog_info.len() & 0xFF) as u8);
        body.extend_from_slice(&prog_info);
        for (stream_type, pid) in entries {
            body.push(*stream_type);
            body.push(0xE0 | ((*pid >> 8) as u8 & 0x1F));
            body.push((*pid & 0xFF) as u8);
            body.push(0xF0);
            body.push(0x00); // ES_info_length 0
        }
        psi_section(0x02, &body)
    }

    /// 一个 TS 包携带指定 PID 的完整 PES（无界长度 PES_packet_length=0，payload 不超过 184-?）。
    fn pes_packet(pid: u16, pusi: bool, payload: &[u8], cc: u8) -> Vec<u8> {
        let mut pkt = vec![0xFFu8; 188];
        pkt[0] = 0x47;
        pkt[1] = (if pusi { 0x40 } else { 0 }) | ((pid >> 8) as u8 & 0x1F);
        pkt[2] = (pid & 0xFF) as u8;
        pkt[3] = 0x10 | (cc & 0x0F);
        let n = payload.len().min(184);
        pkt[4..4 + n].copy_from_slice(&payload[..n]);
        pkt
    }

    fn make_pes_payload(stream_id: u8, pts: u64, data: &[u8]) -> Vec<u8> {
        let mut v = vec![0, 0, 1, stream_id, 0, 0, 0x80, 0x80, 5];
        // PTS 5 字节
        let t = pts;
        v.push(((((t >> 30) & 0x07) as u8) << 1) | 0x21);
        v.push(((t >> 22) & 0xFF) as u8);
        v.push(((((t >> 15) & 0x7F) as u8) << 1) | 0x01);
        v.push(((t >> 7) & 0xFF) as u8);
        v.push((((t & 0x7F) as u8) << 1) | 0x01);
        v.extend_from_slice(data);
        v
    }

    fn adts_frame(payload: &[u8]) -> Vec<u8> {
        let len = 7 + payload.len();
        let mut f = vec![
            0xFF,
            0xF1,
            0x4C,
            0x80 | ((len >> 8) as u8 & 3),
            ((len >> 3) & 0xFF) as u8,
            (((len & 7) << 5) | 0x1F) as u8,
            0xFC,
        ];
        f.extend_from_slice(payload);
        f
    }

    fn h264_aud_nals() -> Vec<u8> {
        // Annex-B AUD + 一个假 IDR 片段（用于关键帧）
        vec![0, 0, 0, 1, 0x09, 0x10, 0, 0, 0, 1, 0x65, 0x88, 0x84]
    }

    #[test]
    fn ts_demuxer_parses_pat_pmt_and_dispatches_audio_video() {
        let sink = Rc::new(RefCell::new(Vec::new()));
        let mut demux = TsDemuxer::new(Box::new(SharedSink(sink.clone())));
        let pmt_pid = 0x100;
        let video_pid = 0x101;
        let audio_pid = 0x102;
        let mut stream = Vec::new();
        stream.extend_from_slice(&psi_packet(0, &pat_section(pmt_pid), 0));
        stream.extend_from_slice(&psi_packet(
            pmt_pid,
            &pmt_section(None, &[(0x1B, video_pid), (0x0F, audio_pid)]),
            0,
        ));
        // 视频 PES：H.264 AUD + IDR 片段
        let vdata = h264_aud_nals();
        let vpes = make_pes_payload(0xE0, 90_000, &vdata);
        // 单个 TS 包 184 字节够放：PES 头 14 + 10 = 24 字节
        stream.extend_from_slice(&pes_packet(video_pid, true, &vpes, 0));
        // 音频 PES：两个 ADTS 帧（probe 识别 ADTS 后转入 ADTS reader）
        let f1 = adts_frame(&[0x21, 1, 2, 3, 4]);
        let f2 = adts_frame(&[0x21, 5, 6, 7, 8]);
        let mut adata = f1.clone();
        adata.extend_from_slice(&f2);
        let apes = make_pes_payload(0xC0, 90_000, &adata);
        stream.extend_from_slice(&pes_packet(audio_pid, true, &apes, 0));
        demux.feed(&stream, stream.len());
        demux.finish();
        let tracks = demux.tracks();
        assert_eq!(tracks.len(), 2);
        // 顺序按 PMT：视频在前，音频在后
        assert_eq!(tracks[0].codec, Codec::H264);
        assert!(tracks[0].samples.size() >= 1);
        assert_eq!(tracks[1].codec, Codec::Aac);
        assert_eq!(tracks[1].sample_rate, 48_000);
        assert_eq!(tracks[1].samples.size(), 2);
        assert_eq!(tracks[1].samples.pts(0), 48_000);
        assert!(demux.lost_streams.is_empty(), "{:?}", demux.lost_streams);
        // sink 里应当包含音频原始负载（ADTS 去掉头）
        let out = sink.borrow();
        let end = out.len();
        assert!(
            out[end - 9..end] == [1, 2, 3, 4, 5, 6, 7, 8][..]
                || out.windows(4).any(|w| w == [1, 2, 3, 4])
        );
    }

    #[test]
    fn ts_demuxer_supports_m2ts_and_192_packets() {
        // 把普通 188 包加上 4 字节时间戳头变成 M2TS 192 包；需至少 4 个 sync 才自动识别。
        let sink = Rc::new(RefCell::new(Vec::new()));
        let mut demux = TsDemuxer::new(Box::new(SharedSink(sink)));
        let pmt_pid = 0x200;
        let audio_pid = 0x201;
        let f = adts_frame(&[0x21, 1, 2, 3, 4, 5]);
        let f2 = adts_frame(&[0x21, 6, 7, 8, 9, 10]);
        let mut data = f;
        data.extend_from_slice(&f2);
        let pes = make_pes_payload(0xC0, 0, &data);
        let pkts = [
            psi_packet(0, &pat_section(pmt_pid), 0),
            psi_packet(pmt_pid, &pmt_section(None, &[(0x0F, audio_pid)]), 0),
            pes_packet(audio_pid, true, &pes, 0),
            psi_packet(0, &pat_section(pmt_pid), 1),
            psi_packet(pmt_pid, &pmt_section(None, &[(0x0F, audio_pid)]), 1),
        ];
        let mut stream = Vec::new();
        for (i, p) in pkts.iter().enumerate() {
            stream.extend_from_slice(&[0, 0, 0, i as u8]);
            stream.extend_from_slice(p);
        }
        demux.feed(&stream, stream.len());
        demux.finish();
        let tracks = demux.tracks();
        assert_eq!(tracks.len(), 1);
        assert_eq!(tracks[0].codec, Codec::Aac);
        assert_eq!(tracks[0].samples.size(), 2);
    }

    #[test]
    fn ts_demuxer_without_pmt_guesses_streams_from_pes_headers() {
        let sink = Rc::new(RefCell::new(Vec::new()));
        let mut demux = TsDemuxer::new(Box::new(SharedSink(sink)));
        let audio_pid = 0x301;
        let f = adts_frame(&[0x21, 1, 2, 3, 4, 5]);
        let f2 = adts_frame(&[0x21, 6, 7, 8, 9, 10]);
        let mut data = f;
        data.extend_from_slice(&f2);
        let pes = make_pes_payload(0xC0, 90_000, &data);
        let mut stream = pes_packet(audio_pid, true, &pes, 0);
        // 补 3 个空包（pid 0x1FFF），让包长探测确认 188 字节。
        for cc in 0..3u8 {
            let mut nullpkt = vec![0xFFu8; 188];
            nullpkt[0] = 0x47;
            nullpkt[1] = 0x1F;
            nullpkt[2] = 0xFF;
            nullpkt[3] = 0x10 | cc;
            stream.extend_from_slice(&nullpkt);
        }
        demux.feed(&stream, stream.len());
        demux.finish();
        let tracks = demux.tracks();
        assert_eq!(tracks.len(), 1);
        assert_eq!(tracks[0].codec, Codec::Aac);
        assert_eq!(tracks[0].samples.size(), 2);
    }

    #[test]
    fn ts_demuxer_detects_lost_stream_with_bytes_but_no_frames() {
        let sink = Rc::new(RefCell::new(Vec::new()));
        let mut demux = TsDemuxer::new(Box::new(SharedSink(sink)));
        let pmt_pid = 0x400;
        let mystery_pid = 0x401;
        let mut stream = Vec::new();
        stream.extend_from_slice(&psi_packet(0, &pat_section(pmt_pid), 0));
        stream.extend_from_slice(&psi_packet(
            pmt_pid,
            &pmt_section(None, &[(0x12, mystery_pid)]),
            0,
        ));
        // 私有数据 PID，无 descriptor：ProbeReader 尝试 4 次后无 fallback，判定 unidentified。
        let payload = vec![0xAAu8; 100];
        let pes = make_pes_payload(0xBD, 0, &payload);
        for i in 0..64u8 {
            // 每个包都是新 PES（pusi=true）：未知类型无回退，探针尝试 PROBE_PES_VIDEO 次后报告丢失。
            stream.extend_from_slice(&pes_packet(mystery_pid, true, &pes, i & 0x0F));
        }
        demux.feed(&stream, stream.len());
        demux.finish();
        assert!(demux.tracks().is_empty());
        assert!(demux
            .lost_streams
            .iter()
            .any(|s| s.contains("unidentified stream") && s.contains("pid 1025")));
    }
}
