//! 逐行移植自 XDM `media/preview/Mp4KeyframeLocator.kt`：
//! 不下载整份文件，在 MP4 中定位几帧关键帧（预览用）。
//! - 顶层盒遍历找到 `moov`（faststart 在前，否则在 `mdat` 之后），fragmented 文件再找其后的 `sidx`；
//! - 渐进式文件解析视频 sample table，给出每个关键帧的偏移与大小；
//! - fragmented 文件由 `sidx` 给出各分片起点，再由分片 `moof` 给出首个采样（关键帧）位置。
//! 不做任何解码；返回 WebCodecs 需要的 codec 字符串与解码器配置。
//!
//! 上游：XDM https://github.com/subhra74/xdm
//! Copyright 2026 Subhra Das Gupta
//! SPDX-License-Identifier: GPL-3.0-or-later WITH AdditionRef-XDM-Android-Official-Store-Builds
//! 本项目按 AGPL-3.0-or-later 兼容方式并入，保留上游版权与许可声明。

use std::collections::BTreeSet;

use super::{codec_strings, mp4_init_probe::Sidx};

/// 上游 `Mp4KeyframeLocator.Keyframe`。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Keyframe {
    pub offset: i64,
    pub size: i32,
    pub time_us: i64,
}

/// 上游 `Mp4KeyframeLocator.Plan`。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Plan {
    /// WebCodecs codec 字符串，例如 `avc1.64001f`。
    pub codec: String,
    /// `avcC`/`hvcC`/`av1C` 盒体（WebCodecs 的 `description`）；VP9 不需要时为 None。
    pub description: Option<Vec<u8>>,
    pub width: i32,
    pub height: i32,
    pub duration_us: i64,
    pub keyframes: Vec<Keyframe>,
}

/// 上游 `Mp4KeyframeLocator.VideoTrack`。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct VideoTrack {
    pub codec: String,
    pub description: Option<Vec<u8>>,
    pub width: i32,
    pub height: i32,
    pub timescale: i64,
    pub track_id: i64,
    /// 采样位于 `moof`（`moov` 中有 `mvex`），不在 `stbl` 表中。
    pub fragmented: bool,
    /// `trex` 默认采样大小，供自身未给出大小的分片使用。
    pub default_sample_size: i64,
    stbl_start: usize,
    stbl_end: usize,
}

/// 上游 `Mp4KeyframeLocator.Fragment`。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Fragment {
    pub offset: i64,
    pub size: i64,
    pub time_us: i64,
}

/// 上游 `Mp4KeyframeLocator.Walk`。
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Walk {
    /// 目标盒从 `offset` 开始，总长 `size` 字节（含盒头）。
    Found { offset: i64, size: i64 },
    /// 缓冲区先结束；下一个盒头位于 `offset`。
    Next { offset: i64 },
    /// 不是可预览的文件（非 MP4，或目标盒不存在）。
    Unsupported { reason: String },
}

/// 上游 `Mp4KeyframeLocator.walk`：在从文件偏移 `at` 读出、以盒头开始的 `bytes` 中
/// 遍历顶层盒，查找 `target`。
pub fn walk(bytes: &[u8], at: i64, target: &str) -> Walk {
    let mut p = 0usize;
    while p + 8 <= bytes.len() {
        let mut size = read_u32(bytes, p).unwrap_or(0) as i64;
        let kind = fourcc(bytes, p + 4).unwrap_or_default();
        if at == 0 && p == 0 && kind != "ftyp" {
            return Walk::Unsupported {
                reason: format!("not an MP4 file (starts with '{}')", kind),
            };
        }
        if size == 1 {
            if p + 16 > bytes.len() {
                return Walk::Next {
                    offset: at + p as i64,
                };
            }
            size = read_u64(bytes, p + 8).unwrap_or(0) as i64;
        } else if size == 0 {
            // 延伸到文件末尾，后面没有别的盒。
            return Walk::Unsupported {
                reason: if kind == target {
                    format!("{} without a size", target)
                } else {
                    format!("no {}", target)
                },
            };
        }
        if size < 8 {
            return Walk::Unsupported {
                reason: format!("bad box size {} for '{}'", size, kind),
            };
        }
        if kind == target {
            return Walk::Found {
                offset: at + p as i64,
                size,
            };
        }
        if kind == "moof" {
            return Walk::Unsupported {
                reason: if target == "sidx" {
                    "fragmented MP4 without a sidx".to_string()
                } else {
                    format!("no {} before the fragments", target)
                },
            };
        }
        let next = p as i64 + size;
        if next > bytes.len() as i64 {
            return Walk::Next { offset: at + next };
        }
        p = next as usize;
    }
    Walk::Next {
        offset: at + p as i64,
    }
}

