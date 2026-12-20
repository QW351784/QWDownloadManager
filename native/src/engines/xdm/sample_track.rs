//! 逐行移植自 XDM `media/muxer/transmux/sample/{SampleTable,Sample,Track}.kt`：
//! 列式分块采样表（含 SampleSpill 临时文件分块溢写与上限中位数）、采样视图与轨道累积状态。
//!
//! 上游：XDM https://github.com/subhra74/xdm
//! Copyright 2026 Subhra Das Gupta
//! SPDX-License-Identifier: GPL-3.0-or-later WITH AdditionRef-XDM-Android-Official-Store-Builds
//! 本项目按 AGPL-3.0-or-later 兼容方式并入，保留上游版权与许可声明。

use std::cell::RefCell;
use std::fs::{self, File, OpenOptions};
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::atomic::{AtomicU64, Ordering};

use super::sample_codec::Codec;

const SHIFT: usize = 11;
const BLOCK: usize = 1 << SHIFT;
const MASK: usize = BLOCK - 1;
const BLOCK_BYTES: usize = BLOCK * 30;
const KEY_FLAG: u16 = 0x8000;
const MAX_DESCRIPTION_INDEX: i32 = 0x7FFF;

static SCRATCH_SEQ: AtomicU64 = AtomicU64::new(1);

thread_local! {
    static SPILL_STACK: RefCell<Vec<Rc<RefCell<SampleSpillInner>>>> = RefCell::new(Vec::new());
}

struct SampleSpillInner {
    dir: PathBuf,
    tables: Vec<Rc<RefCell<SampleTableInner>>>,
    closed: bool,
}

/// 上游 `SampleSpill`：在当前线程打开一个作用域，新建的 `SampleTable` 满块后写到该目录的
/// 临时文件；关闭作用域会关闭其中所有表并删除临时文件。
pub struct SampleSpill {
    inner: Rc<RefCell<SampleSpillInner>>,
}

impl SampleSpill {
    pub fn open(dir: impl Into<PathBuf>) -> Self {
        let inner = Rc::new(RefCell::new(SampleSpillInner {
            dir: dir.into(),
            tables: Vec::new(),
            closed: false,
        }));
        SPILL_STACK.with(|stack| stack.borrow_mut().push(Rc::clone(&inner)));
        Self { inner }
    }

    fn current() -> Option<Rc<RefCell<SampleSpillInner>>> {
        SPILL_STACK.with(|stack| {
            let stack = stack.borrow();
            stack.last().map(Rc::clone)
        })
    }

    pub fn close(&self) {
        let mut inner = self.inner.borrow_mut();
        if inner.closed {
            return;
        }
        inner.closed = true;
        let tables = std::mem::take(&mut inner.tables);
        for table in tables {
            table.borrow_mut().close();
        }
        drop(inner);
        SPILL_STACK.with(|stack| {
            let mut stack = stack.borrow_mut();
            stack.retain(|scope| !Rc::ptr_eq(scope, &self.inner));
        });
    }
}

impl Drop for SampleSpill {
    fn drop(&mut self) {
        self.close();
    }
}

#[derive(Clone)]
struct Block {
    index: usize,
    offset: Vec<i64>,
    size: Vec<i32>,
    pts: Vec<i64>,
    dts: Vec<i64>,
    flags: Vec<u16>,
    used: usize,
    dirty: bool,
}

impl Block {
    fn new(index: usize) -> Self {
        Self {
            index,
            offset: vec![0; BLOCK],
            size: vec![0; BLOCK],
            pts: vec![0; BLOCK],
            dts: vec![0; BLOCK],
            flags: vec![0; BLOCK],
            used: 0,
            dirty: false,
        }
    }
}

struct SampleTableInner {
    count: usize,
    tail: Block,
    memory_blocks: Vec<Block>,
    spill_dir: Option<PathBuf>,
    spill_file: Option<PathBuf>,
    raf: Option<File>,
    cache0: Option<Block>,
    cache1: Option<Block>,
    durations_derived: bool,
    repair_typical: i64,
    repair_limit: i64,
    last_duration: i64,
}

