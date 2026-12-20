//! 逐行移植自 XDM `media/muxer/transmux/es/AnnexBReader.kt`：
//! H.264/H.265 共用基类——把 Annex-B 字节流切成访问单元（每个 AU 一个 MP4 采样，NAL 改写为
//! 4 字节长度前缀）。PES 只是传输层：一个 AU 可跨多个 PES、NAL 或起始码可跨 PES 边界，
//! 因此字节流跨 `consume` 连续处理，AU 由内容界定（AUD、切片后的参数集/SEI、新图像首切片）。
//! 同一 PES 的 PTS 属于在该 PES 内开始的第一个 AU；没有 PTS 开始的 AU 先按推测帧长外推，
//! 下个真实时间戳到来时均匀回填。段首关键帧之前的帧被丢弃，参数集变化时切换 sample entry。
//!
//! 上游：XDM https://github.com/subhra74/xdm
//! Copyright 2026 Subhra Das Gupta
//! SPDX-License-Identifier: GPL-3.0-or-later WITH AdditionRef-XDM-Android-Official-Store-Builds
//! 本项目按 AGPL-3.0-or-later 兼容方式并入，保留上游版权与许可声明。

use std::collections::BTreeMap;
use std::panic::{catch_unwind, AssertUnwindSafe};

use super::dts_inference::{back_fill_leading, DtsInference};
use super::es_common::{ByteArrayBuilder, ElementaryStreamReader, SampleSink};
use super::sample_entries::SampleEntries;
use super::sample_track::{SampleTable, Track};
use super::transmux_io::find_start_code;

pub const NO_TS: i64 = i64::MIN;
/// 30 fps 一帧的 90 kHz 刻度，仅在尚未知帧间隔时使用。
const DEFAULT_INTERVAL: i64 = 3000;
/// 解码时间往回这么远（1 秒，没有重排会这么深）或往前这么远（2 秒）就开始新 section。
const JUMP_BACK: i64 = 90_000;
const JUMP_FORWARD: i64 = 180_000;

