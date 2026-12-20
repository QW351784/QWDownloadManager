//! 逐行移植自 XDM `media/Mp4InitProbe.kt`：读取单文件 fragmented MP4 头部
//! （`ftyp` + `moov` + `sidx`），提取轨道处理器、编码、宽高、时长与 `sidx` 子分段范围。
//!
//! 上游：XDM https://github.com/subhra74/xdm
//! Copyright 2026 Subhra Das Gupta
//! SPDX-License-Identifier: GPL-3.0-or-later WITH AdditionRef-XDM-Android-Official-Store-Builds
//! 本项目按 AGPL-3.0-or-later 兼容方式并入，保留上游版权与许可声明。

/// 上游 `Mp4InitProbe.SidxRef`：一段覆盖 `duration` 个 timescale tick 的 `size` 字节媒体。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SidxRef {
    pub size: u64,
    pub duration: u64,
}

/// 上游 `Mp4InitProbe.Sidx`。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Sidx {
    pub timescale: u64,
    pub first_offset: u64,
    pub refs: Vec<SidxRef>,
}

impl Sidx {
    pub fn duration_seconds(&self) -> f64 {
        if self.timescale > 0 {
            self.refs.iter().map(|r| r.duration).sum::<u64>() as f64 / self.timescale as f64
        } else {
            0.0
        }
    }

    pub fn end_offset(&self) -> u64 {
        self.first_offset + self.refs.iter().map(|r| r.size).sum::<u64>()
    }
}

/// 上游 `Mp4InitProbe.Info`。
#[derive(Clone, Debug, PartialEq)]
pub struct Mp4InitInfo {
    pub handler: Option<String>,
    pub codec: Option<String>,
    pub width: i32,
    pub height: i32,
    pub duration_seconds: f64,
    pub sidx: Option<Sidx>,
    pub need_bytes: u64,
}

impl Mp4InitInfo {
    pub fn is_video(&self) -> bool {
        self.handler.as_deref() == Some("vide")
    }

    pub fn is_audio(&self) -> bool {
        self.handler.as_deref() == Some("soun")
    }
}

#[derive(Default)]
struct State {
    handler: Option<String>,
    codec: Option<String>,
    width: i32,
    height: i32,
    mvhd_seconds: f64,
    mdhd_seconds: f64,
    sidx: Option<Sidx>,
}

struct BoxHeader {
    size: u64,
    kind: String,
    header_len: usize,
}

fn u32(b: &[u8], at: usize) -> u64 {
    let Some(s) = b.get(at..at + 4) else {
        return 0;
    };
    u64::from(s[0]) << 24 | u64::from(s[1]) << 16 | u64::from(s[2]) << 8 | u64::from(s[3])
}

fn u64_be(b: &[u8], at: usize) -> u64 {
    (u32(b, at) << 32) | u32(b, at.wrapping_add(4))
}

fn fourcc(b: &[u8], at: usize) -> String {
    let Some(s) = b.get(at..at + 4) else {
        return String::new();
    };
    s.iter().map(|&byte| byte as char).collect()
}

fn box_header(b: &[u8], pos: u64, end: u64) -> Option<BoxHeader> {
    let pos_usize = usize::try_from(pos).ok()?;
    if pos + 8 > b.len() as u64 {
        return None;
    }
    let mut size = u32(b, pos_usize);
    let kind = fourcc(b, pos_usize + 4);
    let mut header = 8usize;
    if size == 1 {
        if pos + 16 > b.len() as u64 {
            return None;
        }
        size = u64_be(b, pos_usize + 8);
        header = 16;
    } else if size == 0 {
        size = end - pos;
    }
    if size < header as u64 {
        return None;
    }
    Some(BoxHeader {
        size,
        kind,
        header_len: header,
    })
}