/// 上游 `Mp4KeyframeLocator.videoTrack`：`moov`（含盒头）的首条视频轨；
/// 没有视频轨、加密或编码无 WebCodecs 映射时为 None。
pub fn video_track(moov: &[u8]) -> Option<VideoTrack> {
    if moov.len() < 8 || fourcc(moov, 4)? != "moov" {
        return None;
    }
    let mut track: Option<VideoTrack> = None;
    let mut mvex: Option<(usize, usize)> = None;
    for_each_box(moov, 8, moov.len(), |kind, s, e| {
        match kind {
            "mvex" => mvex = Some((s, e)),
            "trak" => {
                if track.is_none() {
                    track = video_trak(moov, s, e);
                }
            }
            _ => {}
        }
        Some(())
    })?;
    let mut found = track?;
    let Some((mvex_start, mvex_end)) = mvex else {
        return Some(found);
    };
    let mut default_size = 0i64;
    let track_id = found.track_id;
    for_each_box(moov, mvex_start, mvex_end, |kind, s, _| {
        // trex: version/flags、track_ID、sample_description_index、duration、size、flags。
        if kind == "trex" && read_u32(moov, s + 4)? as i64 == track_id {
            default_size = read_u32(moov, s + 16)? as i64;
        }
        Some(())
    })?;
    found.fragmented = true;
    found.default_sample_size = default_size;
    Some(found)
}

fn video_trak(b: &[u8], start: usize, end: usize) -> Option<VideoTrack> {
    let mut handler = String::new();
    let mut timescale = 0i64;
    let mut track_id = 0i64;
    let mut stbl: Option<(usize, usize)> = None;
    for_each_box(b, start, end, |kind, s, e| {
        match kind {
            "tkhd" => {
                let offset = s + 4 + if *b.get(s)? == 1 { 16 } else { 8 };
                track_id = read_u32(b, offset)? as i64;
            }
            "mdia" => {
                for_each_box(b, s, e, |kind2, s2, e2| {
                    match kind2 {
                        "mdhd" => {
                            let offset = s2 + 4 + if *b.get(s2)? == 1 { 16 } else { 8 };
                            timescale = read_u32(b, offset)? as i64;
                        }
                        "hdlr" => {
                            handler = fourcc(b, s2 + 8)?;
                        }
                        "minf" => {
                            for_each_box(b, s2, e2, |kind3, s3, e3| {
                                if kind3 == "stbl" {
                                    stbl = Some((s3, e3));
                                }
                                Some(())
                            })?;
                        }
                        _ => {}
                    }
                    Some(())
                })?;
            }
            _ => {}
        }
        Some(())
    })?;
    let (stbl_start, stbl_end) = stbl?;
    if handler != "vide" || timescale <= 0 {
        return None;
    }
    let mut stsd: Option<(usize, usize)> = None;
    for_each_box(b, stbl_start, stbl_end, |kind, s, e| {
        if kind == "stsd" {
            stsd = Some((s, e));
        }
        Some(())
    })?;
    let (stsd_start, stsd_end) = stsd?;
    let entry = sample_entry(b, stsd_start, stsd_end)?;
    Some(VideoTrack {
        codec: entry.codec,
        description: entry.description,
        width: entry.width,
        height: entry.height,
        timescale,
        track_id,
        fragmented: false,
        default_sample_size: 0,
        stbl_start,
        stbl_end,
    })
}

/// 上游 `Mp4KeyframeLocator.plan`（带已定位的 track）：在 `moov` 的渐进式轨道上挑选最多
/// `count` 个均匀分布的关键帧；轨道为 fragmented 或表不可用时返回 None。
pub fn plan(moov: &[u8], track: &VideoTrack, count: usize) -> Option<Plan> {
    if track.fragmented {
        return None;
    }
    plan_samples(moov, track, count)
}

/// 上游 `Mp4KeyframeLocator.plan`（直接按 `moov` 的第一条视频轨）。
pub fn plan_for_moov(moov: &[u8], count: usize) -> Option<Plan> {
    let track = video_track(moov)?;
    plan(moov, &track, count)
}

