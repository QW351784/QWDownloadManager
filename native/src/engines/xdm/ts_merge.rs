//! 逐行移植自 XDM `media/muxer/impl/TsMerge.kt`：不解析编解码器地把两路
//! （视频 TS + 音频 TS 或 HLS packed audio）按 PES 单元与时间轴合并成一路 MPEG-TS，
//! 重写 PAT/PMT、解决 PID 冲突、处理不连续与 33 位时间戳回绕。
//!
//! 上游：XDM https://github.com/subhra74/xdm
//! Copyright 2026 Subhra Das Gupta
//! SPDX-License-Identifier: GPL-3.0-or-later WITH AdditionRef-XDM-Android-Official-Store-Builds
//! 本项目按 AGPL-3.0-or-later 兼容方式并入，保留上游版权与许可声明。

use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs::File;
use std::io::{BufReader, Read, Seek, SeekFrom, Write};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use super::audio_frames::{audio_frame_at, AudioKind};
use super::mpeg_crc32::mpeg_crc32;

const EMPTY_SCAN_FILES: usize = 3;

/// 一个分段文件：媒体从 `from` 字节开始；`section` 来自播放列表，未知为 None。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TsMergeInput {
    pub path: String,
    pub from: i64,
    pub section: Option<i32>,
}

impl TsMergeInput {
    pub fn new(path: impl Into<String>, from: i64, section: Option<i32>) -> Self {
        Self {
            path: path.into(),
            from,
            section,
        }
    }
}

struct Unit {
    section: i32,
    ts: i64,
    packets: Vec<Vec<u8>>,
}

type StreamInfo = (i32, i32, Vec<u8>);

/// 上游 `TsMerge`。
pub struct TsMerge {
    stop: Arc<AtomicBool>,
}

impl TsMerge {
    pub fn new(stop: Arc<AtomicBool>) -> Self {
        Self { stop }
    }

    fn stopped(&self) -> bool {
        self.stop.load(Ordering::SeqCst)
    }

    /// 合并到 `out`；仅因停止时返回 false（IO 错误同样返回 false）。
    pub fn merge(
        &self,
        primary: &[TsMergeInput],
        secondary: &[TsMergeInput],
        secondary_packed: bool,
        out: &mut dyn Write,
    ) -> bool {
        self.merge_impl(primary, secondary, secondary_packed, out)
            .unwrap_or(false)
    }

    fn merge_impl(
        &self,
        primary: &[TsMergeInput],
        secondary: &[TsMergeInput],
        secondary_packed: bool,
        out: &mut dyn Write,
    ) -> std::io::Result<bool> {
        let mut program = Program::default();
        // 前三个主分段扫描哪些 PID 真的起了 PES；没有起过的是占位音轨，有第二路音频时丢弃。
        let mut carrying = HashSet::new();
        {
            let mut scan =
                PacketReader::new(primary[..primary.len().min(EMPTY_SCAN_FILES)].to_vec());
            loop {
                if self.stopped() {
                    return Ok(false);
                }
                let Some(pkt) = scan.next() else {
                    break;
                };
                if pkt[1] & 0x40 != 0 {
                    carrying.insert(pid(&pkt));
                }
            }
        }
        program.primary_carrying = Some(carrying);

        let mut p = TsUnits::new(primary.to_vec(), true);
        let mut s = if secondary_packed {
            SecondaryUnits::Packed(PackedUnits::new(secondary.to_vec()))
        } else {
            SecondaryUnits::Ts(TsUnits::new(secondary.to_vec(), false))
        };
        let mut pu = p.next(&mut program);
        let first_ts = p.first_ts;
        let mut su = s.next(&mut program, first_ts);
        for pkt in program.pat_packets() {
            out.write_all(&pkt)?;
        }
        for pkt in program.pmt_packets() {
            out.write_all(&pkt)?;
        }
        let mut _units: i64 = 0;
        while pu.is_some() || su.is_some() {
            if self.stopped() {
                return Ok(false);
            }
            let take_primary = match (&pu, &su) {
                (_, None) => true,
                (None, _) => false,
                (Some(p), Some(s)) => {
                    p.section < s.section || (p.section == s.section && p.ts <= s.ts)
                }
            };
            if take_primary {
                let unit = pu.take().expect("primary unit");
                for pkt in &unit.packets {
                    if pid(pkt) == 0 {
                        for pat in program.pat_packets() {
                            out.write_all(&pat)?;
                        }
                        for pmt in program.pmt_packets() {
                            out.write_all(&pmt)?;
                        }
                    } else {
                        out.write_all(pkt)?;
                    }
                }
                pu = p.next(&mut program);
            } else {
                let unit = su.take().expect("secondary unit");
                for pkt in &unit.packets {
                    out.write_all(pkt)?;
                }
                su = s.next(&mut program, first_ts);
            }
            if program.changed {
                program.changed = false;
                for pmt in program.pmt_packets() {
                    out.write_all(&pmt)?;
                }
            }
            _units += 1;
        }
        Ok(true)
    }
}

enum SecondaryUnits {
    Ts(TsUnits),
    Packed(PackedUnits),
}

impl SecondaryUnits {
    fn next(&mut self, program: &mut Program, start_ts: Option<i64>) -> Option<Unit> {
        match self {
            Self::Ts(units) => units.next(program),
            Self::Packed(units) => units.next(program, start_ts),
        }
    }
}

// ---- 合并后的节目表 ----

