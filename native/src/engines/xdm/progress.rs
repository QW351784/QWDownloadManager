//! 上游 `downloaders/web/ProgressTracker.kt` 与 `downloaders/web/ConnectionSlots.kt`
//! 的逐行移植。
//!
//! Kotlin 的 `@Synchronized` 方法在 Rust 里落成 `Mutex<TrackerState>`：所有状态在
//! 同一把锁下更新，读快照时也持锁，对应上游“下载线程更新、界面线程取快照”的分工。

use std::collections::{BTreeMap, HashMap};
use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex};
use std::time::{SystemTime, UNIX_EPOCH};

use super::models::{Chunk, ChunkStatus};
use super::streaming::StreamingChunk;

/// 上游 `STREAM_SLOT`：流式分片在进度条上的等宽槽位。
pub const STREAM_SLOT: i64 = 1000;

/// 上游 `SegmentProgress`：进度窗口里的一段。
#[derive(Clone, Debug, Default, PartialEq)]
pub struct SegmentProgress {
    pub start: i64,
    pub length: i64,
    pub downloaded: i64,
    pub id: i64,
    pub status: ChunkStatus,
    pub live: bool,
    pub bytes: i64,
}

/// 上游 `SlotProgress`：进度窗口表格的一行。
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct SlotProgress {
    pub status: ChunkStatus,
    pub bytes: i64,
}

#[derive(Debug, Default)]
struct Slot {
    id: i64,
    status: ChunkStatus,
    bytes: i64,
    live: bool,
    /// 该槽位里更早的分片下载了多少。
    carried: i64,
    /// 当前分片已被别的槽位计过的字节（重试分片），不重复计。
    counted: i64,
}

impl Slot {
    fn total(&self) -> i64 {
        self.carried + (self.bytes - self.counted).max(0)
    }
}

/// 上游 `ConnectionSlots`：一次下载会话的连接槽位，从 1 编号到同时最多的分片数。
#[derive(Debug, Default)]
pub struct ConnectionSlots {
    slots: Vec<Slot>,
    /// 未完成就失去槽位的分片，以及其槽位为它计过的字节。
    left_unfinished: HashMap<i64, i64>,
}

impl ConnectionSlots {
    pub fn new() -> Self {
        Self::default()
    }

    /// 跟随 `segments` 里的分片；`live` 的分片占一个槽位。
    pub fn update(&mut self, segments: &[SegmentProgress]) {
        let by_id: HashMap<i64, &SegmentProgress> = segments.iter().map(|s| (s.id, s)).collect();
        for slot in &mut self.slots {
            match by_id.get(&slot.id) {
                Some(s) => {
                    slot.bytes = s.bytes;
                    slot.live = s.live;
                    slot.status = if !s.live && s.status != ChunkStatus::Failed {
                        ChunkStatus::Finished
                    } else {
                        s.status
                    };
                }
                None => {
                    // 从列表里消失（并入相邻分片）也算完成。
                    slot.live = false;
                    slot.status = ChunkStatus::Finished;
                }
            }
        }
        let mut shown: Vec<i64> = self.slots.iter().filter(|s| s.live).map(|s| s.id).collect();
        for s in segments {
            if !s.live || shown.contains(&s.id) {
                continue;
            }
            shown.push(s.id);
            let counted = self.left_unfinished.remove(&s.id).unwrap_or(0);
            match self.slots.iter().position(|slot| !slot.live) {
                None => self.slots.push(Slot {
                    id: s.id,
                    status: s.status,
                    bytes: s.bytes,
                    live: true,
                    carried: 0,
                    counted,
                }),
                Some(free) => {
                    let carried = self.slots[free].total();
                    if self.slots[free].status != ChunkStatus::Finished {
                        self.left_unfinished
                            .insert(self.slots[free].id, self.slots[free].bytes);
                    }
                    let slot = &mut self.slots[free];
                    slot.carried = carried;
                    slot.id = s.id;
                    slot.status = s.status;
                    slot.bytes = s.bytes;
                    slot.counted = counted;
                    slot.live = true;
                }
            }
        }
    }

