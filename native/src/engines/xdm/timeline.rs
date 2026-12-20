//! 逐行移植自 XDM `media/muxer/transmux/sample/Timeline.kt`：
//! 输出时间线修复——不连续段（HLS discontinuity / 时间戳重启）按 section 首尾对齐，
//! 无法按段对齐时逐轨重写解码时间；呈现起点/终点、前导窗与典型帧长辅助。
//!
//! 上游：XDM https://github.com/subhra74/xdm
//! Copyright 2026 Subhra Das Gupta
//! SPDX-License-Identifier: GPL-3.0-or-later WITH AdditionRef-XDM-Android-Official-Store-Builds
//! 本项目按 AGPL-3.0-or-later 兼容方式并入，保留上游版权与许可声明。

use std::collections::HashSet;

use super::sample_track::{upper_median, SampleTable, Track};

/// PTS-only 轨道在重排（B）帧间允许回退的帧数。
const PTS_ONLY_REORDER_FRAMES: i64 = 16;
/// 扫描最早 PTS 的采样数：远大于任何真实 B 帧重排窗口。
const REORDER_WINDOW: usize = 64;
/// 采样间隔大于典型帧长的该倍数视为不连续跳变。
const DISCONTINUITY_GAP_FACTOR: i64 = 8;

/// 上游 `Timeline.prepare`：返回是否修复了时间线。
pub fn prepare(tracks: &mut [Track], discontinuous: bool) -> bool {
    let usable: Vec<usize> = tracks
        .iter()
        .enumerate()
        .filter(|(_, track)| track.samples.size() > 1)
        .map(|(index, _)| index)
        .collect();
    let jumped = usable
        .iter()
        .copied()
        .find(|&index| backward_jump(&tracks[index]) >= 0);
    if !discontinuous && jumped.is_none() {
        return false;
    }
    if !discontinuous {
        for &index in &usable {
            let jump = largest_jump_back(&tracks[index]);
            tracks[index].unmarked_jump_back = jump;
        }
    }
    if align_sections(tracks) {
        return true;
    }
    for &index in &usable {
        let track = &tracks[index];
        if track.pts_only {
            continue;
        }
        assign_sample_durations(&track.samples, true);
        retime(&track.samples);
    }
    true
}

/// 解码时间首次回退（pts_only 轨道超过重排窗口才算）的采样下标，或 -1。
pub fn backward_jump(track: &Track) -> i64 {
    let samples = &track.samples;
    if samples.is_empty() {
        return -1;
    }
    let allowance = if track.pts_only {
        typical_step(samples, 1, samples.size()).max(0) * PTS_ONLY_REORDER_FRAMES
    } else {
        0
    };
    let mut max = samples.dts(0);
    for k in 1..samples.size() {
        let d = samples.dts(k);
        if d < max - allowance {
            return k as i64;
        }
        if d > max {
            max = d;
        }
    }
    -1
}

/// `track` 的解码时间相对历史最大值回退的最大步长（扣除重排允许量）；没有则 -1。
fn largest_jump_back(track: &Track) -> i64 {
    let samples = &track.samples;
    if samples.is_empty() {
        return -1;
    }
    let allowance = if track.pts_only {
        typical_step(samples, 1, samples.size()).max(0) * PTS_ONLY_REORDER_FRAMES
    } else {
        0
    };
    let mut max = samples.dts(0);
    let mut largest = -1i64;
    for k in 1..samples.size() {
        let d = samples.dts(k);
        if d < max - allowance {
            largest = largest.max(max - d);
        }
        if d > max {
            max = d;
        }
    }
    largest
}

/// 解码时间重写为时长的累加，每个 PTS 保持与原 DTS 的偏移。
fn retime(samples: &SampleTable) {
    if samples.is_empty() {
        return;
    }
    let mut dts = samples.dts(0);
    for i in 0..samples.size() {
        let offset = samples.pts(i) - samples.dts(i);
        samples.set_dts(i, dts);
        samples.set_pts(i, dts + offset);
        dts += samples.duration(i);
    }
}