struct Program {
    program_number: i32,
    pmt_pid: i32,
    pcr_pid: i32,
    program_info: Vec<u8>,
    primary_streams: Vec<StreamInfo>,
    secondary_streams: Vec<StreamInfo>,
    remap: BTreeMap<i32, i32>,
    version: i32,
    changed: bool,
    pmt_cc: i32,
    pat_cc: i32,
    primary_carrying: Option<HashSet<i32>>,
}

impl Program {
    fn new() -> Self {
        Self::default()
    }

    fn used_pids(&self) -> HashSet<i32> {
        let mut used: HashSet<i32> = [
            0,
            1,
            2,
            0x11,
            0x12,
            0x14,
            0x1FFF,
            self.pmt_pid,
            self.pcr_pid,
        ]
        .into_iter()
        .collect();
        for (_, pid, _) in &self.primary_streams {
            used.insert(*pid);
        }
        used
    }

    fn out_pid(&mut self, secondary_pid: i32) -> i32 {
        if let Some(&pid) = self.remap.get(&secondary_pid) {
            return pid;
        }
        let used = self.used_pids();
        let mut pid = if !used.contains(&secondary_pid) {
            secondary_pid
        } else {
            0x101
        };
        while used.contains(&pid) || self.remap.values().any(|&value| value == pid) {
            pid += 1;
        }
        self.remap.insert(secondary_pid, pid);
        pid
    }

    fn dropped_pids(&self) -> HashSet<i32> {
        let Some(carrying) = &self.primary_carrying else {
            return HashSet::new();
        };
        if !self
            .secondary_streams
            .iter()
            .any(|(stream_type, _, info)| is_audio_stream(*stream_type, info))
        {
            return HashSet::new();
        }
        self.primary_streams
            .iter()
            .filter(|(stream_type, pid, info)| {
                is_audio_stream(*stream_type, info) && !carrying.contains(pid)
            })
            .map(|(_, pid, _)| *pid)
            .collect()
    }

    fn set_primary(
        &mut self,
        number: i32,
        pmt: i32,
        pcr: i32,
        info: &[u8],
        streams: Vec<StreamInfo>,
    ) {
        if number == self.program_number
            && pmt == self.pmt_pid
            && pcr == self.pcr_pid
            && info == self.program_info.as_slice()
            && same_streams(&streams, &self.primary_streams)
        {
            return;
        }
        self.program_number = number;
        self.pmt_pid = pmt;
        self.pcr_pid = pcr;
        self.program_info = info.to_vec();
        self.primary_streams = streams;
        self.version = (self.version + 1) & 0x1F;
        self.changed = true;
    }

    fn set_secondary(&mut self, streams: &[StreamInfo]) {
        let mapped: Vec<StreamInfo> = streams
            .iter()
            .map(|(stream_type, pid, info)| (*stream_type, self.out_pid(*pid), info.clone()))
            .collect();
        if same_streams(&mapped, &self.secondary_streams) {
            return;
        }
        self.secondary_streams = mapped;
        self.version = (self.version + 1) & 0x1F;
        self.changed = true;
    }

    fn pat_packets(&mut self) -> Vec<Vec<u8>> {
        let body = vec![
            0,
            1,
            0xC1,
            0,
            0,
            (self.program_number >> 8) as u8,
            self.program_number as u8,
            (0xE0 | (self.pmt_pid >> 8)) as u8,
            self.pmt_pid as u8,
        ];
        let packets = packetize(0x00, &section(0x00, &body), self.pat_cc);
        self.pat_cc += packets.len() as i32;
        packets
    }

    fn pmt_packets(&mut self) -> Vec<Vec<u8>> {
        let mut b = Vec::new();
        b.push((self.program_number >> 8) as u8);
        b.push(self.program_number as u8);
        b.push((0xC1 | (self.version << 1)) as u8);
        b.push(0);
        b.push(0);
        b.push((0xE0 | (self.pcr_pid >> 8)) as u8);
        b.push(self.pcr_pid as u8);
        b.push((0xF0 | (self.program_info.len() >> 8)) as u8);
        b.push(self.program_info.len() as u8);
        b.extend_from_slice(&self.program_info);
        let dropped = self.dropped_pids();
        let streams = self
            .primary_streams
            .iter()
            .filter(|(_, pid, _)| !dropped.contains(pid))
            .chain(self.secondary_streams.iter());
        for (stream_type, pid, info) in streams {
            b.push(*stream_type as u8);
            b.push((0xE0 | (pid >> 8)) as u8);
            b.push(*pid as u8);
            b.push((0xF0 | (info.len() >> 8)) as u8);
            b.push(info.len() as u8);
            b.extend_from_slice(info);
        }
        let packets = packetize(self.pmt_pid, &section(0x02, &b), self.pmt_cc);
        self.pmt_cc += packets.len() as i32;
        packets
    }
}

impl Default for Program {
    fn default() -> Self {
        Self {
            program_number: 1,
            pmt_pid: 0x1000,
            pcr_pid: 0x1FFF,
            program_info: Vec::new(),
            primary_streams: Vec::new(),
            secondary_streams: Vec::new(),
            remap: BTreeMap::new(),
            version: 0,
            changed: false,
            pmt_cc: 0,
            pat_cc: 0,
            primary_carrying: None,
        }
    }
}

fn same_streams(a: &[StreamInfo], b: &[StreamInfo]) -> bool {
    a.len() == b.len()
        && a.iter()
            .zip(b.iter())
            .all(|(left, right)| left.0 == right.0 && left.1 == right.1 && left.2 == right.2)
}