impl SampleTableInner {
    fn new() -> Self {
        Self {
            count: 0,
            tail: Block::new(0),
            memory_blocks: Vec::new(),
            spill_dir: None,
            spill_file: None,
            raf: None,
            cache0: None,
            cache1: None,
            durations_derived: false,
            repair_typical: -1,
            repair_limit: i64::MAX,
            last_duration: -1,
        }
    }

    fn block(&mut self, row: usize) -> &mut Block {
        let bi = row >> SHIFT;
        if bi == self.tail.index {
            return &mut self.tail;
        }
        if self.raf.is_none() {
            return &mut self.memory_blocks[bi];
        }
        if let Some(cache0) = &self.cache0 {
            if cache0.index == bi {
                return self.cache0.as_mut().unwrap();
            }
        }
        if let Some(cache1) = &self.cache1 {
            if cache1.index == bi {
                let b = self.cache1.take().unwrap();
                self.cache1 = self.cache0.take();
                self.cache0 = Some(b);
                return self.cache0.as_mut().unwrap();
            }
        }
        // 装入最久未使用的槽位，脏块先写回。
        let mut b = self.cache1.take().unwrap_or_else(|| Block::new(bi));
        if b.dirty {
            let file = self.raf.as_mut().unwrap();
            write_block(file, &mut b);
        }
        b.index = bi;
        {
            let file = self.raf.as_mut().unwrap();
            read_block(file, &mut b);
        }
        self.cache1 = self.cache0.take();
        self.cache0 = Some(b);
        self.cache0.as_mut().unwrap()
    }

    fn push_tail(&mut self) {
        let next_index = self.tail.index + 1;
        let mut full = std::mem::replace(&mut self.tail, Block::new(next_index));
        full.used = BLOCK;
        let file = if self.raf.is_none() {
            self.open_spill()
        } else {
            Some(())
        };
        if file.is_none() {
            self.memory_blocks.push(full);
            return;
        }
        {
            let raf = self.raf.as_mut().unwrap();
            write_block(raf, &mut full);
        }
        // 写出的块的数组成为新的 tail 缓冲。
        full.index = next_index;
        full.used = 0;
        full.dirty = false;
        self.tail = full;
    }

    fn open_spill(&mut self) -> Option<()> {
        let dir = self.spill_dir.clone()?;
        if !self.memory_blocks.is_empty() {
            return None; // 之前溢写失败过：继续用内存
        }
        let _ = fs::create_dir_all(&dir);
        let name = format!(
            "samples-{}-{}.tbl",
            std::process::id(),
            SCRATCH_SEQ.fetch_add(1, Ordering::SeqCst)
        );
        let path = dir.join(name);
        match OpenOptions::new()
            .create(true)
            .read(true)
            .write(true)
            .truncate(true)
            .open(&path)
        {
            Ok(file) => {
                self.spill_file = Some(path);
                self.raf = Some(file);
                Some(())
            }
            Err(_) => {
                self.spill_dir = None;
                None
            }
        }
    }

    fn close(&mut self) {
        self.raf = None;
        if let Some(path) = self.spill_file.take() {
            let _ = fs::remove_file(path);
        }
        self.memory_blocks.clear();
        self.cache0 = None;
        self.cache1 = None;
    }

    fn add(
        &mut self,
        file_offset: i64,
        size: i32,
        pts: i64,
        dts: i64,
        keyframe: bool,
        description_index: i32,
    ) {
        assert!(
            (1..=MAX_DESCRIPTION_INDEX).contains(&description_index),
            "sample description index {description_index}"
        );
        if self.tail.used == BLOCK {
            self.push_tail();
        }
        let k = self.tail.used;
        self.tail.used += 1;
        self.tail.offset[k] = file_offset;
        self.tail.size[k] = size;
        self.tail.pts[k] = pts;
        self.tail.dts[k] = dts;
        self.tail.flags[k] =
            ((if keyframe { KEY_FLAG } else { 0 }) as i32 | description_index) as u16;
        self.count += 1;
        self.last_duration = -1;
    }