/// 轨道呈现起点：视频为第一个关键帧的 PTS；否则为前窗最早 PTS。
pub fn presentation_start(samples: &SampleTable, video: bool) -> i64 {
    let window = samples.size().min(REORDER_WINDOW);
    if video {
        for i in 0..window {
            if samples.is_keyframe(i) {
                return samples.pts(i);
            }
        }
    }
    let mut min = i64::MAX;
    for i in 0..window {
        min = min.min(samples.pts(i));
    }
    min
}

/// 轨道的 `presentationStart`。
pub fn presentation_start_for_track(track: &Track) -> i64 {
    presentation_start(&track.samples, track.codec.is_video())
}

/// 前导画面可能落在其之前被呈现的解码下标上界（无编辑列表的容器会丢弃它们）；音频为 0。
pub fn leading_window(track: &Track) -> usize {
    if !track.codec.is_video() {
        return 0;
    }
    let samples = &track.samples;
    let window = samples.size().min(REORDER_WINDOW);
    let Some(first_key) = (0..window).find(|&i| samples.is_keyframe(i)) else {
        return 0;
    };
    (first_key + 1..window)
        .find(|&i| samples.is_keyframe(i))
        .unwrap_or(window)
}

/// 写入时间线上最后一个被呈现采样的结束位置（媒体刻度，从首采样 DTS 起）。
pub fn presentation_end(samples: &SampleTable) -> i64 {
    let mut decode_time = 0i64;
    let mut end = 0i64;
    for i in 0..samples.size() {
        let d = samples.duration(i);
        end = end.max(decode_time + (samples.pts(i) - samples.dts(i)) + d);
        decode_time += d;
    }
    end
}

/// 按 section 首尾对齐不连续段；各轨 section 数量不一致时不修改并返回 false。
pub fn align_sections(tracks: &[Track]) -> bool {
    let usable: Vec<&Track> = tracks
        .iter()
        .filter(|track| track.samples.size() > 1 && track.timescale > 0)
        .collect();
    if usable.is_empty() {
        return false;
    }
    let starts: Vec<Vec<usize>> = usable.iter().map(|track| section_starts(track)).collect();
    let count = starts[0].len();
    if count <= 1 || starts.iter().any(|list| list.len() != count) {
        return false;
    }
    // 上一 section 结束的秒数（所有轨道里最晚的）。
    let mut previous_end = f64::NEG_INFINITY;
    for k in 0..count {
        let mut shift = 0.0f64;
        if k > 0 {
            // 让每个轨道本 section 的起点都落在其上一 section 结束之后的最小位移。
            shift = f64::NEG_INFINITY;
            for (i, track) in usable.iter().enumerate() {
                let from = starts[i][k];
                let next_start = starts[i]
                    .get(k + 1)
                    .copied()
                    .unwrap_or(track.samples.size());
                let section_start = section_first_presented(&track.samples, from, next_start);
                let track_end = section_end(track, starts[i][k - 1], from);
                shift = shift.max(track_end - section_start as f64 / track.timescale as f64);
                // 解码时间也必须向前：重排延迟更深的 section 会更早开始解码。
                let after_last_dts = (track.samples.dts(from - 1) + 1 - track.samples.dts(from))
                    as f64
                    / track.timescale as f64;
                shift = shift.max(after_last_dts);
            }
        }
        let mut end = previous_end;
        for (i, track) in usable.iter().enumerate() {
            let from = starts[i][k];
            let to = starts[i]
                .get(k + 1)
                .copied()
                .unwrap_or(track.samples.size());
            let ticks = (shift * track.timescale as f64 + 0.5).floor() as i64;
            track.samples.shift(from, to, ticks);
            end = end.max(section_end(track, from, to));
        }
        previous_end = end;
    }
    true
}

/// 进入采样区间 [from, to) 的正 DTS 步长（每个相对前一采样）的上中位数；没有正步长返回 -1。
pub fn typical_step(samples: &SampleTable, from: usize, to: usize) -> i64 {
    if from == 0 || from >= to {
        return -1;
    }
    upper_median(|sink| {
        for k in from..to {
            let d = samples.dts(k) - samples.dts(k - 1);
            if d > 0 {
                sink(d);
            }
        }
    })
}