fn section(table_id: i32, body: &[u8]) -> Vec<u8> {
    let length = body.len() + 4;
    let mut sec = vec![table_id as u8, (0xB0 | (length >> 8)) as u8, length as u8];
    sec.extend_from_slice(body);
    let crc = mpeg_crc32(&sec);
    sec.extend_from_slice(&[
        (crc >> 24) as u8,
        (crc >> 16) as u8,
        (crc >> 8) as u8,
        crc as u8,
    ]);
    sec
}

fn packetize(pid: i32, sec: &[u8], cc: i32) -> Vec<Vec<u8>> {
    let mut out = Vec::new();
    let mut pos = 0usize;
    let mut n = 0i32;
    while pos < sec.len() || n == 0 {
        let mut pkt = vec![0xFFu8; 188];
        pkt[0] = 0x47;
        pkt[1] = ((if n == 0 { 0x40 } else { 0 }) | (pid >> 8)) as u8;
        pkt[2] = pid as u8;
        pkt[3] = (0x10 | ((cc + n) & 0x0F)) as u8;
        let mut p = 4usize;
        if n == 0 {
            pkt[p] = 0;
            p += 1;
        }
        let take = (188 - p).min(sec.len() - pos);
        pkt[p..p + take].copy_from_slice(&sec[pos..pos + take]);
        pos += take;
        n += 1;
        out.push(pkt);
    }
    out
}

// ---- TS 路 ----

struct TsUnits {
    packets: PacketReader,
    primary: bool,
    pmt_pid: i32,
    es_pids: HashSet<i32>,
    clock: SectionClock,
    pending: Vec<Vec<u8>>,
    current: Option<Vec<Vec<u8>>>,
    current_section: i32,
    current_ts: i64,
    psi: HashMap<i32, Vec<u8>>,
    first_ts: Option<i64>,
}

impl TsUnits {
    fn new(inputs: Vec<TsMergeInput>, primary: bool) -> Self {
        Self {
            packets: PacketReader::new(inputs),
            primary,
            pmt_pid: -1,
            es_pids: HashSet::new(),
            clock: SectionClock::new(),
            pending: Vec::new(),
            current: None,
            current_section: 0,
            current_ts: 0,
            psi: HashMap::new(),
            first_ts: None,
        }
    }

    fn next(&mut self, program: &mut Program) -> Option<Unit> {
        loop {
            let Some(pkt) = self.packets.next() else {
                return self.finish_current();
            };
            let pid = pid(&pkt);
            if pid == 0x1FFF {
                continue;
            }
            if pid == 0 {
                if let Some(sec) = self.psi_packet(&pkt, pid) {
                    self.read_pat(&sec, program);
                }
                if self.primary {
                    self.add(pkt);
                }
                continue;
            }
            if pid == self.pmt_pid {
                if let Some(sec) = self.psi_packet(&pkt, pid) {
                    self.read_pmt(&sec, program);
                }
                continue; // 由合并后的 PMT 替换
            }
            if !self.primary && !self.es_pids.contains(&pid) {
                continue;
            }
            if self.primary && program.dropped_pids().contains(&pid) {
                continue;
            }
            let mut pkt = pkt;
            if !self.primary {
                let out = program.out_pid(pid);
                pkt[1] = ((pkt[1] & 0xE0) | ((out >> 8) as u8)) as u8;
                pkt[2] = out as u8;
            }
            let ts = if self.es_pids.contains(&pid) && (pkt[1] & 0x40) != 0 {
                pes_timestamp(&pkt)
            } else {
                None
            };
            if let Some(ts) = ts {
                let done = self.finish_current();
                let (section, unwrapped) = self.clock.place(ts, self.packets.section);
                if self.first_ts.is_none() {
                    self.first_ts = Some(ts);
                }
                let mut packets = std::mem::take(&mut self.pending);
                packets.push(pkt);
                self.current = Some(packets);
                self.current_section = section;
                self.current_ts = unwrapped;
                if done.is_some() {
                    return done;
                }
            } else {
                match self.current.as_mut() {
                    Some(current) => current.push(pkt),
                    None => self.pending.push(pkt),
                }
            }
        }
    }

    fn finish_current(&mut self) -> Option<Unit> {
        if let Some(current) = self.current.take() {
            return Some(Unit {
                section: self.current_section,
                ts: self.current_ts,
                packets: current,
            });
        }
        if !self.pending.is_empty() && self.primary {
            let packets = std::mem::take(&mut self.pending);
            return Some(Unit {
                section: self.current_section,
                ts: self.current_ts,
                packets,
            });
        }
        None
    }

    fn psi_packet(&mut self, pkt: &[u8], pid: i32) -> Option<Vec<u8>> {
        let mut p = payload_start(pkt)?;
        if pkt[1] & 0x40 != 0 {
            p += 1 + (pkt[p] as usize);
            self.psi.insert(pid, Vec::new());
        }
        let buf = self.psi.get_mut(&pid)?;
        if p < 188 {
            buf.extend_from_slice(&pkt[p..188]);
        }
        if buf.len() < 3 {
            return None;
        }
        let len = 3 + ((((buf[1] & 0x0F) as usize) << 8) | (buf[2] as usize));
        if buf.len() < len {
            return None;
        }
        let section = buf[..len].to_vec();
        self.psi.remove(&pid);
        Some(section)
    }

    fn read_pat(&mut self, s: &[u8], program: &mut Program) {
        if s.len() < 16 || s[0] != 0 {
            return;
        }
        let mut q = 8usize;
        while q + 4 <= s.len() - 4 {
            let number = ((s[q] as i32) << 8) | (s[q + 1] as i32);
            let pid_value = (((s[q + 2] & 0x1F) as i32) << 8) | (s[q + 3] as i32);
            if number != 0 {
                self.pmt_pid = pid_value;
                if self.primary {
                    program.program_number = number;
                }
                return;
            }
            q += 4;
        }
    }