    /// 所有分片都完成：每个槽位显示完成，都不再活跃；失败的槽位保持失败。
    pub fn finish(&mut self, segments: &[SegmentProgress]) {
        self.update(segments);
        for slot in &mut self.slots {
            slot.live = false;
            if slot.status != ChunkStatus::Failed {
                slot.status = ChunkStatus::Finished;
            }
        }
    }

    /// 给界面的快照，按槽位顺序。
    pub fn snapshot(&self) -> Vec<SlotProgress> {
        self.slots
            .iter()
            .map(|slot| SlotProgress {
                status: slot.status,
                bytes: slot.total(),
            })
            .collect()
    }
}

#[derive(Debug, Default)]
struct TrackerState {
    init: bool,
    total_downloaded_bytes: i64,
    last_downloaded_bytes: i64,
    speed_history: Vec<f32>,
    speed_sum: f32,
    downloaded_bytes_since_start_or_resume: i64,
    ticks_at_download_start_or_resume: i64,
    last_progress_updated_at: i64,
    last_chunk_stats_updated: i64,
    progress: i32,
    download_speed: f32,
    eta: i64,
    total_size: Option<i64>,
    /// 单文件下载的分片，按起点排序。
    sorted_segments: BTreeMap<i64, SegmentProgress>,
    /// 流式/批量自有分段的槽位列表。
    segments: Vec<SegmentProgress>,
    slots: ConnectionSlots,
    stream_downloaded_bytes: i64,
}

/// 上游 `ProgressTracker`：速度、ETA、百分比与分片/槽位快照。
pub struct ProgressTracker {
    single_file: bool,
    state: Mutex<TrackerState>,
}

fn now_millis() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

/// 上游 `FormatHelper.getEtaAsSec`。
pub fn eta_as_sec(length: f64, rate: f32) -> i64 {
    if length == 0.0 {
        return 0;
    }
    if length < 1.0 || rate <= 0.0 {
        return -1;
    }
    (length / rate as f64).ceil() as i64
}