/// 每个 section 的起始下标：0，然后播放列表记录的不连续点 `section_breaks`；
/// 没有记录时按时间戳回退或超前典型帧长 8 倍切分。
fn section_starts(track: &Track) -> Vec<usize> {
    let samples = &track.samples;
    let mut seen = HashSet::new();
    let marked: Vec<usize> = track
        .section_breaks
        .iter()
        .copied()
        .filter(|&index| index >= 1 && index < samples.size() && seen.insert(index))
        .collect();
    if !marked.is_empty() {
        let mut out = vec![0];
        out.extend(marked);
        return out;
    }
    let typical = typical_step(samples, 1, samples.size());
    if typical < 0 {
        return vec![0];
    }
    let allowance = if track.pts_only {
        typical * PTS_ONLY_REORDER_FRAMES
    } else {
        0
    };
    let mut out = vec![0usize];
    let mut max = samples.dts(0);
    for k in 1..samples.size() {
        let dts = samples.dts(k);
        let d = dts - max;
        if d < -allowance || d > typical * DISCONTINUITY_GAP_FACTOR {
            out.push(k);
            max = dts;
        } else if dts > max {
            max = dts;
        }
    }
    out
}

/// 区间 [from, to) 最开始若干采样里最早的 PTS。
fn section_first_presented(samples: &SampleTable, from: usize, to: usize) -> i64 {
    let mut min = i64::MAX;
    for j in from..to.min(from + REORDER_WINDOW) {
        min = min.min(samples.pts(j));
    }
    min
}

/// 轨道 [from, to) section 停止呈现的秒数：最晚 PTS 加一帧（该 section 典型 DTS 步长）。
fn section_end(track: &Track, from: usize, to: usize) -> f64 {
    let mut max_pts = i64::MIN;
    for j in from.max(to.saturating_sub(REORDER_WINDOW))..to {
        max_pts = max_pts.max(track.samples.pts(j));
    }
    let step = if to >= from + 2 {
        typical_step(&track.samples, from + 1, to).max(0)
    } else {
        0
    };
    (max_pts + step) as f64 / track.timescale as f64
}

