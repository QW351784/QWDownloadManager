//! 逐行移植自 XDM `media/muxer/impl/SegmentProbe.kt`：识别分段真实容器与媒体起点，
//! 跳过前置图片/ID3 标签并在最多 1MiB 内搜索，识别 Ogg/FLV/WAV 等外部容器与发布扩展名。
//!
//! 上游：XDM https://github.com/subhra74/xdm
//! Copyright 2026 Subhra Das Gupta
//! SPDX-License-Identifier: GPL-3.0-or-later WITH AdditionRef-XDM-Android-Official-Store-Builds
//! 本项目按 AGPL-3.0-or-later 兼容方式并入，保留上游版权与许可声明。

use std::fs::File;
use std::io::{Read, Seek, SeekFrom};
use std::path::Path;

use super::audio_frames::AC3_FRAME_SIZE_TAB;

const SCAN_LIMIT: i64 = 1024 * 1024;
const MAX_WRAPPERS: usize = 8;
const M2TS_PACKET: i32 = 192;
const TS_PACKETS: i32 = 5;
const TS_PACKET_SIZES: [i32; 3] = [188, M2TS_PACKET, 204];
const AUDIO_FRAMES: i32 = 4;
const MIN_ADTS_RUN: i64 = 188;
const MP4_TOP_LEVEL_TYPES: [&str; 13] = [
    "ftyp", "styp", "moov", "moof", "sidx", "ssix", "free", "skip", "mdat", "emsg", "prft", "uuid",
    "meta",
];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Container {
    Ts,
    Mp4,
    Mkv,
    PackedAudio,
    Flv,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Foreign {
    Ogg,
    MpegPs,
    Flv,
    Avi,
    Wav,
    Asf,
    Flac,
    Amr,
    Caf,
    Aiff,
    Real,
}

impl Foreign {
    pub fn extension(&self) -> &'static str {
        match self {
            Foreign::Ogg => "ogg",
            Foreign::MpegPs => "mpg",
            Foreign::Flv => "flv",
            Foreign::Avi => "avi",
            Foreign::Wav => "wav",
            Foreign::Asf => "wmv",
            Foreign::Flac => "flac",
            Foreign::Amr => "amr",
            Foreign::Caf => "caf",
            Foreign::Aiff => "aiff",
            Foreign::Real => "rm",
        }
    }

    pub fn label(&self) -> &'static str {
        match self {
            Foreign::Ogg => "Ogg",
            Foreign::MpegPs => "MPEG program stream",
            Foreign::Flv => "FLV",
            Foreign::Avi => "AVI",
            Foreign::Wav => "WAV",
            Foreign::Asf => "ASF/WMV",
            Foreign::Flac => "FLAC",
            Foreign::Amr => "AMR",
            Foreign::Caf => "CAF",
            Foreign::Aiff => "AIFF",
            Foreign::Real => "RealMedia",
        }
    }

    pub fn concatenable(&self) -> bool {
        matches!(self, Foreign::Ogg | Foreign::MpegPs)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Located {
    pub container: Container,
    pub offset: i64,
}

struct Peek {
    file: File,
    length: i64,
    block: Vec<u8>,
    block_start: i64,
    block_len: usize,
}

impl Peek {
    fn new(mut file: File) -> std::io::Result<Self> {
        let length = file.seek(SeekFrom::End(0))? as i64;
        Ok(Self {
            file,
            length,
            block: vec![0u8; 64 * 1024],
            block_start: -1,
            block_len: 0,
        })
    }

    /// 字节值 0–255；越界返回 -1（对应 Kotlin `RandomAccessFile` 越界/EOF 行为）。
    fn u8(&mut self, pos: i64) -> i32 {
        if pos < 0 || pos >= self.length {
            return -1;
        }
        if pos < self.block_start || pos >= self.block_start + self.block_len as i64 {
            self.block_start = pos;
            self.block_len = 0;
            if self.file.seek(SeekFrom::Start(pos as u64)).is_err() {
                return -1;
            }
            while self.block_len < self.block.len() {
                match self.file.read(&mut self.block[self.block_len..]) {
                    Ok(0) | Err(_) => break,
                    Ok(n) => self.block_len += n,
                }
            }
            if self.block_len == 0 {
                return -1;
            }
        }
        self.block[(pos - self.block_start) as usize] as i32
    }

    fn u32(&mut self, pos: i64) -> i64 {
        let mut value = 0i64;
        for i in 0..4 {
            value = (value << 8) | self.u8(pos + i).max(0) as i64;
        }
        value
    }

    fn u32le(&mut self, pos: i64) -> i64 {
        let mut value = 0i64;
        for i in (0..4).rev() {
            value = (value << 8) | self.u8(pos + i).max(0) as i64;
        }
        value
    }

    fn ascii4(&mut self, pos: i64) -> Option<String> {
        if pos < 0 || pos + 4 > self.length {
            return None;
        }
        let mut out = String::with_capacity(4);
        for i in 0..4 {
            let value = self.u8(pos + i);
            if value < 0 {
                return None;
            }
            out.push(char::from_u32(value as u32)?);
        }
        Some(out)
    }

    fn ascii(&mut self, pos: i64, text: &str) -> bool {
        text.bytes()
            .enumerate()
            .all(|(index, byte)| self.u8(pos + index as i64) == byte as i32)
    }
}

fn open_peek(path: &Path) -> Option<Peek> {
    let file = File::open(path).ok()?;
    Peek::new(file).ok()
}

/// 上游 `SegmentProbe.locate(path)`。
pub fn locate(path: &Path) -> Option<Located> {
    let mut p = open_peek(path)?;
    locate_peek(&mut p)
}

fn locate_peek(p: &mut Peek) -> Option<Located> {
    // 步骤 1/2：媒体在开头，或在前置图片/ID3 标签之后。
    let mut pos = 0i64;
    for i in 0..=MAX_WRAPPERS {
        if pos >= p.length {
            return None;
        }
        if let Some(found) = at(p, pos, i > 0) {
            return Some(found);
        }
        match wrapper_end(p, pos) {
            Some(end) => pos = end,
            None => break,
        }
    }
    // 步骤 3：在 SCAN_LIMIT 内逐字节搜索。
    let end = p.length.min(pos + SCAN_LIMIT);
    let mut k = pos + 1;
    while k < end {
        if let Some(found) = found(p, k) {
            return Some(found);
        }
        k += 1;
    }
    None
}

/// 上游 `SegmentProbe.foreign(path)`：文件（跳过 ID3 后）是否以可原样发布的外部容器开头。
pub fn foreign(path: &Path) -> Option<Foreign> {
    let mut p = open_peek(path)?;
    let pos = if is_id3(&mut p, 0) {
        id3_end(&mut p, 0)
    } else {
        0
    };
    if p.ascii(pos, "OggS") {
        Some(Foreign::Ogg)
    } else if p.u32(pos) == 0x000001BA {
        Some(Foreign::MpegPs)
    } else if p.ascii(pos, "FLV") && p.u8(pos + 3) == 1 {
        Some(Foreign::Flv)
    } else if p.ascii(pos, "RIFF") && (p.ascii(pos + 8, "AVI ") || p.ascii(pos + 8, "AVIX")) {
        Some(Foreign::Avi)
    } else if p.ascii(pos, "RIFF") && p.ascii(pos + 8, "WAVE") {
        Some(Foreign::Wav)
    } else if p.u32(pos) == 0x3026B275 && p.u32(pos + 4) == 0x8E66CF11 {
        Some(Foreign::Asf)
    } else if p.ascii(pos, "fLaC") {
        Some(Foreign::Flac)
    } else if p.ascii(pos, "#!AMR") {
        Some(Foreign::Amr)
    } else if p.ascii(pos, "caff") {
        Some(Foreign::Caf)
    } else if p.ascii(pos, "FORM") && (p.ascii(pos + 8, "AIFF") || p.ascii(pos + 8, "AIFC")) {
        Some(Foreign::Aiff)
    } else if p.ascii(pos, ".RMF") {
        Some(Foreign::Real)
    } else {
        None
    }
}

/// 上游 `SegmentProbe.extensionOf(path)`：原样保留时发布使用的扩展名。
pub fn extension_of(path: &Path) -> String {
    if let Some(found) = foreign(path) {
        return found.extension().to_string();
    }
    match locate(path).map(|found| found.container) {
        Some(Container::Ts) => return "ts".to_string(),
        Some(Container::Mp4) => return "mp4".to_string(),
        Some(Container::Mkv) => return "mkv".to_string(),
        Some(Container::Flv) => return "flv".to_string(),
        Some(Container::PackedAudio) | None => {}
    }
    let raw = path.to_string_lossy();
    let name = raw
        .rsplit(['/', '\\'])
        .next()
        .unwrap_or("")
        .strip_suffix(".enc")
        .unwrap_or_else(|| raw.rsplit(['/', '\\']).next().unwrap_or(""));
    let lower = name.to_lowercase();
    let ext = lower.rsplit('.').next().unwrap_or("");
    if !ext.is_empty() && ext != "tmp" && ext.len() <= 5 && lower.contains('.') {
        ext.to_string()
    } else {
        "bin".to_string()
    }
}

/// 上游 `SegmentProbe.fromName(path)`。
pub fn from_name(path: &str) -> Option<Container> {
    let raw = path
        .rsplit(['/', '\\'])
        .next()
        .unwrap_or(path)
        .to_lowercase();
    let name = raw.strip_suffix(".enc").unwrap_or(&raw);
    let ext = name.rsplit('.').next()?;
    if !name.contains('.') {
        return None;
    }
    match ext {
        "ts" | "m2ts" | "mts" | "tsv" | "tsa" => Some(Container::Ts),
        "mp4" | "m4s" | "m4v" | "m4a" | "fmp4" | "cmfv" | "cmfa" | "mov" | "m4f" | "mp4a"
        | "mp4v" => Some(Container::Mp4),
        "webm" | "mkv" | "mka" | "weba" => Some(Container::Mkv),
        "aac" | "adts" | "ac3" | "ec3" | "eac3" | "mp3" | "mp2" | "mpga" => {
            Some(Container::PackedAudio)
        }
        "flv" => Some(Container::Flv),
        _ => None,
    }
}

fn at(p: &mut Peek, pos: i64, strict: bool) -> Option<Located> {
    if is_ebml_magic(p, pos) && (is_ebml_header(p, pos) || !strict) {
        return Some(Located {
            container: Container::Mkv,
            offset: pos,
        });
    }
    if is_box_type(p, pos + 4) {
        return Some(Located {
            container: Container::Mp4,
            offset: pos,
        });
    }
    if is_cluster(p, pos) {
        return Some(Located {
            container: Container::Mkv,
            offset: pos,
        });
    }
    if let Some(found) = ts_at(p, pos) {
        return Some(found);
    }
    if is_id3(p, pos) {
        let after = id3_end(p, pos);
        if after < p.length {
            if let Some(inner) = at(p, after, true) {
                if inner.container == Container::PackedAudio {
                    return Some(Located {
                        container: Container::PackedAudio,
                        offset: pos,
                    });
                }
                return Some(inner);
            }
        }
        return Some(Located {
            container: Container::PackedAudio,
            offset: pos,
        });
    }
    if audio_run(p, pos) {
        return Some(Located {
            container: Container::PackedAudio,
            offset: pos,
        });
    }
    if is_flv(p, pos) {
        return Some(Located {
            container: Container::Flv,
            offset: pos,
        });
    }
    None
}

fn is_flv(p: &mut Peek, pos: i64) -> bool {
    if p.u8(pos) != b'F' as i32
        || p.u8(pos + 1) != b'L' as i32
        || p.u8(pos + 2) != b'V' as i32
        || p.u8(pos + 3) != 1
    {
        return false;
    }
    if p.u8(pos + 4) & 0xFA != 0 {
        return false;
    }
    let header_size = p.u32(pos + 5);
    (9..=1024).contains(&header_size) && p.u32(pos + header_size) == 0
}

fn found(p: &mut Peek, k: i64) -> Option<Located> {
    let b = p.u8(k);
    if b == 0x1A && is_ebml_magic(p, k) && is_ebml_header(p, k) {
        return Some(Located {
            container: Container::Mkv,
            offset: k,
        });
    }
    if b == 0x1F && is_cluster(p, k) && cluster_has_child(p, k) {
        return Some(Located {
            container: Container::Mkv,
            offset: k,
        });
    }
    if b == 0x47 {
        if let Some(found) = ts_at(p, k) {
            return Some(found);
        }
    }
    if is_mp4_box_chain(p, k) {
        return Some(Located {
            container: Container::Mp4,
            offset: k,
        });
    }
    if (b == 0xFF || b == 0x0B) && audio_run(p, k) {
        return Some(Located {
            container: Container::PackedAudio,
            offset: k,
        });
    }
    if b == b'I' as i32 && is_id3(p, k) {
        let end = id3_end(p, k);
        if audio_run(p, end) {
            return Some(Located {
                container: Container::PackedAudio,
                offset: k,
            });
        }
    }
    if b == b'F' as i32 && is_flv(p, k) {
        return Some(Located {
            container: Container::Flv,
            offset: k,
        });
    }
    None
}

fn ts_at(p: &mut Peek, pos: i64) -> Option<Located> {
    if p.u8(pos) == 0x47 {
        for size in TS_PACKET_SIZES {
            if size == M2TS_PACKET {
                continue;
            }
            if ts_stride_holds(p, pos, size) {
                return Some(Located {
                    container: Container::Ts,
                    offset: pos,
                });
            }
        }
        if pos >= 4 && ts_stride_holds(p, pos, M2TS_PACKET) {
            return Some(Located {
                container: Container::Ts,
                offset: pos - 4,
            });
        }
    }
    if p.u8(pos + 4) == 0x47 && ts_stride_holds(p, pos + 4, M2TS_PACKET) {
        return Some(Located {
            container: Container::Ts,
            offset: pos,
        });
    }
    None
}

fn ts_stride_holds(p: &mut Peek, sync: i64, size: i32) -> bool {
    let mut confirmed = 0;
    let mut at = sync + size as i64;
    while confirmed < TS_PACKETS - 1 {
        if at >= p.length {
            return confirmed > 0;
        }
        if p.u8(at) != 0x47 {
            return false;
        }
        confirmed += 1;
        at += size as i64;
    }
    true
}

fn is_box_type(p: &mut Peek, at: i64) -> bool {
    let first = p.u8(at);
    first >= b'a' as i32
        && first <= b'z' as i32
        && p.ascii4(at)
            .map(|kind| MP4_TOP_LEVEL_TYPES.contains(&kind.as_str()))
            .unwrap_or(false)
}

fn is_mp4_box_chain(p: &mut Peek, k: i64) -> bool {
    if !is_box_type(p, k + 4) {
        return false;
    }
    let mut size = p.u32(k);
    if size == 1 {
        size = (p.u32(k + 8) << 32) | p.u32(k + 12);
        if size < 16 {
            return false;
        }
    } else if size == 0 {
        return true;
    } else if size < 8 {
        if p.ascii4(k + 4).as_deref() != Some("free") {
            return false;
        }
        size = 8;
    }
    let next = k + size;
    if next == p.length {
        return true;
    }
    if next + 8 > p.length {
        return false;
    }
    is_box_type(p, next + 4)
}

fn is_ebml_magic(p: &mut Peek, at: i64) -> bool {
    p.u8(at) == 0x1A && p.u8(at + 1) == 0x45 && p.u8(at + 2) == 0xDF && p.u8(at + 3) == 0xA3
}

fn is_ebml_header(p: &mut Peek, at: i64) -> bool {
    let Some((size, size_len)) = read_vint(p, at + 4) else {
        return false;
    };
    let start = at + 4 + size_len as i64;
    let end = start + size;
    if size <= 0 || size > 4096 || end >= p.length {
        return false;
    }
    let mut q = start;
    while q < end {
        let id_len = id_length(p.u8(q));
        if id_len == 0 {
            return false;
        }
        let Some((child_size, child_len)) = read_vint(p, q + id_len as i64) else {
            return false;
        };
        q += id_len as i64 + child_len as i64 + child_size;
    }
    q == end
}

fn is_cluster(p: &mut Peek, at: i64) -> bool {
    p.u8(at) == 0x1F && p.u8(at + 1) == 0x43 && p.u8(at + 2) == 0xB6 && p.u8(at + 3) == 0x75
}

fn cluster_has_child(p: &mut Peek, at: i64) -> bool {
    let Some((_, size_len)) = read_vint(p, at + 4) else {
        return false;
    };
    let child = p.u8(at + 4 + size_len as i64);
    child == 0xE7 || child == 0xA7 || child == 0xAB
}

fn id_length(first: i32) -> usize {
    if first < 0 {
        0
    } else if first & 0x80 != 0 {
        1
    } else if first & 0x40 != 0 {
        2
    } else if first & 0x20 != 0 {
        3
    } else if first & 0x10 != 0 {
        4
    } else {
        0
    }
}

fn read_vint(p: &mut Peek, at: i64) -> Option<(i64, usize)> {
    let first = p.u8(at);
    if first <= 0 {
        return None;
    }
    let mut len = 1usize;
    let mut mask = 0x80i32;
    while len <= 8 && first & mask == 0 {
        mask >>= 1;
        len += 1;
    }
    if len > 8 {
        return None;
    }
    let mut value = (first & (mask - 1)) as i64;
    for i in 1..len {
        let b = p.u8(at + i as i64);
        if b < 0 {
            return None;
        }
        value = (value << 8) | b as i64;
    }
    Some((value, len))
}

fn is_id3(p: &mut Peek, at: i64) -> bool {
    p.u8(at) == b'I' as i32
        && p.u8(at + 1) == b'D' as i32
        && p.u8(at + 2) == b'3' as i32
        && (2..=4).contains(&p.u8(at + 3))
        && (6..=9).all(|offset| (0..=0x7F).contains(&p.u8(at + offset)))
}

fn id3_end(p: &mut Peek, at: i64) -> i64 {
    let mut body = 0i64;
    for k in 6..=9 {
        body = (body << 7) | (p.u8(at + k) & 0x7F) as i64;
    }
    let footer = if p.u8(at + 5) & 0x10 != 0 { 10 } else { 0 };
    at + 10 + body + footer
}

fn frame_kind(p: &mut Peek, at: i64) -> i32 {
    let b0 = p.u8(at);
    let b1 = p.u8(at + 1);
    if b0 == 0xFF && b1 >= 0 && (b1 & 0xF6) == 0xF0 {
        0
    } else if b0 == 0xFF && b1 >= 0 && (b1 & 0xE0) == 0xE0 && (b1 & 0x06) != 0 {
        1
    } else if b0 == 0x0B && b1 == 0x77 {
        2
    } else {
        -1
    }
}

fn frame_key(p: &mut Peek, at: i64, kind: i32) -> i64 {
    match kind {
        0 => ((p.u8(at + 2) >> 2) & 0x0F) as i64,
        1 => p.u32(at) & 0xFFFE0C00,
        _ => 0,
    }
}

fn mpeg_audio_frame_length(h: i32) -> i32 {
    let version = (h >> 19) & 3;
    let layer_bits = (h >> 17) & 3;
    let bitrate_index = ((h >> 12) & 0xF) as usize;
    let rate_index = ((h >> 10) & 3) as usize;
    if version == 1
        || layer_bits == 0
        || bitrate_index == 0
        || bitrate_index == 15
        || rate_index == 3
    {
        return -1;
    }
    let mpeg1 = version == 3;
    let layer = 4 - layer_bits;
    let sample_rate = [44100, 48000, 32000][rate_index]
        / if mpeg1 {
            1
        } else if version == 2 {
            2
        } else {
            4
        };
    let kbps = match (mpeg1, layer) {
        (true, 1) => [
            0, 32, 64, 96, 128, 160, 192, 224, 256, 288, 320, 352, 384, 416, 448,
        ][bitrate_index],
        (true, 2) => [
            0, 32, 48, 56, 64, 80, 96, 112, 128, 160, 192, 224, 256, 320, 384,
        ][bitrate_index],
        (true, _) => [
            0, 32, 40, 48, 56, 64, 80, 96, 112, 128, 160, 192, 224, 256, 320,
        ][bitrate_index],
        (false, 1) => [
            0, 32, 48, 56, 64, 80, 96, 112, 128, 144, 160, 176, 192, 224, 256,
        ][bitrate_index],
        (false, _) => [0, 8, 16, 24, 32, 40, 48, 56, 64, 80, 96, 112, 128, 144, 160][bitrate_index],
    } * 1000;
    let padding = (h >> 9) & 1;
    if layer == 1 {
        (12 * kbps / sample_rate + padding) * 4
    } else if layer == 2 || mpeg1 {
        144 * kbps / sample_rate + padding
    } else {
        72 * kbps / sample_rate + padding
    }
}

fn ac3_frame_length(p: &mut Peek, at: i64) -> i32 {
    let bsid = (p.u8(at + 5) >> 3) & 0x1F;
    if bsid > 16 {
        return -1;
    }
    if bsid > 10 {
        return ((((p.u8(at + 2) & 0x07) << 8) | p.u8(at + 3)) + 1) * 2;
    }
    let fscod = ((p.u8(at + 4) >> 6) & 3) as usize;
    let frmsizecod = (p.u8(at + 4) & 0x3F) as usize;
    if fscod >= 3 || frmsizecod >= AC3_FRAME_SIZE_TAB.len() {
        return -1;
    }
    AC3_FRAME_SIZE_TAB[frmsizecod][fscod] * 2
}

fn frame_length(p: &mut Peek, at: i64, kind: i32) -> i32 {
    match kind {
        0 => {
            let freq = (p.u8(at + 2) >> 2) & 0x0F;
            let len = ((p.u8(at + 3) & 0x03) << 11) | (p.u8(at + 4) << 3) | (p.u8(at + 5) >> 5);
            if freq > 12 || len < 7 {
                -1
            } else {
                len
            }
        }
        1 => mpeg_audio_frame_length(p.u32(at) as i32),
        _ => ac3_frame_length(p, at),
    }
}

fn audio_run(p: &mut Peek, at: i64) -> bool {
    let kind = frame_kind(p, at);
    if kind < 0 {
        return false;
    }
    let key = frame_key(p, at, kind);
    let mut pos = at;
    let mut frames = 0;
    let mut bytes = 0i64;
    while frames < AUDIO_FRAMES || (kind == 0 && bytes <= MIN_ADTS_RUN) {
        if pos == p.length {
            return frames > 0;
        }
        if frame_kind(p, pos) != kind || frame_key(p, pos, kind) != key {
            return false;
        }
        let len = frame_length(p, pos, kind);
        if len <= 0 {
            return false;
        }
        frames += 1;
        bytes += len as i64;
        pos += len as i64;
    }
    true
}

fn wrapper_end(p: &mut Peek, at: i64) -> Option<i64> {
    let end = if is_id3(p, at) {
        Some(id3_end(p, at))
    } else if p.u8(at) == 0x89
        && p.ascii4(at + 1)
            .map(|value| value.starts_with("PNG"))
            .unwrap_or(false)
    {
        png_end(p, at)
    } else if p.ascii4(at).as_deref() == Some("GIF8") {
        gif_end(p, at)
    } else if p.u8(at) == 0xFF && p.u8(at + 1) == 0xD8 {
        jpeg_end(p, at)
    } else if p.u8(at) == b'B' as i32 && p.u8(at + 1) == b'M' as i32 {
        bmp_end(p, at)
    } else if p.ascii4(at).as_deref() == Some("RIFF") && p.ascii4(at + 8).as_deref() == Some("WEBP")
    {
        let len = p.u32le(at + 4) + 8;
        Some(at + len + (len & 1))
    } else {
        None
    }?;
    (end > at && end <= p.length).then_some(end)
}

fn png_end(p: &mut Peek, at: i64) -> Option<i64> {
    if p.u8(at + 4) != 0x0D || p.u8(at + 5) != 0x0A || p.u8(at + 6) != 0x1A || p.u8(at + 7) != 0x0A
    {
        return None;
    }
    let mut pos = at + 8;
    while pos + 12 <= p.length {
        let len = p.u32(pos);
        if len > i32::MAX as i64 {
            return None;
        }
        let kind = p.ascii4(pos + 4)?;
        pos += 12 + len;
        if kind == "IEND" {
            return Some(pos);
        }
    }
    None
}

fn gif_end(p: &mut Peek, at: i64) -> Option<i64> {
    let flags = p.u8(at + 10);
    if flags < 0 {
        return None;
    }
    let mut pos = at + 13;
    if flags & 0x80 != 0 {
        pos += 3i64 << ((flags & 7) + 1);
    }
    while pos < p.length {
        match p.u8(pos) {
            0x3B => return Some(pos + 1),
            0x21 => pos = skip_sub_blocks(p, pos + 2)?,
            0x2C => {
                let local = p.u8(pos + 9);
                if local < 0 {
                    return None;
                }
                pos += 10;
                if local & 0x80 != 0 {
                    pos += 3i64 << ((local & 7) + 1);
                }
                pos = skip_sub_blocks(p, pos + 1)?;
            }
            _ => return None,
        }
    }
    None
}

fn skip_sub_blocks(p: &mut Peek, from: i64) -> Option<i64> {
    let mut pos = from;
    loop {
        let n = p.u8(pos);
        if n < 0 {
            return None;
        }
        pos += 1 + n as i64;
        if n == 0 {
            return Some(pos);
        }
    }
}

fn jpeg_end(p: &mut Peek, at: i64) -> Option<i64> {
    let mut pos = at + 2;
    while pos < p.length {
        if p.u8(pos) != 0xFF {
            return None;
        }
        let mut marker = p.u8(pos + 1);
        while marker == 0xFF {
            pos += 1;
            marker = p.u8(pos + 1);
        }
        pos += 2;
        if marker < 0 {
            return None;
        } else if marker == 0xD9 {
            return Some(pos);
        } else if (0xD0..=0xD7).contains(&marker) || marker == 0x01 {
            // no segment
        } else {
            let len = (p.u8(pos) << 8) | p.u8(pos + 1);
            if len < 2 {
                return None;
            }
            pos += len as i64;
            if marker == 0xDA {
                while pos < p.length {
                    if p.u8(pos) == 0xFF {
                        let next = p.u8(pos + 1);
                        if next != 0x00 && !(0xD0..=0xD7).contains(&next) {
                            break;
                        }
                        pos += 2;
                    } else {
                        pos += 1;
                    }
                }
            }
        }
    }
    None
}

fn bmp_end(p: &mut Peek, at: i64) -> Option<i64> {
    let size = p.u32le(at + 2);
    let dib = p.u32le(at + 14);
    if size < 26 || ![12, 40, 52, 56, 64, 108, 124].contains(&dib) {
        return None;
    }
    Some(at + size)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicU64, Ordering};

    static NEXT: AtomicU64 = AtomicU64::new(1);

    fn temp_file(bytes: &[u8]) -> PathBuf {
        let path = std::env::temp_dir().join(format!(
            "xdm-segprobe-{}-{}.bin",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::SeqCst)
        ));
        let mut file = File::create(&path).unwrap();
        file.write_all(bytes).unwrap();
        path
    }

    fn locate_bytes(bytes: &[u8]) -> Option<Located> {
        let path = temp_file(bytes);
        let found = locate(&path);
        let _ = std::fs::remove_file(&path);
        found
    }

    fn assert_at(container: Container, offset: i64, bytes: &[u8]) {
        assert_eq!(
            locate_bytes(bytes),
            Some(Located { container, offset }),
            "expected {container:?} at {offset}"
        );
    }

    fn hex(text: &str) -> Vec<u8> {
        (0..text.len())
            .step_by(2)
            .map(|i| u8::from_str_radix(&text[i..i + 2], 16).unwrap())
            .collect()
    }

    fn u32be(v: u32) -> [u8; 4] {
        v.to_be_bytes()
    }

    fn gif() -> Vec<u8> {
        hex("47494638396101000100800000000000ffffff21f9040100000000002c00000000010001000002024401003b")
    }

    fn png(data_size: usize) -> Vec<u8> {
        let mut idat = vec![0x11u8; data_size];
        let mut i = 0;
        while i < data_size {
            idat[i] = 0x47;
            i += 188;
        }
        let pos = 1000usize.min(data_size.saturating_sub(8));
        idat[pos..pos + 8].copy_from_slice(b"\x00\x00\x00\x10moof");
        fn chunk(kind: &[u8], data: &[u8]) -> Vec<u8> {
            let mut out = u32be(data.len() as u32).to_vec();
            out.extend_from_slice(kind);
            out.extend_from_slice(data);
            out.extend_from_slice(&[0u8; 4]);
            out
        }
        let mut out = hex("89504e470d0a1a0a");
        out.extend(chunk(b"IHDR", &[0u8; 13]));
        out.extend(chunk(b"IDAT", &idat));
        out.extend(chunk(b"IEND", &[]));
        out
    }

    fn jpeg() -> Vec<u8> {
        let mut out = hex("ffd8");
        out.extend(hex("ffe00010"));
        out.extend(vec![0u8; 14]);
        out.extend(hex("ffdb0043"));
        out.extend(vec![0u8; 65]);
        out.extend(hex("ffda000c"));
        out.extend(vec![0u8; 10]);
        let mut state = 7u32;
        let mut next = || {
            state = state.wrapping_mul(1103515245).wrapping_add(12345);
            ((state >> 16) % 0xFF) as u8
        };
        for _ in 0..600 {
            out.push(next());
        }
        out.extend(hex("ff00"));
        for _ in 0..300 {
            out.push(next());
        }
        out.extend(hex("ffd0"));
        for _ in 0..300 {
            out.push(next());
        }
        out.extend(hex("ffd9"));
        out
    }

    fn bmp() -> Vec<u8> {
        let size = (54 + 16) as u32;
        let mut out = b"BM".to_vec();
        out.extend(size.to_le_bytes());
        out.extend([0u8; 4]);
        out.extend(54u32.to_le_bytes());
        out.extend(40u32.to_le_bytes());
        out.extend(vec![0u8; 36]);
        out.extend(vec![0u8; 16]);
        out
    }

    fn id3(body_size: usize) -> Vec<u8> {
        let mut out = b"ID3".to_vec();
        out.extend([4, 0, 0]);
        out.push(((body_size >> 21) & 0x7F) as u8);
        out.push(((body_size >> 14) & 0x7F) as u8);
        out.push(((body_size >> 7) & 0x7F) as u8);
        out.push((body_size & 0x7F) as u8);
        out.extend(vec![0u8; body_size]);
        out
    }

    fn junk(n: usize, seed: u64) -> Vec<u8> {
        let mut state = seed
            .wrapping_mul(2862933555777941757)
            .wrapping_add(3037000493);
        (0..n)
            .map(|_| {
                state = state
                    .wrapping_mul(6364136223846793005)
                    .wrapping_add(1442695040888963407);
                (state >> 33) as u8
            })
            .collect()
    }

    fn ts_packets(n: usize, packet_size: usize) -> Vec<u8> {
        let mut out = Vec::new();
        for _ in 0..n {
            if packet_size == 192 {
                out.extend([0x3A; 4]);
            }
            out.extend(hex("471fff10"));
            out.extend([0xFFu8; 184]);
            if packet_size == 204 {
                out.extend([0u8; 16]);
            }
        }
        out
    }

    fn adts(n: usize, frame_size: usize) -> Vec<u8> {
        let header = [
            0xFF,
            0xF1,
            (1 << 6) | (3 << 2),
            (2 << 6) | ((frame_size >> 11) as u8),
            (frame_size >> 3) as u8,
            (((frame_size & 7) << 5) | 0x1F) as u8,
            0xFC,
        ];
        let mut out = Vec::new();
        for _ in 0..n {
            out.extend(header);
            out.extend(vec![0u8; frame_size - 7]);
        }
        out
    }

    fn ac3(n: usize) -> Vec<u8> {
        let mut out = Vec::new();
        for _ in 0..n {
            out.extend(hex("0b77000008"));
            out.push(8 << 3);
            out.extend(vec![0u8; 250]);
        }
        out
    }

    fn ebml() -> Vec<u8> {
        let doc_type = [hex("4282"), vec![0x84], b"webm".to_vec()].concat();
        let body = [hex("42868101"), doc_type].concat();
        let mut out = hex("1a45dfa3");
        out.push(0x80 | body.len() as u8);
        out.extend(body);
        out.extend(hex("1853806701ffffffffffffff"));
        out
    }

    #[test]
    fn media_at_the_start() {
        assert_at(Container::Ts, 0, &ts_packets(10, 188));
        assert_at(Container::Ts, 0, &ts_packets(10, 192));
        assert_at(Container::Ts, 0, &ts_packets(10, 204));
        assert_at(Container::PackedAudio, 0, &adts(10, 100));
        assert_at(Container::PackedAudio, 0, &ac3(10));
        assert_at(
            Container::PackedAudio,
            0,
            &[id3(40), adts(10, 100)].concat(),
        );
        assert_at(Container::Mkv, 0, &ebml());
    }

    #[test]
    fn gif_in_front_is_not_taken_for_ts() {
        assert_at(
            Container::Ts,
            gif().len() as i64,
            &[gif(), ts_packets(10, 188)].concat(),
        );
        assert_at(
            Container::PackedAudio,
            gif().len() as i64,
            &[gif(), adts(10, 100)].concat(),
        );
        assert_at(
            Container::Mkv,
            gif().len() as i64,
            &[gif(), ebml()].concat(),
        );
    }

    #[test]
    fn pictures_of_any_size_are_skipped_exactly() {
        let big = png(300_000);
        assert_at(
            Container::Ts,
            big.len() as i64,
            &[big.clone(), ts_packets(10, 188)].concat(),
        );
        let j = jpeg();
        assert_at(
            Container::Ts,
            j.len() as i64,
            &[j.clone(), ts_packets(10, 188)].concat(),
        );
        assert_at(
            Container::PackedAudio,
            j.len() as i64,
            &[j.clone(), ac3(10)].concat(),
        );
        let b = bmp();
        assert_at(
            Container::Ts,
            b.len() as i64,
            &[b, ts_packets(10, 192)].concat(),
        );
        assert_at(
            Container::Ts,
            (gif().len() + j.len()) as i64,
            &[gif(), j, ts_packets(10, 188)].concat(),
        );
    }

    #[test]
    fn id3_in_front_of_a_container_is_skipped() {
        let tag = id3(100);
        assert_at(
            Container::Ts,
            tag.len() as i64,
            &[tag.clone(), ts_packets(10, 188)].concat(),
        );
        assert_at(
            Container::Mkv,
            tag.len() as i64,
            &[tag.clone(), ebml()].concat(),
        );
        assert_at(Container::PackedAudio, 0, &[tag, adts(10, 100)].concat());
    }

    #[test]
    fn junk_in_front_is_searched() {
        let j = junk(1000, 1);
        let offset = j.len() as i64;
        assert_at(
            Container::Ts,
            offset,
            &[j.clone(), ts_packets(10, 188)].concat(),
        );
        assert_at(
            Container::Ts,
            offset,
            &[j.clone(), ts_packets(10, 192)].concat(),
        );
        assert_at(
            Container::PackedAudio,
            offset,
            &[j.clone(), adts(10, 100)].concat(),
        );
        assert_at(
            Container::PackedAudio,
            offset,
            &[j.clone(), ac3(10)].concat(),
        );
        assert_at(Container::Mkv, offset, &[j.clone(), ebml()].concat());
        let moov = [vec![0, 0, 0, 16], b"moov".to_vec(), vec![0u8; 8]].concat();
        let free = [vec![0, 0, 0, 4], b"free".to_vec()].concat();
        assert_at(Container::Mp4, offset, &[j.clone(), free, moov].concat());
    }

    #[test]
    fn lone_sync_bytes_are_not_media() {
        let fake = [
            vec![0x47],
            junk(600, 2),
            vec![0xFF, 0xF1],
            junk(600, 3),
            vec![0x0B, 0x77],
            junk(600, 4),
            vec![0x1A, 0x45, 0xDF, 0xA3],
            junk(600, 5),
        ]
        .concat();
        assert_eq!(locate_bytes(&fake), None);
    }

    #[test]
    fn a_picture_alone_is_no_media() {
        assert_eq!(locate_bytes(&gif()), None);
        assert_eq!(locate_bytes(&png(2000)), None);
    }

    #[test]
    fn container_from_the_file_name() {
        assert_eq!(from_name("/tmp/temp-3.tmp.ts"), Some(Container::Ts));
        assert_eq!(from_name("/tmp/temp-3.tmp.m4s.enc"), Some(Container::Mp4));
        assert_eq!(from_name("C:\\t\\temp-3.tmp.webm"), Some(Container::Mkv));
        assert_eq!(
            from_name("/tmp/temp-3.tmp.aac"),
            Some(Container::PackedAudio)
        );
        assert_eq!(from_name("/tmp/temp-3.tmp."), None);
    }
}