fn full_box_duration(b: &[u8], body: usize) -> f64 {
    let Some(&version) = b.get(body) else {
        return 0.0;
    };
    let (timescale, duration) = if version == 1 {
        (u32(b, body + 20), u64_be(b, body + 24))
    } else {
        (u32(b, body + 12), u32(b, body + 16))
    };
    if timescale > 0 {
        duration as f64 / timescale as f64
    } else {
        0.0
    }
}

fn parse_sidx(b: &[u8], body: usize, end: usize) -> Option<Sidx> {
    if body + 12 > end {
        return None;
    }
    let version = *b.get(body)?;
    let timescale = u32(b, body + 8);
    let mut p = body + 12;
    let first_offset = if version == 0 {
        p += 4;
        let value = u32(b, p);
        p += 4;
        value
    } else {
        p += 8;
        let value = u64_be(b, p);
        p += 8;
        value
    };
    let count = (u32(b, p) & 0xFFFF) as usize;
    p += 4;
    if (p as u64) + (count as u64) * 12 > end as u64 {
        return None;
    }
    let mut refs = Vec::with_capacity(count);
    for _ in 0..count {
        let size_word = u32(b, p);
        if size_word & 0x8000_0000 != 0 {
            return None;
        }
        refs.push(SidxRef {
            size: size_word & 0x7FFF_FFFF,
            duration: u32(b, p + 4),
        });
        p += 12;
    }
    Some(Sidx {
        timescale,
        first_offset: end as u64 + first_offset,
        refs,
    })
}

fn walk(b: &[u8], from: usize, end: usize, st: &mut State) {
    let mut pos = from as u64;
    let end_u64 = end as u64;
    while pos + 8 <= end_u64 {
        let Some(header) = box_header(b, pos, end_u64) else {
            return;
        };
        let box_end = pos + header.size;
        if box_end > end_u64 {
            return;
        }
        let body = (pos + header.header_len as u64) as usize;
        let box_end_usize = box_end as usize;
        match header.kind.as_str() {
            "moov" | "trak" | "mdia" | "minf" | "stbl" => {
                walk(b, body, box_end_usize, st);
            }
            "mvhd" => st.mvhd_seconds = full_box_duration(b, body),
            "mdhd" => {
                if st.mdhd_seconds == 0.0 {
                    st.mdhd_seconds = full_box_duration(b, body)
                }
            }
            "hdlr" => {
                if st.handler.is_none() && (body as u64) + 12 <= box_end {
                    st.handler = Some(fourcc(b, body + 8));
                }
            }
            "tkhd" => {
                if st.width == 0 && box_end >= 8 && box_end - 8 >= body as u64 {
                    st.width = (u32(b, box_end_usize - 8) >> 16) as i32;
                    st.height = (u32(b, box_end_usize - 4) >> 16) as i32;
                }
            }
            "stsd" => {
                if st.codec.is_none() && (body as u64) + 16 <= box_end && u32(b, body + 4) > 0 {
                    st.codec = Some(fourcc(b, body + 12));
                }
            }
            _ => {}
        }
        pos = box_end;
    }
}

/// 上游 `Mp4InitProbe.parse`：解析文件开头；不是 MP4 box 结构时返回 `None`。
pub fn parse(bytes: &[u8]) -> Option<Mp4InitInfo> {
    let mut st = State::default();
    let len = bytes.len() as u64;
    let mut pos = 0u64;
    let mut saw_moov = false;
    let mut need_bytes = 0u64;
    while pos + 8 <= len {
        let Some(header) = box_header(bytes, pos, len) else {
            break;
        };
        if pos == 0 && header.kind != "ftyp" && header.kind != "styp" && header.kind != "moov" {
            return None;
        }
        let end = pos + header.size;
        match header.kind.as_str() {
            "moov" => {
                saw_moov = true;
                if end > len {
                    need_bytes = end;
                    break;
                }
                walk(
                    bytes,
                    (pos + header.header_len as u64) as usize,
                    end as usize,
                    &mut st,
                );
            }
            "sidx" => {
                if end > len {
                    need_bytes = end;
                    break;
                }
                st.sidx = parse_sidx(
                    bytes,
                    (pos + header.header_len as u64) as usize,
                    end as usize,
                );
            }
            "moof" | "mdat" => break,
            _ => {}
        }
        pos = end;
    }
    if !saw_moov && need_bytes == 0 {
        return None;
    }
    let duration = st
        .sidx
        .as_ref()
        .map(Sidx::duration_seconds)
        .filter(|seconds| *seconds > 0.0)
        .or_else(|| (st.mdhd_seconds > 0.0).then_some(st.mdhd_seconds))
        .unwrap_or(st.mvhd_seconds);
    Some(Mp4InitInfo {
        handler: st.handler,
        codec: st.codec,
        width: st.width,
        height: st.height,
        duration_seconds: duration,
        sidx: st.sidx,
        need_bytes,
    })
}