/// 上游 `Mp4KeyframeLocator.fragments`：按 `sidx` 在 fragmented 文件中挑选最多 `count` 个分片，
/// 取每个均匀分布时间点最近的分片且不重复；每个分片以关键帧开始。
pub fn fragments(sidx: &Sidx, count: usize) -> Vec<Fragment> {
    if sidx.refs.is_empty() || sidx.timescale == 0 {
        return Vec::new();
    }
    let timescale = sidx.timescale as i64;
    let mut starts = Vec::with_capacity(sidx.refs.len());
    let mut offset = sidx.first_offset as i64;
    let mut time = 0i64;
    for reference in &sidx.refs {
        starts.push(Fragment {
            offset,
            size: reference.size as i64,
            time_us: time * 1_000_000 / timescale,
        });
        offset += reference.size as i64;
        time += reference.duration as i64;
    }
    let total_us = time * 1_000_000 / timescale;
    let mut chosen: BTreeSet<usize> = BTreeSet::new();
    for target in targets(total_us, count) {
        let mut best: Option<(usize, i64)> = None;
        for (index, fragment) in starts.iter().enumerate() {
            if chosen.contains(&index) {
                continue;
            }
            let distance = (fragment.time_us - target).abs();
            if best.is_none_or(|(_, best_distance)| distance < best_distance) {
                best = Some((index, distance));
            }
        }
        if let Some((index, _)) = best {
            chosen.insert(index);
        }
    }
    chosen.into_iter().map(|index| starts[index]).collect()
}

/// 上游 `Mp4KeyframeLocator.firstSample`：`moof`（完整盒，读自 `moof_offset`）中该轨道首采样的位置；
/// 分片没有该轨道采样时为 None。
pub fn first_sample(
    moof: &[u8],
    moof_offset: i64,
    track: &VideoTrack,
    time_us: i64,
) -> Option<Keyframe> {
    let mut result: Option<Keyframe> = None;
    for_each_box(moof, 8, moof.len(), |kind, s, e| {
        if kind != "traf" || result.is_some() {
            return Some(());
        }
        let mut track_id = -1i64;
        let mut base = moof_offset;
        let mut default_size = track.default_sample_size;
        let mut data_offset: Option<i64> = None;
        let mut size: Option<i64> = None;
        for_each_box(moof, s, e, |kind2, s2, _| {
            match kind2 {
                "tfhd" => {
                    let flags = read_u24(moof, s2 + 1)?;
                    track_id = read_u32(moof, s2 + 4)? as i64;
                    let mut p = s2 + 8;
                    if flags & 0x01 != 0 {
                        base = read_u64(moof, p)? as i64;
                        p += 8;
                    }
                    if flags & 0x02 != 0 {
                        p += 4;
                    }
                    if flags & 0x08 != 0 {
                        p += 4;
                    }
                    if flags & 0x10 != 0 {
                        default_size = read_u32(moof, p)? as i64;
                    }
                }
                "trun" => {
                    if size.is_none() {
                        let flags = read_u24(moof, s2 + 1)?;
                        if read_u32(moof, s2 + 4)? == 0 {
                            return Some(());
                        }
                        let mut p = s2 + 8;
                        if flags & 0x01 != 0 {
                            // Java: u32(...).toInt().toLong() 符号扩展。
                            data_offset = Some(read_u32(moof, p)? as i32 as i64);
                            p += 4;
                        }
                        if flags & 0x04 != 0 {
                            p += 4;
                        }
                        if flags & 0x100 != 0 {
                            p += 4;
                        }
                        size = Some(if flags & 0x200 != 0 {
                            read_u32(moof, p)? as i64
                        } else {
                            default_size
                        });
                    }
                }
                _ => {}
            }
            Some(())
        })?;
        if let Some(first) = size {
            if track_id == track.track_id && first > 0 && first <= i32::MAX as i64 {
                // 没有 data offset 时，采样从 moof 之后的 mdat 盒体开始。
                let offset = match data_offset {
                    Some(data) => base + data,
                    None => moof_offset + moof.len() as i64 + 8,
                };
                result = Some(Keyframe {
                    offset,
                    size: first as i32,
                    time_us,
                });
            }
        }
        Some(())
    })?;
    result
}

