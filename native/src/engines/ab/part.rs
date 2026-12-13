//! 上游 `part/RangedPart.kt` / `part/PartSplitSupport.kt` 的逐行移植。
//!
//! 分片用闭区间表示；`current` 是下一个要写入的位置，完成的判据是
//! `current == to + 1`。`safe_zone` 表示已经切给本分片、可以安全读取的右边界，
//! 新分片只能从安全区右侧切出，避免两个分片同时写同一段文件。

use serde::{Deserialize, Serialize};

/// 上游 `PartSplitSupport.SAFE_ZONE_SIZE = 128 * 8192`。
pub const SAFE_ZONE_SIZE: i64 = 128 * 8192;

/// 上游 `PartDownloadStatus`：分片当前阶段。
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum PartDownloadStatus {
    #[default]
    Idle,
    Canceled(String),
    Completed,
    Connecting,
    ReceivingData,
}

impl PartDownloadStatus {
    pub fn is_active(&self) -> bool {
        matches!(self, Self::Connecting | Self::ReceivingData)
    }

    pub fn is_inactive(&self) -> bool {
        !self.is_active()
    }
}

/// 上游 `DownloadPart` 接口的 Rust 表达；`RangedPart` 与 `MediaSegment` 都实现它。
pub trait DownloadPart {
    fn current(&self) -> i64;
    fn set_current(&mut self, current: i64);
    fn status(&self) -> &PartDownloadStatus;
    fn set_status(&mut self, status: PartDownloadStatus);
    fn is_completed(&self) -> bool;
    fn percent(&self) -> Option<i64>;
    fn how_much_proceed(&self) -> i64;
    fn reset_current(&mut self);
    fn id(&self) -> i64;
}

/// 上游 `RangedPart`。
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct RangedPart {
    pub from: i64,
    pub to: Option<i64>,
    pub current: i64,
    #[serde(skip)]
    pub status: PartDownloadStatus,
}

impl RangedPart {
    pub fn new(from: i64, to: Option<i64>) -> Self {
        Self {
            from,
            to,
            current: from,
            status: PartDownloadStatus::Idle,
        }
    }

    pub fn how_much_proceed(&self) -> i64 {
        self.current - self.from
    }

    pub fn reset_current(&mut self) {
        self.current = self.from;
    }

    pub fn remaining_length(&self) -> Option<i64> {
        self.to.map(|to| (to - self.current) + 1)
    }

    pub fn part_length(&self) -> Option<i64> {
        self.to.map(|to| (to - self.from) + 1)
    }

    pub fn percent(&self) -> Option<i64> {
        let length = self.part_length()?;
        if length == 0 {
            return None;
        }
        Some(self.how_much_proceed() * 100 / length)
    }

    /// 闭区间：写完 `to` 后 `current` 变成 `to + 1`。
    pub fn is_completed(&self) -> bool {
        self.to.map(|to| self.current == to + 1).unwrap_or(false)
    }

    /// 未知末尾的分片在收尾时把 `to` 钉到已收到的最后一个字节。
    pub fn set_blind_as_completed(&mut self) {
        self.to = Some(self.current - 1);
    }

    pub fn range(&self) -> Option<std::ops::RangeInclusive<i64>> {
        self.to.map(|to| self.from..=to)
    }

    pub fn is_blind(&self) -> bool {
        self.to.is_none()
    }

    pub fn id(&self) -> i64 {
        self.from
    }
}

impl DownloadPart for RangedPart {
    fn current(&self) -> i64 {
        self.current
    }

    fn set_current(&mut self, current: i64) {
        self.current = current;
    }

    fn status(&self) -> &PartDownloadStatus {
        &self.status
    }

    fn set_status(&mut self, status: PartDownloadStatus) {
        self.status = status;
    }

    fn is_completed(&self) -> bool {
        RangedPart::is_completed(self)
    }

    fn percent(&self) -> Option<i64> {
        RangedPart::percent(self)
    }

    fn how_much_proceed(&self) -> i64 {
        RangedPart::how_much_proceed(self)
    }

    fn reset_current(&mut self) {
        RangedPart::reset_current(self);
    }

    fn id(&self) -> i64 {
        RangedPart::id(self)
    }
}

/// 上游 `MediaSegment`（HLS 分片）。
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MediaSegment {
    pub segment_index: i64,
    pub link: String,
    pub duration: f64,
    pub is_completed: bool,
    pub length: Option<i64>,
    pub current: i64,
    #[serde(skip)]
    pub status: PartDownloadStatus,
}