    fn raw_duration(&self, i: usize) -> i64 {
        if i + 1 < self.count {
            self.dts_at(i + 1) - self.dts_at(i)
        } else if self.last_duration > 0 {
            self.last_duration
        } else if self.count == 1 {
            1
        } else {
            self.dts_at(i) - self.dts_at(i - 1)
        }
    }

    fn dts_at(&self, i: usize) -> i64 {
        let bi = i >> SHIFT;
        let k = i & MASK;
        if bi == self.tail.index {
            return self.tail.dts[k];
        }
        if let Some(cache0) = &self.cache0 {
            if cache0.index == bi {
                return cache0.dts[k];
            }
        }
        if let Some(cache1) = &self.cache1 {
            if cache1.index == bi {
                return cache1.dts[k];
            }
        }
        if self.raf.is_some() {
            // 调用方只会在可变的读取路径之外调用；为了只读访问，从文件直接读块。
            let mut block = Block::new(bi);
            let mut file = OpenOptions::new()
                .read(true)
                .open(self.spill_file.as_ref().unwrap())
                .expect("open spill");
            read_block(&mut file, &mut block);
            return block.dts[k];
        }
        self.memory_blocks[bi].dts[k]
    }
}

fn write_block(file: &mut File, b: &mut Block) {
    let mut bytes = Vec::with_capacity(BLOCK_BYTES);
    for value in &b.offset {
        bytes.extend_from_slice(&value.to_be_bytes());
    }
    for value in &b.size {
        bytes.extend_from_slice(&value.to_be_bytes());
    }
    for value in &b.pts {
        bytes.extend_from_slice(&value.to_be_bytes());
    }
    for value in &b.dts {
        bytes.extend_from_slice(&value.to_be_bytes());
    }
    for value in &b.flags {
        bytes.extend_from_slice(&value.to_be_bytes());
    }
    file.seek(SeekFrom::Start((b.index * BLOCK_BYTES) as u64))
        .expect("seek spill block");
    file.write_all(&bytes).expect("write spill block");
    b.dirty = false;
}

fn read_block(file: &mut File, b: &mut Block) {
    let mut bytes = vec![0u8; BLOCK_BYTES];
    file.seek(SeekFrom::Start((b.index * BLOCK_BYTES) as u64))
        .expect("seek spill block");
    file.read_exact(&mut bytes).expect("read spill block");
    let mut pos = 0usize;
    for value in b.offset.iter_mut() {
        *value = i64::from_be_bytes(bytes[pos..pos + 8].try_into().unwrap());
        pos += 8;
    }
    for value in b.size.iter_mut() {
        *value = i32::from_be_bytes(bytes[pos..pos + 4].try_into().unwrap());
        pos += 4;
    }
    for value in b.pts.iter_mut() {
        *value = i64::from_be_bytes(bytes[pos..pos + 8].try_into().unwrap());
        pos += 8;
    }
    for value in b.dts.iter_mut() {
        *value = i64::from_be_bytes(bytes[pos..pos + 8].try_into().unwrap());
        pos += 8;
    }
    for value in b.flags.iter_mut() {
        *value = u16::from_be_bytes(bytes[pos..pos + 2].try_into().unwrap());
        pos += 2;
    }
    b.used = BLOCK;
    b.dirty = false;
}

/// 上游 `SampleTable`：一个轨道按解码顺序排列的采样记录（列式分块）。
#[derive(Clone)]
pub struct SampleTable {
    inner: Rc<RefCell<SampleTableInner>>,
}

impl Default for SampleTable {
    fn default() -> Self {
        Self::new()
    }
}