impl ProgressTracker {
    pub fn new(single_file: bool) -> Self {
        Self {
            single_file,
            state: Mutex::new(TrackerState {
                ticks_at_download_start_or_resume: now_millis(),
                ..TrackerState::default()
            }),
        }
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, TrackerState> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    pub fn init(&self) -> bool {
        self.lock().init
    }

    pub fn set_init(&self, value: bool) {
        self.lock().init = value;
    }

    pub fn total_downloaded_bytes(&self) -> i64 {
        self.lock().total_downloaded_bytes
    }

    pub fn set_total_downloaded_bytes(&self, value: i64) {
        self.lock().total_downloaded_bytes = value;
    }

    pub fn progress(&self) -> i32 {
        self.lock().progress
    }

    pub fn download_speed(&self) -> f32 {
        self.lock().download_speed
    }

    pub fn eta(&self) -> i64 {
        self.lock().eta
    }

    pub fn total_size(&self) -> Option<i64> {
        self.lock().total_size
    }

    /// 上游 `segmentData`：给进度窗口的快照。
    pub fn segment_data(&self) -> Vec<SegmentProgress> {
        let state = self.lock();
        if self.single_file {
            state.sorted_segments.values().cloned().collect()
        } else {
            state.segments.clone()
        }
    }

    /// 上游 `slotData`：进度窗口表格的连接槽位。
    pub fn slot_data(&self) -> Vec<SlotProgress> {
        self.lock().slots.snapshot()
    }

    /// 上游 `slotsFor`：批量任务自建分段时跟随进槽位。
    pub fn slots_for(&self, segments: &[SegmentProgress]) -> Vec<SlotProgress> {
        let mut state = self.lock();
        state.slots.update(segments);
        state.slots.snapshot()
    }

    /// 上游流式 `finish(chunks: List<StreamingChunk>)`。
    pub fn finish_streaming(&self, chunks: &[Arc<StreamingChunk>]) {
        let mut state = self.lock();
        Self::update_chunk_progress_data(&mut state, chunks);
        let segments = state.segments.clone();
        state.slots.finish(&segments);
    }

    /// 上游流式 `update(downloadedBytes, totalSize, chunks, completed)`：
    /// 已知全部分段大小时按字节算进度，否则按已完成分片数；ETA 用剩余字节估算。
    pub fn update_streaming(
        &self,
        downloaded_bytes: i64,
        total_size: Option<i64>,
        chunks: &[Arc<StreamingChunk>],
        completed: i32,
    ) -> bool {
        let mut state = self.lock();
        let ticks = now_millis();
        let ticks_elapsed = ticks - state.ticks_at_download_start_or_resume;
        let stream_bytes: i64 = chunks
            .iter()
            .map(|chunk| chunk.downloaded.load(Ordering::SeqCst))
            .sum();
        let (estimated, exact) = stream_size(chunks, total_size);
        let percent = if exact && estimated > 0 {
            ((stream_bytes as f32 * 100.0 / estimated as f32).min(100.0)) as i32
        } else if !chunks.is_empty() {
            completed * 100 / chunks.len() as i32
        } else {
            0
        };
        let remaining = if estimated > 0 {
            Some(estimated - stream_bytes)
        } else {
            None
        };
        state.stream_downloaded_bytes = stream_bytes;
        let base = state.total_downloaded_bytes;
        let prg = total_size.map(|size| (base + downloaded_bytes) as f32 * 100.0 / size as f32);
        // 流式任务没有单一 Content-Length：把 `stream_size` 按全部分段长度求出的总长
        // 留给宿主读取；未完全已知时为按已取得长度估算的总长，0 表示尚无可估算依据。
        let tracked_total = if estimated > 0 {
            Some(estimated)
        } else {
            total_size
        };
        Self::tick(
            &mut state,
            ticks,
            ticks_elapsed,
            downloaded_bytes,
            tracked_total,
            Some(prg.unwrap_or(percent as f32)),
            remaining.or_else(|| total_size.map(|size| size - base)),
        );
        if ticks - state.last_chunk_stats_updated > 1000 && ticks_elapsed > 0 {
            Self::update_chunk_progress_data(&mut state, chunks);
            state.last_chunk_stats_updated = ticks;
            return true;
        }
        false
    }

    pub fn stream_downloaded_bytes(&self) -> i64 {
        self.lock().stream_downloaded_bytes
    }

    /// 上游 `updateChunkProgressData(chunks: List<StreamingChunk>)`。
    fn update_chunk_progress_data(state: &mut TrackerState, chunks: &[Arc<StreamingChunk>]) {
        while state.segments.len() < chunks.len() {
            let id = state.segments.len() as i64;
            state.segments.push(SegmentProgress {
                id,
                ..SegmentProgress::default()
            });
        }
        while state.segments.len() > chunks.len() {
            state.segments.pop();
        }
        for (index, chunk) in chunks.iter().enumerate() {
            let len = chunk.length.load(Ordering::SeqCst);
            let status = chunk.status();
            let downloaded = chunk.downloaded.load(Ordering::SeqCst);
            let fraction = if status == ChunkStatus::Finished {
                1.0
            } else if len > 0 {
                (downloaded as f64 / len as f64).clamp(0.0, 1.0)
            } else {
                0.0
            };
            let segment = &mut state.segments[index];
            segment.start = index as i64 * STREAM_SLOT;
            segment.length = STREAM_SLOT;
            segment.downloaded = (fraction * STREAM_SLOT as f64) as i64;
            segment.status = status;
            segment.live = status == ChunkStatus::Downloading;
            segment.bytes = downloaded;
        }
        let segments = state.segments.clone();
        state.slots.update(&segments);
    }

    /// 上游 `finish(chunks)`：下载完成，取分片最终状态并让每个槽位显示完成。
    pub fn finish(&self, chunks: &HashMap<i64, Arc<Chunk>>) {
        let mut state = self.lock();
        Self::update_chunk_progress_data_single_file(&mut state, chunks);
        let segments: Vec<SegmentProgress> = state.sorted_segments.values().cloned().collect();
        state.slots.finish(&segments);
    }

    /// 上游 `finishSlots`：批量任务，按调用方给的分段收尾。
    pub fn finish_slots(&self, segments: &[SegmentProgress]) -> Vec<SlotProgress> {
        let mut state = self.lock();
        state.slots.finish(segments);
        state.slots.snapshot()
    }

    /// 上游 `update(ticks, ticksElapsed, downloadedBytes, totalSize, prg, remainingBytes)`
    /// 的公共部分：每 500 ms 以上重算一次速度与 ETA。
    fn tick(
        state: &mut TrackerState,
        ticks: i64,
        ticks_elapsed: i64,
        downloaded_bytes: i64,
        total_size: Option<i64>,
        prg: Option<f32>,
        remaining_bytes: Option<i64>,
    ) {
        state.total_size = total_size;
        state.total_downloaded_bytes += downloaded_bytes;
        state.downloaded_bytes_since_start_or_resume += downloaded_bytes;
        if ticks - state.last_progress_updated_at > 500 && ticks_elapsed > 0 {
            let instant_speed =
                ((state.total_downloaded_bytes - state.last_downloaded_bytes) as f32 * 1000.0)
                    / (ticks - state.last_progress_updated_at) as f32;
            if state.speed_history.len() > 5 {
                let first = state.speed_history.remove(0);
                state.speed_sum -= first;
            }
            state.speed_history.push(instant_speed);
            state.speed_sum += instant_speed;
            let bounded = state.speed_sum / state.speed_history.len() as f32;
            let avg_speed = (state.downloaded_bytes_since_start_or_resume as f32 * 1000.0)
                / ticks_elapsed as f32;
            state.last_progress_updated_at = ticks;
            state.last_downloaded_bytes = state.total_downloaded_bytes;
            state.download_speed = bounded;
            let Some(percent) = prg else {
                return;
            };
            state.progress = percent as i32;
            match remaining_bytes {
                Some(remaining) => {
                    state.eta = eta_as_sec(remaining.max(0) as f64, avg_speed);
                }
                None => {
                    if percent > 0.0 {
                        // 没有字节数可依：按已完成部分的速度推算剩余。
                        state.eta =
                            (ticks_elapsed * (100 - percent as i64)) / (percent as i64 * 1000);
                    }
                }
            }
        }
    }

    /// 上游 `update(downloadedBytes, totalSize, chunks)`：单文件下载，返回是否该报进度。
    pub fn update(
        &self,
        downloaded_bytes: i64,
        total_size: Option<i64>,
        chunks: &HashMap<i64, Arc<Chunk>>,
    ) -> bool {
        let mut state = self.lock();
        let base = state.total_downloaded_bytes;
        let prg = total_size.map(|size| (base + downloaded_bytes) as f32 * 100.0 / size as f32);
        let ticks = now_millis();
        let ticks_elapsed = ticks - state.ticks_at_download_start_or_resume;
        let remaining = total_size.map(|size| size - base);
        Self::tick(
            &mut state,
            ticks,
            ticks_elapsed,
            downloaded_bytes,
            total_size,
            prg,
            remaining,
        );
        if ticks - state.last_chunk_stats_updated > 1000 && ticks_elapsed > 0 {
            Self::update_chunk_progress_data_single_file(&mut state, chunks);
            state.last_chunk_stats_updated = ticks;
            return true;
        }
        false
    }

    /// 上游 `update(downloadedBytes, totalSize, progress)`：只算速度、ETA 与百分比。
    pub fn update_progress(
        &self,
        downloaded_bytes: i64,
        total_size: Option<i64>,
        progress: f32,
    ) -> bool {
        let mut state = self.lock();
        let ticks = now_millis();
        let ticks_elapsed = ticks - state.ticks_at_download_start_or_resume;
        let base = state.total_downloaded_bytes;
        let remaining = total_size.map(|size| size - base);
        Self::tick(
            &mut state,
            ticks,
            ticks_elapsed,
            downloaded_bytes,
            total_size,
            Some(progress),
            remaining,
        );
        if ticks - state.last_chunk_stats_updated > 1000 && ticks_elapsed > 0 {
            state.last_chunk_stats_updated = ticks;
            return true;
        }
        false
    }

    /// 上游 `updateChunkProgressDataSingleFile`。
    fn update_chunk_progress_data_single_file(
        state: &mut TrackerState,
        chunks: &HashMap<i64, Arc<Chunk>>,
    ) {
        loop {
            let stale = state
                .sorted_segments
                .values()
                .find(|seg| !chunks.contains_key(&seg.id))
                .map(|seg| seg.start);
            match stale {
                Some(start) => {
                    state.sorted_segments.remove(&start);
                }
                None => break,
            }
        }
        for chunk in chunks.values() {
            let id = chunk.id;
            let start = chunk.offset;
            let length = chunk.length();
            let downloaded = chunk.downloaded();
            let status = chunk.status();
            let entry = state
                .sorted_segments
                .entry(start)
                .or_insert_with(|| SegmentProgress {
                    id,
                    start,
                    ..SegmentProgress::default()
                });
            entry.id = id;
            entry.length = length;
            entry.downloaded = downloaded;
            entry.status = status;
            // 刚拆出来的分片在其连接接手前是 Ready。
            entry.live = status == ChunkStatus::Downloading || status == ChunkStatus::Ready;
            entry.bytes = downloaded;
        }
        let segments: Vec<SegmentProgress> = state.sorted_segments.values().cloned().collect();
        state.slots.update(&segments);
    }
}

fn stream_size(chunks: &[Arc<StreamingChunk>], total_size: Option<i64>) -> (i64, bool) {
    if let Some(size) = total_size {
        if size > 0 {
            return (size, true);
        }
    }
    let mut known = 0i64;
    let mut known_count = 0i64;
    for chunk in chunks {
        let len = chunk.length.load(Ordering::SeqCst);
        let len = if len > 0 {
            len
        } else {
            match chunk.byte_range {
                Some((_, range_len)) if range_len > 0 => range_len,
                _ => continue,
            }
        };
        known += len;
        known_count += 1;
    }
    let count = chunks.len() as i64;
    if known_count == 0 {
        (0, false)
    } else if count == known_count {
        (known, true)
    } else {
        (known + known / known_count * (count - known_count), false)
    }
}

/// 上游 `chunk.status.get()` 的无锁只读封装。
pub fn chunk_status(chunk: &Chunk) -> ChunkStatus {
    *chunk.status.lock().unwrap_or_else(|e| e.into_inner())
}

/// 上游 `chunk.isAlreadyDone()` 的无锁版本。
pub fn chunk_already_done(chunk: &Chunk) -> bool {
    let length = chunk.length.load(Ordering::SeqCst);
    length > 0 && chunk.downloaded.load(Ordering::SeqCst) >= length
}

#[cfg(test)]
mod tests {
    use super::*;