/// 由相邻 DTS 差推导每个采样时长（duration）；repair_timeline 时把负值或超大跳变
/// 替换为典型（中位）帧长，保持输出时间线单调连续。
pub fn assign_sample_durations(samples: &SampleTable, repair_timeline: bool) {
    if samples.is_empty() {
        return;
    }
    if !repair_timeline {
        samples.derive_durations();
        return;
    }
    let typical = upper_median(|sink| {
        for i in 0..samples.size() {
            let d = samples.raw_duration(i);
            if d > 0 {
                sink(d);
            }
        }
    });
    if typical > 0 {
        samples.derive_durations_repair(typical, typical.saturating_mul(DISCONTINUITY_GAP_FACTOR));
    } else {
        samples.derive_durations();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engines::xdm::sample_codec::Codec;

    fn sample_track(codec: Codec, time_scale: i32, times: &[i64]) -> Track {
        let mut track = Track::new(codec);
        for (i, &t) in times.iter().enumerate() {
            let key = i == 0;
            track.samples.add(i as i64 * 10, 10, t, t, key, 1);
        }
        track.timescale = time_scale;
        track
    }

    #[test]
    fn prepare_returns_false_for_monotonic_tracks() {
        let mut video = sample_track(Codec::H264, 90000, &[0, 3000, 6000, 9000]);
        video.samples.set_pts(1, 4500); // 重排但不回退 DTS
        let mut tracks = vec![video];
        assert!(!prepare(&mut tracks, false));
        assert_eq!(tracks[0].unmarked_jump_back, -1);
    }

    #[test]
    fn backward_jump_finds_first_restart_and_repairs_timeline() {
        let mut track = sample_track(Codec::H264, 90000, &[0, 3000, 6000, 0, 3000]);
        assert_eq!(backward_jump(&track), 3);
        track.pts_only = false;
        let mut tracks = vec![track];
        assert!(prepare(&mut tracks, false));
        // 各轨 section 数量 1（无播放列表断点且时间戳回退超过 10 秒? 回退只有 6000 ticks 小于 1<<32，
        // 但 backward_jump 检测到 0 < 6000 即算回退；alignSections 若只有单 section 则逐轨重写。
        assert!(tracks[0].unmarked_jump_back >= 0);
        // 时长已推导，时间戳被重写为累计时长。
        assert_eq!(tracks[0].samples.dts(3), 9000);
        assert_eq!(tracks[0].samples.dts(4), 12000);
    }

    #[test]
    fn align_sections_shifts_restarted_sections_back_to_back() {
        let mut video = sample_track(Codec::H264, 90000, &[0, 3000, 0, 3000]);
        video.section_breaks = vec![2];
        let mut audio = sample_track(Codec::Aac, 48000, &[0, 1024, 0, 1024]);
        audio.section_breaks = vec![2];
        let tracks = vec![video, audio];
        assert!(align_sections(&tracks));
        assert_eq!(tracks[0].samples.dts(2), 6000);
        assert_eq!(tracks[0].samples.dts(3), 9000);
        assert_eq!(tracks[1].samples.dts(2), 3200);
        assert_eq!(tracks[1].samples.dts(3), 4224);
    }

    #[test]
    fn align_sections_requires_matching_section_counts() {
        let mut video = sample_track(Codec::H264, 90000, &[0, 3000, 0, 3000]);
        video.section_breaks = vec![2];
        let audio = sample_track(Codec::Aac, 48000, &[0, 1024, 2048, 3072]);
        let tracks = vec![video, audio];
        assert!(!align_sections(&tracks));
        // 未修改
        assert_eq!(tracks[0].samples.dts(2), 0);
    }

    #[test]
    fn presentation_start_prefers_first_keyframe_for_video() {
        let mut samples = SampleTable::new();
        // 第一个采样 pts=100 非关键帧；第二个是关键帧 pts=3000；前导 B 帧 pts=50 也不应选。
        samples.add(0, 1, 100, 0, false, 1);
        samples.add(1, 1, 3000, 3000, true, 1);
        samples.add(2, 1, 50, 6000, false, 1);
        assert_eq!(presentation_start(&samples, true), 3000);
        assert_eq!(presentation_start(&samples, false), 50);
    }

    #[test]
    fn leading_window_and_presentation_end_handle_b_frames() {
        let mut track = Track::new(Codec::H264);
        track.samples.add(0, 1, 0, 0, true, 1);
        track.samples.add(1, 1, 6000, 3000, false, 1);
        track.samples.add(2, 1, 3000, 6000, true, 1);
        track.samples.add(3, 1, 9000, 9000, false, 1);
        assign_sample_durations(&track.samples, false);
        assert_eq!(leading_window(&track), 2);
        // 最后一帧 PTS 领先 DTS 3000，结束位置应把它算进去。
        let end = presentation_end(&track.samples);
        assert!(end >= 12000);
        let audio = sample_track(Codec::Aac, 48000, &[0, 1024, 2048]);
        assert_eq!(leading_window(&audio), 0);
    }

    #[test]
    fn repair_durations_replaces_bad_gaps() {
        let mut track = sample_track(Codec::H264, 90000, &[0, 3000, 6000, 0, 3000]);
        assign_sample_durations(&track.samples, true);
        for i in 0..track.samples.size() {
            assert!(track.samples.duration(i) > 0);
        }
        // 全部 3000 典型帧长
        assert_eq!(track.samples.duration(2), 3000);
        // 正常推导模式保留负值钳零
        let plain = sample_track(Codec::H264, 90000, &[0, 3000, 6000, 0]);
        assign_sample_durations(&plain.samples, false);
        assert_eq!(plain.samples.duration(2), 0);
        let _ = &mut track;
    }
}