impl SampleTable {
    /// 底层采样表的稳定身份（克隆共享同一张表），用于按轨道对象身份建索引。
    pub(crate) fn identity(&self) -> usize {
        Rc::as_ptr(&self.inner) as usize
    }

    pub fn new() -> Self {
        let inner = Rc::new(RefCell::new(SampleTableInner::new()));
        if let Some(scope) = SampleSpill::current() {
            {
                let scope_ref = scope.borrow();
                if !scope_ref.closed {
                    inner.borrow_mut().spill_dir = Some(scope_ref.dir.clone());
                    drop(scope_ref);
                    scope.borrow_mut().tables.push(Rc::clone(&inner));
                }
            }
        }
        Self { inner }
    }

    pub fn size(&self) -> usize {
        self.inner.borrow().count
    }

    pub fn is_empty(&self) -> bool {
        self.size() == 0
    }

    pub fn get(&self, index: usize) -> Sample {
        let count = self.size();
        assert!(index < count, "index {index}, size {count}");
        Sample {
            table: self.clone(),
            index,
        }
    }

    pub fn add(
        &self,
        file_offset: i64,
        size: i32,
        pts: i64,
        dts: i64,
        keyframe: bool,
        description_index: i32,
    ) {
        self.inner
            .borrow_mut()
            .add(file_offset, size, pts, dts, keyframe, description_index);
    }

    pub fn add_default(&self, file_offset: i64, size: i32, pts: i64, dts: i64, keyframe: bool) {
        self.add(file_offset, size, pts, dts, keyframe, 1);
    }

    pub fn last_duration(&self) -> i64 {
        self.inner.borrow().last_duration
    }

    pub fn set_last_duration(&self, value: i64) {
        self.inner.borrow_mut().last_duration = value;
    }

    pub fn file_offset(&self, i: usize) -> i64 {
        let mut inner = self.inner.borrow_mut();
        let k = i & MASK;
        inner.block(i).offset[k]
    }

    pub fn sample_size(&self, i: usize) -> i32 {
        let mut inner = self.inner.borrow_mut();
        let k = i & MASK;
        inner.block(i).size[k]
    }

    pub fn pts(&self, i: usize) -> i64 {
        let mut inner = self.inner.borrow_mut();
        let k = i & MASK;
        inner.block(i).pts[k]
    }

    pub fn dts(&self, i: usize) -> i64 {
        let mut inner = self.inner.borrow_mut();
        let k = i & MASK;
        inner.block(i).dts[k]
    }

    pub fn is_keyframe(&self, i: usize) -> bool {
        let mut inner = self.inner.borrow_mut();
        let k = i & MASK;
        (inner.block(i).flags[k] & KEY_FLAG) != 0
    }

    pub fn description_index(&self, i: usize) -> i32 {
        let mut inner = self.inner.borrow_mut();
        let k = i & MASK;
        (inner.block(i).flags[k] & MAX_DESCRIPTION_INDEX as u16) as i32
    }

    pub fn set_pts(&self, i: usize, v: i64) {
        let mut inner = self.inner.borrow_mut();
        let k = i & MASK;
        let b = inner.block(i);
        b.pts[k] = v;
        b.dirty = true;
    }

    pub fn set_dts(&self, i: usize, v: i64) {
        let mut inner = self.inner.borrow_mut();
        let k = i & MASK;
        let b = inner.block(i);
        b.dts[k] = v;
        b.dirty = true;
    }

    /// 把 [from, to) 行的 pts/dts 平移 `ticks`。
    pub fn shift(&self, from: usize, to: usize, ticks: i64) {
        if ticks == 0 {
            return;
        }
        let mut inner = self.inner.borrow_mut();
        for j in from..to {
            let k = j & MASK;
            let b = inner.block(j);
            b.pts[k] += ticks;
            b.dts[k] += ticks;
            b.dirty = true;
        }
    }

    pub fn raw_duration(&self, i: usize) -> i64 {
        self.inner.borrow().raw_duration(i)
    }