    fn read_pmt(&mut self, s: &[u8], program: &mut Program) {
        if s.len() < 16 || s[0] != 2 {
            return;
        }
        let number = ((s[3] as i32) << 8) | (s[4] as i32);
        let pcr = (((s[8] & 0x1F) as i32) << 8) | (s[9] as i32);
        let info_len = (((s[10] & 0x0F) as usize) << 8) | (s[11] as usize);
        let mut streams: Vec<StreamInfo> = Vec::new();
        let mut q = 12 + info_len;
        let end = s.len() - 4;
        while q + 5 <= end {
            let len = (((s[q + 3] & 0x0F) as usize) << 8) | (s[q + 4] as usize);
            let first = q + 5;
            let last = (q + 5 + len).min(end);
            streams.push((
                s[q] as i32,
                (((s[q + 1] & 0x1F) as i32) << 8) | (s[q + 2] as i32),
                s[first..last].to_vec(),
            ));
            q += 5 + len;
        }
        self.es_pids = streams.iter().map(|(_, pid, _)| *pid).collect();
        if self.primary {
            let info_end = 12 + info_len;
            program.set_primary(number, self.pmt_pid, pcr, &s[12..info_end], streams);
        } else {
            program.set_secondary(&streams);
        }
    }

    fn add(&mut self, pkt: Vec<u8>) {
        match self.current.as_mut() {
            Some(current) => current.push(pkt),
            None => self.pending.push(pkt),
        }
    }
}

// ---- HLS packed audio ----

struct PackedUnits {
    inputs: Vec<TsMergeInput>,
    file: usize,
    data: Vec<u8>,
    pos: usize,
    pts: i64,
    samples_into_segment: i64,
    section: Option<i32>,
    next_pts: Option<i64>,
    pid: i32,
    cc: i32,
    kind: Option<AudioKind>,
    clock: SectionClock,
}

impl PackedUnits {
    fn new(inputs: Vec<TsMergeInput>) -> Self {
        Self {
            inputs,
            file: 0,
            data: Vec::new(),
            pos: 0,
            pts: 0,
            samples_into_segment: 0,
            section: None,
            next_pts: None,
            pid: -1,
            cc: 0,
            kind: None,
            clock: SectionClock::new(),
        }
    }

    fn next(&mut self, program: &mut Program, start_ts: Option<i64>) -> Option<Unit> {
        loop {
            if self.pos >= self.data.len() && !self.open_next(start_ts) {
                return None;
            }
            let Some(first) = audio_frame_at(&self.data, self.pos) else {
                self.pos += 1;
                continue;
            };
            if self.kind.is_none() {
                self.declare(first.kind, program);
            }
            let unit_start = self.pos;
            let unit_pts = self.pts + self.samples_into_segment * 90000 / first.sample_rate as i64;
            let mut samples: i64 = 0;
            while self.pos < self.data.len()
                && samples * 1000 < 100 * first.sample_rate as i64
                && self.pos - unit_start < 60000
            {
                let Some(frame) = audio_frame_at(&self.data, self.pos) else {
                    break;
                };
                if self.pos + frame.length > self.data.len() {
                    self.pos = self.data.len();
                    break;
                }
                self.pos += frame.length;
                samples += frame.samples as i64;
            }
            if self.pos == unit_start {
                self.pos += 1;
                continue;
            }
            self.samples_into_segment += samples;
            self.next_pts =
                Some(self.pts + self.samples_into_segment * 90000 / first.sample_rate as i64);
            let (sec, unwrapped) = self.clock.place(unit_pts & 0x1FFFF_FFFF, self.section);
            return Some(Unit {
                section: sec,
                ts: unwrapped,
                packets: self.pes(unit_start, self.pos - unit_start, unit_pts & 0x1FFFF_FFFF),
            });
        }
    }

    fn declare(&mut self, kind: AudioKind, program: &mut Program) {
        self.kind = Some(kind);
        self.pid = program.out_pid(0x100);
        let info = match kind.registration() {
            Some(registration) => {
                let mut info = vec![0x05, 4];
                info.extend_from_slice(registration.as_bytes());
                info
            }
            None => Vec::new(),
        };
        // packed audio 没有 PMT：直接声明唯一一路流（已用输出 PID）。
        program.secondary_streams = vec![(kind.stream_type(), self.pid, info)];
        program.changed = true;
    }

    fn open_next(&mut self, start_ts: Option<i64>) -> bool {
        if self.file >= self.inputs.len() {
            return false;
        }
        let input = self.inputs[self.file].clone();
        self.file += 1;
        let Ok(data) = std::fs::read(&input.path) else {
            self.data = Vec::new();
            return self.open_next(start_ts);
        };
        self.data = data;
        self.pos = input.from.max(0) as usize;
        if let Some((pts, after)) = id3_timestamp(&self.data, self.pos) {
            self.pts = pts;
            self.pos = after;
        } else {
            self.pos = skip_id3(&self.data, self.pos);
            self.pts = self.next_pts.or(start_ts).unwrap_or(0);
        }
        self.samples_into_segment = 0;
        self.section = input.section;
        true
    }