fn plan_samples(b: &[u8], track: &VideoTrack, count: usize) -> Option<Plan> {
    let timescale = track.timescale;
    let mut stts: Option<usize> = None;
    let mut stss: Option<usize> = None;
    let mut stsc: Option<usize> = None;
    let mut stsz: Option<usize> = None;
    let mut stco: Option<usize> = None;
    let mut co64: Option<usize> = None;
    for_each_box(b, track.stbl_start, track.stbl_end, |kind, s, _| {
        match kind {
            "stts" => stts = Some(s),
            "stss" => stss = Some(s),
            "stsc" => stsc = Some(s),
            "stsz" => stsz = Some(s),
            "stco" => stco = Some(s),
            "co64" => co64 = Some(s),
            _ => {}
        }
        Some(())
    })?;
    let stts = stts?;
    let stsc = stsc?;
    let stsz = stsz?;
    if stco.is_none() && co64.is_none() {
        return None;
    }

    let sample_count = read_count(b, stsz + 8)?;
    if sample_count == 0 {
        return None;
    }
    let fixed_size = read_u32(b, stsz + 4)?;
    let size_of = |index: usize| -> Option<i64> {
        if fixed_size != 0 {
            Some(fixed_size as i64)
        } else {
            Some(read_u32(b, stsz + 12 + 4 * index)? as i64)
        }
    };

    // 由 run-length stts 还原每个采样的解码时间。
    let mut dts = vec![0i64; sample_count];
    let mut t = 0i64;
    let mut i = 0usize;
    let stts_runs = read_count(b, stts + 4)?;
    for run in 0..stts_runs {
        let n = read_u32(b, stts + 8 + 8 * run)?;
        let delta = read_u32(b, stts + 12 + 8 * run)? as i64;
        let mut k = 0u32;
        while k < n && i < sample_count {
            dts[i] = t;
            t += delta;
            k += 1;
            i += 1;
        }
    }
    while i < sample_count {
        dts[i] = t;
        i += 1;
    }
    let duration_us = t * 1_000_000 / timescale;

    // 同步采样（1-based）；没有 stss 的轨道全部是关键帧。
    let sync: Vec<usize> = if let Some(stss) = stss {
        let sync_count = read_count(b, stss + 4)?;
        let mut out = Vec::with_capacity(sync_count);
        for index in 0..sync_count {
            let value = read_u32(b, stss + 8 + 4 * index)? as i64 - 1;
            if value >= 0 && (value as usize) < sample_count {
                out.push(value as usize);
            }
        }
        out
    } else {
        (0..sample_count).collect()
    };
    if sync.is_empty() {
        return None;
    }

    // 每个目标时间点取尚未选中的最近关键帧，稀疏关键帧也能给出 min(count, keyframes)。
    let mut chosen: BTreeSet<usize> = BTreeSet::new();
    for target in targets(t, count) {
        let mut best: Option<(usize, i64)> = None;
        for &sample in &sync {
            if chosen.contains(&sample) {
                continue;
            }
            let distance = (dts[sample] - target).abs();
            if best.is_none_or(|(_, best_distance)| distance < best_distance) {
                best = Some((sample, distance));
            }
        }
        if let Some((sample, _)) = best {
            chosen.insert(sample);
        }
    }

    let chunk_offsets = if let Some(co64) = co64 {
        let count = read_count(b, co64 + 4)?;
        let mut offsets = Vec::with_capacity(count);
        for index in 0..count {
            offsets.push(read_u64(b, co64 + 8 + 8 * index)? as i64);
        }
        offsets
    } else {
        let stco = stco?;
        let count = read_count(b, stco + 4)?;
        let mut offsets = Vec::with_capacity(count);
        for index in 0..count {
            offsets.push(read_u32(b, stco + 8 + 4 * index)? as i64);
        }
        offsets
    };
    let mut keyframes: Vec<Keyframe> = Vec::new();
    for sample in chosen {
        let Some(offset) = sample_offset(b, stsc, &chunk_offsets, sample, &size_of) else {
            continue;
        };
        let Some(size) = size_of(sample) else {
            continue;
        };
        if size <= 0 || size > i32::MAX as i64 {
            continue;
        }
        keyframes.push(Keyframe {
            offset,
            size: size as i32,
            time_us: dts[sample] * 1_000_000 / timescale,
        });
    }
    if keyframes.is_empty() {
        return None;
    }
    Some(Plan {
        codec: track.codec.clone(),
        description: track.description.clone(),
        width: track.width,
        height: track.height,
        duration_us,
        keyframes,
    })
}

