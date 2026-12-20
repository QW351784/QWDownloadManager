//! 逐行移植自 XDM `media/muxer/transmux/es/DtsInference.kt`：
//! 为 PES 未给 DTS 或 DTS 晚于 PTS 的视频采样推断解码时间，并把首个 PES 时间戳之前
//! 的未定时采样回填到它之前。
//!
//! 上游：XDM https://github.com/subhra74/xdm
//! Copyright 2026 Subhra Das Gupta
//! SPDX-License-Identifier: GPL-3.0-or-later WITH AdditionRef-XDM-Android-Official-Store-Builds
//! 本项目按 AGPL-3.0-or-later 兼容方式并入，保留上游版权与许可声明。

use super::sample_track::SampleTable;

/// 上游 `DtsInference`：一段连续（解码顺序、同一 section 内）缺少可用 DTS 的采样在下一个
/// 有可用 DTS 的采样、section 起点或流结束时收束；其 DTS 取 PTS 排序后回退整段重排深度，
/// 单调且永不超过各自 PTS；前后留不出空间时按单 tick 移动（同 ffmpeg muxer 的做法）。
/// 绝不修改呈现时间。
pub struct DtsInference {
    samples: SampleTable,
    run: Vec<usize>,
    /// 同一 section 内紧挨在 run 之前那个采样的 DTS；section 起点为 None。
    before: Option<i64>,
    /// 那个采样的下标，以及它前一个采样的 DTS（决定它最多能回退到哪），或 None。
    before_index: i64,
    before_floor: Option<i64>,
    section: i32,
    /// 被推断或移动过解码时间的采样数（用于日志）。
    pub inferred: i32,
}

impl DtsInference {
    pub fn new(samples: SampleTable) -> Self {
        Self {
            samples,
            run: Vec::new(),
            before: None,
            before_index: -1,
            before_floor: None,
            section: i32::MIN,
            inferred: 0,
        }
    }

    /// 采样 `index` 以 PTS `pts`、DTS `dts` 追加到 `section_of` 段之后调用；`dts_given` 表示
    /// PES 是否自带 DTS。
    pub fn added(&mut self, index: usize, pts: i64, dts: i64, dts_given: bool, section_of: i32) {
        if section_of != self.section {
            self.close(None);
            self.section = section_of;
            self.before = None;
            self.before_index = -1;
            self.before_floor = None;
        }
        if !dts_given || dts > pts {
            self.run.push(index);
            return;
        }
        self.close(Some(dts));
        self.before_floor = self.before;
        self.before = Some(self.samples.dts(index));
        self.before_index = index as i64;
    }

    /// 完全没有真实时间戳的采样（时间由别处外推）：run 不能跨过它。
    pub fn interrupted(&mut self) {
        self.close(None);
        self.before = None;
        self.before_index = -1;
        self.before_floor = None;
    }

    /// section 或流结束。
    pub fn finish(&mut self) {
        self.close(None);
    }

    fn close(&mut self, next: Option<i64>) {
        if self.run.is_empty() {
            return;
        }
        let n = self.run.len();
        let pts: Vec<i64> = (0..n).map(|i| self.samples.pts(self.run[i])).collect();
        let mut sorted = pts.clone();
        sorted.sort_unstable();
        let mut depth = 0i64;
        for i in 0..n {
            depth = depth.max(sorted[i] - pts[i]);
        }
        let mut dts: Vec<i64> = (0..n).map(|i| sorted[i] - depth).collect();
        // run 周围的空间：严格在前一个采样之后、后一个采样之前。
        let mut low = self.before;
        for value in dts.iter_mut() {
            if let Some(l) = low {
                if *value <= l {
                    *value = l + 1;
                }
            }
            low = Some(*value);
        }
        let mut high = next;
        for i in (0..n).rev() {
            let cap = pts[i].min(match high {
                Some(h) => h - 1,
                None => i64::MAX,
            });
            if dts[i] > cap {
                dts[i] = cap;
            }
            high = Some(dts[i]);
        }
        // 前一个采样之后没有空间（它的 DTS 已经顶到第一个采样的 PTS，例如切段器把 B 帧
        // 的 DTS 放晚一帧）：改为把那个采样往回移，最多移到它前一个采样允许的位置。
        if let Some(b) = self.before {
            if self.before_index >= 0 && dts[0] <= b {
                let moved =
                    (dts[0] - 1).max(self.before_floor.unwrap_or(i64::MIN).saturating_add(1));
                if moved < b && moved <= self.samples.pts(self.before_index as usize) {
                    self.samples.set_dts(self.before_index as usize, moved);
                    self.inferred += 1;
                }
            }
        }
        for i in 0..n {
            let index = self.run[i];
            if self.samples.dts(index) != dts[i] {
                self.inferred += 1;
            }
            self.samples.set_dts(index, dts[i]);
        }
        self.before_floor = if n > 1 {
            Some(dts[n - 2])
        } else if self.before_index >= 0 {
            Some(self.samples.dts(self.before_index.max(0) as usize))
        } else {
            None
        };
        self.before = Some(dts[n - 1]);
        self.before_index = self.run[n - 1] as i64;
        self.run.clear();
    }
}

