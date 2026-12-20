//! 逐行移植自 XDM `media/muxer/transmux/sample/RemuxCheck.kt`：
//! 写容器前检查 `Timeline.prepare` 之后的采样时序；硬问题在存在无损整文件回退时拒绝重封装。
//!
//! 上游：XDM https://github.com/subhra74/xdm
//! Copyright 2026 Subhra Das Gupta
//! SPDX-License-Identifier: GPL-3.0-or-later WITH AdditionRef-XDM-Android-Official-Store-Builds
//! 本项目按 AGPL-3.0-or-later 兼容方式并入，保留上游版权与许可声明。

use std::fmt;
use std::sync::atomic::{AtomicBool, Ordering};

use super::sample_codec::Codec;
use super::sample_track::Track;

/// 在解码顺序往回数多少个采样内查找重复的呈现时间。
const PTS_WINDOW: usize = 32;

static ENFORCE: AtomicBool = AtomicBool::new(true);

/// 上游 `RemuxCheck.enforce`：硬问题时抛出（这里返回 Err）而不是只记录。
pub fn enforce() -> bool {
    ENFORCE.load(Ordering::SeqCst)
}

pub fn set_enforce(value: bool) {
    ENFORCE.store(value, Ordering::SeqCst);
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Check {
    DtsBack,
    DtsRepeat,
    PtsBeforeDts,
    CtsRange,
    PtsRepeat,
    InputPtsRepeat,
    UnmarkedJump,
    GuessedTimestamps,
}

impl Check {
    pub fn hard(self) -> bool {
        matches!(
            self,
            Check::DtsBack
                | Check::DtsRepeat
                | Check::PtsBeforeDts
                | Check::CtsRange
                | Check::PtsRepeat
        )
    }

    pub fn what(self) -> &'static str {
        match self {
            Check::DtsBack => "decode time goes back",
            Check::DtsRepeat => "decode time repeats (zero duration)",
            Check::PtsBeforeDts => "presented before decoded",
            Check::CtsRange => "composition offset outside 32 bits",
            Check::PtsRepeat => "presentation time repeats",
            Check::InputPtsRepeat => "presentation time repeats in the input's own timing",
            Check::UnmarkedJump => {
                "small backward jump repaired in a stream not marked discontinuous"
            }
            Check::GuessedTimestamps => "many frames with guessed timestamps",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Finding {
    pub track: i32,
    pub codec: Codec,
    pub check: Check,
    pub first_sample: i32,
    pub count: i32,
    pub detail: String,
}

impl Finding {
    pub fn hard(&self) -> bool {
        self.check.hard()
    }
}

impl fmt::Display for Finding {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "track {} ({}): {}, {} sample{} from #{}",
            self.track,
            self.codec,
            self.check.what(),
            self.count,
            if self.count == 1 { "" } else { "s" },
            self.first_sample
        )?;
        if !self.detail.is_empty() {
            write!(f, "; {}", self.detail)?;
        }
        Ok(())
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RemuxCheckException {
    pub message: String,
}

impl fmt::Display for RemuxCheckException {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for RemuxCheckException {}

/// 上游 `RemuxCheck` 命名空间。
pub struct RemuxCheck;

impl RemuxCheck {
    /// 检查并返回 findings；硬问题且 `enforce` 开启、提供 `fallback` 且其返回 true 时返回 Err。
    pub fn review(
        tracks: &[Track],
        mp4: bool,
        mut fallback: Option<&mut dyn FnMut() -> bool>,
    ) -> Result<Vec<Finding>, RemuxCheckException> {
        let findings = Self::run(tracks, mp4);
        let Some(hard) = findings.iter().find(|finding| finding.hard()) else {
            return Ok(findings);
        };
        if enforce() && fallback.is_some() && fallback.as_mut().unwrap()() {
            return Err(RemuxCheckException {
                message: hard.to_string(),
            });
        }
        Ok(findings)
    }

    /// 各轨按顺序发现的时序问题；时序正常时为空。
    pub fn run(tracks: &[Track], mp4: bool) -> Vec<Finding> {
        let mut out = Vec::new();
        for (index, track) in tracks.iter().enumerate() {
            if track.samples.is_empty() {
                continue;
            }
            check_track(index + 1, track, mp4, &mut out);
        }
        out
    }
}

struct Tally {
    check: Check,
    first: i32,
    count: i32,
    worst: i64,
}

impl Tally {
    fn new(check: Check) -> Self {
        Self {
            check,
            first: -1,
            count: 0,
            worst: 0,
        }
    }

    fn hit(&mut self, i: usize, size: i64) {
        if self.first < 0 {
            self.first = i as i32;
        }
        self.count += 1;
        if size > self.worst {
            self.worst = size;
        }
    }
}

fn ticks(v: i64, timescale: i32) -> String {
    format!("{:.3} s", v as f64 / timescale.max(1) as f64)
}

fn check_track(number: usize, track: &Track, mp4: bool, out: &mut Vec<Finding>) {
    let s = &track.samples;
    let n = s.size();
    let mut back = Tally::new(Check::DtsBack);
    let mut repeat = Tally::new(Check::DtsRepeat);
    let mut early = Tally::new(Check::PtsBeforeDts);
    let mut range = Tally::new(Check::CtsRange);
    let mut pts_repeat = Tally::new(if track.composition_may_precede_decode {
        Check::InputPtsRepeat
    } else {
        Check::PtsRepeat
    });
    // 仅呈现时间的轨道（Matroska 输入）存 DTS=PTS，B 帧之间会乱序。
    let decode_checks = !track.pts_only;
    let mut ring = [0i64; PTS_WINDOW];
    let mut prev_dts = 0i64;
    for i in 0..n {
        let pts = s.pts(i);
        let dts = s.dts(i);
        if decode_checks && i > 0 {
            if dts < prev_dts {
                back.hit(i, prev_dts - dts);
            } else if dts == prev_dts {
                repeat.hit(i, 0);
            }
        }
        if decode_checks && pts < dts && !track.composition_may_precede_decode {
            early.hit(i, dts - pts);
        }
        if mp4 {
            let cts = pts - dts;
            if cts > i32::MAX as i64 || cts < i32::MIN as i64 {
                let magnitude = cts.unsigned_abs().min(i64::MAX as u64) as i64;
                range.hit(i, magnitude);
            }
        }
        for k in 1..=i.min(PTS_WINDOW - 1) {
            if ring[(i - k) % PTS_WINDOW] == pts {
                pts_repeat.hit(i, k as i64);
                break;
            }
        }
        ring[i % PTS_WINDOW] = pts;
        prev_dts = dts;
    }
    for tally in [&back, &repeat, &early, &range, &pts_repeat] {
        if tally.count == 0 {
            continue;
        }
        let detail = match tally.check {
            Check::DtsBack | Check::PtsBeforeDts => {
                format!("up to {}", ticks(tally.worst, track.timescale))
            }
            Check::PtsRepeat | Check::InputPtsRepeat => {
                format!("within {} samples", tally.worst)
            }
            _ => String::new(),
        };
        out.push(Finding {
            track: number as i32,
            codec: track.codec,
            check: tally.check,
            first_sample: tally.first,
            count: tally.count,
            detail,
        });
    }
    let jump = track.unmarked_jump_back;
    if jump >= 1 && jump < track.timescale as i64 {
        out.push(Finding {
            track: number as i32,
            codec: track.codec,
            check: Check::UnmarkedJump,
            first_sample: -1,
            count: 1,
            detail: ticks(jump, track.timescale),
        });
    }
    let guessed = track.guessed_timestamps as i64;
    if track.codec.is_video() && guessed > 0 && guessed < n as i64 && guessed * 100 > n as i64 {
        out.push(Finding {
            track: number as i32,
            codec: track.codec,
            check: Check::GuessedTimestamps,
            first_sample: -1,
            count: track.guessed_timestamps,
            detail: format!("of {} frames", n),
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engines::xdm::sample_track::SampleTable;
    use std::sync::Mutex;

    static ENFORCE_LOCK: Mutex<()> = Mutex::new(());

    fn track(codec: Codec, pts: &[i64], dts: &[i64]) -> Track {
        let track = Track::new(codec);
        for i in 0..pts.len() {
            track
                .samples
                .add(i as i64 * 10, 10, pts[i], dts[i], i == 0, 1);
        }
        track
    }

    #[test]
    fn healthy_tracks_have_no_findings() {
        let video = track(Codec::H264, &[0, 3000, 6000], &[0, 3000, 6000]);
        let audio = track(Codec::Aac, &[0, 1024, 2048], &[0, 1024, 2048]);
        assert!(RemuxCheck::run(&[video, audio], true).is_empty());
    }

    #[test]
    fn hard_timing_findings_are_reported_in_track_order() {
        // 回退、重复、提前呈现、重复呈现
        let video = track(Codec::H264, &[0, 0, 100, 0], &[0, 3000, 3000, 2000]);
        let findings = RemuxCheck::run(std::slice::from_ref(&video), false);
        let checks: Vec<Check> = findings.iter().map(|f| f.check).collect();
        assert!(checks.contains(&Check::DtsRepeat));
        assert!(checks.contains(&Check::DtsBack));
        assert!(checks.contains(&Check::PtsBeforeDts));
        assert!(checks.contains(&Check::PtsRepeat));
        assert!(findings.iter().all(|f| f.track == 1 && f.hard()));
        // DTS 重复从第 2 个采样开始（dts=3000 两次）
        let repeat = findings
            .iter()
            .find(|f| f.check == Check::DtsRepeat)
            .unwrap();
        assert_eq!(repeat.first_sample, 2);
        assert_eq!(repeat.count, 1);
    }

    #[test]
    fn composition_may_precede_decode_and_pts_only_soften_checks() {
        let mut video = track(Codec::H264, &[0, 0, -3000, 3000], &[0, 3000, 3000, 0]);
        video.composition_may_precede_decode = true;
        video.pts_only = true; // 关闭 DTS 检查
        let findings = RemuxCheck::run(std::slice::from_ref(&video), false);
        assert_eq!(findings.len(), 1);
        assert_eq!(findings[0].check, Check::InputPtsRepeat);
        assert!(!findings[0].hard());
    }

    #[test]
    fn mp4_rejects_composition_offsets_beyond_32_bits() {
        let mut video = track(Codec::H264, &[0, 2_500_000_000], &[0, 0]);
        video.samples.set_pts(1, 3_000_000_000);
        let findings = RemuxCheck::run(std::slice::from_ref(&video), true);
        let range = findings
            .iter()
            .find(|f| f.check == Check::CtsRange)
            .unwrap();
        assert!(range.hard());
        assert_eq!(range.first_sample, 1);
        assert_eq!(range.count, 1);
    }

    #[test]
    fn unmarked_jump_and_guessed_timestamps_are_soft_findings() {
        let mut video = track(Codec::H264, &[0, 3000, 6000, 9000], &[0, 3000, 6000, 9000]);
        video.unmarked_jump_back = 900; // < timescale 90000
        video.guessed_timestamps = 3; // 3/4 > 0% 且 < n
        let findings = RemuxCheck::run(std::slice::from_ref(&video), false);
        assert_eq!(findings.len(), 2);
        let jump = findings
            .iter()
            .find(|f| f.check == Check::UnmarkedJump)
            .unwrap();
        assert!(!jump.hard());
        assert_eq!(jump.detail, "0.010 s");
        let guessed = findings
            .iter()
            .find(|f| f.check == Check::GuessedTimestamps)
            .unwrap();
        assert_eq!(guessed.count, 3);
        assert_eq!(guessed.detail, "of 4 frames");
    }

    #[test]
    fn review_enforces_hard_findings_only_with_fallback() {
        let _guard = ENFORCE_LOCK.lock().unwrap();
        set_enforce(true);
        let video = track(Codec::H264, &[0, 0], &[0, 0]);
        let soft = track(Codec::Aac, &[0, 1000], &[0, 1000]);
        assert!(RemuxCheck::review(&[soft], false, Some(&mut || true)).is_ok());
        let mut fallback_calls = 0;
        let error = RemuxCheck::review(
            std::slice::from_ref(&video),
            false,
            Some(&mut || {
                fallback_calls += 1;
                true
            }),
        )
        .unwrap_err();
        assert_eq!(fallback_calls, 1);
        assert!(error.message.contains("decode time repeats"));
        assert!(
            RemuxCheck::review(std::slice::from_ref(&video), false, Some(&mut || false)).is_ok()
        );
        assert!(RemuxCheck::review(std::slice::from_ref(&video), false, None).is_ok());

        set_enforce(false);
        let mut called = false;
        assert!(RemuxCheck::review(
            std::slice::from_ref(&video),
            false,
            Some(&mut || {
                called = true;
                true
            })
        )
        .is_ok());
        assert!(!called);
        set_enforce(true);
    }

    #[test]
    fn duplicate_pts_is_seen_within_window_only() {
        let mut pts = vec![0i64; 40];
        for i in 0..40 {
            pts[i] = i as i64 * 1000;
        }
        pts[35] = pts[5]; // 相隔 30 个采样，仍在 32 窗口内（实际比较最多 31 步）
        let dts: Vec<i64> = (0..40).map(|i| i * 1000).collect();
        let t = track(Codec::H264, &pts, &dts);
        let findings = RemuxCheck::run(&[t], false);
        let repeat = findings
            .iter()
            .find(|f| f.check == Check::PtsRepeat)
            .unwrap();
        assert_eq!(repeat.first_sample, 35);
        assert_eq!(repeat.count, 1);

        let mut pts = vec![0i64; 50];
        for i in 0..50 {
            pts[i] = i as i64 * 1000;
        }
        pts[40] = pts[0]; // 40 步之前，超出窗口
        let dts: Vec<i64> = (0..50).map(|i| i * 1000).collect();
        let mut t = track(Codec::H264, &pts, &dts);
        // 允许呈现早于解码，避免 pts<dts 触发另一项硬问题，只验证“超窗不报重复”。
        t.composition_may_precede_decode = true;
        assert!(RemuxCheck::run(&[t], false).is_empty());
        let _ = SampleTable::new();
    }
}