    fn pes(&mut self, from: usize, len: usize, pts: i64) -> Vec<Vec<u8>> {
        let kind = self.kind.expect("audio kind");
        let mut header = vec![0u8; 14];
        header[0] = 0;
        header[1] = 0;
        header[2] = 1;
        header[3] = kind.stream_id() as u8;
        let pes_len = 8 + len;
        header[4] = (pes_len >> 8) as u8;
        header[5] = pes_len as u8;
        header[6] = 0x80;
        header[7] = 0x80;
        header[8] = 5;
        header[9] = (0x21 | ((pts >> 29) & 0x0E)) as u8;
        header[10] = (pts >> 22) as u8;
        header[11] = (((pts >> 14) & 0xFE) | 1) as u8;
        header[12] = (pts >> 7) as u8;
        header[13] = (((pts << 1) & 0xFE) | 1) as u8;
        let mut payload = header;
        payload.extend_from_slice(&self.data[from..from + len]);
        let mut out = Vec::new();
        let mut p = 0usize;
        while p < payload.len() {
            let mut pkt = vec![0u8; 188];
            pkt[0] = 0x47;
            pkt[1] = ((if p == 0 { 0x40 } else { 0 }) | (self.pid >> 8)) as u8;
            pkt[2] = self.pid as u8;
            let room = 184usize;
            let left = payload.len() - p;
            if left >= room {
                pkt[3] = (0x10 | (self.cc & 0x0F)) as u8;
                pkt[4..4 + room].copy_from_slice(&payload[p..p + room]);
                p += room;
            } else {
                // 最后一包用 adaptation field 填充剩余空间。
                pkt[3] = (0x30 | (self.cc & 0x0F)) as u8;
                let af_len = room - left - 1;
                pkt[4] = af_len as u8;
                if af_len > 0 {
                    pkt[5] = 0;
                    for byte in pkt.iter_mut().take(5 + af_len).skip(6) {
                        *byte = 0xFF;
                    }
                }
                pkt[5 + af_len..5 + af_len + left].copy_from_slice(&payload[p..p + left]);
                p += left;
            }
            self.cc += 1;
            out.push(pkt);
        }
        out
    }
}

fn skip_id3(d: &[u8], at: usize) -> usize {
    if at + 10 > d.len() || d[at] != b'I' || d[at + 1] != b'D' || d[at + 2] != b'3' {
        return at;
    }
    let size = (((d[at + 6] & 0x7F) as usize) << 21)
        | (((d[at + 7] & 0x7F) as usize) << 14)
        | (((d[at + 8] & 0x7F) as usize) << 7)
        | ((d[at + 9] & 0x7F) as usize);
    let footer = if d[at + 5] & 0x10 != 0 { 10 } else { 0 };
    d.len().min(at + 10 + size + footer)
}

fn id3_timestamp(d: &[u8], at: usize) -> Option<(i64, usize)> {
    let end = skip_id3(d, at);
    if end == at {
        return None;
    }
    let owner = b"com.apple.streaming.transportStreamTimestamp";
    if end < owner.len() + 9 || at + 10 > end - owner.len() - 9 {
        return None;
    }
    for i in at + 10..end - owner.len() - 9 {
        if &d[i..i + owner.len()] == owner && d[i + owner.len()] == 0 {
            let mut v: i64 = 0;
            for k in 1..=8 {
                v = (v << 8) | (d[i + owner.len() + k] as i64);
            }
            return Some((v & 0x1FFFF_FFFF, end));
        }
    }
    None
}

// ---- 公共辅助 ----

struct SectionClock {
    section: i32,
    last: i64,
    wrap: i64,
    known: Option<i32>,
}

impl SectionClock {
    fn new() -> Self {
        Self {
            section: 0,
            last: i64::MIN,
            wrap: 0,
            known: None,
        }
    }

    /// 把时间戳放到 (section, 展开后的时间)：播放列表给了 section 就用它，
    /// 否则时间倒退超过 10 秒或前进超过 60 秒视为新的不连续段。
    fn place(&mut self, ts33: i64, playlist_section: Option<i32>) -> (i32, i64) {
        if let Some(playlist_section) = playlist_section {
            if Some(playlist_section) != self.known {
                self.known = Some(playlist_section);
                self.section = playlist_section;
                self.last = i64::MIN;
                self.wrap = 0;
            }
        }
        let mut t = ts33 + self.wrap;
        if self.last != i64::MIN {
            if self.last - t > (1i64 << 32) {
                self.wrap += 1i64 << 33;
                t += 1i64 << 33;
            } else if playlist_section.is_none()
                && (t < self.last - 900_000 || t > self.last + 5_400_000)
            {
                self.section += 1;
                self.wrap = 0;
                t = ts33;
            }
        }
        if t > self.last {
            self.last = t;
        }
        (self.section, t)
    }
}

struct PacketReader {
    inputs: Vec<TsMergeInput>,
    index: i32,
    input: Option<BufReader<File>>,
    size: usize,
    skip_front: usize,
    push_back: Vec<u8>,
    section: Option<i32>,
}

impl PacketReader {
    fn new(inputs: Vec<TsMergeInput>) -> Self {
        Self {
            inputs,
            index: -1,
            input: None,
            size: 188,
            skip_front: 0,
            push_back: Vec::new(),
            section: None,
        }
    }

    fn next(&mut self) -> Option<Vec<u8>> {
        loop {
            if self.input.is_none() && !self.open() {
                return None;
            }
            let mut raw = vec![0u8; self.size];
            let n = self.read_fully(&mut raw);
            if n < self.size {
                self.input = None;
                continue;
            }
            let pkt = raw[self.skip_front..self.skip_front + 188].to_vec();
            if pkt[0] != 0x47 {
                self.resync(&raw);
                continue;
            }
            return Some(pkt);
        }
    }