/// 上游 `Mp4KeyframeLocator.targets`：单个取开头，否则在总时长上均匀分布。
fn targets(total: i64, count: usize) -> Vec<i64> {
    if count == 1 {
        vec![0]
    } else {
        (0..count)
            .map(|k| total * (2 * k as i64 + 1) / (2 * count as i64))
            .collect()
    }
}

/// 上游 `Mp4KeyframeLocator.sampleOffset`：该采样（0-based）的文件偏移。
fn sample_offset(
    b: &[u8],
    stsc: usize,
    chunk_offsets: &[i64],
    sample: usize,
    size_of: &dyn Fn(usize) -> Option<i64>,
) -> Option<i64> {
    let runs = read_count(b, stsc + 4)?;
    let mut first = 0i64;
    for r in 0..runs {
        let first_chunk = read_u32(b, stsc + 8 + 12 * r)? as i64 - 1;
        let per_chunk = read_u32(b, stsc + 12 + 12 * r)? as i64;
        let next_first_chunk = if r + 1 < runs {
            read_u32(b, stsc + 8 + 12 * (r + 1))? as i64 - 1
        } else {
            chunk_offsets.len() as i64
        };
        if per_chunk <= 0 || first_chunk < 0 || next_first_chunk <= first_chunk {
            continue;
        }
        let chunks_in_run = next_first_chunk - first_chunk;
        let samples_in_run = chunks_in_run * per_chunk;
        if (sample as i64) < first + samples_in_run {
            let chunk = first_chunk + (sample as i64 - first) / per_chunk;
            if chunk < 0 || chunk as usize >= chunk_offsets.len() {
                return None;
            }
            let mut offset = chunk_offsets[chunk as usize];
            let start_sample = sample as i64 - (sample as i64 - first) % per_chunk;
            for s in start_sample as usize..sample {
                offset += size_of(s)?;
            }
            return Some(offset);
        }
        first += samples_in_run;
    }
    None
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct Entry {
    codec: String,
    description: Option<Vec<u8>>,
    width: i32,
    height: i32,
}

/// 上游 `Mp4KeyframeLocator.sampleEntry`：`stsd` 的首个 visual sample entry 映射为 WebCodecs 所需。
fn sample_entry(b: &[u8], stsd: usize, stsd_end: usize) -> Option<Entry> {
    // stsd: version/flags(4) + entry_count(4)，随后是各个 entry。
    let p = stsd + 8;
    if p + 8 > stsd_end {
        return None;
    }
    let size = read_u32(b, p)? as i64;
    if size < 86 || p as i64 + size > stsd_end as i64 {
        return None;
    }
    let format = fourcc(b, p + 4)?;
    let width = read_u16(b, p + 32)? as i32;
    let height = read_u16(b, p + 34)? as i32;
    let entry_end = p + size as usize;
    let mut entry: Option<Entry> = None;
    for_each_box(b, p + 86, entry_end, |kind, s, e| {
        if entry.is_some() {
            return Some(());
        }
        let body = &b[s..e];
        let codec = match kind {
            "avcC" if format == "avc1" || format == "avc3" => codec_strings::avc(&format, body),
            "hvcC" if format == "hvc1" || format == "hev1" => codec_strings::hevc(&format, body),
            "av1C" if format == "av01" => codec_strings::av1(body),
            "vpcC" if format == "vp09" => codec_strings::vp9(body),
            _ => None,
        };
        let Some(codec) = codec else {
            return Some(());
        };
        entry = Some(Entry {
            codec,
            description: if kind == "vpcC" {
                None
            } else {
                Some(body.to_vec())
            },
            width,
            height,
        });
        Some(())
    })?;
    entry
}

/// 上游 `Mp4KeyframeLocator.forEachBox`：遍历 `[start, end)` 内的同级盒，回调收到
/// `(type, content_start, content_end)`；盒不完整时提前停止。
fn for_each_box(
    b: &[u8],
    start: usize,
    end: usize,
    mut body: impl FnMut(&str, usize, usize) -> Option<()>,
) -> Option<()> {
    let mut p = start;
    while p + 8 <= end {
        let mut size = read_u32(b, p)? as i64;
        let mut header = 8usize;
        if size == 1 {
            if p + 16 > end {
                return Some(());
            }
            size = read_u64(b, p + 8)? as i64;
            header = 16;
        } else if size == 0 {
            size = (end - p) as i64;
        }
        if size < header as i64 || p as i64 + size > end as i64 {
            return Some(());
        }
        let kind = fourcc(b, p + 4)?;
        body(&kind, p + header, (p as i64 + size) as usize)?;
        p += size as usize;
    }
    Some(())
}

/// 对应 Java `u32(...).toInt()` 后的计数：超过 `i32::MAX` 会变成负数，按不可用处理。
fn read_count(b: &[u8], at: usize) -> Option<usize> {
    let value = read_u32(b, at)?;
    if value > i32::MAX as u32 {
        return None;
    }
    Some(value as usize)
}

/// 上游 `Mp4KeyframeLocator.u16`（越界返回 None，对应 Java 越界异常）。
pub(crate) fn read_u16(b: &[u8], at: usize) -> Option<u16> {
    let bytes = b.get(at..at + 2)?;
    Some(((bytes[0] as u16) << 8) | bytes[1] as u16)
}

/// 上游 `Mp4KeyframeLocator.u32`（越界返回 None，对应 Java 越界异常）。
pub(crate) fn read_u32(b: &[u8], at: usize) -> Option<u32> {
    let bytes = b.get(at..at + 4)?;
    Some(u32::from_be_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]))
}

