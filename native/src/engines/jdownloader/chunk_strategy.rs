//! 逐行移植自 JDownloader 2 `src/jd/plugins/download/raf/MaxJumpStrategy.java`：
//! 未标记区间排序、活跃分片重叠判定、`maxJumpLength`/`minChunkSplitSize` 跳跃切分、
//! 初始连接复用条件、完成分片错误统计与未知总长回填。
//! 上游 Copyright (C) 2009 JD-Team support@jdownloader.org（GPL-3.0，按 AGPL-3.0-or-later 兼容移植）。

use super::bytes_map::FileBytesMap;
use super::chunk::{ChunkError, ChunkRange};

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FinishedChunk {
    pub range: ChunkRange,
    pub error: ChunkError,
    pub running: bool,
}

impl FinishedChunk {
    pub fn new(range: ChunkRange, error: ChunkError) -> Self {
        Self {
            range,
            error,
            running: true,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NextChunk {
    pub range: ChunkRange,
    pub reuse_initial_connection: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ChunkStrategyError {
    UnknownLengthInUnmarkedArea,
    TooManyIterations,
}

/// `MaxJumpStrategy` 访问下载器状态的最小上下文快照。
pub struct MaxJumpContext<'a> {
    pub map: &'a mut FileBytesMap,
    pub verified_file_size: i64,
    pub chunk_num: i32,
    pub active_chunks: &'a [ChunkRange],
    pub initial_connection_range: Option<[i64; 3]>,
    pub range_request_supported: bool,
    pub state_running: bool,
}

#[derive(Clone, Debug)]
pub struct MaxJumpStrategy {
    pub max_jump_length: i64,
    pub min_chunk_split_size: i64,
    pub chunk_history: Vec<FinishedChunk>,
    pub initial_connection_used: bool,
    pub errors_added: Vec<ChunkError>,
    pub max_chunks_override: Option<i32>,
}

impl MaxJumpStrategy {
    pub fn new(max_jump_length: i64, min_chunk_split_size: i64) -> Self {
        Self {
            max_jump_length,
            min_chunk_split_size,
            chunk_history: Vec::new(),
            initial_connection_used: false,
            errors_added: Vec::new(),
            max_chunks_override: None,
        }
    }

    /// 对应 `getInitialConnection(ChunkRange)`；成功返回 true 并标记已消费初始连接。
    pub fn get_initial_connection(
        &mut self,
        ctx: &MaxJumpContext<'_>,
        chunk_range: &ChunkRange,
    ) -> bool {
        if self.initial_connection_used {
            return false;
        }
        if let Some(initial_range) = ctx.initial_connection_range {
            if chunk_range.from() == initial_range[0] {
                let to_matches =
                    chunk_range.length() >= 0 && chunk_range.to() == Some(initial_range[1]);
                if to_matches || initial_range[2] == ctx.verified_file_size {
                    self.initial_connection_used = true;
                    return true;
                }
            }
        } else if (chunk_range.from() == 0 && chunk_range.length() < 0)
            || (chunk_range.length() >= 0 && chunk_range.length() == ctx.verified_file_size)
        {
            self.initial_connection_used = true;
            return true;
        }
        false
    }

    fn process_finished_chunks(
        &mut self,
        ctx: &MaxJumpContext<'_>,
        finished_chunks: &[FinishedChunk],
    ) -> i32 {
        let mut max_chunks = -1;
        for chunk in finished_chunks {
            match chunk.error {
                ChunkError::Range
                | ChunkError::InvalidContent
                | ChunkError::InvalidResponse
                | ChunkError::Redirect
                | ChunkError::Connecting
                | ChunkError::Downloading => {
                    self.errors_added.push(chunk.error);
                    let active = ctx.active_chunks.len() as i32;
                    self.max_chunks_override = Some(active.max(0));
                    max_chunks = active.max(0);
                }
                ChunkError::Abort | ChunkError::Flushing | ChunkError::NotEnoughSpaceOnDisk => {
                    self.errors_added.push(chunk.error);
                }
                ChunkError::None => {}
            }
        }
        max_chunks
    }

    fn chunks_in_area(active_chunks: &[ChunkRange], area: &ChunkRange) -> i32 {
        let mut count = 0;
        for chunk in active_chunks {
            if chunk.length() >= 0 {
                let chunk_from = chunk.from();
                let chunk_to = chunk.to().unwrap_or(-1);
                if area.from() >= chunk_from && area.from() <= chunk_to {
                    count += 1;
                } else if area.length() >= 0
                    && area.to().unwrap_or(-1) >= chunk_from
                    && area.to().unwrap_or(-1) <= chunk_to
                {
                    count += 1;
                }
            } else if area.from() >= chunk.from() {
                count += 1;
            }
        }
        count
    }

    fn get_unmarked_areas(ctx: &MaxJumpContext<'_>) -> Vec<ChunkRange> {
        ctx.map
            .unmarked_areas()
            .into_iter()
            .filter(|area| area[1] < 0 || area[1] >= area[0])
            .map(|area| {
                let to = if area[1] < 0 { Some(-1) } else { Some(area[1]) };
                ChunkRange::new_range(area[0], to).expect("unmarked area valid")
            })
            .collect()
    }

    /// 对应 `getNextChunks(List<HTTPChunk> finishedChunks)`。
    pub fn get_next_chunks(
        &mut self,
        ctx: &mut MaxJumpContext<'_>,
        finished_chunks: &[FinishedChunk],
    ) -> Result<Vec<NextChunk>, ChunkStrategyError> {
        let max_chunks = self.process_finished_chunks(ctx, finished_chunks);
        self.chunk_history.extend_from_slice(finished_chunks);
        for finished in finished_chunks {
            if finished.error == ChunkError::None {
                let range = &finished.range;
                if range.is_valid_loaded()
                    && range.to().is_none()
                    && range.from() == 0
                    && range.loaded() >= 0
                    && ctx.map.final_size() < 0
                {
                    ctx.map.set_final_size(range.loaded());
                }
            }
        }
        if !ctx.state_running {
            return Ok(Vec::new());
        }
        if ctx.active_chunks.len() as i32 >= ctx.chunk_num {
            return Ok(Vec::new());
        }
        if max_chunks == 0 && ctx.active_chunks.is_empty() {
            return Ok(Vec::new());
        }
        let mut ret: Vec<NextChunk> = Vec::new();
        let mut unmarked_areas = Self::get_unmarked_areas(ctx);
        if unmarked_areas.is_empty() {
            return Ok(ret);
        }
        if ctx.range_request_supported {
            if ctx.map.final_size() >= 0 {
                let mut min_chunk_size: i64 = 10 * 1024 * 1024;
                let mut chunk_jump_position: i64 = 0;
                unmarked_areas.sort_by(|left, right| right.length().cmp(&left.length()));
                let mut iterations = 0usize;
                while ret.is_empty() {
                    iterations += 1;
                    if iterations > 4096 {
                        return Err(ChunkStrategyError::TooManyIterations);
                    }
                    let mut skip_chunk = false;
                    for unmarked_area in &unmarked_areas {
                        if unmarked_area.from() > chunk_jump_position {
                            continue;
                        }
                        if unmarked_area.length() < 0 {
                            return Err(ChunkStrategyError::UnknownLengthInUnmarkedArea);
                        }
                        let chunk_size = (chunk_jump_position + self.max_jump_length)
                            .min(unmarked_area.length());
                        let next_chunk =
                            if Self::chunks_in_area(ctx.active_chunks, unmarked_area) > 0 {
                                let new_chunk_size = chunk_size / 2;
                                if new_chunk_size <= min_chunk_size {
                                    skip_chunk = true;
                                    continue;
                                }
                                let offset =
                                    unmarked_area.from() + self.max_jump_length.min(new_chunk_size);
                                Some(
                                    ChunkRange::new_range(offset, unmarked_area.to())
                                        .expect("split range valid"),
                                )
                            } else {
                                Some(unmarked_area.clone())
                            };
                        if let Some(next_chunk) = next_chunk {
                            let reuse_initial = self.get_initial_connection(ctx, &next_chunk);
                            ret.push(NextChunk {
                                range: next_chunk,
                                reuse_initial_connection: reuse_initial,
                            });
                            break;
                        }
                    }
                    chunk_jump_position += self.max_jump_length;
                    if skip_chunk && chunk_jump_position >= ctx.verified_file_size {
                        min_chunk_size = self.min_chunk_split_size.max(min_chunk_size / 2);
                        chunk_jump_position = 0;
                        if min_chunk_size == self.min_chunk_split_size {
                            break;
                        }
                    }
                    if self.max_jump_length <= 0 {
                        break;
                    }
                }
            } else if ctx.active_chunks.is_empty() {
                let mut next_chunk = ChunkRange::new_range(unmarked_areas[0].from(), None)
                    .expect("open range valid");
                // 上游此处 new ChunkRange(from, null)，rangeRequested=true；to=null。
                let reuse_initial = self.get_initial_connection(ctx, &next_chunk);
                let _ = &mut next_chunk;
                ret.push(NextChunk {
                    range: next_chunk,
                    reuse_initial_connection: reuse_initial,
                });
            }
        } else if ctx.active_chunks.is_empty() {
            let next_chunk = ChunkRange::new_range(0, None).expect("initial open range valid");
            let reuse_initial = self.get_initial_connection(ctx, &next_chunk);
            ret.push(NextChunk {
                range: next_chunk,
                reuse_initial_connection: reuse_initial,
            });
        }
        Ok(ret)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ctx<'a>(
        map: &'a mut FileBytesMap,
        verified: i64,
        active: &'a [ChunkRange],
    ) -> MaxJumpContext<'a> {
        MaxJumpContext {
            map,
            verified_file_size: verified,
            chunk_num: 4,
            active_chunks: active,
            initial_connection_range: None,
            range_request_supported: true,
            state_running: true,
        }
    }

    #[test]
    fn unknown_final_size_returns_first_open_range_and_reuses_initial_connection() {
        let mut map = FileBytesMap::new();
        let active: Vec<ChunkRange> = Vec::new();
        let mut strategy = MaxJumpStrategy::new(10 * 1024 * 1024, 1024 * 1024);
        let mut context = ctx(&mut map, -1, &active);
        let next = strategy.get_next_chunks(&mut context, &[]).unwrap();
        assert_eq!(next.len(), 1);
        assert_eq!(next[0].range.from(), 0);
        assert_eq!(next[0].range.to(), None);
        assert!(next[0].range.is_range_requested());
        assert!(next[0].reuse_initial_connection);
        assert!(strategy.initial_connection_used);

        // 已有活跃分片且 finalSize 未知：不再加新分片（上游仅 activeChunks==0 时开首个）。
        let active2 = vec![ChunkRange::from_start(0).unwrap()];
        let mut context2 = ctx(&mut map, -1, &active2);
        let next2 = strategy.get_next_chunks(&mut context2, &[]).unwrap();
        assert!(next2.is_empty());
    }

    #[test]
    fn known_final_size_returns_full_area_when_no_active_chunks() {
        let mut map = FileBytesMap::new();
        map.set_final_size(25 * 1024 * 1024);
        let active: Vec<ChunkRange> = Vec::new();
        let mut strategy = MaxJumpStrategy::new(10 * 1024 * 1024, 1024 * 1024);
        let mut context = ctx(&mut map, 25 * 1024 * 1024, &active);
        let next = strategy.get_next_chunks(&mut context, &[]).unwrap();
        assert_eq!(next.len(), 1);
        assert_eq!(next[0].range.from(), 0);
        assert_eq!(next[0].range.to(), Some(25 * 1024 * 1024 - 1));
        assert!(next[0].reuse_initial_connection);
    }

    #[test]
    fn max_jump_splits_area_covered_by_active_chunk() {
        let mut map = FileBytesMap::new();
        let total = 25 * 1024 * 1024i64;
        map.set_final_size(total);
        let active = vec![ChunkRange::new_range(0, Some(total - 1)).unwrap()];
        let mut strategy = MaxJumpStrategy::new(10 * 1024 * 1024, 1024 * 1024);
        let mut context = ctx(&mut map, total, &active);
        let next = strategy.get_next_chunks(&mut context, &[]).unwrap();
        assert_eq!(next.len(), 1);
        // chunkJump=0 -> size10MB 新片5MB <= 10MB 跳过；jump=10MB -> size20MB 新片10MB <= 10MB 跳过；
        // jump=20MB -> size25MB 新片12.5MB > 10MB -> from = 0 + min(10MB,12.5MB) = 10MB。
        assert_eq!(next[0].range.from(), 10 * 1024 * 1024);
        assert_eq!(next[0].range.to(), Some(total - 1));
        assert!(!next[0].reuse_initial_connection);
    }

    #[test]
    fn initial_connection_reuse_requires_matching_range() {
        let mut map = FileBytesMap::new();
        map.set_final_size(1000);
        let active: Vec<ChunkRange> = Vec::new();
        let mut strategy = MaxJumpStrategy::new(100, 10);
        let chunk = ChunkRange::new_range(0, Some(999)).unwrap();
        let context = MaxJumpContext {
            map: &mut map,
            verified_file_size: 1000,
            chunk_num: 4,
            active_chunks: &active,
            initial_connection_range: Some([10, 20, 1000]),
            range_request_supported: true,
            state_running: true,
        };
        assert!(!strategy.get_initial_connection(&context, &chunk));
        let matching = ChunkRange::new_range(10, Some(20)).unwrap();
        assert!(strategy.get_initial_connection(&context, &matching));
        assert!(strategy.initial_connection_used);
        assert!(!strategy.get_initial_connection(&context, &matching));
    }

    #[test]
    fn finished_chunk_errors_update_history_errors_and_max_chunks() {
        let mut map = FileBytesMap::new();
        map.set_final_size(1000);
        let active = vec![ChunkRange::new_range(0, Some(99)).unwrap()];
        let mut strategy = MaxJumpStrategy::new(100, 10);
        let mut context = ctx(&mut map, 1000, &active);
        let finished = vec![
            FinishedChunk::new(
                ChunkRange::new_range(100, Some(199)).unwrap(),
                ChunkError::Range,
            ),
            FinishedChunk::new(
                ChunkRange::new_range(200, Some(299)).unwrap(),
                ChunkError::Abort,
            ),
        ];
        let next = strategy.get_next_chunks(&mut context, &finished).unwrap();
        assert_eq!(strategy.chunk_history.len(), 2);
        assert_eq!(
            strategy.errors_added,
            vec![ChunkError::Range, ChunkError::Abort]
        );
        assert_eq!(strategy.max_chunks_override, Some(1));
        // 活跃分片 1 个覆盖部分区域：按算法切分或空；至少不 panic 且记录错误。
        let _ = next;
    }

    #[test]
    fn finished_initial_chunk_sets_unknown_final_size_from_loaded_bytes() {
        let mut map = FileBytesMap::new();
        let active: Vec<ChunkRange> = Vec::new();
        let mut strategy = MaxJumpStrategy::new(100, 10);
        let mut range = ChunkRange::from_start(0).unwrap();
        range.inc_loaded(512);
        range.set_valid_loaded(true);
        let finished = vec![FinishedChunk::new(range, ChunkError::None)];
        let mut context = ctx(&mut map, -1, &active);
        let next = strategy.get_next_chunks(&mut context, &finished).unwrap();
        drop(context);
        assert_eq!(map.final_size(), 512);
        let _ = next;
    }

    #[test]
    fn stopped_state_or_full_chunk_slots_return_empty() {
        let mut map = FileBytesMap::new();
        map.set_final_size(1000);
        let active = vec![ChunkRange::new_range(0, Some(99)).unwrap()];
        let mut strategy = MaxJumpStrategy::new(100, 10);
        let mut stopped = MaxJumpContext {
            map: &mut map,
            verified_file_size: 1000,
            chunk_num: 4,
            active_chunks: &active,
            initial_connection_range: None,
            range_request_supported: true,
            state_running: false,
        };
        assert!(strategy
            .get_next_chunks(&mut stopped, &[])
            .unwrap()
            .is_empty());
        let mut full = MaxJumpContext {
            map: &mut map,
            verified_file_size: 1000,
            chunk_num: 1,
            active_chunks: &active,
            initial_connection_range: None,
            range_request_supported: true,
            state_running: true,
        };
        assert!(strategy.get_next_chunks(&mut full, &[]).unwrap().is_empty());
    }
}