/// 流首个 PES 时间戳之前写入的 `count` 个采样（从 0 按推测帧长计时）：按每帧 `step`
/// 从 `first_dts` 往回排，使它们正好结束在它之前（同 ffmpeg 回填首个时间戳之前的帧）。
/// 永不低于 0（步长相应缩小）。
pub fn back_fill_leading(samples: &SampleTable, count: usize, first_dts: i64, step: i64) {
    if count == 0 || first_dts <= 0 {
        return;
    }
    let s = step.min(first_dts / count as i64);
    if s <= 0 {
        return;
    }
    for i in 0..count {
        let offset = samples.pts(i) - samples.dts(i);
        let d = first_dts - s * (count as i64 - i as i64);
        samples.set_dts(i, d);
        samples.set_pts(i, d + offset);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn run_without_dts_gets_sorted_pts_shifted_by_reorder_depth() {
        let samples = SampleTable::new();
        // 三个仅 PTS 的 B 帧采样（dts_given=false），再加一个带 DTS 的下一帧。
        samples.add(0, 10, 3000, 0, false, 1);
        samples.add(10, 10, 0, 0, true, 1);
        samples.add(20, 10, 4500, 0, false, 1);
        samples.add(30, 10, 6000, 6000, true, 1);
        let mut inf = DtsInference::new(samples.clone());
        inf.added(0, 3000, 0, false, 0);
        inf.added(1, 0, 0, false, 0);
        inf.added(2, 4500, 0, false, 0);
        inf.added(3, 6000, 6000, true, 0);
        // sorted [0,3000,4500], depth 3000 -> [-3000, 0, 1500]
        assert_eq!(samples.dts(0), -3000);
        assert_eq!(samples.dts(1), 0);
        assert_eq!(samples.dts(2), 1500);
        assert_eq!(samples.dts(3), 6000);
        assert_eq!(samples.pts(0), 3000); // PTS 不变
        assert_eq!(inf.inferred, 2); // 只有 dts 实际变化的采样计数
    }

    #[test]
    fn dts_later_than_pts_is_also_a_run_member() {
        let samples = SampleTable::new();
        samples.add(0, 10, 3000, 4000, false, 1);
        samples.add(10, 10, 6000, 6000, true, 1);
        let mut inf = DtsInference::new(samples.clone());
        inf.added(0, 3000, 4000, true, 0); // dts > pts -> 入 run
        inf.added(1, 6000, 6000, true, 0); // 关闭 run
                                           // sorted [3000], depth 0, dts=[3000]，且 cap = min(3000, next-1=5999) => 3000
        assert_eq!(samples.dts(0), 3000);
        assert_eq!(inf.inferred, 1);
    }

    #[test]
    fn section_change_closes_run_and_interrupted_breaks_it() {
        let samples = SampleTable::new();
        samples.add(0, 10, 1000, 0, true, 1);
        samples.add(10, 10, 2000, 0, true, 1);
        samples.add(20, 10, 0, 0, true, 1);
        let mut inf = DtsInference::new(samples.clone());
        inf.added(0, 1000, 0, false, 0); // run
        inf.interrupted(); // 关闭 run，无 next
                           // sorted [1000]，无 next 约束也受 cap=PTS=1000 限制 => dts=1000
        assert_eq!(samples.dts(0), 1000);
        inf.added(1, 2000, 0, false, 0);
        inf.added(2, 0, 0, false, 1); // 新 section 先 close 上一 run，再自己入 run
        assert_eq!(samples.dts(1), 2000);
        inf.finish();
        assert_eq!(samples.dts(2), 0);
        assert_eq!(inf.inferred, 2);
        let _ = samples.pts(2);
    }

    #[test]
    fn backfill_leading_spreads_frames_before_first_pts() {
        let samples = SampleTable::new();
        for i in 0..3i64 {
            samples.add(i * 10, 10, i * 3000, i * 3000, i == 0, 1);
        }
        // 首个 PTS 6000，之前有 3 帧，希望步长不超过 4000 -> s=min(4000, 6000/3=2000)=2000
        back_fill_leading(&samples, 3, 6000, 4000);
        assert_eq!(
            (samples.dts(0), samples.dts(1), samples.dts(2)),
            (0, 2000, 4000)
        );
        assert_eq!(
            (samples.pts(0), samples.pts(1), samples.pts(2)),
            (0, 2000, 4000)
        );

        // 太短的 firstDts 不移动
        let other = SampleTable::new();
        other.add(0, 10, 100, 100, true, 1);
        back_fill_leading(&other, 2, 1, 3000);
        assert_eq!(other.dts(0), 100);
    }
}