    fn open(&mut self) -> bool {
        self.index += 1;
        if self.index < 0 || self.index as usize >= self.inputs.len() {
            return false;
        }
        let input = self.inputs[self.index as usize].clone();
        self.section = input.section;
        let mut head = [0u8; 4 + 204 * 3];
        let mut n = 0usize;
        if let Ok(mut file) = File::open(&input.path) {
            if file.seek(SeekFrom::Start(input.from.max(0) as u64)).is_ok() {
                n = file.read(&mut head).unwrap_or(0);
            }
        }
        let sync = |at: usize| at < n && head[at] == 0x47;
        if sync(0) && sync(188) && sync(376) {
            self.size = 188;
            self.skip_front = 0;
        } else if sync(4) && sync(196) && sync(388) {
            self.size = 192;
            self.skip_front = 4;
        } else if sync(0) && sync(204) && sync(408) {
            self.size = 204;
            self.skip_front = 0;
        } else {
            self.size = 188;
            self.skip_front = 0;
        }
        let Ok(mut file) = File::open(&input.path) else {
            return false;
        };
        if file
            .seek(SeekFrom::Start(input.from.max(0) as u64))
            .is_err()
        {
            return false;
        }
        self.input = Some(BufReader::with_capacity(1 << 20, file));
        true
    }

    fn resync(&mut self, raw: &[u8]) {
        for i in self.skip_front + 1..raw.len() {
            if raw[i] == 0x47 {
                self.push_back = raw[i - self.skip_front..].to_vec();
                break;
            }
        }
    }

    fn read_fully(&mut self, b: &mut [u8]) -> usize {
        let mut n = 0usize;
        if !self.push_back.is_empty() {
            let k = self.push_back.len().min(b.len());
            b[..k].copy_from_slice(&self.push_back[..k]);
            self.push_back.drain(..k);
            n = k;
        }
        if let Some(input) = self.input.as_mut() {
            while n < b.len() {
                let r = match input.read(&mut b[n..]) {
                    Ok(0) | Err(_) => break,
                    Ok(r) => r,
                };
                n += r;
            }
        }
        n
    }
}

const AUDIO_TYPES: [i32; 13] = [
    0x03, 0x04, 0x0F, 0x11, 0x1C, 0x81, 0x82, 0x83, 0x84, 0x85, 0x86, 0x87, 0x8A,
];
const AUDIO_REGISTRATIONS: [&str; 8] = [
    "AC-3", "EAC3", "AC-4", "Opus", "DTS1", "DTS2", "DTS3", "mlpa",
];

/// 上游 `TsMerge.isAudio(type, info)`：按 stream_type 或私有流描述符判断音频。
pub(crate) fn is_audio_stream(stream_type: i32, info: &[u8]) -> bool {
    if AUDIO_TYPES.contains(&stream_type) {
        return true;
    }
    if stream_type != 0x06 {
        return false;
    }
    let mut q = 0usize;
    while q + 2 <= info.len() {
        let tag = info[q];
        let len = info[q + 1] as usize;
        if tag == 0x6A || tag == 0x7A || tag == 0x7B || tag == 0x7C {
            return true; // DVB AC-3, E-AC-3, DTS, AAC
        }
        if tag == 0x05
            && len >= 4
            && q + 6 <= info.len()
            && std::str::from_utf8(&info[q + 2..q + 6])
                .map(|value| AUDIO_REGISTRATIONS.contains(&value))
                .unwrap_or(false)
        {
            return true;
        }
        q += 2 + len;
    }
    false
}

pub(crate) fn pid(p: &[u8]) -> i32 {
    (((p[1] & 0x1F) as i32) << 8) | (p[2] as i32)
}

fn payload_start(p: &[u8]) -> Option<usize> {
    let afc = (p[3] >> 4) & 3;
    if afc == 0 || afc == 2 {
        return None;
    }
    let mut i = 4usize;
    if afc == 3 {
        i += 1 + (p[4] as usize);
    }
    if i < 188 {
        Some(i)
    } else {
        None
    }
}