impl MediaSegment {
    pub fn new(segment_index: i64, link: impl Into<String>, duration: f64) -> Self {
        Self {
            segment_index,
            link: link.into(),
            duration,
            is_completed: false,
            length: None,
            current: 0,
            status: PartDownloadStatus::Idle,
        }
    }
}

impl DownloadPart for MediaSegment {
    fn current(&self) -> i64 {
        self.current
    }

    fn set_current(&mut self, current: i64) {
        self.current = current;
    }

    fn status(&self) -> &PartDownloadStatus {
        &self.status
    }

    fn set_status(&mut self, status: PartDownloadStatus) {
        self.status = status;
    }

    fn is_completed(&self) -> bool {
        self.is_completed
    }

    fn percent(&self) -> Option<i64> {
        let length = self.length?;
        if length == 0 {
            return None;
        }
        Some(self.current * 100 / length)
    }

    fn how_much_proceed(&self) -> i64 {
        self.current
    }

    fn reset_current(&mut self) {
        self.current = 0;
    }

    fn id(&self) -> i64 {
        self.segment_index
    }
}

/// 上游 `Parts`：可持久化的分片列表。
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type")]
pub enum Parts {
    #[serde(rename = "ranges")]
    Ranges { list: Vec<RangedPart> },
    #[serde(rename = "mediaSegments")]
    MediaSegments { list: Vec<MediaSegment> },
}

/// 上游 `PartSplitSupport`：安全区推进与对半分裂。
#[derive(Clone, Debug)]
pub struct PartSplitSupport {
    pub part: RangedPart,
    pub safe_zone: i64,
    pub min_part_size: i64,
}

impl PartSplitSupport {
    pub fn new(part: RangedPart, min_part_size: i64) -> Self {
        let safe_zone = part.current - 1;
        Self {
            part,
            safe_zone,
            min_part_size,
        }
    }

    pub fn remaining_safe(&self) -> i64 {
        (self.safe_zone + 1 - self.part.current).max(0)
    }

    /// 上游 `howMuchCanRead(expandToBufferSize, tryToExtendSafeZone)`。
    /// `try_to_extend_safe_zone` 默认为 `expand_to_buffer_size != None`，
    /// 这里显式传入以保留上游“传了大小但明确不扩展”的分支。
    pub fn how_much_can_read(
        &mut self,
        expand_to_buffer_size: Option<i64>,
        try_to_extend_safe_zone: bool,
    ) -> i64 {
        let default_remaining = self.remaining_safe();
        if try_to_extend_safe_zone {
            if let Some(buffer_size) = expand_to_buffer_size {
                if default_remaining < buffer_size && self.extend_safe_zone() {
                    return self.remaining_safe();
                }
            } else if default_remaining == 0 && self.extend_safe_zone() {
                return self.remaining_safe();
            }
        }
        default_remaining
    }

    /// HTTP 分片下载器的实际调用形态：总是尝试扩展。
    pub fn how_much_can_read_for_buffer(&mut self, buffer_size: i64) -> i64 {
        self.how_much_can_read(Some(buffer_size), true)
    }

    /// 把安全区向右推进 `min(剩余长度, SAFE_ZONE_SIZE)`，到分片末尾为止。
    pub fn extend_safe_zone(&mut self) -> bool {
        let remaining = self.part.remaining_length().unwrap_or(i64::MAX);
        if remaining == 0 {
            return false;
        }
        let old_safe_zone = self.safe_zone;
        let new_safe_zone = old_safe_zone
            .saturating_add(remaining.min(SAFE_ZONE_SIZE))
            .min(self.part.to.unwrap_or(i64::MAX));
        if old_safe_zone == new_safe_zone {
            return false;
        }
        self.safe_zone = new_safe_zone;
        true
    }

    fn divide_delta(delta: i64) -> i64 {
        (delta / 2) + delta % 2
    }

    /// 从安全区右侧切出后半段；切不动时返回 `None`。
    pub fn split_part(&mut self) -> Option<RangedPart> {
        if !self.can_split() {
            return None;
        }
        let to = self.part.to?;
        let delta = to - self.safe_zone;
        let safe_zone_to_end = self.safe_zone + Self::divide_delta(delta);
        if safe_zone_to_end + 1 > to {
            return None;
        }
        let new_part = RangedPart::new(safe_zone_to_end + 1, Some(to));
        self.part.to = Some(safe_zone_to_end);
        Some(new_part)
    }

