//! 逐行移植自 XDM `media/muxer/impl/TrackMerge.kt`：
//! 把同一分段列表里切换容器/解复用器产生的多组轨道按种类与出现顺序合并为每路一条轨道，
//! 采样按读取顺序拼接并重标时间刻度，不同解码配置登记为新的 sample entry。
//!
//! 上游：XDM https://github.com/subhra74/xdm
//! Copyright 2026 Subhra Das Gupta
//! SPDX-License-Identifier: GPL-3.0-or-later WITH AdditionRef-XDM-Android-Official-Store-Builds
//! 本项目按 AGPL-3.0-or-later 兼容方式并入，保留上游版权与许可声明。

use std::collections::HashMap;

use super::sample_entries::SampleEntries;
use super::sample_track::Track;

pub(crate) struct Run {
    pub track: Track,
    pub from: usize,
    pub to: usize,
}

/// 上游 `TrackMerge`。
pub(crate) struct TrackMerge;

impl TrackMerge {
    /// `groups` are each demuxer's tracks, in its own order; `runs` are in reading order.
    pub fn merge(runs: &[Run], groups: &[Vec<Track>]) -> Vec<Track> {
        // Kotlin IdentityHashMap<Track, String>: our clones of one Track share the SampleTable Rc.
        let mut slot_of: HashMap<usize, String> = HashMap::new();
        for group in groups {
            let mut video = 0usize;
            let mut audio = 0usize;
            for t in group {
                if t.samples.is_empty() {
                    continue;
                }
                let slot = if t.codec.is_video() {
                    let slot = format!("v{video}");
                    video += 1;
                    slot
                } else {
                    let slot = format!("a{audio}");
                    audio += 1;
                    slot
                };
                slot_of.insert(t.samples.identity(), slot);
            }
        }
        // LinkedHashMap<String, Track>
        let mut out: Vec<(String, Track)> = Vec::new();
        let mut source_of: HashMap<usize, Track> = HashMap::new();
        let mut entry_maps: HashMap<usize, Vec<i32>> = HashMap::new();
        for run in runs {
            let Some(slot) = slot_of.get(&run.track.samples.identity()) else {
                continue;
            };
            let target_idx = if let Some(index) = out.iter().position(|(key, _)| key == slot) {
                index
            } else {
                let mut target = Track::new(run.track.codec);
                target.copy_config_from(&run.track);
                source_of.insert(target.samples.identity(), run.track.clone());
                out.push((slot.clone(), target));
                out.len() - 1
            };
            let target_identity = out[target_idx].1.samples.identity();
            let run_identity = run.track.samples.identity();
            let entry_map = match entry_maps.get(&run_identity) {
                Some(map) => map.clone(),
                None => {
                    let source = source_of
                        .get(&target_identity)
                        .expect("merge target source")
                        .clone();
                    let map = entry_map(&mut out[target_idx].1, &source, &run.track);
                    entry_maps.insert(run_identity, map.clone());
                    map
                }
            };
            let target = &mut out[target_idx].1;
            if run.track.composition_may_precede_decode {
                target.composition_may_precede_decode = true;
            }
            if run.from == 0 {
                target.guessed_timestamps += run.track.guessed_timestamps;
            }
            let s = &run.track.samples;
            let from = run.track.timescale;
            let to = target.timescale;
            for i in run.from..run.to {
                let d = s.description_index(i);
                let mapped = entry_map.get((d - 1).max(0) as usize).copied().unwrap_or(1);
                target.samples.add(
                    s.file_offset(i),
                    s.sample_size(i),
                    rescale(s.pts(i), from, to),
                    rescale(s.dts(i), from, to),
                    s.is_keyframe(i),
                    mapped,
                );
            }
            if run.to == s.size() && run.to > run.from && s.last_duration() > 0 {
                target
                    .samples
                    .set_last_duration(rescale(s.last_duration(), from, to));
            }
        }
        out.into_iter().map(|(_, track)| track).collect()
    }
}

/// Output stsd index for each of `track`'s 1-based entries.
fn entry_map(target: &mut Track, source: &Track, track: &Track) -> Vec<i32> {
    if track.samples.identity() == source.samples.identity() {
        return (1..=1 + track.additional_sample_entries.len())
            .map(|i| i as i32)
            .collect();
    }
    let mut entries: Vec<Option<Vec<u8>>> =
        Vec::with_capacity(1 + track.additional_sample_entries.len());
    entries.push(
        track
            .sample_entry_box
            .clone()
            .or_else(|| SampleEntries::build(track)),
    );
    entries.extend(track.additional_sample_entries.iter().cloned().map(Some));
    // The output track becomes a list of explicit entries: its own config frozen as the first.
    if target.sample_entry_box.is_none() && target.matroska_codec_id.is_none() {
        target.sample_entry_box = SampleEntries::build(target);
    }
    if target.sample_entry_box.is_none() || entries[0].is_none() {
        return vec![1; entries.len()];
    }
    entries
        .into_iter()
        .map(|entry| match entry {
            Some(bytes) => target.description_index_for(&bytes),
            None => 1,
        })
        .collect()
}

fn rescale(v: i64, from: i32, to: i32) -> i64 {
    if from == to || from <= 0 {
        v
    } else {
        v.wrapping_mul(to as i64) / from as i64
    }
}