    pub fn derive_durations(&self) {
        self.derive_durations_repair(-1, i64::MAX);
    }

    pub fn derive_durations_repair(&self, repair_typical: i64, repair_limit: i64) {
        let mut inner = self.inner.borrow_mut();
        inner.durations_derived = true;
        inner.repair_typical = repair_typical;
        inner.repair_limit = repair_limit;
    }

    pub fn duration(&self, i: usize) -> i64 {
        let inner = self.inner.borrow();
        if !inner.durations_derived {
            return 0;
        }
        let mut d = inner.raw_duration(i);
        if inner.repair_typical > 0 && (d < 0 || d > inner.repair_limit) {
            d = inner.repair_typical;
        }
        if d < 0 {
            0
        } else {
            d
        }
    }

    pub fn close(&self) {
        self.inner.borrow_mut().close();
    }
}

/// 上游 `Sample`：一行采样记录的视图。
pub struct Sample {
    table: SampleTable,
    index: usize,
}

impl Sample {
    pub fn index(&self) -> usize {
        self.index
    }
    pub fn file_offset(&self) -> i64 {
        self.table.file_offset(self.index)
    }
    pub fn size(&self) -> i32 {
        self.table.sample_size(self.index)
    }
    pub fn pts(&self) -> i64 {
        self.table.pts(self.index)
    }
    pub fn set_pts(&self, v: i64) {
        self.table.set_pts(self.index, v);
    }
    pub fn dts(&self) -> i64 {
        self.table.dts(self.index)
    }
    pub fn set_dts(&self, v: i64) {
        self.table.set_dts(self.index, v);
    }
    pub fn is_keyframe(&self) -> bool {
        self.table.is_keyframe(self.index)
    }
    pub fn duration_ticks(&self) -> i64 {
        self.table.duration(self.index)
    }
    pub fn sample_description_index(&self) -> i32 {
        self.table.description_index(self.index)
    }
}

/// 上游 `upperMedian(source)`：非负值源的上中位数（排序后下标 n/2），空返回 -1。
/// 精确基数选择：16 位直方图分四趟，不需要把值全部存下来。
pub fn upper_median<F>(mut source: F) -> i64
where
    F: FnMut(&mut dyn FnMut(i64)),
{
    let mut n: i64 = 0;
    source(&mut |_| n += 1);
    if n == 0 {
        return -1;
    }
    let mut rank = n / 2;
    let mut prefix: u64 = 0;
    let mut prefix_mask: u64 = 0;
    let mut hist = [0i64; 1 << 16];
    for shift in [48u32, 32, 16, 0] {
        hist.fill(0);
        let p = prefix;
        let m = prefix_mask;
        source(&mut |v| {
            let u = v as u64;
            if (u & m) == p {
                hist[((u >> shift) & 0xFFFF) as usize] += 1;
            }
        });
        let mut b = 0usize;
        while rank >= hist[b] {
            rank -= hist[b];
            b += 1;
        }
        prefix |= (b as u64) << shift;
        prefix_mask |= 0xFFFFu64 << shift;
    }
    prefix as i64
}

