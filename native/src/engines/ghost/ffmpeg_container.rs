//! 逐行移植自 Ghost Downloader 3 `features/ffmpeg_pack/container.py`
//! （GPL-3.0，按 AGPL-3.0-or-later 兼容方式移植，保留上游版权）。
//!
//! 负责 MP4 / fMP4 / WebM 容器索引解析、moov/sidx/cues 尾部探测与片段字节范围计算。
//! Python 的 `struct.unpack_from` 越界抛异常在这里改成 Option/Result + 显式边界检查，
//! 其余分支顺序与截断语义保持不变。

use std::collections::{HashMap, HashSet};

pub const MAX_MOOV_SIZE: usize = 16 << 20;
pub const TOP_LEVEL_MP4_BOXES: &[&[u8; 4]] = &[
    b"ftyp", b"styp", b"moov", b"moof", b"mdat", b"free", b"skip", b"wide", b"pdin", b"sidx",
    b"uuid",
];

#[derive(Clone, Debug, PartialEq)]
pub struct TrackTable {
    pub track_index: usize,
    pub handler_type: [u8; 4],
    pub timescale: u64,
    pub duration: u64,
    pub stsd_box: Vec<u8>,
    pub sample_durations: Vec<u64>,
    pub sample_cts_offsets: Option<Vec<i64>>,
    pub ctts_version: u8,
    pub sync_samples: Option<HashSet<usize>>,
    pub sample_sizes: Vec<u64>,
    pub sample_offsets: Vec<u64>,
    pub chunk_sample_ranges: Vec<(usize, usize, u32)>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct ContainerIndex {
    pub format: String,
    pub duration: f64,
    pub init_end: u64,
    pub entries: Vec<(f64, u64, u64)>,
    pub tracks: Vec<TrackTable>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct SegmentRange {
    pub patched_header: Vec<u8>,
    pub seg_start: u64,
    pub seg_end: u64,
    pub seg_start_time: f64,
    pub seg_duration: f64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Mp4Box {
    pub box_type: [u8; 4],
    pub pos: usize,
    pub size: usize,
    pub body_start: usize,
    pub end: usize,
}

fn read_u16(data: &[u8], pos: usize) -> Option<u16> {
    let bytes: [u8; 2] = data.get(pos..pos + 2)?.try_into().ok()?;
    Some(u16::from_be_bytes(bytes))
}

fn read_u32(data: &[u8], pos: usize) -> Option<u32> {
    let bytes: [u8; 4] = data.get(pos..pos + 4)?.try_into().ok()?;
    Some(u32::from_be_bytes(bytes))
}

fn read_i32(data: &[u8], pos: usize) -> Option<i32> {
    let bytes: [u8; 4] = data.get(pos..pos + 4)?.try_into().ok()?;
    Some(i32::from_be_bytes(bytes))
}

fn read_u64(data: &[u8], pos: usize) -> Option<u64> {
    let bytes: [u8; 8] = data.get(pos..pos + 8)?.try_into().ok()?;
    Some(u64::from_be_bytes(bytes))
}

fn read_i64(data: &[u8], pos: usize) -> Option<i64> {
    let bytes: [u8; 8] = data.get(pos..pos + 8)?.try_into().ok()?;
    Some(i64::from_be_bytes(bytes))
}

fn read_f32(data: &[u8], pos: usize) -> Option<f32> {
    let bytes: [u8; 4] = data.get(pos..pos + 4)?.try_into().ok()?;
    Some(f32::from_be_bytes(bytes))
}

fn read_f64(data: &[u8], pos: usize) -> Option<f64> {
    let bytes: [u8; 8] = data.get(pos..pos + 8)?.try_into().ok()?;
    Some(f64::from_be_bytes(bytes))
}

fn write_u32(data: &mut [u8], pos: usize, value: u32) {
    if let Some(target) = data.get_mut(pos..pos + 4) {
        target.copy_from_slice(&value.to_be_bytes());
    }
}

fn write_u64(data: &mut [u8], pos: usize, value: u64) {
    if let Some(target) = data.get_mut(pos..pos + 8) {
        target.copy_from_slice(&value.to_be_bytes());
    }
}

fn write_i64(data: &mut [u8], pos: usize, value: i64) {
    if let Some(target) = data.get_mut(pos..pos + 8) {
        target.copy_from_slice(&value.to_be_bytes());
    }
}

pub fn build_time_suffix(start_time: f64, end_time: f64) -> String {
    let start_sec = start_time.max(0.0) as i64;
    let end_sec = end_time.max(0.0) as i64;
    if start_sec == 0 && end_sec == 0 {
        return String::new();
    }
    fn to_min_sec(sec: i64) -> String {
        let minutes = sec / 60;
        let seconds = sec % 60;
        format!("{minutes:02}m{seconds:02}s")
    }
    format!("[{}-{}]", to_min_sec(start_sec), to_min_sec(end_sec))
}

fn first_four(data: &[u8]) -> [u8; 4] {
    let mut out = [0u8; 4];
    if data.len() >= 4 {
        out.copy_from_slice(&data[..4]);
    }
    out
}

pub fn parse_box_list(data: &[u8], start: usize, end: Option<usize>) -> Vec<Mp4Box> {
    let end = end.unwrap_or(data.len()).min(data.len());
    let mut boxes = Vec::new();
    let mut pos = start;
    while pos + 8 <= end {
        let Some(mut size) = read_u32(data, pos).map(u64::from) else {
            break;
        };
        let box_type = first_four(&data[pos + 4..pos + 8]);
        let mut header_len = 8usize;
        if size == 1 {
            if pos + 16 > end {
                break;
            }
            size = read_u64(data, pos + 8).unwrap_or(0);
            header_len = 16;
        } else if size == 0 {
            size = (end - pos) as u64;
        }
        if size < header_len as u64 || pos as u64 + size > end as u64 {
            break;
        }
        let size = size as usize;
        boxes.push(Mp4Box {
            box_type,
            pos,
            size,
            body_start: pos + header_len,
            end: pos + size,
        });
        pos += size;
    }
    boxes
}

pub fn parse_mp4_boxes(data: &[u8]) -> HashMap<[u8; 4], (usize, usize)> {
    let mut boxes = HashMap::new();
    for item in parse_box_list(data, 0, None) {
        boxes.insert(item.box_type, (item.pos, item.size));
    }
    boxes
}

pub fn build_box(box_type: &[u8; 4], payload: &[u8]) -> Vec<u8> {
    let size = (8 + payload.len()) as u32;
    let mut out = Vec::with_capacity(8 + payload.len());
    out.extend_from_slice(&size.to_be_bytes());
    out.extend_from_slice(box_type);
    out.extend_from_slice(payload);
    out
}

pub fn parse_sidx(data: &[u8], offset: usize, size: usize) -> Result<Vec<(f64, u64)>, String> {
    let mut pos = offset + 8;
    let version = *data.get(pos).ok_or_else(|| "sidx truncated".to_string())?;
    pos += 4;
    pos += 4;
    let timescale = read_u32(data, pos).ok_or_else(|| "sidx truncated".to_string())? as u64;
    pos += 4;
    if version == 0 {
        pos += 8;
    } else {
        pos += 16;
    }
    pos += 2;
    let reference_count = read_u16(data, pos).ok_or_else(|| "sidx truncated".to_string())? as usize;
    pos += 2;
    if timescale == 0 {
        return Err("sidx timescale is zero".to_string());
    }
    let mut references = Vec::with_capacity(reference_count.min(4096));
    for _ in 0..reference_count {
        let field1 = read_u32(data, pos).ok_or_else(|| "sidx truncated".to_string())?;
        let referenced_size = (field1 & 0x7FFF_FFFF) as u64;
        let subsegment_duration =
            read_u32(data, pos + 4).ok_or_else(|| "sidx truncated".to_string())?;
        if pos + 12 > offset.saturating_add(size) {
            return Err("sidx truncated".to_string());
        }
        pos += 12;
        let duration_sec = subsegment_duration as f64 / timescale as f64;
        references.push((duration_sec, referenced_size));
    }
    Ok(references)
}

pub fn build_byte_range(
    references: &[(f64, u64)],
    header_size: u64,
    start_time: f64,
    end_time: f64,
) -> (u64, u64, f64, f64) {
    let mut byte_pos = header_size;
    let mut time_sec = 0.0f64;
    let mut seg_start = header_size;
    let mut seg_end = header_size;
    let mut seg_start_time = 0.0f64;
    let mut seg_end_time = 0.0f64;
    let mut found_start = false;

    for (duration, size) in references {
        let ref_end = time_sec + *duration;
        if !found_start && ref_end > start_time {
            seg_start = byte_pos;
            seg_start_time = time_sec;
            found_start = true;
        }
        byte_pos += *size;
        if ref_end >= end_time {
            seg_end = byte_pos;
            seg_end_time = ref_end;
            break;
        }
        if found_start {
            seg_end = byte_pos;
            seg_end_time = ref_end;
        }
        time_sec = ref_end;
    }

    if seg_end <= seg_start {
        seg_end = byte_pos;
    }
    (
        seg_start,
        seg_end,
        seg_start_time,
        seg_end_time - seg_start_time,
    )
}

pub fn find_moov_range(head: &[u8], file_size: i64) -> Option<(Vec<u8>, u64, u64)> {
    if head.len() < 8 {
        return None;
    }
    if &head[..4] == b"\x1a\x45\xdf\xa3" {
        return find_webm_index_range(head, file_size);
    }
    let first_type = first_four(&head[4..8]);
    if !TOP_LEVEL_MP4_BOXES
        .iter()
        .any(|item| item.as_slice() == first_type.as_slice())
    {
        return None;
    }

    let mut ftyp_bytes: Vec<u8> = Vec::new();
    let mut moov_span: Option<(usize, usize)> = None;
    let mut sidx_span: Option<(usize, usize)> = None;
    let mut mdat_end: u64 = 0;
    let total: u64 = if file_size > 0 {
        file_size as u64
    } else {
        head.len() as u64
    };

    let mut pos = 0usize;
    while pos + 8 <= head.len() {
        let Some(mut size) = read_u32(head, pos).map(u64::from) else {
            break;
        };
        let box_type = first_four(&head[pos + 4..pos + 8]);
        let header_len: u64 = if size == 1 {
            if pos + 16 > head.len() {
                break;
            }
            size = read_u64(head, pos + 8).unwrap_or(0);
            16
        } else if size == 0 {
            total.saturating_sub(pos as u64)
        } else {
            8
        };
        if size < header_len {
            break;
        }
        let box_end = pos as u64 + size;
        if box_type == *b"ftyp" && box_end <= head.len() as u64 {
            ftyp_bytes = head[pos..box_end as usize].to_vec();
        } else if box_type == *b"moov" {
            moov_span = Some((pos, size as usize));
        } else if box_type == *b"sidx" {
            sidx_span = Some((pos, size as usize));
        } else if box_type == *b"mdat" && moov_span.is_none() {
            mdat_end = box_end;
        }
        if box_end > head.len() as u64 {
            break;
        }
        pos = box_end as usize;
    }

    if let Some((moov_pos, moov_size)) = moov_span {
        if let Some((sidx_pos, sidx_size)) = sidx_span {
            let sidx_end = sidx_pos as u64 + sidx_size as u64;
            if sidx_end <= head.len() as u64 {
                return Some((Vec::new(), 0, 0));
            }
            if sidx_end <= MAX_MOOV_SIZE as u64 && (file_size <= 0 || sidx_end <= file_size as u64)
            {
                return Some((
                    head.to_vec(),
                    head.len() as u64,
                    sidx_end - head.len() as u64,
                ));
            }
            return None;
        }
        let moov_end = moov_pos as u64 + moov_size as u64;
        if moov_end <= head.len() as u64 {
            let has_mvex = parse_box_list(head, moov_pos + 8, Some(moov_end as usize))
                .iter()
                .any(|item| item.box_type == *b"mvex");
            if has_mvex && (file_size <= 0 || (head.len() as u64) < file_size as u64) {
                let extra_len = if file_size > 0 {
                    (file_size as u64 - head.len() as u64).min(65536) as u64
                } else {
                    65536
                };
                return Some((head.to_vec(), head.len() as u64, extra_len));
            }
            return Some((Vec::new(), 0, 0));
        }
        if moov_size as u64 > MAX_MOOV_SIZE as u64 || (file_size > 0 && moov_end > file_size as u64)
        {
            return None;
        }
        if mdat_end == 0 {
            return Some((
                head.to_vec(),
                head.len() as u64,
                moov_end - head.len() as u64,
            ));
        }
        return Some((ftyp_bytes, moov_pos as u64, moov_size as u64));
    }

    if mdat_end > 0 && file_size > 0 && (file_size as u64) > mdat_end {
        let tail_len = file_size as u64 - mdat_end;
        if tail_len <= MAX_MOOV_SIZE as u64 {
            return Some((ftyp_bytes, mdat_end, tail_len));
        }
    }
    None
}

pub fn parse_container_index(data: &[u8]) -> Option<ContainerIndex> {
    if data.len() < 8 {
        return None;
    }
    if &data[..4] == b"\x1a\x45\xdf\xa3" {
        let (segment_data_offset, duration, cues) = match parse_webm_header(data) {
            Ok(value) => value,
            Err(_) => return None,
        };
        if cues.is_empty() || duration <= 0.0 {
            return None;
        }
        let mut entries = Vec::with_capacity(cues.len());
        for (index, (cue_time_ms, cue_pos)) in cues.iter().enumerate() {
            let abs_pos = segment_data_offset + *cue_pos;
            let next_pos = if index + 1 < cues.len() {
                segment_data_offset + cues[index + 1].1
            } else {
                abs_pos.max(data.len() as u64)
            };
            entries.push((
                *cue_time_ms as f64 / 1000.0,
                abs_pos,
                next_pos.saturating_sub(abs_pos),
            ));
        }
        let init_end = entries
            .first()
            .map(|entry| entry.1)
            .unwrap_or(segment_data_offset);
        return Some(ContainerIndex {
            format: "webm".to_string(),
            duration,
            init_end,
            entries,
            tracks: Vec::new(),
        });
    }

    let boxes = parse_mp4_boxes(data);
    let (moov_offset, moov_size) = *boxes.get(b"moov")?;
    if moov_size == 0 || moov_offset + moov_size > data.len() {
        return None;
    }
    if let Some((sidx_offset, sidx_size)) = boxes.get(b"sidx").copied() {
        if sidx_size > 0 && sidx_offset + sidx_size <= data.len() {
            let references = parse_sidx(data, sidx_offset, sidx_size).unwrap_or_default();
            if !references.is_empty() {
                let init_end = (sidx_offset + sidx_size) as u64;
                let mut byte_pos = init_end;
                let mut time_sec = 0.0f64;
                let mut entries = Vec::with_capacity(references.len());
                for (ref_dur, ref_size) in references {
                    entries.push((time_sec, byte_pos, ref_size));
                    time_sec += ref_dur;
                    byte_pos += ref_size;
                }
                if time_sec <= 0.0 {
                    return None;
                }
                return Some(ContainerIndex {
                    format: "fmp4".to_string(),
                    duration: time_sec,
                    init_end,
                    entries,
                    tracks: Vec::new(),
                });
            }
        }
    }

    let (duration, tracks) = parse_progressive_moov(data, moov_offset, moov_size);
    if duration <= 0.0 || tracks.is_empty() {
        return None;
    }
    let (ftyp_offset, ftyp_size) = boxes.get(b"ftyp").copied().unwrap_or((0, 0));
    let init_end = ((if ftyp_offset == 0 { ftyp_size } else { 0 }) + moov_size + 8) as u64;
    Some(ContainerIndex {
        format: "mp4".to_string(),
        duration,
        init_end,
        entries: Vec::new(),
        tracks,
    })
}

pub fn build_segment_range(
    data: &[u8],
    index: &ContainerIndex,
    start_time: f64,
    end_time: f64,
) -> Option<SegmentRange> {
    let effective_end = if end_time > 0.0 {
        end_time
    } else {
        index.duration
    };
    if start_time < 0.0 || effective_end <= start_time {
        return None;
    }
    let result = match index.format.as_str() {
        "fmp4" => build_mp4_segment_range(data, start_time, effective_end),
        "webm" => build_webm_segment_range(data, start_time, effective_end),
        "mp4" => build_progressive_segment_range(data, index, start_time, effective_end),
        _ => return None,
    };
    result.ok()
}

pub fn build_mp4_segment_range(
    header_data: &[u8],
    start_time: f64,
    end_time: f64,
) -> Result<SegmentRange, String> {
    let boxes = parse_mp4_boxes(header_data);
    let (moov_offset, moov_size) = boxes.get(b"moov").copied().unwrap_or((0, 0));
    let (sidx_offset, sidx_size) = boxes.get(b"sidx").copied().unwrap_or((0, 0));
    if sidx_size == 0 {
        return Err("sidx box not found".to_string());
    }
    let data_start = (sidx_offset + sidx_size) as u64;
    let references = parse_sidx(header_data, sidx_offset, sidx_size)?;
    let (seg_start, seg_end, seg_start_time, seg_duration) =
        build_byte_range(&references, data_start, start_time, end_time);

    let init_end = moov_offset + moov_size;
    let patched_source = header_data
        .get(..init_end)
        .ok_or_else(|| "truncated mp4 header".to_string())?;
    let moov_data = header_data
        .get(moov_offset..init_end)
        .ok_or_else(|| "truncated moov".to_string())?;
    let mut patched = patched_source.to_vec();
    let delta = init_end as i64 - seg_start as i64;
    patch_chunk_offsets(
        &mut patched,
        moov_offset,
        moov_data,
        0,
        moov_data.len(),
        delta,
    );
    patch_moov_duration(&mut patched, moov_offset, moov_data, seg_duration);
    Ok(SegmentRange {
        patched_header: patched,
        seg_start,
        seg_end,
        seg_start_time,
        seg_duration,
    })
}

pub fn build_webm_segment_range(
    header_data: &[u8],
    start_time: f64,
    end_time: f64,
) -> Result<SegmentRange, String> {
    let (segment_data_offset, _, cues) = parse_webm_header(header_data)?;
    if cues.is_empty() {
        return Err("WebM cues not found".to_string());
    }
    let start_ms = start_time * 1000.0;
    let end_ms = end_time * 1000.0;
    let last = cues[cues.len() - 1];
    let mut seg_start = segment_data_offset + last.1;
    let mut seg_end = seg_start;
    let mut seg_start_time = 0.0f64;
    let mut seg_end_time = 0.0f64;
    for (index, (cue_time, cue_pos)) in cues.iter().enumerate() {
        let abs_pos = segment_data_offset + *cue_pos;
        if (*cue_time as f64) <= start_ms {
            seg_start = abs_pos;
            seg_start_time = *cue_time as f64 / 1000.0;
        }
        if (*cue_time as f64) <= end_ms {
            let next_pos = cues
                .get(index + 1)
                .map(|(_, next_cue_pos)| segment_data_offset + *next_cue_pos);
            seg_end = next_pos.unwrap_or(abs_pos);
            let next_time = cues
                .get(index + 1)
                .map(|(next_time, _)| *next_time as f64 / 1000.0)
                .unwrap_or(*cue_time as f64 / 1000.0);
            seg_end_time = next_time;
        }
    }
    if seg_end <= seg_start {
        seg_end = header_data.len() as u64;
    }
    let header_size = seg_start.min(header_data.len() as u64) as usize;
    let seg_duration = if seg_end_time > seg_start_time {
        seg_end_time - seg_start_time
    } else {
        0.0
    };
    Ok(SegmentRange {
        patched_header: header_data[..header_size].to_vec(),
        seg_start,
        seg_end,
        seg_start_time,
        seg_duration,
    })
}

fn parse_mdhd_box(data: &[u8], body_start: usize, body_end: usize) -> (u64, u64) {
    if body_start + 4 > body_end {
        return (0, 0);
    }
    let version = data[body_start];
    if version == 0 && body_start + 20 <= body_end {
        let ts = read_u32(data, body_start + 12).unwrap_or(0) as u64;
        let dur = read_u32(data, body_start + 16).unwrap_or(0) as u64;
        return (ts, dur);
    }
    if version == 1 && body_start + 28 <= body_end {
        let ts = read_u32(data, body_start + 20).unwrap_or(0) as u64;
        let dur = read_u64(data, body_start + 24).unwrap_or(0);
        return (ts, dur);
    }
    (0, 0)
}

fn parse_hdlr_box(data: &[u8], body_start: usize, body_end: usize) -> [u8; 4] {
    if body_start + 12 <= body_end {
        first_four(&data[body_start + 8..body_start + 12])
    } else {
        [0; 4]
    }
}

#[allow(clippy::too_many_arguments)]
fn parse_stbl_box(
    data: &[u8],
    body_start: usize,
    body_end: usize,
    track_index: usize,
    handler_type: [u8; 4],
    timescale: u64,
    duration: u64,
) -> Option<TrackTable> {
    let mut stsd_box = Vec::new();
    let mut stts_entries: Vec<(u32, u32)> = Vec::new();
    let mut ctts_entries: Vec<(u32, i32)> = Vec::new();
    let mut ctts_version = 0u8;
    let mut has_ctts = false;
    let mut sync_samples: Option<HashSet<usize>> = None;
    let mut stsc_entries: Vec<(u32, u32, u32)> = Vec::new();
    let mut default_sample_size = 0u32;
    let mut sample_count = 0usize;
    let mut sample_sizes_list: Vec<u64> = Vec::new();
    let mut chunk_offsets: Vec<u64> = Vec::new();

    for item in parse_box_list(data, body_start, Some(body_end)) {
        let (box_type, box_pos, sub_start, sub_end) =
            (item.box_type, item.pos, item.body_start, item.end);
        if box_type == *b"stsd" {
            stsd_box = data[box_pos..sub_end].to_vec();
        } else if box_type == *b"stts" && sub_start + 8 <= sub_end {
            let count = read_u32(data, sub_start + 4).unwrap_or(0) as usize;
            let mut pos = sub_start + 8;
            for _ in 0..count {
                if pos + 8 > sub_end {
                    break;
                }
                let sc = read_u32(data, pos).unwrap_or(0);
                let sd = read_u32(data, pos + 4).unwrap_or(0);
                stts_entries.push((sc, sd));
                pos += 8;
            }
        } else if box_type == *b"ctts" && sub_start + 8 <= sub_end {
            has_ctts = true;
            ctts_version = data[sub_start];
            let count = read_u32(data, sub_start + 4).unwrap_or(0) as usize;
            let mut pos = sub_start + 8;
            for _ in 0..count {
                if pos + 8 > sub_end {
                    break;
                }
                let sc = read_u32(data, pos).unwrap_or(0);
                let co = if ctts_version == 1 {
                    read_i32(data, pos + 4).unwrap_or(0)
                } else {
                    read_u32(data, pos + 4).unwrap_or(0) as i32
                };
                ctts_entries.push((sc, co));
                pos += 8;
            }
        } else if box_type == *b"stss" && sub_start + 8 <= sub_end {
            let count = read_u32(data, sub_start + 4).unwrap_or(0) as usize;
            let mut pos = sub_start + 8;
            let mut set = HashSet::new();
            for _ in 0..count {
                if pos + 4 > sub_end {
                    break;
                }
                let sample = read_u32(data, pos).unwrap_or(0) as usize;
                set.insert(sample.wrapping_sub(1));
                pos += 4;
            }
            sync_samples = Some(set);
        } else if box_type == *b"stsc" && sub_start + 8 <= sub_end {
            let count = read_u32(data, sub_start + 4).unwrap_or(0) as usize;
            let mut pos = sub_start + 8;
            for _ in 0..count {
                if pos + 12 > sub_end {
                    break;
                }
                let fc = read_u32(data, pos).unwrap_or(0);
                let spc = read_u32(data, pos + 4).unwrap_or(0);
                let sdi = read_u32(data, pos + 8).unwrap_or(0);
                stsc_entries.push((fc, spc, sdi));
                pos += 12;
            }
        } else if box_type == *b"stsz" && sub_start + 12 <= sub_end {
            default_sample_size = read_u32(data, sub_start + 4).unwrap_or(0);
            sample_count = read_u32(data, sub_start + 8).unwrap_or(0) as usize;
            if default_sample_size == 0 {
                let mut pos = sub_start + 12;
                for _ in 0..sample_count {
                    if pos + 4 > sub_end {
                        break;
                    }
                    sample_sizes_list.push(read_u32(data, pos).unwrap_or(0) as u64);
                    pos += 4;
                }
            }
        } else if box_type == *b"stco" && sub_start + 8 <= sub_end {
            let count = read_u32(data, sub_start + 4).unwrap_or(0) as usize;
            let mut pos = sub_start + 8;
            for _ in 0..count {
                if pos + 4 > sub_end {
                    break;
                }
                chunk_offsets.push(read_u32(data, pos).unwrap_or(0) as u64);
                pos += 4;
            }
        } else if box_type == *b"co64" && sub_start + 8 <= sub_end {
            let count = read_u32(data, sub_start + 4).unwrap_or(0) as usize;
            let mut pos = sub_start + 8;
            for _ in 0..count {
                if pos + 8 > sub_end {
                    break;
                }
                chunk_offsets.push(read_u64(data, pos).unwrap_or(0));
                pos += 8;
            }
        }
    }

    if stsd_box.is_empty()
        || stts_entries.is_empty()
        || stsc_entries.is_empty()
        || chunk_offsets.is_empty()
        || sample_count == 0
    {
        return None;
    }

    let mut sample_sizes: Vec<u64> = if default_sample_size > 0 {
        vec![default_sample_size as u64; sample_count]
    } else {
        sample_sizes_list
    };
    if sample_sizes.len() != sample_count {
        return None;
    }

    let mut sample_durations: Vec<u64> = Vec::with_capacity(sample_count);
    for (sc, sd) in &stts_entries {
        let remaining = sample_count.saturating_sub(sample_durations.len());
        let take = (*sc as usize).min(remaining);
        sample_durations.extend(std::iter::repeat(*sd as u64).take(take));
        if sample_durations.len() >= sample_count {
            break;
        }
    }
    if sample_durations.len() < sample_count {
        let last_delta = sample_durations.last().copied().unwrap_or(0);
        sample_durations.resize(sample_count, last_delta);
    } else if sample_durations.len() > sample_count {
        sample_durations.truncate(sample_count);
    }

    let mut sample_cts_offsets: Option<Vec<i64>> = None;
    if has_ctts {
        let mut cts_list: Vec<i64> = Vec::with_capacity(sample_count);
        for (sc, co) in &ctts_entries {
            let remaining = sample_count.saturating_sub(cts_list.len());
            let take = (*sc as usize).min(remaining);
            cts_list.extend(std::iter::repeat(*co as i64).take(take));
            if cts_list.len() >= sample_count {
                break;
            }
        }
        if cts_list.len() < sample_count {
            cts_list.resize(sample_count, 0);
        } else if cts_list.len() > sample_count {
            cts_list.truncate(sample_count);
        }
        sample_cts_offsets = Some(cts_list);
    }

    let chunk_count = chunk_offsets.len();
    let mut sample_offsets = vec![0u64; sample_count];
    let mut chunk_sample_ranges: Vec<(usize, usize, u32)> = Vec::new();
    let mut sample_idx = 0usize;

    for (idx, (first_chunk, samples_per_chunk, sdi)) in stsc_entries.iter().enumerate() {
        let next_first_chunk = stsc_entries
            .get(idx + 1)
            .map(|entry| entry.0)
            .unwrap_or(chunk_count as u32 + 1);
        let start_chunk_idx = (*first_chunk).saturating_sub(1) as usize;
        let end_chunk_idx = (next_first_chunk.saturating_sub(1) as usize).min(chunk_count);
        for chunk_idx in start_chunk_idx..end_chunk_idx {
            if sample_idx >= sample_count || *samples_per_chunk == 0 {
                break;
            }
            let c_start = sample_idx;
            let c_end = sample_count.min(sample_idx + *samples_per_chunk as usize);
            let mut byte_offset = chunk_offsets[chunk_idx];
            for sample in c_start..c_end {
                sample_offsets[sample] = byte_offset;
                byte_offset += sample_sizes[sample];
            }
            chunk_sample_ranges.push((c_start, c_end, *sdi));
            sample_idx = c_end;
        }
    }

    if sample_idx == 0 {
        return None;
    }
    if sample_idx < sample_count {
        sample_count = sample_idx;
        sample_sizes.truncate(sample_count);
        sample_durations.truncate(sample_count);
        sample_offsets.truncate(sample_count);
        if let Some(cts) = sample_cts_offsets.as_mut() {
            cts.truncate(sample_count);
        }
    }

    Some(TrackTable {
        track_index,
        handler_type,
        timescale,
        duration,
        stsd_box,
        sample_durations,
        sample_cts_offsets,
        ctts_version,
        sync_samples,
        sample_sizes,
        sample_offsets,
        chunk_sample_ranges,
    })
}

fn parse_track_box(
    data: &[u8],
    start: usize,
    end: usize,
    track_index: usize,
) -> Option<TrackTable> {
    for item in parse_box_list(data, start, Some(end)) {
        if item.box_type == *b"mdia" {
            let mut timescale = 0u64;
            let mut duration = 0u64;
            let mut handler_type = [0u8; 4];
            let mut stbl_span: Option<(usize, usize)> = None;
            for sub in parse_box_list(data, item.body_start, Some(item.end)) {
                if sub.box_type == *b"mdhd" {
                    let (ts, dur) = parse_mdhd_box(data, sub.body_start, sub.end);
                    timescale = ts;
                    duration = dur;
                } else if sub.box_type == *b"hdlr" {
                    handler_type = parse_hdlr_box(data, sub.body_start, sub.end);
                } else if sub.box_type == *b"minf" {
                    for minf in parse_box_list(data, sub.body_start, Some(sub.end)) {
                        if minf.box_type == *b"stbl" {
                            stbl_span = Some((minf.body_start, minf.end));
                        }
                    }
                }
            }
            if timescale > 0 {
                if let Some((stbl_start, stbl_end)) = stbl_span {
                    return parse_stbl_box(
                        data,
                        stbl_start,
                        stbl_end,
                        track_index,
                        handler_type,
                        timescale,
                        duration,
                    );
                }
            }
        }
    }
    None
}

pub fn parse_progressive_moov(
    data: &[u8],
    moov_offset: usize,
    moov_size: usize,
) -> (f64, Vec<TrackTable>) {
    let mut movie_duration = 0.0f64;
    let mut tracks = Vec::new();
    let mut track_index = 0usize;
    let moov_end = moov_offset.saturating_add(moov_size).min(data.len());
    for item in parse_box_list(data, moov_offset + 8, Some(moov_end)) {
        if item.box_type == *b"mvhd" {
            let version = data.get(item.body_start).copied().unwrap_or(0);
            if version == 0 && item.body_start + 20 <= item.end {
                let ts = read_u32(data, item.body_start + 12).unwrap_or(0) as u64;
                let dur = read_u32(data, item.body_start + 16).unwrap_or(0) as u64;
                if ts > 0 {
                    movie_duration = dur as f64 / ts as f64;
                }
            } else if version == 1 && item.body_start + 28 <= item.end {
                let ts = read_u32(data, item.body_start + 20).unwrap_or(0) as u64;
                let dur = read_u64(data, item.body_start + 24).unwrap_or(0);
                if ts > 0 {
                    movie_duration = dur as f64 / ts as f64;
                }
            }
        } else if item.box_type == *b"trak" {
            if let Some(table) = parse_track_box(data, item.body_start, item.end, track_index) {
                tracks.push(table);
            }
            track_index += 1;
        }
    }
    if movie_duration <= 0.0 && !tracks.is_empty() {
        movie_duration = tracks
            .iter()
            .filter(|track| track.timescale > 0)
            .map(|track| track.duration as f64 / track.timescale as f64)
            .fold(0.0f64, f64::max);
    }
    (movie_duration, tracks)
}

pub fn find_track_sample_range(
    table: &TrackTable,
    start_time: f64,
    end_time: f64,
    align_to_sync: bool,
) -> (usize, usize, f64, f64) {
    let sample_count = table.sample_sizes.len();
    let timescale = table.timescale;
    let start_ticks = start_time * timescale as f64;
    let end_ticks = end_time * timescale as f64;

    let mut dts = 0.0f64;
    let mut s0 = 0usize;
    let mut s0_ticks = 0.0f64;
    let mut s1 = sample_count;
    let mut s1_ticks: f64 = table.sample_durations.iter().sum::<u64>() as f64;

    for (i, dur) in table.sample_durations.iter().enumerate() {
        let is_sync = table
            .sync_samples
            .as_ref()
            .map(|set| set.contains(&i))
            .unwrap_or(true);
        if dts <= start_ticks {
            if !align_to_sync || is_sync {
                s0 = i;
                s0_ticks = dts;
            }
        }
        if dts >= end_ticks && i > s0 {
            s1 = i;
            s1_ticks = dts;
            break;
        }
        dts += *dur as f64;
    }
    if s1 <= s0 {
        s1 = sample_count;
        s1_ticks = table.sample_durations.iter().sum::<u64>() as f64;
    }
    let actual_start = if timescale > 0 {
        s0_ticks / timescale as f64
    } else {
        0.0
    };
    let actual_end = if timescale > 0 {
        s1_ticks / timescale as f64
    } else {
        0.0
    };
    (s0, s1, actual_start, (actual_end - actual_start).max(0.0))
}

pub fn build_progressive_segment_range(
    data: &[u8],
    index: &ContainerIndex,
    start_time: f64,
    end_time: f64,
) -> Result<SegmentRange, String> {
    if index.tracks.is_empty() {
        return Err("no tracks".to_string());
    }
    let primary = index
        .tracks
        .iter()
        .find(|track| &track.handler_type == b"vide")
        .unwrap_or(&index.tracks[0]);
    let (p0, p1, seg_start_time, seg_duration) =
        find_track_sample_range(primary, start_time, end_time, true);
    let seg_end_time = seg_start_time + seg_duration;

    let mut track_slices: Vec<(TrackTable, usize, usize)> = Vec::new();
    track_slices.push((primary.clone(), p0, p1));
    for track in &index.tracks {
        if track.track_index == primary.track_index {
            continue;
        }
        let (t0, t1, _, _) = find_track_sample_range(track, seg_start_time, seg_end_time, false);
        track_slices.push((track.clone(), t0, t1));
    }

    let mut seg_start = u64::MAX;
    let mut seg_end = 0u64;
    for (track, s0, s1) in &track_slices {
        if *s1 == 0 || *s1 > track.sample_offsets.len() || *s0 >= track.sample_offsets.len() {
            return Err("track sample range out of bounds".to_string());
        }
        seg_start = seg_start.min(track.sample_offsets[*s0]);
        seg_end = seg_end.max(
            track.sample_offsets[*s1 - 1] + track.sample_sizes.get(*s1 - 1).copied().unwrap_or(0),
        );
    }
    if seg_start == u64::MAX || seg_end <= seg_start {
        return Err("empty segment range".to_string());
    }

    let boxes = parse_mp4_boxes(data);
    let (ftyp_offset, ftyp_size) = boxes.get(b"ftyp").copied().unwrap_or((0, 0));
    let ftyp_bytes = if ftyp_size > 0 {
        data.get(ftyp_offset..ftyp_offset + ftyp_size)
            .unwrap_or(&[])
            .to_vec()
    } else {
        Vec::new()
    };
    let (moov_offset, moov_size) = boxes
        .get(b"moov")
        .copied()
        .ok_or_else(|| "moov box not found".to_string())?;

    let dummy_moov =
        build_patched_moov(data, moov_offset, moov_size, &track_slices, seg_duration, 0);
    let new_mdat_data_start = (ftyp_bytes.len() + dummy_moov.len() + 8) as i64;
    let delta = new_mdat_data_start - seg_start as i64;
    let patched_moov = build_patched_moov(
        data,
        moov_offset,
        moov_size,
        &track_slices,
        seg_duration,
        delta,
    );

    let mdat_payload_size = seg_end - seg_start;
    let mdat_box_size = if 8 + mdat_payload_size <= u32::MAX as u64 {
        (8 + mdat_payload_size) as u32
    } else {
        0
    };
    let mut patched_header = Vec::with_capacity(ftyp_bytes.len() + patched_moov.len() + 8);
    patched_header.extend_from_slice(&ftyp_bytes);
    patched_header.extend_from_slice(&patched_moov);
    patched_header.extend_from_slice(&mdat_box_size.to_be_bytes());
    patched_header.extend_from_slice(b"mdat");

    Ok(SegmentRange {
        patched_header,
        seg_start,
        seg_end,
        seg_start_time,
        seg_duration,
    })
}

pub fn build_patched_moov(
    data: &[u8],
    moov_offset: usize,
    moov_size: usize,
    track_slices: &[(TrackTable, usize, usize)],
    seg_duration: f64,
    delta: i64,
) -> Vec<u8> {
    let mut movie_timescale = 1000u64;
    let mut children: Vec<Vec<u8>> = Vec::new();
    let mut track_index = 0usize;
    let moov_end = moov_offset.saturating_add(moov_size).min(data.len());
    for item in parse_box_list(data, moov_offset + 8, Some(moov_end)) {
        if item.box_type == *b"mvhd" {
            let raw = data[item.pos..item.end].to_vec();
            let (patched_mvhd, ts) =
                patch_mvhd_duration(&raw, item.body_start - item.pos, seg_duration);
            if ts > 0 {
                movie_timescale = ts;
            }
            children.push(patched_mvhd);
        } else if item.box_type == *b"trak" {
            if let Some(slice) = track_slices
                .iter()
                .find(|(table, _, _)| table.track_index == track_index)
            {
                children.push(build_patched_trak(
                    data,
                    item.body_start,
                    item.end,
                    slice,
                    seg_duration,
                    movie_timescale,
                    delta,
                ));
            }
            track_index += 1;
        } else if item.box_type != *b"mvex" {
            children.push(data[item.pos..item.end].to_vec());
        }
    }
    let mut payload = Vec::new();
    for child in children {
        payload.extend_from_slice(&child);
    }
    build_box(b"moov", &payload)
}

#[allow(clippy::too_many_arguments)]
pub fn build_patched_trak(
    data: &[u8],
    start: usize,
    end: usize,
    track_slice: &(TrackTable, usize, usize),
    seg_duration: f64,
    movie_timescale: u64,
    delta: i64,
) -> Vec<u8> {
    let mut children: Vec<Vec<u8>> = Vec::new();
    for item in parse_box_list(data, start, Some(end)) {
        if item.box_type == *b"tkhd" {
            let raw = data[item.pos..item.end].to_vec();
            children.push(patch_tkhd_duration(
                &raw,
                item.body_start - item.pos,
                seg_duration,
                movie_timescale,
            ));
        } else if item.box_type == *b"mdia" {
            children.push(build_patched_mdia(
                data,
                item.body_start,
                item.end,
                track_slice,
                seg_duration,
                delta,
            ));
        } else if item.box_type != *b"edts" {
            children.push(data[item.pos..item.end].to_vec());
        }
    }
    let mut payload = Vec::new();
    for child in children {
        payload.extend_from_slice(&child);
    }
    build_box(b"trak", &payload)
}

pub fn build_patched_mdia(
    data: &[u8],
    start: usize,
    end: usize,
    track_slice: &(TrackTable, usize, usize),
    seg_duration: f64,
    delta: i64,
) -> Vec<u8> {
    let mut children: Vec<Vec<u8>> = Vec::new();
    for item in parse_box_list(data, start, Some(end)) {
        if item.box_type == *b"mdhd" {
            let raw = data[item.pos..item.end].to_vec();
            children.push(patch_mdhd_duration_box(
                &raw,
                item.body_start - item.pos,
                seg_duration,
            ));
        } else if item.box_type == *b"minf" {
            children.push(build_patched_minf(
                data,
                item.body_start,
                item.end,
                track_slice,
                delta,
            ));
        } else {
            children.push(data[item.pos..item.end].to_vec());
        }
    }
    let mut payload = Vec::new();
    for child in children {
        payload.extend_from_slice(&child);
    }
    build_box(b"mdia", &payload)
}

pub fn build_patched_minf(
    data: &[u8],
    start: usize,
    end: usize,
    track_slice: &(TrackTable, usize, usize),
    delta: i64,
) -> Vec<u8> {
    let (table, s0, s1) = track_slice;
    let mut children: Vec<Vec<u8>> = Vec::new();
    for item in parse_box_list(data, start, Some(end)) {
        if item.box_type == *b"stbl" {
            children.push(build_patched_stbl(table, *s0, *s1, delta));
        } else {
            children.push(data[item.pos..item.end].to_vec());
        }
    }
    let mut payload = Vec::new();
    for child in children {
        payload.extend_from_slice(&child);
    }
    build_box(b"minf", &payload)
}

pub fn to_run_length_entries<T: Copy + PartialEq>(values: &[T]) -> Vec<(u32, T)> {
    if values.is_empty() {
        return Vec::new();
    }
    let mut entries = Vec::new();
    let mut prev = values[0];
    let mut count = 1u32;
    for value in &values[1..] {
        if *value == prev {
            count += 1;
        } else {
            entries.push((count, prev));
            prev = *value;
            count = 1;
        }
    }
    entries.push((count, prev));
    entries
}

pub fn build_patched_stbl(table: &TrackTable, s0: usize, s1: usize, delta: i64) -> Vec<u8> {
    let mut children: Vec<Vec<u8>> = vec![table.stsd_box.clone()];

    let stts_runs = to_run_length_entries(&table.sample_durations[s0..s1]);
    let mut stts_payload = Vec::with_capacity(8 + stts_runs.len() * 8);
    stts_payload.extend_from_slice(&0u32.to_be_bytes());
    stts_payload.extend_from_slice(&(stts_runs.len() as u32).to_be_bytes());
    for (sc, sd) in stts_runs {
        stts_payload.extend_from_slice(&sc.to_be_bytes());
        stts_payload.extend_from_slice(&(sd as u32).to_be_bytes());
    }
    children.push(build_box(b"stts", &stts_payload));

    if let Some(ctts_offsets) = table.sample_cts_offsets.as_ref() {
        let ctts_runs = to_run_length_entries(&ctts_offsets[s0..s1]);
        let ctts_header = (table.ctts_version as u32) << 24;
        let mut ctts_payload = Vec::with_capacity(8 + ctts_runs.len() * 8);
        ctts_payload.extend_from_slice(&ctts_header.to_be_bytes());
        ctts_payload.extend_from_slice(&(ctts_runs.len() as u32).to_be_bytes());
        for (sc, co) in ctts_runs {
            ctts_payload.extend_from_slice(&sc.to_be_bytes());
            if table.ctts_version == 1 {
                ctts_payload.extend_from_slice(&(co as i32).to_be_bytes());
            } else {
                ctts_payload.extend_from_slice(&(co as u32).to_be_bytes());
            }
        }
        children.push(build_box(b"ctts", &ctts_payload));
    }

    if let Some(sync_samples) = table.sync_samples.as_ref() {
        let mut sliced_sync: Vec<u32> = sync_samples
            .iter()
            .filter(|sample| **sample >= s0 && **sample < s1)
            .map(|sample| (*sample - s0 + 1) as u32)
            .collect();
        sliced_sync.sort_unstable();
        if sliced_sync.is_empty() || sliced_sync[0] != 1 {
            sliced_sync.insert(0, 1);
        }
        let mut stss_payload = Vec::with_capacity(8 + sliced_sync.len() * 4);
        stss_payload.extend_from_slice(&0u32.to_be_bytes());
        stss_payload.extend_from_slice(&(sliced_sync.len() as u32).to_be_bytes());
        for sample in sliced_sync {
            stss_payload.extend_from_slice(&sample.to_be_bytes());
        }
        children.push(build_box(b"stss", &stss_payload));
    }

    let mut sliced_chunks: Vec<(u32, u32, u64)> = Vec::new();
    for (c_start, c_end, sdi) in &table.chunk_sample_ranges {
        if *c_end <= s0 {
            continue;
        }
        if *c_start >= s1 {
            break;
        }
        let sub_start = (*c_start).max(s0);
        let sub_end = (*c_end).min(s1);
        let raw_offset = table.sample_offsets[sub_start] as i64 + delta;
        let chunk_offset = raw_offset.max(0) as u64;
        sliced_chunks.push(((sub_end - sub_start) as u32, *sdi, chunk_offset));
    }

    let mut stsc_entries: Vec<(u32, u32, u32)> = Vec::new();
    for (idx, (spc, sdi, _)) in sliced_chunks.iter().enumerate() {
        let changed = stsc_entries
            .last()
            .map(|entry| entry.1 != *spc || entry.2 != *sdi)
            .unwrap_or(true);
        if changed {
            stsc_entries.push((idx as u32 + 1, *spc, *sdi));
        }
    }
    let mut stsc_payload = Vec::with_capacity(8 + stsc_entries.len() * 12);
    stsc_payload.extend_from_slice(&0u32.to_be_bytes());
    stsc_payload.extend_from_slice(&(stsc_entries.len() as u32).to_be_bytes());
    for (fc, spc, sdi) in stsc_entries {
        stsc_payload.extend_from_slice(&fc.to_be_bytes());
        stsc_payload.extend_from_slice(&spc.to_be_bytes());
        stsc_payload.extend_from_slice(&sdi.to_be_bytes());
    }
    children.push(build_box(b"stsc", &stsc_payload));

    let sliced_sizes = &table.sample_sizes[s0..s1];
    let mut stsz_payload = Vec::with_capacity(12 + sliced_sizes.len() * 4);
    stsz_payload.extend_from_slice(&0u32.to_be_bytes());
    stsz_payload.extend_from_slice(&0u32.to_be_bytes());
    stsz_payload.extend_from_slice(&(sliced_sizes.len() as u32).to_be_bytes());
    for size in sliced_sizes {
        stsz_payload.extend_from_slice(&(*size as u32).to_be_bytes());
    }
    children.push(build_box(b"stsz", &stsz_payload));

    let use_co64 = sliced_chunks
        .iter()
        .any(|(_, _, offset)| *offset > 0xFFFF_FFFF);
    if use_co64 {
        let mut co64_payload = Vec::with_capacity(8 + sliced_chunks.len() * 8);
        co64_payload.extend_from_slice(&0u32.to_be_bytes());
        co64_payload.extend_from_slice(&(sliced_chunks.len() as u32).to_be_bytes());
        for (_, _, offset) in &sliced_chunks {
            co64_payload.extend_from_slice(&offset.to_be_bytes());
        }
        children.push(build_box(b"co64", &co64_payload));
    } else {
        let mut stco_payload = Vec::with_capacity(8 + sliced_chunks.len() * 4);
        stco_payload.extend_from_slice(&0u32.to_be_bytes());
        stco_payload.extend_from_slice(&(sliced_chunks.len() as u32).to_be_bytes());
        for (_, _, offset) in &sliced_chunks {
            stco_payload.extend_from_slice(&(*offset as u32).to_be_bytes());
        }
        children.push(build_box(b"stco", &stco_payload));
    }

    let mut payload = Vec::new();
    for child in children {
        payload.extend_from_slice(&child);
    }
    build_box(b"stbl", &payload)
}

pub fn patch_mvhd_duration(raw_box: &[u8], body_start: usize, seg_duration: f64) -> (Vec<u8>, u64) {
    let mut patched = raw_box.to_vec();
    let Some(&version) = patched.get(body_start) else {
        return (patched, 0);
    };
    if version == 0 && body_start + 20 <= patched.len() {
        let ts = read_u32(&patched, body_start + 12).unwrap_or(0) as u64;
        let new_dur = (seg_duration * ts as f64) as u32;
        write_u32(&mut patched, body_start + 16, new_dur);
        return (patched, ts);
    }
    if version == 1 && body_start + 28 <= patched.len() {
        let ts = read_u32(&patched, body_start + 20).unwrap_or(0) as u64;
        let new_dur = (seg_duration * ts as f64) as u64;
        write_u64(&mut patched, body_start + 24, new_dur);
        return (patched, ts);
    }
    (patched, 0)
}

pub fn patch_tkhd_duration(
    raw_box: &[u8],
    body_start: usize,
    seg_duration: f64,
    movie_timescale: u64,
) -> Vec<u8> {
    let mut patched = raw_box.to_vec();
    let Some(&version) = patched.get(body_start) else {
        return patched;
    };
    let new_dur = (seg_duration * movie_timescale as f64) as u64;
    if version == 0 && body_start + 24 <= patched.len() {
        write_u32(&mut patched, body_start + 20, new_dur as u32);
    } else if version == 1 && body_start + 36 <= patched.len() {
        write_u64(&mut patched, body_start + 28, new_dur);
    }
    patched
}

pub fn patch_mdhd_duration_box(raw_box: &[u8], body_start: usize, seg_duration: f64) -> Vec<u8> {
    let mut patched = raw_box.to_vec();
    let Some(&version) = patched.get(body_start) else {
        return patched;
    };
    if version == 0 && body_start + 20 <= patched.len() {
        let ts = read_u32(&patched, body_start + 12).unwrap_or(0) as u64;
        let new_dur = (seg_duration * ts as f64) as u32;
        write_u32(&mut patched, body_start + 16, new_dur);
    } else if version == 1 && body_start + 28 <= patched.len() {
        let ts = read_u32(&patched, body_start + 20).unwrap_or(0) as u64;
        let new_dur = (seg_duration * ts as f64) as u64;
        write_u64(&mut patched, body_start + 24, new_dur);
    }
    patched
}

pub fn patch_moov_duration(
    header: &mut [u8],
    moov_offset: usize,
    moov_data: &[u8],
    seg_duration: f64,
) {
    let mut movie_timescale = 0u64;
    let mut pos = 8usize;
    let end = moov_data.len();
    while pos + 8 <= end {
        let Some(size) = read_u32(moov_data, pos).map(|value| value as usize) else {
            break;
        };
        let box_type = first_four(&moov_data[pos + 4..pos + 8]);
        if size < 8 || pos + size > end {
            break;
        }
        if box_type == *b"mvhd" {
            let version = moov_data[pos + 8];
            movie_timescale =
                read_u32(moov_data, pos + if version == 0 { 20 } else { 28 }).unwrap_or(0) as u64;
            let new_dur = (seg_duration * movie_timescale as f64) as u64 + movie_timescale;
            if version == 0 {
                write_u32(header, moov_offset + pos + 24, new_dur as u32);
            } else {
                write_i64(header, moov_offset + pos + 32, new_dur as i64);
            }
            break;
        }
        pos += size;
    }

    if movie_timescale == 0 {
        return;
    }
    pos = 8;
    while pos + 8 <= end {
        let Some(size) = read_u32(moov_data, pos).map(|value| value as usize) else {
            break;
        };
        let box_type = first_four(&moov_data[pos + 4..pos + 8]);
        if size < 8 || pos + size > end {
            break;
        }
        if box_type == *b"trak" {
            patch_track_duration(
                header,
                moov_offset,
                moov_data,
                pos + 8,
                pos + size,
                seg_duration,
                movie_timescale,
            );
        }
        pos += size;
    }
}

fn patch_track_duration(
    header: &mut [u8],
    moov_offset: usize,
    data: &[u8],
    start: usize,
    end: usize,
    seg_duration: f64,
    movie_timescale: u64,
) {
    let mut pos = start;
    while pos + 8 <= end {
        let Some(size) = read_u32(data, pos).map(|value| value as usize) else {
            break;
        };
        let box_type = first_four(&data[pos + 4..pos + 8]);
        if size < 8 || pos + size > end {
            break;
        }
        if box_type == *b"tkhd" {
            let version = data[pos + 8];
            let new_dur = (seg_duration * movie_timescale as f64) as u64 + movie_timescale;
            if version == 0 {
                write_u32(header, moov_offset + pos + 28, new_dur as u32);
            } else {
                write_i64(header, moov_offset + pos + 36, new_dur as i64);
            }
        } else if box_type == *b"mdia" {
            patch_mdhd_duration(header, moov_offset, data, pos + 8, pos + size, seg_duration);
        }
        pos += size;
    }
}

fn patch_mdhd_duration(
    header: &mut [u8],
    moov_offset: usize,
    data: &[u8],
    start: usize,
    end: usize,
    seg_duration: f64,
) {
    let mut pos = start;
    while pos + 8 <= end {
        let Some(size) = read_u32(data, pos).map(|value| value as usize) else {
            break;
        };
        let box_type = first_four(&data[pos + 4..pos + 8]);
        if size < 8 || pos + size > end {
            break;
        }
        if box_type == *b"mdhd" {
            let version = data[pos + 8];
            if version == 0 {
                let timescale = read_u32(data, pos + 20).unwrap_or(0) as u64;
                let new_dur = (seg_duration * timescale as f64) as u64 + timescale;
                write_u32(header, moov_offset + pos + 24, new_dur as u32);
            } else {
                let timescale = read_u32(data, pos + 28).unwrap_or(0) as u64;
                let new_dur = (seg_duration * timescale as f64) as u64 + timescale;
                write_i64(header, moov_offset + pos + 32, new_dur as i64);
            }
            break;
        }
        pos += size;
    }
}

pub fn patch_chunk_offsets(
    header: &mut [u8],
    base_offset: usize,
    data: &[u8],
    start: usize,
    end: usize,
    delta: i64,
) {
    let container_boxes: [&[u8; 4]; 5] = [b"moov", b"trak", b"mdia", b"minf", b"stbl"];
    let mut pos = start;
    while pos + 8 <= end {
        let Some(size) = read_u32(data, pos).map(|value| value as usize) else {
            break;
        };
        let box_type = first_four(&data[pos + 4..pos + 8]);
        if size < 8 || pos + size > end {
            break;
        }
        if container_boxes
            .iter()
            .any(|item| item.as_slice() == box_type.as_slice())
        {
            patch_chunk_offsets(header, base_offset, data, pos + 8, pos + size, delta);
        } else if box_type == *b"stco" {
            patch_offset_entries(header, base_offset + pos, data, pos, size, delta, 4);
        } else if box_type == *b"co64" {
            patch_offset_entries(header, base_offset + pos, data, pos, size, delta, 8);
        }
        pos += size;
    }
}

pub fn patch_offset_entries(
    header: &mut [u8],
    abs_offset: usize,
    data: &[u8],
    pos: usize,
    size: usize,
    delta: i64,
    entry_size: usize,
) {
    let box_header_size = 12usize;
    let entry_count = read_u32(data, pos + box_header_size).unwrap_or(0) as usize;
    let entries_start = pos + box_header_size + 4;
    for index in 0..entry_count {
        let off = entries_start + index * entry_size;
        if off + entry_size > pos + size {
            break;
        }
        let write_off = abs_offset + (off - pos);
        if entry_size == 4 {
            let value = read_u32(data, off).unwrap_or(0) as i64;
            let new_value = (value.wrapping_add(delta)) & 0xFFFF_FFFF;
            write_u32(header, write_off, new_value as u32);
        } else {
            let value = read_i64(data, off).unwrap_or(0);
            let new_value = value.wrapping_add(delta);
            write_i64(header, write_off, new_value);
        }
    }
}

pub fn parse_ebml_var_int(data: &[u8], pos: usize) -> Result<(u64, usize), String> {
    let first = *data
        .get(pos)
        .ok_or_else(|| "unexpected end of EBML data".to_string())?;
    if first == 0 {
        return Err("invalid EBML varint".to_string());
    }
    let mut length = 1usize;
    let mut mask = 0x80u8;
    while length <= 8 && (first & mask) == 0 {
        length += 1;
        mask >>= 1;
    }
    let mut value = (first & (mask.wrapping_sub(1))) as u64;
    for i in 1..length {
        let byte = *data
            .get(pos + i)
            .ok_or_else(|| "unexpected end of EBML data".to_string())?;
        value = (value << 8) | byte as u64;
    }
    Ok((value, pos + length))
}

pub fn parse_ebml_element_id(data: &[u8], pos: usize) -> Result<(u64, usize), String> {
    let first = *data
        .get(pos)
        .ok_or_else(|| "unexpected end of EBML data".to_string())?;
    if first == 0 {
        return Err("invalid EBML element ID".to_string());
    }
    let mut length = 1usize;
    let mut mask = 0x80u8;
    while length <= 4 && (first & mask) == 0 {
        length += 1;
        mask >>= 1;
    }
    let mut value = 0u64;
    for i in 0..length {
        let byte = *data
            .get(pos + i)
            .ok_or_else(|| "unexpected end of EBML data".to_string())?;
        value = (value << 8) | byte as u64;
    }
    Ok((value, pos + length))
}

pub fn parse_ebml_uint(data: &[u8], pos: usize, size: usize) -> u64 {
    let mut value = 0u64;
    for i in 0..size {
        let byte = data.get(pos + i).copied().unwrap_or(0);
        value = (value << 8) | byte as u64;
    }
    value
}

pub fn parse_ebml_float(data: &[u8], pos: usize, size: usize) -> f64 {
    if size == 4 {
        return read_f32(data, pos).unwrap_or(0.0) as f64;
    }
    if size == 8 {
        return read_f64(data, pos).unwrap_or(0.0);
    }
    0.0
}

pub const EBML_ID_SEGMENT: u64 = 0x18538067;
pub const EBML_ID_INFO: u64 = 0x1549A966;
pub const EBML_ID_TIMESTAMP_SCALE: u64 = 0x2AD7B1;
pub const EBML_ID_DURATION: u64 = 0x4489;
pub const EBML_ID_CUES: u64 = 0x1C53BB6B;
pub const EBML_ID_CLUSTER: u64 = 0x1F43B675;
pub const EBML_ID_CUE_POINT: u64 = 0xBB;
pub const EBML_ID_CUE_TIME: u64 = 0xB3;
pub const EBML_ID_CUE_TRACK_POSITIONS: u64 = 0xB7;
pub const EBML_ID_CUE_CLUSTER_POSITION: u64 = 0xF1;

pub fn is_ebml_master_id(elem_id: u64) -> bool {
    matches!(
        elem_id,
        EBML_ID_SEGMENT | EBML_ID_CUES | EBML_ID_CUE_POINT | EBML_ID_CUE_TRACK_POSITIONS
    )
}

pub fn find_webm_index_range(head: &[u8], file_size: i64) -> Option<(Vec<u8>, u64, u64)> {
    let parse_prefix = || -> Result<usize, String> {
        let (_, mut pos) = parse_ebml_element_id(head, 0)?;
        let (ebml_size, next) = parse_ebml_var_int(head, pos)?;
        pos = next + ebml_size as usize;
        let (seg_id, next) = parse_ebml_element_id(head, pos)?;
        if seg_id != EBML_ID_SEGMENT {
            return Err("segment not found".to_string());
        }
        let (_, next) = parse_ebml_var_int(head, next)?;
        Ok(next)
    };
    let mut pos = match parse_prefix() {
        Ok(value) => value,
        Err(_) => return None,
    };

    while pos < head.len() {
        let parsed = (|| -> Result<(u64, u64, usize), String> {
            let (elem_id, next_pos) = parse_ebml_element_id(head, pos)?;
            let (elem_size, next_pos) = parse_ebml_var_int(head, next_pos)?;
            Ok((elem_id, elem_size, next_pos))
        })();
        let (elem_id, elem_size, next_pos) = match parsed {
            Ok(value) => value,
            Err(_) => {
                if file_size <= 0 || head.len() < file_size as usize {
                    let extra_len = if file_size > 0 {
                        (file_size as usize - head.len()).min(65536) as u64
                    } else {
                        65536
                    };
                    return Some((head.to_vec(), head.len() as u64, extra_len));
                }
                return None;
            }
        };
        let elem_end = next_pos as u64 + elem_size;
        if elem_id == EBML_ID_CUES {
            if elem_end <= head.len() as u64 {
                return Some((Vec::new(), 0, 0));
            }
            if elem_end <= MAX_MOOV_SIZE as u64 && (file_size <= 0 || elem_end <= file_size as u64)
            {
                return Some((
                    head.to_vec(),
                    head.len() as u64,
                    elem_end - head.len() as u64,
                ));
            }
            return None;
        }
        if elem_id == EBML_ID_CLUSTER {
            return None;
        }
        if elem_end > head.len() as u64 {
            if elem_end <= MAX_MOOV_SIZE as u64 && (file_size <= 0 || elem_end <= file_size as u64)
            {
                return Some((
                    head.to_vec(),
                    head.len() as u64,
                    elem_end - head.len() as u64,
                ));
            }
            return None;
        }
        pos = elem_end as usize;
    }
    None
}

pub fn parse_webm_info_duration(data: &[u8], start: usize, end: usize) -> f64 {
    let mut timestamp_scale = 1_000_000u64;
    let mut raw_duration = 0.0f64;
    let mut pos = start;
    while pos < end {
        let parsed = (|| -> Result<(u64, u64, usize), String> {
            let (elem_id, next_pos) = parse_ebml_element_id(data, pos)?;
            let (elem_size, next_pos) = parse_ebml_var_int(data, next_pos)?;
            Ok((elem_id, elem_size, next_pos))
        })();
        let (elem_id, elem_size, next_pos) = match parsed {
            Ok(value) => value,
            Err(_) => break,
        };
        if next_pos as u64 + elem_size > end as u64 {
            break;
        }
        let next_usize = next_pos + elem_size as usize;
        if elem_id == EBML_ID_TIMESTAMP_SCALE {
            let value = parse_ebml_uint(data, next_pos, elem_size as usize);
            timestamp_scale = if value > 0 { value } else { 1_000_000 };
        } else if elem_id == EBML_ID_DURATION {
            raw_duration = parse_ebml_float(data, next_pos, elem_size as usize);
        }
        pos = next_usize;
    }
    if raw_duration > 0.0 {
        raw_duration * timestamp_scale as f64 / 1_000_000_000.0
    } else {
        0.0
    }
}

pub fn parse_webm_header(data: &[u8]) -> Result<(u64, f64, Vec<(u64, u64)>), String> {
    let mut pos = 0usize;
    let (_, next) = parse_ebml_element_id(data, pos)?;
    pos = next;
    let (elem_size, next) = parse_ebml_var_int(data, pos)?;
    pos = next + elem_size as usize;
    let (elem_id, next) = parse_ebml_element_id(data, pos)?;
    if elem_id != EBML_ID_SEGMENT {
        return Err("expected Segment element".to_string());
    }
    let (_, next) = parse_ebml_var_int(data, next)?;
    let segment_data_offset = next as u64;

    let mut duration = 0.0f64;
    let mut cues: Vec<(u64, u64)> = Vec::new();
    let limit = data.len();
    while pos < limit {
        let parsed = (|| -> Result<(u64, u64, usize), String> {
            let (elem_id, next_pos) = parse_ebml_element_id(data, pos)?;
            let (elem_size, next_pos) = parse_ebml_var_int(data, next_pos)?;
            Ok((elem_id, elem_size, next_pos))
        })();
        let (elem_id, elem_size, next_pos) = match parsed {
            Ok(value) => value,
            Err(_) => break,
        };
        if elem_id == EBML_ID_INFO {
            if next_pos as u64 + elem_size > data.len() as u64 {
                return Err("truncated WebM Info element".to_string());
            }
            let info_end = next_pos + elem_size as usize;
            duration = parse_webm_info_duration(data, next_pos, info_end);
            pos = info_end;
        } else if elem_id == EBML_ID_CUES {
            if next_pos as u64 + elem_size > data.len() as u64 {
                return Err("truncated WebM Cues element".to_string());
            }
            cues = parse_cues_element(data, next_pos, next_pos + elem_size as usize)?;
            break;
        } else if elem_id == EBML_ID_CLUSTER {
            break;
        } else if is_ebml_master_id(elem_id) {
            pos = next_pos;
        } else {
            pos = next_pos.saturating_add(elem_size as usize);
        }
    }
    if duration <= 0.0 && !cues.is_empty() {
        duration = cues[cues.len() - 1].0 as f64 / 1000.0;
    }
    Ok((segment_data_offset, duration, cues))
}

pub fn parse_webm_cues(data: &[u8]) -> Result<(u64, Vec<(u64, u64)>), String> {
    let (segment_data_offset, _, cues) = parse_webm_header(data)?;
    Ok((segment_data_offset, cues))
}

pub fn parse_cues_element(
    data: &[u8],
    start: usize,
    end: usize,
) -> Result<Vec<(u64, u64)>, String> {
    let mut cues = Vec::new();
    let mut pos = start;
    while pos < end {
        let (elem_id, next_pos) = parse_ebml_element_id(data, pos)?;
        let (elem_size, next_pos) = parse_ebml_var_int(data, next_pos)?;
        if next_pos as u64 + elem_size > end as u64 {
            return Err("truncated WebM CuePoint element".to_string());
        }
        let next_end = next_pos + elem_size as usize;
        if elem_id == EBML_ID_CUE_POINT {
            let (cue_time, cue_pos) = parse_cue_point(data, next_pos, next_end);
            if cue_time >= 0 && cue_pos >= 0 {
                cues.push((cue_time as u64, cue_pos as u64));
            }
        }
        pos = next_end;
    }
    Ok(cues)
}

pub fn parse_cue_point(data: &[u8], start: usize, end: usize) -> (i64, i64) {
    let mut cue_time = -1i64;
    let mut cluster_pos = -1i64;
    let mut pos = start;
    while pos < end {
        let parsed = (|| -> Result<(u64, u64, usize), String> {
            let (elem_id, next_pos) = parse_ebml_element_id(data, pos)?;
            let (elem_size, next_pos) = parse_ebml_var_int(data, next_pos)?;
            Ok((elem_id, elem_size, next_pos))
        })();
        let (elem_id, elem_size, next_pos) = match parsed {
            Ok(value) => value,
            Err(_) => break,
        };
        if elem_id == EBML_ID_CUE_TIME {
            cue_time = parse_ebml_uint(data, next_pos, elem_size as usize) as i64;
        } else if elem_id == EBML_ID_CUE_TRACK_POSITIONS {
            cluster_pos = parse_cue_track_positions(
                data,
                next_pos,
                next_pos.saturating_add(elem_size as usize),
            );
        }
        pos = next_pos.saturating_add(elem_size as usize);
    }
    (cue_time, cluster_pos)
}

pub fn parse_cue_track_positions(data: &[u8], start: usize, end: usize) -> i64 {
    let mut pos = start;
    while pos < end {
        let parsed = (|| -> Result<(u64, u64, usize), String> {
            let (elem_id, next_pos) = parse_ebml_element_id(data, pos)?;
            let (elem_size, next_pos) = parse_ebml_var_int(data, next_pos)?;
            Ok((elem_id, elem_size, next_pos))
        })();
        let (elem_id, elem_size, next_pos) = match parsed {
            Ok(value) => value,
            Err(_) => break,
        };
        if elem_id == EBML_ID_CUE_CLUSTER_POSITION {
            return parse_ebml_uint(data, next_pos, elem_size as usize) as i64;
        }
        pos = next_pos.saturating_add(elem_size as usize);
    }
    -1
}

#[cfg(test)]
#[path = "ffmpeg_container_tests.rs"]
mod tests;