/// 编解码器专用钩子（H264Handler / H265Handler）。
pub trait AnnexBHandler {
    fn header_size(&self) -> usize;
    fn is_vcl(&self, buf: &[u8], start: usize) -> bool;
    fn is_keyframe(&self, buf: &[u8], start: usize) -> bool;
    fn is_first_slice_of_picture(&mut self, buf: &[u8], start: usize, end: usize) -> bool;
    fn starts_access_unit(&self, buf: &[u8], start: usize) -> bool;
    /// 检查任意 NAL（采集参数集）并返回是否写入采样，以及要登记的 `(NAL类型, 参数集id)`。
    fn keep_nal(&mut self, buf: &[u8], start: usize, end: usize) -> NalDecision;
    fn parameter_set_type(&self, nal: &[u8]) -> u8;
    fn sps_type(&self) -> u8;
    /// 把参数集字段（尺寸、位深、色彩…）读进 `into`；畸形的集合可能 panic，由调用方捕获。
    fn on_parameter_set(&self, nal_type: u8, nal: &[u8], into: &mut Track);
    fn is_base_layer(&self, _buf: &[u8], _start: usize) -> bool {
        true
    }
    fn marks_random_access(&self, _buf: &[u8], _start: usize, _end: usize) -> bool {
        false
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct NalDecision {
    pub keep: bool,
    pub parameter_set: Option<(u8, i32)>,
}

impl NalDecision {
    pub fn keep(keep: bool) -> Self {
        Self {
            keep,
            parameter_set: None,
        }
    }
    pub fn param_set(ty: u8, id: i32) -> Self {
        Self {
            keep: true,
            parameter_set: Some((ty, id)),
        }
    }
}

/// 上游 `AnnexBReader`。
pub struct AnnexBReader {
    sink: Box<dyn SampleSink>,
    handler: Box<dyn AnnexBHandler>,
    track: Track,
    /// 正在读取的 NAL 单元字节，从 NAL 头起（不含起始码）。
    nal: ByteArrayBuilder,
    /// 见到第一个起始码之前为 false：之前的字节不属于任何 NAL 单元。
    synced: bool,
    /// 当前 NAL 开始所在 PES 的时间戳（尚未被 AU 使用）。
    nal_pts: i64,
    nal_dts: i64,
    /// 最近 PES 的 PTS/DTS，直到其后开始的第一个 NAL 取走它们。
    pes_pts: i64,
    pes_dts: i64,
    /// 该 PES（NAL/AU）是否自带 DTS 而不只是 PTS。
    pes_dts_given: bool,
    nal_dts_given: bool,
    au_dts_given: bool,
    /// 切在图像中间的 PES：它开头是上一幅图的最后几片，本 PES 的 PTS/DTS 属于
    /// 随后在该 PES 内开始的第一个 AU，因此暂存（heldPes 匹配才取走）。
    held_pts: i64,
    held_dts: i64,
    held_dts_given: bool,
    held_pes: i64,
    pes_count: i64,
    nal_pes: i64,

    // ---- 正在组装的访问单元 ----
    au: ByteArrayBuilder,
    au_has_vcl: bool,
    au_keyframe: bool,
    au_pts: i64,
    au_dts: i64,

    // ---- 时间戳外推 ----
    last_pts: i64,
    last_dts: i64,
    last_interval: i64,

    dts_inference: DtsInference,
    /// 上一个真实时间戳之后时间被外推的采样（track.samples 下标）。
    provisional: Vec<usize>,
    last_real_dts: i64,

    // ---- section 与解码配置 ----
    /// 到目前的流 section 数（每次 `section_start` 或时间戳跳变 +1）。
    section: i32,
    /// 正在组装的 AU 开始时的 section。
    au_section: i32,
    au_open: bool,
    /// 第一个关键帧已写出的 section（-1 尚未有）。
    keyframe_section: i32,
    /// 在其 section 首个关键帧之前被丢弃的 AU 总数。
    pub dropped_leading: i32,
    dropped_in_section: i32,
    /// 每 `(NAL类型, id)` 的最新参数集，整条流范围。
    latest_parameter_sets: BTreeMap<i64, Vec<u8>>,
    /// 正在组装的 AU 携带的参数集，每 `(类型, id)`。
    au_parameter_sets: BTreeMap<i64, Vec<u8>>,
    config_frozen: bool,
    /// 当前采样指向的 sample entry 所用参数集，以及其 1-based stsd 下标。
    current_sets: Vec<Vec<u8>>,
    description_index: i32,
}

impl AnnexBReader {
    pub fn new(handler: Box<dyn AnnexBHandler>, track: Track, sink: Box<dyn SampleSink>) -> Self {
        let dts_inference = DtsInference::new(track.samples.clone());
        Self {
            sink,
            handler,
            track,
            nal: ByteArrayBuilder::new(256 * 1024),
            synced: false,
            nal_pts: NO_TS,
            nal_dts: NO_TS,
            pes_pts: NO_TS,
            pes_dts: NO_TS,
            pes_dts_given: false,
            nal_dts_given: false,
            au_dts_given: false,
            held_pts: NO_TS,
            held_dts: NO_TS,
            held_dts_given: false,
            held_pes: -1,
            pes_count: 0,
            nal_pes: -1,
            au: ByteArrayBuilder::new(64 * 1024),
            au_has_vcl: false,
            au_keyframe: false,
            au_pts: NO_TS,
            au_dts: NO_TS,
            last_pts: NO_TS,
            last_dts: NO_TS,
            last_interval: 0,
            dts_inference,
            provisional: Vec::new(),
            last_real_dts: NO_TS,
            section: 0,
            au_section: 0,
            au_open: false,
            keyframe_section: -1,
            dropped_leading: 0,
            dropped_in_section: 0,
            latest_parameter_sets: BTreeMap::new(),
            au_parameter_sets: BTreeMap::new(),
            config_frozen: false,
            current_sets: Vec::new(),
            description_index: 1,
        }
    }

    pub fn track(&self) -> &Track {
        &self.track
    }

    pub fn track_mut(&mut self) -> &mut Track {
        &mut self.track
    }

    pub fn consume(&mut self, data: &[u8], offset: usize, length: usize, pts: i64, dts: i64) {
        self.pes_count += 1;
        if pts >= 0 {
            self.pes_pts = pts;
            self.pes_dts = if dts >= 0 { dts } else { pts };
            self.pes_dts_given = dts >= 0;
        }
        // 往回 3 字节继续扫描，跨 PES 拆开的起始码仍能找到。
        let mut scan_from = self.nal.size.saturating_sub(3);
        self.nal.write(data, offset, length);
        let end = self.nal.size;
        let mut nal_start = 0usize;
        loop {
            let sc = find_start_code(&self.nal.buffer, scan_from, end);
            if sc >= end {
                break;
            }
            if self.synced {
                self.complete_nal(nal_start, sc);
            }
            self.synced = true;
            nal_start = sc + 3;
            scan_from = nal_start;
            // 这个 NAL 在当前 PES 开始：取走 PES 时间戳（只取一次）。
            self.nal_pts = self.pes_pts;
            self.nal_dts = self.pes_dts;
            self.nal_dts_given = self.pes_dts_given;
            self.nal_pes = self.pes_count;
            self.pes_pts = NO_TS;
            self.pes_dts = NO_TS;
        }
        if !self.synced {
            // 只保留可能的半个起始码。
            self.nal.compact(end.saturating_sub(3));
        } else {
            self.nal.compact(nal_start);
        }
        // PES 时间戳只属于在该 PES 开始的 AU。
        self.pes_pts = NO_TS;
        self.pes_dts = NO_TS;
    }

    pub fn finish(&mut self) {
        if self.synced && self.nal.size > 0 {
            let end = self.nal.size;
            self.complete_nal(0, end);
        }
        self.nal.reset();
        self.emit_access_unit();
        self.dts_inference.finish();
        // 上游在此记录推断日志；Rust 侧无日志后端，保持静默计数在 dts_inference.inferred。
    }

    /// NAL 字节 [start, end) 完整；去掉尾部零字节（4 字节起始码、填充）。
    fn complete_nal(&mut self, start: usize, end: usize) {
        let mut e = end;
        while e > start && self.nal.buffer[e - 1] == 0 {
            e -= 1;
        }
        if e - start < self.handler.header_size() {
            return;
        }
        let ts = self.nal_pts;
        let ts_dts = self.nal_dts;
        let given = self.nal_dts_given;
        self.nal_pts = NO_TS;
        self.nal_dts = NO_TS;
        let pes = self.nal_pes;
        self.on_nal(start, e, ts, ts_dts, given, pes);
    }

    fn on_nal(&mut self, start: usize, end: usize, pts: i64, dts: i64, dts_given: bool, pes: i64) {
        if !self.handler.is_base_layer(&self.nal.buffer, start) {
            // 增强层 NAL（MV-HEVC、SHVC）随基础图像一起传输，绝不切分图像。
            if self.au_has_vcl || self.au.size > 0 {
                let len = end - start;
                self.au.write_int(len as i32);
                self.au.write(&self.nal.buffer, start, len);
            }
            return;
        }
        let vcl = self.handler.is_vcl(&self.nal.buffer, start);
        // 每个切片都要看（读取器可能记住上一个切片的位置），不只是 AU 首个切片之后的。
        let starts_au = if vcl {
            self.handler
                .is_first_slice_of_picture(&self.nal.buffer, start, end)
                && self.au_has_vcl
        } else {
            self.au_has_vcl && self.handler.starts_access_unit(&self.nal.buffer, start)
        };
        if starts_au {
            self.emit_access_unit();
        }
        if !self.au_open {
            self.au_open = true;
            self.au_section = self.section;
        }
        if pts != NO_TS && self.au_pts != NO_TS {
            // 这幅图在更早的 PES 开始：这些时间戳属于下一幅图。
            self.held_pts = pts;
            self.held_dts = dts;
            self.held_dts_given = dts_given;
            self.held_pes = pes;
        } else if pts != NO_TS {
            self.au_pts = pts;
            self.au_dts = dts;
            self.au_dts_given = dts_given;
            self.held_pts = NO_TS;
        } else if self.held_pts != NO_TS && self.au_pts == NO_TS && pes == self.held_pes {
            self.au_pts = self.held_pts;
            self.au_dts = self.held_dts;
            self.au_dts_given = self.held_dts_given;
            self.held_pts = NO_TS;
            self.held_dts = NO_TS;
        }

        if vcl {
            self.au_has_vcl = true;
            if self.handler.is_keyframe(&self.nal.buffer, start) {
                self.au_keyframe = true;
            }
        } else if self
            .handler
            .marks_random_access(&self.nal.buffer, start, end)
        {
            self.au_keyframe = true;
        }
        let decision = self.handler.keep_nal(&self.nal.buffer, start, end);
        if let Some((nal_type, id)) = decision.parameter_set {
            let nal = self.nal.buffer[start..end].to_vec();
            self.offer_parameter_set(nal_type, id, &nal);
        }
        if decision.keep {
            let len = end - start;
            self.au.write_int(len as i32);
            self.au.write(&self.nal.buffer, start, len);
        }
    }

    fn emit_access_unit(&mut self) {
        if !self.au_has_vcl {
            self.au_open = false;
            return;
        }
        // 解码时间跳变（往回超过 JUMP_BACK 或往前超过 JUMP_FORWARD）也开新 section，
        // 适用于没有播放列表标注不连续点的输入。
        if self.au_pts != NO_TS
            && self.last_real_dts != NO_TS
            && self.au_section == self.section
            && (self.au_dts < self.last_real_dts - JUMP_BACK
                || self.au_dts > self.last_real_dts + JUMP_FORWARD)
        {
            self.section += 1;
            self.au_section = self.section;
        }
        if self.au_section != self.keyframe_section {
            if !self.au_keyframe {
                // 在其 section 首个关键帧之前（流开头或不连续点之后）：参考帧从未发送或属于
                // 其他内容，丢弃（同 ffmpeg stream copy 在开头丢弃非关键帧）。
                self.dropped_leading += 1;
                self.dropped_in_section += 1;
                self.discard_access_unit();
                return;
            }
            self.keyframe_section = self.au_section;
            if !self.config_frozen {
                self.freeze_config();
            }
            self.dropped_in_section = 0;
        }
        if self.au_keyframe && self.config_frozen {
            self.follow_config();
        }
        self.au_parameter_sets.clear();
        let mut pts = self.au_pts;
        let mut dts = self.au_dts;
        let real = pts != NO_TS;
        if !real {
            // 没有 PES 时间戳到达这幅图：先沿用节奏外推；下个真实时间戳到来后这些采样会
            // 均匀铺到它之前（同一 PES 的隔行两场各得半帧）。
            let step = if self.last_interval > 0 {
                self.last_interval
            } else {
                DEFAULT_INTERVAL
            };
            dts = if self.last_dts != NO_TS {
                self.last_dts + step
            } else {
                0
            };
            pts = if self.last_pts != NO_TS {
                dts + (self.last_pts - self.last_dts)
            } else {
                dts
            };
        } else if !self.provisional.is_empty() && self.last_real_dts == NO_TS {
            // 流首个时间戳之前的图像：从它往回排。
            back_fill_leading(
                &self.track.samples,
                self.provisional.len(),
                dts,
                DEFAULT_INTERVAL,
            );
        } else if !self.provisional.is_empty()
            && self.last_real_dts != NO_TS
            && dts > self.last_real_dts
        {
            let n = (self.provisional.len() + 1) as i64;
            let span = dts - self.last_real_dts;
            let provisional = self.provisional.clone();
            for (k, &index) in provisional.iter().enumerate() {
                let offset = self.track.samples.pts(index) - self.track.samples.dts(index);
                let new_dts = self.last_real_dts + span * (k as i64 + 1) / n;
                self.track.samples.set_dts(index, new_dts);
                self.track.samples.set_pts(index, new_dts + offset);
            }
            self.last_interval = span / n;
        } else if self.last_dts != NO_TS && dts > self.last_dts {
            self.last_interval = dts - self.last_dts;
        }
        self.last_pts = pts;
        self.last_dts = dts;

        let au_size = self.au.size;
        let file_offset = self.sink.write_sample_data(&self.au.buffer, 0, au_size);
        self.track.samples.add(
            file_offset,
            au_size as i32,
            pts,
            dts,
            self.au_keyframe,
            self.description_index,
        );
        if real {
            self.provisional.clear();
            self.last_real_dts = dts;
            let index = self.track.samples.size() - 1;
            self.dts_inference
                .added(index, pts, dts, self.au_dts_given, self.au_section);
        } else {
            let index = self.track.samples.size() - 1;
            self.provisional.push(index);
            self.track.guessed_timestamps += 1;
            self.dts_inference.interrupted();
        }
        self.au.reset();
        self.au_has_vcl = false;
        self.au_keyframe = false;
        self.au_open = false;
        self.au_pts = NO_TS;
        self.au_dts = NO_TS;
        self.au_dts_given = false;
    }

    fn discard_access_unit(&mut self) {
        self.au.reset();
        self.au_has_vcl = false;
        self.au_keyframe = false;
        self.au_open = false;
        self.au_pts = NO_TS;
        self.au_dts = NO_TS;
        self.au_dts_given = false;
        self.au_parameter_sets.clear();
    }

    /// 之后的分段属于另一 section（播放列表在它前面标注了 discontinuity）：其首个关键帧
    /// 之前的帧被丢弃。已喂入的数据（尚未被起始码结束的最后一个 NAL 及其 AU）属于上一段，
    /// 现在写出。
    pub fn section_start(&mut self) {
        if self.synced && self.nal.size > 0 {
            let end = self.nal.size;
            self.complete_nal(0, end);
        }
        self.nal.reset();
        self.emit_access_unit();
        self.section += 1;
    }

    /// 参数集在流中出现（它同时留在采样内带内）。在首个关键帧固定解码配置之前把字段读入
    /// `track`（同 ffmpeg 的 extradata 取自首个关键帧）；之后变化另开 sample entry
    /// （`follow_config`）。同一配置记录里放多个同 id 集合会让按记录配置的解码器只取最后一个。
    fn offer_parameter_set(&mut self, nal_type: u8, id: i32, nal: &[u8]) {
        let key = ((nal_type as i64) << 32) | ((id as i64) & 0xFFFF_FFFF);
        self.au_parameter_sets.insert(key, nal.to_vec());
        if self.latest_parameter_sets.get(&key).map(|v| v.as_slice()) == Some(nal) {
            return;
        }
        self.latest_parameter_sets.insert(key, nal.to_vec());
        if !self.config_frozen {
            let handler = &self.handler;
            let track = &mut self.track;
            let _ = catch_unwind(AssertUnwindSafe(|| {
                handler.on_parameter_set(nal_type, nal, track);
            }));
        }
    }

    /// 关键帧生效的参数集：它自带 SPS 时取它携带的（编码器每关键帧重复整套），
    /// 否则取各 `(类型, id)` 的最新值，按类型再按 id 排序。
    fn sets_in_effect(&self) -> Vec<Vec<u8>> {
        let carries_sps = self
            .au_parameter_sets
            .keys()
            .any(|&key| (key >> 32) as i32 == self.handler.sps_type() as i32);
        let from = if carries_sps {
            &self.au_parameter_sets
        } else {
            &self.latest_parameter_sets
        };
        from.values().cloned().collect()
    }

    /// 在首个关键帧固定 `track` 的参数集，并从这些参数集读取字段。
    fn freeze_config(&mut self) {
        self.config_frozen = true;
        let sets = self.sets_in_effect();
        self.current_sets = sets.clone();
        self.track.parameter_sets = sets.clone();
        for nal in &sets {
            let nal_type = self.handler.parameter_set_type(nal);
            let handler = &self.handler;
            let track = &mut self.track;
            let _ = catch_unwind(AssertUnwindSafe(|| {
                handler.on_parameter_set(nal_type, nal, track);
            }));
        }
    }

    /// 后续关键帧：与当前 entry 不同的参数集（分辨率、档次或位深变化，例如广告处）另开
    /// sample entry，让按 entry 配置的解码器重新配置。首个配置始终是 `track` 自己的配置。
    fn follow_config(&mut self) {
        let sets = self.sets_in_effect();
        if sets == self.current_sets {
            return;
        }
        if !sets
            .iter()
            .any(|nal| self.handler.parameter_set_type(nal) == self.handler.sps_type())
        {
            return;
        }
        if self.track.sample_entry_box.is_none() {
            match SampleEntries::build(&self.track) {
                Some(entry) => self.track.sample_entry_box = Some(entry),
                None => return,
            }
        }
        let mut config = Track::new(self.track.codec);
        config.parameter_sets = sets.clone();
        for nal in &sets {
            let nal_type = self.handler.parameter_set_type(nal);
            let handler = &self.handler;
            let _ = catch_unwind(AssertUnwindSafe(|| {
                handler.on_parameter_set(nal_type, nal, &mut config);
            }));
        }
        let Some(entry) = SampleEntries::build(&config) else {
            return;
        };
        self.description_index = self.track.description_index_for(&entry);
        self.current_sets = sets;
    }

    /// 读取一条参数集 NAL（不含起始码）进 `track`，如同它出现在流里：用于从配置记录
    /// 携带参数集的容器（FLV）读取图像尺寸。
    pub fn read_parameter_set(&mut self, nal: &[u8]) {
        if nal.len() > self.handler.header_size() {
            let decision = self.handler.keep_nal(nal, 0, nal.len());
            if let Some((nal_type, id)) = decision.parameter_set {
                self.offer_parameter_set(nal_type, id, nal);
            }
        }
    }
}

impl ElementaryStreamReader for AnnexBReader {
    fn track(&self) -> &Track {
        &self.track
    }
    fn track_mut(&mut self) -> &mut Track {
        &mut self.track
    }
    fn consume(&mut self, data: &[u8], offset: usize, length: usize, pts: i64, dts: i64) {
        AnnexBReader::consume(self, data, offset, length, pts, dts);
    }
    fn finish(&mut self) {
        AnnexBReader::finish(self);
    }
    fn section_start(&mut self) {
        AnnexBReader::section_start(self);
    }
}

/// 测试/调用辅助：读取采样表（克隆句柄）——便于不借用 reader 的情况下检查采样。
pub fn track_samples(track: &Track) -> SampleTable {
    track.samples.clone()
}