/// 上游 `Track`：解复用一个轨道累积出的编解码配置、尺寸/音频参数与采样表。
#[derive(Clone)]
pub struct Track {
    pub codec: Codec,
    pub samples: SampleTable,
    /// MP4 媒体时间刻度：视频 90000，音频为采样率。
    pub timescale: i32,
    pub language: Option<String>,
    // --- 视频 ---
    pub width: i32,
    pub height: i32,
    pub matrix: Option<[i32; 9]>,
    /// 采样只有呈现时间（DTS=PTS，B 帧间可乱序），如 Matroska 输入。
    pub pts_only: bool,
    pub sar_num: i32,
    pub sar_den: i32,
    pub colour_primaries: i32,
    pub transfer_characteristics: i32,
    pub matrix_coefficients: i32,
    pub full_range: bool,
    pub chroma_format: i32,
    pub bit_depth_luma: i32,
    pub bit_depth_chroma: i32,
    pub temporal_layers: i32,
    pub temporal_id_nested: bool,
    // --- 音频 ---
    pub sample_rate: i32,
    pub channel_count: i32,
    pub mpeg_audio_layer: i32,
    pub parameter_sets: Vec<Vec<u8>>,
    pub audio_specific_config: Option<Vec<u8>>,
    pub decoder_config_record: Option<Vec<u8>>,
    pub nal_length_size: i32,
    pub sample_entry_box: Option<Vec<u8>>,
    pub additional_sample_entries: Vec<Vec<u8>>,
    pub section_breaks: Vec<usize>,
    pub matroska_codec_id: Option<String>,
    pub object_type_indication: i32,
    pub codec_delay_ns: i64,
    pub seek_pre_roll_ns: i64,
    pub end_padding_ns: i64,
    pub end_padding_sample: i32,
    pub audio_bit_depth: i32,
    // --- RemuxCheck 关注项 ---
    pub composition_may_precede_decode: bool,
    pub guessed_timestamps: i32,
    pub unmarked_jump_back: i64,
}

impl Track {
    pub fn new(codec: Codec) -> Self {
        Self {
            codec,
            samples: SampleTable::new(),
            timescale: 90000,
            language: None,
            width: 0,
            height: 0,
            matrix: None,
            pts_only: false,
            sar_num: 0,
            sar_den: 0,
            colour_primaries: -1,
            transfer_characteristics: -1,
            matrix_coefficients: -1,
            full_range: false,
            chroma_format: 1,
            bit_depth_luma: 8,
            bit_depth_chroma: 8,
            temporal_layers: 1,
            temporal_id_nested: false,
            sample_rate: 0,
            channel_count: 0,
            mpeg_audio_layer: 3,
            parameter_sets: Vec::new(),
            audio_specific_config: None,
            decoder_config_record: None,
            nal_length_size: 4,
            sample_entry_box: None,
            additional_sample_entries: Vec::new(),
            section_breaks: Vec::new(),
            matroska_codec_id: None,
            object_type_indication: 0,
            codec_delay_ns: 0,
            seek_pre_roll_ns: 0,
            end_padding_ns: 0,
            end_padding_sample: -1,
            audio_bit_depth: 0,
            composition_may_precede_decode: false,
            guessed_timestamps: 0,
            unmarked_jump_back: -1,
        }
    }

    pub fn is_ready(&self) -> bool {
        if self.samples.is_empty() {
            return false;
        }
        if self.matroska_codec_id.is_some() {
            return true;
        }
        if self.sample_entry_box.is_some() {
            return true;
        }
        match self.codec {
            Codec::H264 | Codec::H265 => {
                self.width > 0 && self.height > 0 && !self.parameter_sets.is_empty()
            }
            Codec::Aac => self.audio_specific_config.is_some() && self.sample_rate > 0,
            Codec::Ac3 | Codec::Eac3 | Codec::Mp3 => self.sample_rate > 0,
            Codec::Opus => self.decoder_config_record.is_some(),
            Codec::MpegVideo | Codec::Mpeg4Visual => {
                self.width > 0 && self.height > 0 && self.decoder_config_record.is_some()
            }
            Codec::Dts => self.sample_rate > 0,
            _ => true,
        }
    }

    pub fn duration_ticks(&self) -> i64 {
        let mut sum = 0i64;
        for i in 0..self.samples.size() {
            sum += self.samples.duration(i);
        }
        sum
    }