fn read_u24(b: &[u8], at: usize) -> Option<u32> {
    let bytes = b.get(at..at + 3)?;
    Some(((bytes[0] as u32) << 16) | ((bytes[1] as u32) << 8) | bytes[2] as u32)
}

/// 上游 `Mp4KeyframeLocator.u64`（越界返回 None，对应 Java 越界异常）。
pub(crate) fn read_u64(b: &[u8], at: usize) -> Option<u64> {
    let hi = read_u32(b, at)? as u64;
    let lo = read_u32(b, at + 4)? as u64;
    Some((hi << 32) | lo)
}

fn fourcc(b: &[u8], at: usize) -> Option<String> {
    let bytes = b.get(at..at + 4)?;
    Some(String::from_utf8_lossy(bytes).into_owned())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engines::xdm::mp4_init_probe::SidxRef;

    fn push_u32(out: &mut Vec<u8>, value: u32) {
        out.extend_from_slice(&value.to_be_bytes());
    }

    fn push_box(out: &mut Vec<u8>, kind: &str, body: &[u8]) {
        push_u32(out, (body.len() + 8) as u32);
        out.extend_from_slice(kind.as_bytes());
        out.extend_from_slice(body);
    }

    fn sample_entry(format: &str, config_kind: &str, config_body: &[u8]) -> Vec<u8> {
        let mut body = vec![0u8; 78];
        body[6..8].copy_from_slice(&1u16.to_be_bytes()); // data_reference_index
        body[24..26].copy_from_slice(&1280u16.to_be_bytes()); // width
        body[26..28].copy_from_slice(&720u16.to_be_bytes()); // height
        push_box(&mut body, config_kind, config_body);
        let mut entry = Vec::new();
        push_box(&mut entry, format, &body);
        entry
    }

    fn build_progressive_moov() -> Vec<u8> {
        let avcc = [1u8, 0x64, 0x00, 0x1f, 0xff];
        let avcc_box = {
            let mut out = Vec::new();
            push_box(&mut out, "avcC", &avcc);
            out
        };
        let entry = sample_entry("avc1", "avcC", &avcc);
        let mut stsd_body = Vec::new();
        push_u32(&mut stsd_body, 0);
        push_u32(&mut stsd_body, 1);
        stsd_body.extend_from_slice(&entry);
        let stsd = {
            let mut out = Vec::new();
            push_box(&mut out, "stsd", &stsd_body);
            out
        };
        // stts: 4 samples, delta 1000 each (timescale 1000 -> 4s)
        let stts_body = [0, 0, 0, 0, 0, 0, 0, 1, 0, 0, 0, 4, 0, 0, 0x03, 0xe8];
        let stts = {
            let mut out = Vec::new();
            push_box(&mut out, "stts", &stts_body);
            out
        };
        // stss: samples 1 and 3 (1-based) are keyframes
        let stss_body = [0, 0, 0, 0, 0, 0, 0, 2, 0, 0, 0, 1, 0, 0, 0, 3];
        let stss = {
            let mut out = Vec::new();
            push_box(&mut out, "stss", &stss_body);
            out
        };
        // stsc: one run, 1 chunk, 2 samples per chunk
        let stsc_body = [0, 0, 0, 0, 0, 0, 0, 1, 0, 0, 0, 1, 0, 0, 0, 2, 0, 0, 0, 1];
        let stsc = {
            let mut out = Vec::new();
            push_box(&mut out, "stsc", &stsc_body);
            out
        };
        // stsz: variable size, 4 samples: 100, 200, 300, 400
        let mut stsz_body = vec![0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 4];
        for size in [100u32, 200, 300, 400] {
            push_u32(&mut stsz_body, size);
        }
        let stsz = {
            let mut out = Vec::new();
            push_box(&mut out, "stsz", &stsz_body);
            out
        };
        // stco: 2 chunks at 1000 and 2000
        let stco_body = [0, 0, 0, 0, 0, 0, 0, 2, 0, 0, 0x03, 0xe8, 0, 0, 0x07, 0xd0];
        let stco = {
            let mut out = Vec::new();
            push_box(&mut out, "stco", &stco_body);
            out
        };
        let mut stbl = Vec::new();
        stbl.extend_from_slice(&stsd);
        stbl.extend_from_slice(&stts);
        stbl.extend_from_slice(&stss);
        stbl.extend_from_slice(&stsc);
        stbl.extend_from_slice(&stsz);
        stbl.extend_from_slice(&stco);
        let stbl_box = {
            let mut out = Vec::new();
            push_box(&mut out, "stbl", &stbl);
            out
        };
        let minf_box = {
            let mut out = Vec::new();
            push_box(&mut out, "minf", &stbl_box);
            out
        };
        let mut hdlr_body = vec![0u8; 24];
        hdlr_body[8..12].copy_from_slice(b"vide");
        let hdlr_box = {
            let mut out = Vec::new();
            push_box(&mut out, "hdlr", &hdlr_body);
            out
        };
        let mut mdhd_body = vec![0u8; 20];
        mdhd_body[12..16].copy_from_slice(&1000u32.to_be_bytes());
        let mdhd_box = {
            let mut out = Vec::new();
            push_box(&mut out, "mdhd", &mdhd_body);
            out
        };
        let mut mdia = Vec::new();
        mdia.extend_from_slice(&mdhd_box);
        mdia.extend_from_slice(&hdlr_box);
        mdia.extend_from_slice(&minf_box);
        let mdia_box = {
            let mut out = Vec::new();
            push_box(&mut out, "mdia", &mdia);
            out
        };
        let mut tkhd_body = vec![0u8; 20];
        tkhd_body[12..16].copy_from_slice(&1u32.to_be_bytes()); // track_ID
        let tkhd_box = {
            let mut out = Vec::new();
            push_box(&mut out, "tkhd", &tkhd_body);
            out
        };
        let mut trak = Vec::new();
        trak.extend_from_slice(&tkhd_box);
        trak.extend_from_slice(&mdia_box);
        let trak_box = {
            let mut out = Vec::new();
            push_box(&mut out, "trak", &trak);
            out
        };
        let mut moov = Vec::new();
        moov.extend_from_slice(&trak_box);
        let mut moov_box = Vec::new();
        push_box(&mut moov_box, "moov", &moov);
        moov_box
    }

    #[test]
    fn walk_hops_over_mdat_and_reports_next_or_found() {
        let mut ftyp = Vec::new();
        push_box(&mut ftyp, "ftyp", b"isom0000");
        let mut mdat = Vec::new();
        push_u32(&mut mdat, 8 + 1000);
        mdat.extend_from_slice(b"mdat");
        mdat.extend_from_slice(&vec![0u8; 1000]);
        let mut moov = Vec::new();
        push_box(&mut moov, "moov", &[0u8; 16]);
        let mut file = Vec::new();
        file.extend_from_slice(&ftyp);
        file.extend_from_slice(&mdat);
        file.extend_from_slice(&moov);
        let head = &file[..file.len() - moov.len()];
        match walk(head, 0, "moov") {
            Walk::Next { offset } => assert_eq!(offset as usize, ftyp.len() + mdat.len()),
            other => panic!("unexpected {:?}", other),
        }
        match walk(&file, 0, "moov") {
            Walk::Found { offset, size } => {
                assert_eq!(offset as usize, ftyp.len() + mdat.len());
                assert_eq!(size as usize, moov.len());
            }
            other => panic!("unexpected {:?}", other),
        }
    }

    #[test]
    fn walk_rejects_non_mp4_and_moof_before_target() {
        let mut bad = Vec::new();
        push_box(&mut bad, "junk", &[0u8; 8]);
        assert!(matches!(
            walk(&bad, 0, "moov"),
            Walk::Unsupported { reason } if reason.contains("not an MP4 file")
        ));
        let mut moof = Vec::new();
        push_box(&mut moof, "ftyp", b"isom0000");
        push_box(&mut moof, "moof", &[0u8; 8]);
        assert!(matches!(
            walk(&moof, 0, "sidx"),
            Walk::Unsupported { reason } if reason == "fragmented MP4 without a sidx"
        ));
    }

    #[test]
    fn video_track_and_plan_find_spread_keyframes() {
        let moov = build_progressive_moov();
        let track = video_track(&moov).unwrap();
        assert_eq!(track.codec, "avc1.64001f");
        assert_eq!(track.width, 1280);
        assert_eq!(track.height, 720);
        assert_eq!(track.timescale, 1000);
        assert_eq!(track.track_id, 1);
        assert!(!track.fragmented);
        assert_eq!(
            track.description.as_deref(),
            Some(&[1u8, 0x64, 0x00, 0x1f, 0xff][..])
        );
        let plan = plan(&moov, &track, 2).unwrap();
        assert_eq!(plan.duration_us, 4_000_000);
        // targets: 1s and 3s; keyframes at 0s (sample 0) and 2s (sample 2).
        assert_eq!(
            plan.keyframes,
            vec![
                Keyframe {
                    offset: 1000,
                    size: 100,
                    time_us: 0
                },
                Keyframe {
                    offset: 2000,
                    size: 300,
                    time_us: 2_000_000
                },
            ]
        );
        let single = plan_for_moov(&moov, 1).unwrap();
        assert_eq!(single.keyframes.len(), 1);
        assert_eq!(single.keyframes[0].offset, 1000);
    }

    #[test]
    fn fragments_pick_nearest_subsegment_without_duplicates() {
        let sidx = Sidx {
            timescale: 1000,
            first_offset: 100,
            refs: vec![
                SidxRef {
                    size: 10,
                    duration: 1000,
                },
                SidxRef {
                    size: 20,
                    duration: 1000,
                },
                SidxRef {
                    size: 30,
                    duration: 1000,
                },
            ],
        };
        let all = fragments(&sidx, 2);
        // targets 0.75s/2.25s -> fragments at 1s and 2s
        assert_eq!(
            all,
            vec![
                Fragment {
                    offset: 110,
                    size: 20,
                    time_us: 1_000_000
                },
                Fragment {
                    offset: 130,
                    size: 30,
                    time_us: 2_000_000
                },
            ]
        );
        assert_eq!(fragments(&sidx, 10).len(), 3);
    }

    #[test]
    fn first_sample_reads_tfhd_default_size_and_trun_data_offset() {
        let track = VideoTrack {
            codec: "avc1.64001f".into(),
            description: None,
            width: 1280,
            height: 720,
            timescale: 1000,
            track_id: 7,
            fragmented: true,
            default_sample_size: 900,
            stbl_start: 0,
            stbl_end: 0,
        };
        // tfhd flags 0x020000: default-base-is-moof, no size; trun flags 0x1 (data offset) + 0x200 (size)
        let mut tfhd_body = Vec::new();
        push_u32(&mut tfhd_body, 0x020000); // version 0 + flags 24-bit
        tfhd_body.extend_from_slice(&7u32.to_be_bytes());
        let mut tfhd = Vec::new();
        push_box(&mut tfhd, "tfhd", &tfhd_body);
        let mut trun_body = Vec::new();
        push_u32(&mut trun_body, 0x201);
        push_u32(&mut trun_body, 1);
        push_u32(&mut trun_body, 0x40); // data offset
        push_u32(&mut trun_body, 0x1234); // sample size
        let mut trun = Vec::new();
        push_box(&mut trun, "trun", &trun_body);
        let mut traf = Vec::new();
        traf.extend_from_slice(&tfhd);
        traf.extend_from_slice(&trun);
        let mut traf_box = Vec::new();
        push_box(&mut traf_box, "traf", &traf);
        let mut moof_body = Vec::new();
        push_box(&mut moof_body, "mfhd", &[0, 0, 0, 0, 0, 0, 0, 1]);
        moof_body.extend_from_slice(&traf_box);
        let mut moof = Vec::new();
        push_box(&mut moof, "moof", &moof_body);
        let keyframe = first_sample(&moof, 1000, &track, 5_000_000).unwrap();
        assert_eq!(
            keyframe,
            Keyframe {
                offset: 1000 + 0x40,
                size: 0x1234,
                time_us: 5_000_000
            }
        );
    }
}
