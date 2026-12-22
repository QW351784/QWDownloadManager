//! 逐行移植自 JDownloader 2 `src/jd/plugins/download/raf/FileBytesMap.java`：
//! 已写入字节区间表（合并/重叠处理、`skippable`、`getUnMarkedAreas`、`getSize`、
//! `markedBytes` 记账、`FileBytesMapView` 快照恢复）。
//! 上游 Copyright (C) 2009 JD-Team support@jdownloader.org（GPL-3.0，按 AGPL-3.0-or-later 兼容移植）。

use std::fmt;

#[derive(Clone, Debug, PartialEq, Eq)]
struct FileBytesMapEntry {
    begin: i64,
    length: i64,
    end: i64,
}

impl FileBytesMapEntry {
    fn new(begin: i64, length: i64) -> Result<Self, BytesMapError> {
        if length < 0 {
            return Err(BytesMapError::NegativeLength);
        }
        let mut entry = Self {
            begin,
            length: 0,
            end: 0,
        };
        entry.modify_length(length);
        Ok(entry)
    }

    fn update_end(&mut self) {
        self.end = self.begin + self.length - 1;
    }

    fn modify_length(&mut self, length: i64) {
        self.length += length;
        self.update_end();
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BytesMapError {
    NegativeLength,
    InvalidLength,
    MarkBeyondFinalSize { final_size: i64, mark_end: i64 },
}

impl fmt::Display for BytesMapError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NegativeLength => write!(f, "length is negative"),
            Self::InvalidLength => write!(f, "invalid length"),
            Self::MarkBeyondFinalSize {
                final_size,
                mark_end,
            } => write!(f, "invalid mark:finalSize:{final_size}|markEnd:{mark_end}"),
        }
    }
}

/// 对应 `FileBytesMap.FileBytesMapView` 快照（finalSize + markedAreas + marked + size）。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FileBytesMapView {
    pub final_size: i64,
    pub marked_areas: Vec<[i64; 2]>,
    pub marked: i64,
    pub size: i64,
}