    /// 把 `from` 的编解码配置（不含采样）复制进本轨道（编解码器相同）。
    pub fn copy_config_from(&mut self, from: &Track) {
        self.timescale = from.timescale;
        if self.language.is_none() {
            self.language = from.language.clone();
        }
        self.width = from.width;
        self.height = from.height;
        self.matrix = from.matrix;
        self.pts_only = from.pts_only;
        self.sar_num = from.sar_num;
        self.sar_den = from.sar_den;
        self.colour_primaries = from.colour_primaries;
        self.transfer_characteristics = from.transfer_characteristics;
        self.matrix_coefficients = from.matrix_coefficients;
        self.full_range = from.full_range;
        self.chroma_format = from.chroma_format;
        self.bit_depth_luma = from.bit_depth_luma;
        self.bit_depth_chroma = from.bit_depth_chroma;
        self.temporal_layers = from.temporal_layers;
        self.temporal_id_nested = from.temporal_id_nested;
        self.sample_rate = from.sample_rate;
        self.channel_count = from.channel_count;
        self.mpeg_audio_layer = from.mpeg_audio_layer;
        self.parameter_sets = from.parameter_sets.clone();
        self.audio_specific_config = from.audio_specific_config.clone();
        self.decoder_config_record = from.decoder_config_record.clone();
        self.sample_entry_box = from.sample_entry_box.clone();
        self.additional_sample_entries = from.additional_sample_entries.clone();
        self.matroska_codec_id = from.matroska_codec_id.clone();
        self.object_type_indication = from.object_type_indication;
        self.audio_bit_depth = from.audio_bit_depth;
        self.codec_delay_ns = from.codec_delay_ns;
        self.seek_pre_roll_ns = from.seek_pre_roll_ns;
        self.composition_may_precede_decode = from.composition_may_precede_decode;
    }