/// PES 起始包的 DTS（没有则 PTS）；不支持的流返回 None。
fn pes_timestamp(p: &[u8]) -> Option<i64> {
    let i = payload_start(p)?;
    if i + 14 > 188 || p[i] != 0 || p[i + 1] != 0 || p[i + 2] != 1 {
        return None;
    }
    let sid = p[i + 3];
    if sid == 0xBE || sid == 0xBF {
        return None;
    }
    let flags = (p[i + 7] & 0xFF) >> 6;
    let o = match flags {
        3 => i + 14,
        2 => i + 9,
        _ => return None,
    };
    if o + 5 > 188 {
        return None;
    }
    Some(
        (((p[o] & 0x0E) as i64) << 29)
            | ((p[o + 1] as i64) << 22)
            | (((p[o + 2] & 0xFE) as i64) << 14)
            | ((p[o + 3] as i64) << 7)
            | (((p[o + 4] & 0xFE) as i64) >> 1),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_dir(name: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "xdm-ts-merge-{name}-{}-{}",
            std::process::id(),
            uuid::Uuid::new_v4().simple()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn ts_packet(pid_value: i32, payload_start: bool, payload: &[u8], cc: u8) -> Vec<u8> {
        let mut pkt = vec![0xFFu8; 188];
        pkt[0] = 0x47;
        pkt[1] = ((if payload_start { 0x40 } else { 0 }) | (pid_value >> 8)) as u8;
        pkt[2] = pid_value as u8;
        pkt[3] = 0x10 | (cc & 0x0F);
        let p = 4usize;
        let take = payload.len().min(188 - p);
        pkt[p..p + take].copy_from_slice(&payload[..take]);
        pkt
    }

    fn psi_packets(pid_value: i32, section_bytes: &[u8]) -> Vec<Vec<u8>> {
        let mut pkt = vec![0xFFu8; 188];
        pkt[0] = 0x47;
        pkt[1] = (0x40 | (pid_value >> 8)) as u8;
        pkt[2] = pid_value as u8;
        pkt[3] = 0x10;
        pkt[4] = 0;
        pkt[5..5 + section_bytes.len()].copy_from_slice(section_bytes);
        vec![pkt]
    }

    fn pat_section(program_number: i32, pmt_pid: i32) -> Vec<u8> {
        let body = vec![
            0,
            1,
            0xC1,
            0,
            0,
            (program_number >> 8) as u8,
            program_number as u8,
            (0xE0 | (pmt_pid >> 8)) as u8,
            pmt_pid as u8,
        ];
        section(0x00, &body)
    }

    fn pmt_section(program_number: i32, pcr_pid: i32, stream_type: i32, es_pid: i32) -> Vec<u8> {
        let mut body = vec![
            (program_number >> 8) as u8,
            program_number as u8,
            0xC1,
            0,
            0,
            (0xE0 | (pcr_pid >> 8)) as u8,
            pcr_pid as u8,
            0xF0,
            0,
            stream_type as u8,
            (0xE0 | (es_pid >> 8)) as u8,
            es_pid as u8,
            0xF0,
            0,
        ];
        body.truncate(12);
        let mut full = vec![
            (program_number >> 8) as u8,
            program_number as u8,
            0xC1,
            0,
            0,
            (0xE0 | (pcr_pid >> 8)) as u8,
            pcr_pid as u8,
            0xF0,
            0,
        ];
        full.extend_from_slice(&[
            stream_type as u8,
            (0xE0 | (es_pid >> 8)) as u8,
            es_pid as u8,
            0xF0,
            0,
        ]);
        section(0x02, &full)
    }

    fn pes_start_packet(pid_value: i32, pts: i64, stream_id: u8, cc: u8) -> Vec<u8> {
        let mut pes = vec![0u8; 14];
        pes[0] = 0;
        pes[1] = 0;
        pes[2] = 1;
        pes[3] = stream_id;
        pes[4] = 0;
        pes[5] = 0;
        pes[6] = 0x80;
        pes[7] = 0x80;
        pes[8] = 5;
        pes[9] = (0x21 | ((pts >> 29) & 0x0E)) as u8;
        pes[10] = (pts >> 22) as u8;
        pes[11] = (((pts >> 14) & 0xFE) | 1) as u8;
        pes[12] = (pts >> 7) as u8;
        pes[13] = (((pts << 1) & 0xFE) | 1) as u8;
        ts_packet(pid_value, true, &pes, cc)
    }

    fn build_ts(stream_type: i32, es_pid: i32, pts: i64, stream_id: u8) -> Vec<u8> {
        let mut bytes = Vec::new();
        for pkt in psi_packets(0, &pat_section(1, 0x1000)) {
            bytes.extend(pkt);
        }
        for pkt in psi_packets(0x1000, &pmt_section(1, es_pid, stream_type, es_pid)) {
            bytes.extend(pkt);
        }
        bytes.extend(pes_start_packet(es_pid, pts, stream_id, 0));
        bytes.extend(ts_packet(es_pid, false, b"DATA", 1));
        bytes
    }

    #[test]
    fn is_audio_detects_types_and_descriptors() {
        assert!(is_audio_stream(0x0F, &[]));
        assert!(is_audio_stream(0x03, &[]));
        assert!(is_audio_stream(0x8A, &[]));
        assert!(is_audio_stream(0x06, &[0x6A, 1, 0]));
        assert!(is_audio_stream(0x06, &[0x05, 4, b'A', b'C', b'-', b'3']));
        assert!(!is_audio_stream(0x06, &[0x05, 4, b'X', b'X', b'X', b'X']));
        assert!(!is_audio_stream(0x1B, &[]));
    }

    #[test]
    fn section_clock_unwraps_and_detects_discontinuities() {
        let mut clock = SectionClock::new();
        assert_eq!(clock.place(1000, None), (0, 1000));
        assert_eq!(clock.place(1200, None), (0, 1200));
        // 33 位回绕：上一个 0x1FFFFFFF，新时间 100，展开后跨过 1<<33。
        let mut wrap_clock = SectionClock::new();
        assert_eq!(wrap_clock.place(0x1_FFFF_FF00, None), (0, 0x1_FFFF_FF00));
        let (_, t) = wrap_clock.place(100, None);
        assert_eq!(t, (1i64 << 33) + 100);
        // 倒退超过 10 秒：进入新 section，时间回到原值。
        assert_eq!(clock.place(2_000_000, None), (0, 2_000_000));
        let (section, t) = clock.place(100_000, None);
        assert_eq!(section, 1);
        assert_eq!(t, 100_000);
        // 播放列表显式 section 覆盖并重置已知状态。
        let (section, t) = clock.place(500, Some(4));
        assert_eq!((section, t), (4, 500));
        assert_eq!(clock.place(600, Some(4)), (4, 600));
        // 无播放列表 section 时前进超过 60 秒：进入下一 section，时间回到原值。
        let (section, t) = clock.place(900_000_000, None);
        assert_eq!(section, 5);
        assert_eq!(t, 900_000_000);
    }

    #[test]
    fn merges_video_and_secondary_audio_remapping_colliding_pid() {
        let dir = temp_dir("merge");
        let video_path = dir.join("video.ts");
        let audio_path = dir.join("audio.ts");
        // 主路 video 0x100；副路 audio 也使用 0x100，必须重映射到 0x101。
        std::fs::write(&video_path, build_ts(0x1B, 0x100, 90_000, 0xE0)).unwrap();
        std::fs::write(&audio_path, build_ts(0x0F, 0x100, 90_000, 0xC0)).unwrap();
        let stop = Arc::new(AtomicBool::new(false));
        let merger = TsMerge::new(stop);
        let primary = vec![TsMergeInput::new(
            video_path.to_string_lossy().into_owned(),
            0,
            Some(0),
        )];
        let secondary = vec![TsMergeInput::new(
            audio_path.to_string_lossy().into_owned(),
            0,
            Some(0),
        )];
        let mut out = Vec::new();
        assert!(merger.merge(&primary, &secondary, false, &mut out));
        assert_eq!(out.len() % 188, 0);
        let packets: Vec<&[u8]> = out.chunks(188).collect();
        assert!(packets.iter().all(|pkt| pkt[0] == 0x47));
        let pids: Vec<i32> = packets.iter().map(|pkt| pid(pkt)).collect();
        assert!(pids.contains(&0));
        assert!(pids.contains(&0x1000));
        assert!(pids.contains(&0x100)); // primary video
        assert!(pids.contains(&0x101)); // remapped audio
                                        // 写出的 PAT/PMT 带正确 MPEG CRC。
        for pkt in &packets {
            let p = pid(pkt);
            if p == 0 || p == 0x1000 {
                let start = payload_start(pkt).unwrap() + 1;
                let sec_len =
                    3 + ((((pkt[start + 1] & 0x0F) as usize) << 8) | pkt[start + 2] as usize);
                let sec = &pkt[start..start + sec_len];
                assert_eq!(
                    mpeg_crc32(&sec[..sec.len() - 4]),
                    u32::from_be_bytes([
                        sec[sec.len() - 4],
                        sec[sec.len() - 3],
                        sec[sec.len() - 2],
                        sec[sec.len() - 1],
                    ])
                );
            }
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn stop_flag_aborts_merge() {
        let dir = temp_dir("stop");
        let path = dir.join("video.ts");
        std::fs::write(&path, build_ts(0x1B, 0x100, 90_000, 0xE0)).unwrap();
        let merger = TsMerge::new(Arc::new(AtomicBool::new(true)));
        let mut out = Vec::new();
        assert!(!merger.merge(
            &[TsMergeInput::new(
                path.to_string_lossy().into_owned(),
                0,
                None
            )],
            &[],
            false,
            &mut out
        ));
        assert!(out.is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn packet_reader_handles_192_byte_packets_with_leading_zero() {
        let dir = temp_dir("packets");
        let path = dir.join("m2ts.ts");
        let pkt = ts_packet(0x100, true, b"HELLO", 0);
        let mut data = vec![0u8; 4];
        data.extend_from_slice(&pkt);
        data.extend_from_slice(&[0u8; 4]);
        data.extend_from_slice(&pkt);
        data.extend_from_slice(&[0u8; 4]);
        data.extend_from_slice(&pkt);
        std::fs::write(&path, data).unwrap();
        let mut reader = PacketReader::new(vec![TsMergeInput::new(
            path.to_string_lossy().into_owned(),
            0,
            None,
        )]);
        let first = reader.next().unwrap();
        assert_eq!(first.len(), 188);
        assert_eq!(pid(&first), 0x100);
        assert!(reader.next().is_some());
        assert!(reader.next().is_some());
        assert!(reader.next().is_none());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn packed_audio_wraps_adts_frames_into_pes() {
        let dir = temp_dir("packed");
        let path = dir.join("audio.aac");
        // 若干 ADTS 帧（44.1kHz, AAC-LC, 帧长 7+2=9 字节）。
        fn adts_frame(payload: &[u8]) -> Vec<u8> {
            let len = 7 + payload.len();
            let mut frame = vec![0u8; 7];
            frame[0] = 0xFF;
            frame[1] = 0xF1; // MPEG-4, layer 0, protection absent
            frame[2] = 0x50; // AAC-LC, 44100Hz (4), channel config high bit
            frame[3] = 0x80 | ((len >> 11) as u8 & 0x03);
            frame[4] = ((len >> 3) & 0xFF) as u8;
            frame[5] = (((len & 0x07) << 5) | 0x1F) as u8;
            frame[6] = 0xFC;
            frame.extend_from_slice(payload);
            frame
        }
        let mut data = Vec::new();
        for i in 0..10 {
            data.extend(adts_frame(&[i as u8; 2]));
        }
        std::fs::write(&path, &data).unwrap();
        let mut units = PackedUnits::new(vec![TsMergeInput::new(
            path.to_string_lossy().into_owned(),
            0,
            Some(0),
        )]);
        let mut program = Program::new();
        let mut unit = units.next(&mut program, Some(90_000)).unwrap();
        assert_eq!(unit.section, 0);
        assert_eq!(unit.ts, 90_000);
        assert!(!unit.packets.is_empty());
        let pkt = &unit.packets[0];
        assert_eq!(pkt[0], 0x47);
        assert_eq!(pid(pkt), 0x100);
        assert_eq!(pkt[1] & 0x40, 0x40);
        let start = payload_start(pkt).unwrap();
        assert_eq!(&pkt[start..start + 3], &[0, 0, 1]);
        assert_eq!(pkt[start + 3], 0xC0);
        assert!(program.changed);
        assert_eq!(program.secondary_streams[0].0, 0x0F);
        // 继续取到第二个单元（10 帧 > 100ms 约 4.4 帧）。
        let second = units.next(&mut program, Some(90_000)).unwrap();
        assert!(second.ts >= unit.ts);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