    fn chunk(id: i64, offset: i64, length: i64, downloaded: i64) -> Arc<Chunk> {
        Arc::new(Chunk::with_downloaded(id, offset, length, downloaded))
    }

    #[test]
    fn updates_progress_and_eta() {
        let tracker = ProgressTracker::new(true);
        // 上游以 `ticksElapsed > 0` 为前提，先让时间走一点。
        std::thread::sleep(std::time::Duration::from_millis(5));
        let mut chunks = HashMap::new();
        chunks.insert(1, chunk(1, 0, 1000, 0));
        // 首次更新一定带分片统计（上游 `lastChunkStatsUpdated = 0`）。
        assert!(tracker.update(500, Some(1000), &chunks));
        assert_eq!(tracker.progress(), 50);
        assert_eq!(tracker.total_downloaded_bytes(), 500);
        // 一秒内的第二次调用不再重算分片，也就不报进度。
        assert!(!tracker.update(100, Some(1000), &chunks));
    }

    #[test]
    fn segment_data_follows_chunks_and_drops_removed() {
        let tracker = ProgressTracker::new(true);
        std::thread::sleep(std::time::Duration::from_millis(5));
        let mut chunks = HashMap::new();
        chunks.insert(1, chunk(1, 0, 100, 100));
        chunks.insert(2, chunk(2, 100, 100, 50));
        for c in chunks.values() {
            c.set_status(ChunkStatus::Downloading);
        }
        tracker.update(150, Some(200), &chunks);
        let data = tracker.segment_data();
        assert_eq!(data.len(), 2);
        assert_eq!(data[0].start, 0);
        assert!(data[1].live);
        chunks.remove(&2);
        // 分片统计每秒一次，用 `finish` 走同一段更新逻辑。
        tracker.finish(&chunks);
        assert_eq!(tracker.segment_data().len(), 1);
    }