impl FileBytesMapView {
    pub fn unmarked_bytes(&self) -> i64 {
        self.size.max(0) - self.marked
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct FileBytesMap {
    entries: Vec<FileBytesMapEntry>,
    final_size: i64,
    marked_bytes: i64,
}

impl FileBytesMap {
    pub fn new() -> Self {
        Self {
            entries: Vec::new(),
            final_size: -1,
            marked_bytes: 0,
        }
    }

    pub fn final_size(&self) -> i64 {
        self.final_size
    }

    pub fn set_final_size(&mut self, final_size: i64) {
        self.final_size = final_size.max(-1);
    }

    pub fn reset_marked_bytes_live(&mut self) {
        self.marked_bytes = 0;
    }

    /// 对应 `set(FileBytesMapView)`：reset 后按 view 的 finalSize 和 markedAreas 重建。
    pub fn set_from_view(&mut self, view: &FileBytesMapView) -> Result<(), BytesMapError> {
        self.reset();
        self.set_final_size(view.final_size);
        for area in &view.marked_areas {
            self.mark(area[0], area[1])?;
        }
        Ok(())
    }

    /// 对应 `set(FileBytesMap)`。
    pub fn set_from_map(&mut self, other: &FileBytesMap) -> Result<(), BytesMapError> {
        self.reset();
        self.set_final_size(other.final_size);
        let entries = other.entries.clone();
        for entry in entries {
            self.mark(entry.begin, entry.length)?;
        }
        Ok(())
    }

    pub fn view(&self) -> FileBytesMapView {
        FileBytesMapView {
            final_size: self.final_size,
            marked_areas: self
                .entries
                .iter()
                .map(|entry| [entry.begin, entry.length])
                .collect(),
            marked: self.marked_bytes,
            size: self.get_size(),
        }
    }

    /// 对应 `skippable(begin, length)`：返回与已标记区间重叠的字节数（从 begin 起可跳过多少）。
    pub fn skippable(&self, marked_area_begin: i64, marked_area_length: i64) -> i64 {
        let marked_area_end = marked_area_begin + marked_area_length - 1;
        for entry in &self.entries {
            if marked_area_begin >= entry.begin && marked_area_begin <= entry.end {
                if marked_area_end <= entry.end {
                    return marked_area_length;
                }
                return entry.end - marked_area_begin + 1;
            }
        }
        0
    }

    /// 对应 `mark(begin, length)`：返回实际新标记的字节数；与已有区间完全重叠时返回
    /// 负的 `-length`（上游 `return -markedAreaLength`）。
    pub fn mark(
        &mut self,
        marked_area_begin: i64,
        mut marked_area_length: i64,
    ) -> Result<i64, BytesMapError> {
        if marked_area_length <= 0 {
            return Err(BytesMapError::InvalidLength);
        }
        let marked_area_end = marked_area_begin + marked_area_length - 1;
        if self.final_size >= 0 && marked_area_end + 1 > self.final_size {
            return Err(BytesMapError::MarkBeyondFinalSize {
                final_size: self.final_size,
                mark_end: marked_area_end + 1,
            });
        }
        let mut check_overlap_index: Option<usize> = None;
        for index in 0..self.entries.len() {
            let (entry_begin, entry_end) = {
                let entry = &self.entries[index];
                (entry.begin, entry.end)
            };
            if marked_area_begin >= entry_begin && marked_area_begin <= entry_end {
                if marked_area_end <= entry_end {
                    return Ok(-marked_area_length);
                }
                marked_area_length = marked_area_end - entry_end;
                self.entries[index].modify_length(marked_area_length);
                self.marked_bytes += marked_area_length;
                check_overlap_index = Some(index);
                break;
            } else if marked_area_begin == entry_end + 1 {
                self.entries[index].modify_length(marked_area_length);
                self.marked_bytes += marked_area_length;
                check_overlap_index = Some(index);
                break;
            }
        }
        if let Some(index) = check_overlap_index {
            if index < self.entries.len() - 1 {
                let mut base_entry = self.entries[index].clone();
                let mut cursor = index + 1;
                while cursor < self.entries.len() {
                    let next_entry = self.entries[cursor].clone();
                    if base_entry.end >= next_entry.begin {
                        self.entries.remove(cursor);
                        if next_entry.end <= base_entry.end {
                            self.marked_bytes -= next_entry.length;
                            marked_area_length -= next_entry.length;
                        } else {
                            let marked_bytes_offset = base_entry.end - next_entry.begin + 1;
                            self.marked_bytes -= marked_bytes_offset;
                            let length_offset = next_entry.end - base_entry.end;
                            base_entry.modify_length(length_offset);
                            marked_area_length += length_offset;
                        }
                    } else if next_entry.begin == base_entry.end + 1 {
                        self.entries.remove(cursor);
                        base_entry.modify_length(next_entry.length);
                        marked_area_length += next_entry.length;
                    } else {
                        break;
                    }
                }
                self.entries[index] = base_entry;
            }
            return Ok(marked_area_length);
        }
        let entry = FileBytesMapEntry::new(marked_area_begin, marked_area_length)?;
        self.entries.push(entry);
        self.marked_bytes += marked_area_length;
        self.entries.sort_by_key(|entry| entry.begin);
        Ok(marked_area_length)
    }

    /// 对应 `getUnMarkedAreas()`：返回 `[begin, end]`，末尾开放时为 `[begin, -1]`。
    pub fn unmarked_areas(&self) -> Vec<[i64; 2]> {
        let mut result = Vec::new();
        for index in 0..self.entries.len() {
            let current = &self.entries[index];
            let unmarked_begin = current.end + 1;
            if index + 1 < self.entries.len() {
                let next = &self.entries[index + 1];
                result.push([unmarked_begin, next.begin - 1]);
            } else if self.final_size >= 0 {
                if unmarked_begin < self.final_size {
                    result.push([unmarked_begin, self.final_size - 1]);
                }
            } else {
                result.push([unmarked_begin, -1]);
            }
        }
        if self.entries.is_empty() {
            if self.final_size == 0 {
                return result;
            } else if self.final_size > 0 {
                result.push([0, self.final_size - 1]);
            } else {
                result.push([0, -1]);
            }
        }
        result
    }

    /// 对应 `reset()`：清空 entries、markedBytes，finalSize 置 -1。
    pub fn reset(&mut self) {
        self.entries.clear();
        self.marked_bytes = 0;
        self.final_size = -1;
    }

    /// 对应 `getSize()`：已知 finalSize 时优先，否则取最后一个 entry 的 end+1。
    pub fn get_size(&self) -> i64 {
        if self.final_size >= 0 {
            return self.final_size;
        }
        if let Some(last) = self.entries.last() {
            return last.end + 1;
        }
        -1
    }

    pub fn get_unmarked_bytes(&self) -> i64 {
        self.get_size().max(0) - self.marked_bytes
    }

    pub fn marked_bytes_live(&self) -> i64 {
        self.marked_bytes
    }

    /// 对应 `getMarkedBytes()`：重新逐项累加（与 live 记账互相校验）。
    pub fn get_marked_bytes(&self) -> i64 {
        self.entries.iter().map(|entry| entry.length).sum()
    }

    pub fn entry_ranges(&self) -> Vec<(i64, i64, i64)> {
        self.entries
            .iter()
            .map(|entry| (entry.begin, entry.end, entry.length))
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mark_and_skippable_match_upstream_main_example() {
        let mut map = FileBytesMap::new();
        map.set_final_size(100);
        assert_eq!(map.mark(0, 10).unwrap(), 10);
        assert_eq!(map.marked_bytes_live(), 10);
        assert_eq!(map.get_marked_bytes(), 10);
        assert_eq!(map.get_size(), 100);
        assert_eq!(map.get_unmarked_bytes(), 90);
        assert_eq!(map.skippable(4, 10), 6);
        assert_eq!(map.skippable(0, 10), 10);
        assert_eq!(map.skippable(10, 5), 0);
        assert_eq!(map.unmarked_areas(), vec![[10, 99]]);
        assert_eq!(map.entry_ranges(), vec![(0, 9, 10)]);
    }

    #[test]
    fn mark_extends_merges_and_handles_full_and_partial_overlap() {
        let mut map = FileBytesMap::new();
        map.set_final_size(100);
        map.mark(10, 5).unwrap(); // 10-14
        assert_eq!(map.mark(10, 5).unwrap(), -5); // 完全重叠
        assert_eq!(map.mark(12, 5).unwrap(), 2); // 12-16 仅 15-16 新增
        assert_eq!(map.entry_ranges(), vec![(10, 16, 7)]);
        assert_eq!(map.marked_bytes_live(), 7);

        // begin=5 既不在 10-16 内也不紧邻 16+1，上游新建独立区间 5-9（不向前合并）。
        assert_eq!(map.mark(5, 5).unwrap(), 5);
        assert_eq!(map.entry_ranges(), vec![(5, 9, 5), (10, 16, 7)]);
        assert_eq!(map.marked_bytes_live(), 12);

        map.mark(22, 3).unwrap(); // 22-24
        assert_eq!(map.marked_bytes_live(), 15);
        // 相邻 entry（5-9 与 10-16）按上游算法会产出 [10,9] 的空区间，原样保留。
        assert_eq!(map.unmarked_areas(), vec![[10, 9], [17, 21], [25, 99]]);
        // begin=17 紧邻 10-16 末尾：扩展到 10-23，再与后面的 22-24 重叠：
        // offset=23-22+1=2、length_offset=24-23=1，最终合并为 10-24，返回新增 8 字节。
        assert_eq!(map.mark(17, 7).unwrap(), 8);
        assert_eq!(map.entry_ranges(), vec![(5, 9, 5), (10, 24, 15)]);
        assert_eq!(map.marked_bytes_live(), 20);
    }

    #[test]
    fn mark_between_entries_merges_both_sides() {
        let mut map = FileBytesMap::new();
        map.set_final_size(30);
        map.mark(0, 5).unwrap(); // 0-4
        map.mark(10, 5).unwrap(); // 10-14
        assert_eq!(map.unmarked_areas(), vec![[5, 9], [15, 29]]);
        assert_eq!(map.mark(7, 5).unwrap(), 5); // 7-11，不与 0-4 或 10-14 相邻（7 != 5）
                                                // 上游只检查 begin 是否落在/紧邻已有区间；7 不接 0-4，也不接 10-14，故新建 7-11；
                                                // 之后 entries 排序为 0-4、7-11、10-14 存在重叠且未合并（逐行保持上游行为）。
        assert_eq!(map.entry_ranges(), vec![(0, 4, 5), (7, 11, 5), (10, 14, 5)]);
        assert_eq!(map.marked_bytes_live(), 15);
        assert_eq!(map.skippable(8, 10), 4); // 8-11 落在 7-11
        assert_eq!(map.skippable(12, 10), 3); // 12-14 落在 10-14

        // 紧邻 7-11 的 11-12 会接到 7-11 并吞并 10-14。
        let mut map2 = FileBytesMap::new();
        map2.set_final_size(30);
        map2.mark(0, 5).unwrap();
        map2.mark(10, 5).unwrap();
        // 5-9 紧邻 0-4，扩展后再吞并紧邻的 10-14 -> 返回新增长度 10（5 + 吞并的 5）。
        assert_eq!(map2.mark(5, 5).unwrap(), 10);
        assert_eq!(map2.entry_ranges(), vec![(0, 14, 15)]);
        assert_eq!(map2.marked_bytes_live(), 15);
    }

    #[test]
    fn unmarked_areas_empty_final_size_and_open_end() {
        let mut map = FileBytesMap::new();
        assert_eq!(map.unmarked_areas(), vec![[0, -1]]);
        assert_eq!(map.get_size(), -1);
        map.set_final_size(0);
        assert_eq!(map.unmarked_areas(), Vec::<[i64; 2]>::new());
        assert_eq!(map.get_size(), 0);
        map.set_final_size(10);
        assert_eq!(map.unmarked_areas(), vec![[0, 9]]);
        map.mark(0, 10).unwrap();
        assert_eq!(map.unmarked_areas(), Vec::<[i64; 2]>::new());
        assert_eq!(map.get_unmarked_bytes(), 0);

        let mut open = FileBytesMap::new();
        open.mark(0, 4).unwrap();
        assert_eq!(open.get_size(), 4);
        assert_eq!(open.unmarked_areas(), vec![[4, -1]]);
        assert_eq!(open.get_unmarked_bytes(), 0);
        open.mark(10, 2).unwrap();
        assert_eq!(open.unmarked_areas(), vec![[4, 9], [12, -1]]);
    }

    #[test]
    fn mark_errors_and_final_size_clamp() {
        let mut map = FileBytesMap::new();
        map.set_final_size(-5);
        assert_eq!(map.final_size(), -1);
        assert_eq!(map.mark(0, 0).unwrap_err(), BytesMapError::InvalidLength);
        assert_eq!(map.mark(0, -1).unwrap_err(), BytesMapError::InvalidLength);
        map.set_final_size(10);
        assert_eq!(
            map.mark(5, 6).unwrap_err(),
            BytesMapError::MarkBeyondFinalSize {
                final_size: 10,
                mark_end: 11
            }
        );
        assert_eq!(map.mark(5, 5).unwrap(), 5);
        // 上游 getUnMarkedAreas 只从各 entry 末尾向后生成区间，不补首个 entry 之前的空洞。
        assert_eq!(map.unmarked_areas(), Vec::<[i64; 2]>::new());
    }

    #[test]
    fn view_round_trip_and_reset() {
        let mut map = FileBytesMap::new();
        map.set_final_size(20);
        map.mark(3, 4).unwrap();
        map.mark(12, 3).unwrap();
        let view = map.view();
        assert_eq!(view.final_size, 20);
        assert_eq!(view.marked_areas, vec![[3, 4], [12, 3]]);
        assert_eq!(view.marked, 7);
        assert_eq!(view.size, 20);
        assert_eq!(view.unmarked_bytes(), 13);

        let mut restored = FileBytesMap::new();
        restored.set_from_view(&view).unwrap();
        assert_eq!(restored, map);

        let mut copy = FileBytesMap::new();
        copy.set_from_map(&map).unwrap();
        assert_eq!(copy, map);

        map.reset();
        assert_eq!(map.final_size(), -1);
        assert_eq!(map.marked_bytes_live(), 0);
        assert_eq!(map.entry_ranges(), Vec::new());
        map.reset_marked_bytes_live();
        assert_eq!(map.marked_bytes_live(), 0);
    }
}