/// 上游 `Mp4InitProbe.segmentRanges`：按 `sidx` 子分段边界切分字节范围；
/// 首段覆盖头部，相邻子段合并到至少 `min_piece` 字节，尾部箱并入最后一段。
pub fn segment_ranges(
    info: &Mp4InitInfo,
    total_size: u64,
    min_piece: u64,
) -> Option<Vec<(u64, u64)>> {
    let sidx = info.sidx.as_ref()?;
    if sidx.refs.is_empty() || sidx.first_offset == 0 || sidx.end_offset() > total_size {
        return None;
    }
    let mut ranges = Vec::new();
    ranges.push((0, sidx.first_offset));
    let mut start = sidx.first_offset;
    let mut piece_len = 0u64;
    for reference in &sidx.refs {
        piece_len += reference.size;
        if piece_len >= min_piece {
            ranges.push((start, piece_len));
            start += piece_len;
            piece_len = 0;
        }
    }
    piece_len += total_size - sidx.end_offset();
    if piece_len > 0 {
        ranges.push((start, piece_len));
    }
    Some(ranges)
}

/// 上游 `Mp4InitProbe.parseSidxBox`：解析从文件偏移 `at` 读出的完整 `sidx` 盒，
/// 并把 `first_offset` 换算成绝对偏移。
pub fn parse_sidx_box(box_bytes: &[u8], at: u64) -> Option<Sidx> {
    let header = box_header(box_bytes, 0, box_bytes.len() as u64)?;
    if header.kind != "sidx" || header.size > box_bytes.len() as u64 {
        return None;
    }
    parse_sidx(box_bytes, header.header_len, header.size as usize).map(|mut sidx| {
        sidx.first_offset += at;
        sidx
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashSet;
    use std::path::PathBuf;

    fn fixture(name: &str) -> Vec<u8> {
        let path: PathBuf = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("tests/fixtures/xdm/mp4probe")
            .join(name);
        std::fs::read(path).unwrap()
    }

    #[test]
    fn instagram_audio() {
        let info = parse(&fixture("ig-audio-mp4a.mp4")).unwrap();
        assert!(info.is_audio(), "hdlr soun");
        assert_eq!(info.codec.as_deref(), Some("mp4a"));
        assert!((info.duration_seconds - 69.05).abs() < 0.01);
        let sidx = info.sidx.as_ref().unwrap();
        assert_eq!(sidx.first_offset, 1276);
        assert_eq!(sidx.refs.len(), 35);
        assert_eq!(sidx.end_offset(), 555095);
        assert_eq!(info.need_bytes, 0);
    }

    #[test]
    fn facebook_av1_video() {
        let info = parse(&fixture("fb-video-av01.mp4")).unwrap();
        assert!(info.is_video(), "hdlr vide");
        assert_eq!(info.codec.as_deref(), Some("av01"));
        assert_eq!(info.width, 1080);
        assert_eq!(info.height, 1080);
        assert!((info.duration_seconds - 64.73).abs() < 0.01);
        assert_eq!(info.sidx.as_ref().unwrap().end_offset(), 8015005);
    }

    #[test]
    fn bilibili_hevc_video_version1_sidx() {
        let info = parse(&fixture("bili-video-hvc1.mp4")).unwrap();
        assert_eq!(info.codec.as_deref(), Some("hvc1"));
        assert_eq!(info.width, 853);
        assert_eq!(info.height, 480);
        assert!((info.duration_seconds - 1491.46).abs() < 0.01);
        let sidx = info.sidx.as_ref().unwrap();
        assert_eq!(sidx.first_offset, 4766);
        assert_eq!(sidx.refs.len(), 302);
        assert_eq!(sidx.end_offset(), 36690287);
    }

    #[test]
    fn truncated_sidx_reports_bytes_needed() {
        let full = fixture("bili-video-hvc1.mp4");
        let info = parse(&full[..2000]).unwrap();
        assert!(info.sidx.is_none(), "sidx cut off");
        assert_eq!(info.need_bytes, 4766);
    }

    #[test]
    fn truncated_moov_reports_bytes_needed() {
        let full = fixture("fb-video-av01.mp4");
        let info = parse(&full[..100]).unwrap();
        assert_eq!(info.need_bytes, 826);
    }

    #[test]
    fn not_mp4_is_none() {
        assert!(parse(b"<html><body>nope</body></html>").is_none(), "HTML");
        assert!(parse(&[0u8; 4]).is_none(), "too short");
    }

    #[test]
    fn segment_ranges_cover_whole_file_on_subsegment_boundaries() {
        let info = parse(&fixture("bili-video-hvc1.mp4")).unwrap();
        let total = 36690287u64;
        let ranges = segment_ranges(&info, total, 4 * 1024 * 1024).unwrap();
        assert_eq!(ranges.first().copied(), Some((0, 4766)), "head first");
        let mut expected = 0u64;
        for (offset, length) in &ranges {
            assert_eq!(expected, *offset, "contiguous");
            expected += length;
        }
        assert_eq!(expected, total, "covers the file");
        let sidx = info.sidx.as_ref().unwrap();
        let mut boundaries = HashSet::new();
        let mut at = sidx.first_offset;
        boundaries.insert(at);
        for reference in &sidx.refs {
            at += reference.size;
            boundaries.insert(at);
        }
        for (offset, _) in ranges.iter().skip(1) {
            assert!(boundaries.contains(offset), "cut at {offset} is a boundary");
        }
        for (_, length) in ranges.iter().skip(1).take(ranges.len().saturating_sub(2)) {
            assert!(*length >= 4 * 1024 * 1024, "merged up to 4 MB");
        }
    }

    #[test]
    fn segment_ranges_trailing_bytes_join_last_piece() {
        let info = parse(&fixture("ig-audio-mp4a.mp4")).unwrap();
        let ranges = segment_ranges(&info, 555095 + 100, 4 * 1024 * 1024).unwrap();
        let last = ranges.last().unwrap();
        assert_eq!(last.0 + last.1, 555195, "trailing box included");
    }

    #[test]
    fn segment_ranges_none_without_sidx_or_when_sidx_exceeds_file() {
        let full = fixture("fb-video-av01.mp4");
        let no_sidx = parse(&full[..826]).unwrap();
        assert!(segment_ranges(&no_sidx, 8015005, 4 * 1024 * 1024).is_none());
        let info = parse(&full).unwrap();
        assert!(segment_ranges(&info, 1000, 4 * 1024 * 1024).is_none());
    }

    #[test]
    fn parse_sidx_box_makes_first_offset_absolute() {
        let full = fixture("ig-audio-mp4a.mp4");
        // Find the sidx box by walking the head: ftyp + moov + sidx.
        let mut pos = 0usize;
        loop {
            let header = box_header(&full, pos as u64, full.len() as u64).unwrap();
            if header.kind == "sidx" {
                let sidx = parse_sidx_box(&full[pos..], pos as u64).unwrap();
                assert_eq!(sidx.first_offset, 1276);
                assert_eq!(sidx.refs.len(), 35);
                return;
            }
            pos += header.size as usize;
        }
    }
}