    #[test]
    fn slots_carry_bytes_of_earlier_pieces() {
        let mut slots = ConnectionSlots::new();
        let first = vec![SegmentProgress {
            id: 1,
            start: 0,
            length: 100,
            downloaded: 40,
            status: ChunkStatus::Downloading,
            live: true,
            bytes: 40,
        }];
        slots.update(&first);
        assert_eq!(slots.snapshot().len(), 1);
        assert_eq!(slots.snapshot()[0].bytes, 40);
        let finished = vec![SegmentProgress {
            id: 1,
            start: 0,
            length: 100,
            downloaded: 100,
            status: ChunkStatus::Finished,
            live: false,
            bytes: 100,
        }];
        slots.update(&finished);
        assert_eq!(slots.snapshot()[0].status, ChunkStatus::Finished);
        assert_eq!(slots.snapshot()[0].bytes, 100);
        // 新分片接手同一槽位：字节继续累加。
        let next = vec![SegmentProgress {
            id: 2,
            start: 100,
            length: 100,
            downloaded: 10,
            status: ChunkStatus::Downloading,
            live: true,
            bytes: 10,
        }];
        slots.update(&next);
        assert_eq!(slots.snapshot()[0].bytes, 110);
    }

    #[test]
    fn streaming_update_tracks_estimated_and_exact_total() {
        let tracker = ProgressTracker::new(false);
        std::thread::sleep(std::time::Duration::from_millis(5));
        let first = Arc::new(StreamingChunk::new(1, 0, "https://cdn/a.ts", "VIDEO"));
        first.length.store(100, Ordering::SeqCst);
        let second = Arc::new(StreamingChunk::new(2, 1, "https://cdn/b.ts", "VIDEO"));
        let chunks = vec![Arc::clone(&first), Arc::clone(&second)];
        // 只有第一段知道长度：按已知均长估算总长 200。
        tracker.update_streaming(0, None, &chunks, 0);
        assert_eq!(tracker.total_size(), Some(200));
        // 第二段长度到达后，总长变为精确的 400。
        second.length.store(300, Ordering::SeqCst);
        tracker.update_streaming(0, None, &chunks, 0);
        assert_eq!(tracker.total_size(), Some(400));
        // 没有任何长度信息时保持 None，不虚构总长。
        let empty = ProgressTracker::new(false);
        empty.update_streaming(0, None, &[], 0);
        assert_eq!(empty.total_size(), None);
    }

    #[test]
    fn finish_marks_all_slots_finished() {
        let tracker = ProgressTracker::new(true);
        let mut chunks = HashMap::new();
        let c = chunk(1, 0, 100, 100);
        c.set_status(ChunkStatus::Downloading);
        chunks.insert(1, c);
        tracker.update(100, Some(100), &chunks);
        tracker.finish(&chunks);
        let slots = tracker.slot_data();
        assert_eq!(slots.len(), 1);
        assert_eq!(slots[0].status, ChunkStatus::Finished);
    }
}