    /// `entry` 的 1-based stsd 下标；未见过则登记为额外 sample entry。
    pub fn description_index_for(&mut self, entry: &[u8]) -> i32 {
        if self.sample_entry_box.as_deref() == Some(entry) {
            return 1;
        }
        if let Some(index) = self
            .additional_sample_entries
            .iter()
            .position(|existing| existing.as_slice() == entry)
        {
            return index as i32 + 2;
        }
        self.additional_sample_entries.push(entry.to_vec());
        self.additional_sample_entries.len() as i32 + 1
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fill(table: &SampleTable, n: usize) {
        for i in 0..n {
            table.add(
                i as i64 * 7 + (1i64 << 33),
                100 + i as i32,
                i as i64 * 3000 + 6000,
                i as i64 * 3000,
                i % 5 == 0,
                1 + (i % 3) as i32,
            );
        }
    }

    fn rows(table: &SampleTable) -> Vec<(i64, i32, i64, i64, bool, i32)> {
        (0..table.size())
            .map(|i| {
                (
                    table.file_offset(i),
                    table.sample_size(i),
                    table.pts(i),
                    table.dts(i),
                    table.is_keyframe(i),
                    table.description_index(i),
                )
            })
            .collect()
    }

    fn temp_dir(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "xdm-sample-table-{name}-{}-{}",
            std::process::id(),
            uuid::Uuid::new_v4().simple()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn spilled_rows_read_back_and_keep_changes() {
        let dir = temp_dir("spill");
        let n = 10_000;
        let memory = SampleTable::new();
        fill(&memory, n);
        {
            let scope = SampleSpill::open(&dir);
            let spilled = SampleTable::new();
            fill(&spilled, n);
            let files = fs::read_dir(&dir).unwrap().count();
            assert_eq!(files, 1, "one scratch file");
            assert_eq!(rows(&memory), rows(&spilled), "same rows as in memory");
            for table in [&memory, &spilled] {
                table.set_pts(5, -1);
                table.set_dts(2049, 42);
                table.shift(3000, 9000, 90_000);
                table.get(7000).set_pts(123);
            }
            for i in [9999usize, 0, 4100, 6200, 8300] {
                let _ = spilled.pts(i);
            }
            assert_eq!(rows(&memory), rows(&spilled), "changes survive eviction");
            scope.close();
            assert_eq!(
                fs::read_dir(&dir).unwrap().count(),
                0,
                "scratch file deleted"
            );
        }
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn upper_median_matches_sorting_and_empty() {
        assert_eq!(upper_median(|_sink| {}), -1);
        for values in [
            vec![5i64],
            vec![1, 9],
            vec![1, 2, 3, 10, 1001],
            (0..101)
                .map(|i| ((i * 7919) % 10007) as i64)
                .collect::<Vec<_>>(),
        ] {
            let mut sorted = values.clone();
            sorted.sort();
            let expected = sorted[values.len() / 2];
            assert_eq!(
                upper_median(|sink| {
                    for &v in &values {
                        sink(v);
                    }
                }),
                expected
            );
        }
    }

    #[test]
    fn durations_and_last_row_duration() {
        let table = SampleTable::new();
        assert_eq!(table.duration(0), 0);
        fill(&table, 5);
        assert_eq!(table.duration(0), 0); // derives not enabled
        table.derive_durations();
        for i in 0..4 {
            assert_eq!(table.duration(i), 3000);
        }
        assert_eq!(table.duration(4), 3000);
        // 最后一帧自带短时长时不再重复上一步长。
        let short = SampleTable::new();
        short.add(0, 10, 0, 0, true, 1);
        short.add(10, 10, 1024, 1024, false, 1);
        short.set_last_duration(500);
        short.derive_durations();
        assert_eq!(short.duration(0), 1024);
        assert_eq!(short.duration(1), 500);
    }

    #[test]
    fn negative_and_huge_gaps_are_repaired() {
        let table = SampleTable::new();
        table.add(0, 1, 0, 0, true, 1);
        table.add(1, 1, 100, 100, false, 1);
        table.add(2, 1, 50, 50, false, 1); // 回退
        table.add(3, 1, 100_000, 100_000, false, 1); // 超大间隔
        table.add(4, 1, 100_100, 100_100, false, 1);
        table.derive_durations_repair(100, 800);
        assert_eq!(table.duration(0), 100);
        assert_eq!(table.duration(1), 100); // 回退替换
        assert_eq!(table.duration(2), 100);
        assert_eq!(table.duration(3), 100); // 超大间隔替换
        assert_eq!(table.duration(4), 100);
    }

    #[test]
    fn sample_view_and_track_readiness() {
        let table = SampleTable::new();
        fill(&table, 3);
        let sample = table.get(2);
        assert_eq!(sample.index(), 2);
        assert_eq!(sample.sample_description_index(), 3);
        assert!(!sample.is_keyframe());
        sample.set_pts(777);
        assert_eq!(table.pts(2), 777);

        let mut track = Track::new(Codec::H264);
        assert!(!track.is_ready());
        track.samples.add(0, 4, 0, 0, true, 1);
        assert!(!track.is_ready());
        track.width = 1920;
        track.height = 1080;
        assert!(!track.is_ready());
        track.parameter_sets.push(vec![0x67, 0x42]);
        assert!(track.is_ready());

        let mut audio = Track::new(Codec::Aac);
        audio.samples.add(0, 4, 0, 0, true, 1);
        assert!(!audio.is_ready());
        audio.sample_rate = 48000;
        assert!(!audio.is_ready());
        audio.audio_specific_config = Some(vec![0x11, 0x90]);
        assert!(audio.is_ready());

        let mut copy = Track::new(Codec::H264);
        copy.copy_config_from(&track);
        assert_eq!(copy.width, 1920);
        assert_eq!(copy.parameter_sets, vec![vec![0x67, 0x42]]);
        assert!(copy.samples.is_empty());

        let entry = vec![1, 2, 3];
        let mut track = Track::new(Codec::OtherVideo);
        track.sample_entry_box = Some(entry.clone());
        assert_eq!(track.description_index_for(&entry), 1);
        assert_eq!(track.description_index_for(&[9, 9]), 2);
        assert_eq!(track.description_index_for(&entry), 1);
        assert_eq!(track.description_index_for(&[9, 9]), 2);
        assert_eq!(track.description_index_for(&[8]), 3);
    }
}