    pub fn can_split(&self) -> bool {
        let Some(to) = self.part.to else {
            return false;
        };
        let delta = to - self.safe_zone;
        Self::divide_delta(delta) >= self.min_part_size
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ranged_part_progress_and_completion() {
        let mut part = RangedPart::new(100, Some(199));
        assert_eq!(part.remaining_length(), Some(100));
        assert_eq!(part.part_length(), Some(100));
        part.current = 150;
        assert_eq!(part.how_much_proceed(), 50);
        assert_eq!(part.percent(), Some(50));
        part.current = 200;
        assert!(part.is_completed());
        assert_eq!(part.range(), Some(100..=199));
        part.reset_current();
        assert_eq!(part.current, 100);
    }

    #[test]
    fn blind_part_completes_at_current_minus_one() {
        let mut part = RangedPart::new(0, None);
        part.current = 42;
        assert!(part.is_blind());
        assert!(!part.is_completed());
        assert_eq!(part.remaining_length(), None);
        part.set_blind_as_completed();
        assert_eq!(part.to, Some(41));
        assert!(part.is_completed());
    }

    #[test]
    fn split_takes_right_half_after_safe_zone() {
        let mut support = PartSplitSupport::new(RangedPart::new(0, Some(99)), 10);
        assert!(support.can_split());
        let new_part = support.split_part().unwrap();
        assert_eq!(support.part.to, Some(49));
        assert_eq!(new_part.from, 50);
        assert_eq!(new_part.to, Some(99));
        assert_eq!(new_part.current, 50);
        assert_eq!(support.safe_zone, -1);

        let mut moved = PartSplitSupport::new(
            RangedPart {
                from: 0,
                to: Some(99),
                current: 60,
                status: PartDownloadStatus::Idle,
            },
            10,
        );
        let right = moved.split_part().unwrap();
        assert_eq!(moved.part.to, Some(79));
        assert_eq!(right.from, 80);
    }

    #[test]
    fn split_is_blocked_for_blind_or_too_small_parts() {
        let mut blind = PartSplitSupport::new(RangedPart::new(0, None), 10);
        assert!(!blind.can_split());
        assert!(blind.split_part().is_none());

        let mut small = PartSplitSupport::new(RangedPart::new(0, Some(15)), 10);
        assert!(!small.can_split());
        assert!(small.split_part().is_none());
    }

    #[test]
    fn safe_zone_extends_by_at_most_one_window() {
        let mut support = PartSplitSupport::new(RangedPart::new(0, Some(SAFE_ZONE_SIZE * 2)), 1);
        assert_eq!(support.remaining_safe(), 0);
        assert!(support.extend_safe_zone());
        assert_eq!(support.safe_zone, SAFE_ZONE_SIZE - 1);
        assert_eq!(support.remaining_safe(), SAFE_ZONE_SIZE);
        assert!(support.extend_safe_zone());
        assert_eq!(support.safe_zone, SAFE_ZONE_SIZE * 2 - 1);
    }

    #[test]
    fn how_much_can_read_extends_when_buffer_is_larger() {
        let mut support = PartSplitSupport::new(RangedPart::new(0, Some(99)), 10);
        assert_eq!(support.how_much_can_read(None, false), 0);
        assert_eq!(support.how_much_can_read_for_buffer(50), 100);
        assert_eq!(support.how_much_can_read_for_buffer(50), 100);

        let mut explicit = PartSplitSupport::new(RangedPart::new(0, Some(99)), 10);
        assert_eq!(explicit.how_much_can_read(None, true), 100);
    }

    #[test]
    fn completed_part_does_not_extend_safe_zone() {
        let mut support = PartSplitSupport::new(RangedPart::new(0, Some(9)), 1);
        support.part.current = 10;
        assert_eq!(support.remaining_safe(), 0);
        assert!(!support.extend_safe_zone());
    }

    #[test]
    fn status_classification_and_media_segment() {
        assert!(PartDownloadStatus::Connecting.is_active());
        assert!(PartDownloadStatus::ReceivingData.is_active());
        assert!(PartDownloadStatus::Completed.is_inactive());
        assert!(PartDownloadStatus::Canceled("x".into()).is_inactive());

        let mut segment = MediaSegment::new(3, "https://example.com/seg.ts", 4.5);
        assert_eq!(segment.id(), 3);
        assert_eq!(segment.how_much_proceed(), 0);
        segment.length = Some(200);
        segment.current = 50;
        assert_eq!(segment.percent(), Some(25));
        segment.is_completed = true;
        assert!(segment.is_completed());
        segment.reset_current();
        assert_eq!(segment.current, 0);
    }

    #[test]
    fn parts_enum_clones_both_variants() {
        let ranges = Parts::Ranges {
            list: vec![RangedPart::new(0, Some(9))],
        };
        assert_eq!(ranges.clone(), ranges);
        let segments = Parts::MediaSegments {
            list: vec![MediaSegment::new(0, "a.ts", 1.0)],
        };
        assert_eq!(segments.clone(), segments);
    }
}
