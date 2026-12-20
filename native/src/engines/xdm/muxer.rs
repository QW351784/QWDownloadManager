//! 逐行移植自 XDM `media/muxer/Muxer.kt`：分段合并器抽象、输出种类与分段元信息。
//! 具体 `TransmuxingMuxer`/`FFmpegMuxer` 实现见后续批次。
//!
//! 上游：XDM https://github.com/subhra74/xdm
//! Copyright 2026 Subhra Das Gupta
//! SPDX-License-Identifier: GPL-3.0-or-later WITH AdditionRef-XDM-Android-Official-Store-Builds
//! 本项目按 AGPL-3.0-or-later 兼容方式并入，保留上游版权与许可声明。

use std::collections::BTreeMap;
use std::path::Path;

/// 上游 `OutputKind`：上次成功合并的输出方式。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum OutputKind {
    Remuxed,
    TsFallback,
    AsIs,
}

impl Default for OutputKind {
    fn default() -> Self {
        OutputKind::Remuxed
    }
}

/// 上游 `SegmentInfo`：合并回退时每个分段文件的播放列表信息。
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct SegmentInfo {
    pub duration: f64,
    pub section: i32,
    pub init: bool,
}

/// 上游 `Muxer` 接口。方法接收 `&self`：上游 `stop()` 可从其它线程与正在进行的
/// `mux()` 并发调用（子类内部用原子量/互斥量保存可变状态）。
pub trait Muxer: Send + Sync {
    fn mux(
        &self,
        segments: &[String],
        output: &Path,
        progress: &mut dyn FnMut(i32),
        temp_dir: &str,
        independent_segment: bool,
        is_mp4: bool,
        discontinuous: bool,
    ) -> bool;

    fn mux_two_files(
        &self,
        file1: &str,
        file2: &str,
        output: &Path,
        progress: &mut dyn FnMut(i32),
        temp_dir: &str,
    ) -> bool;

    fn mux_streams(
        &self,
        audio_segments: &[String],
        video_segments: &[String],
        output: &Path,
        progress: &mut dyn FnMut(i32),
        temp_dir: &str,
        independent_segment: bool,
        is_mp4: bool,
        discontinuous: bool,
    ) -> bool;

    fn stop(&self);

    /// 上次成功合并的时间零点（源时间轴秒）；字幕据此平移。
    fn timeline_start_sec(&self) -> Option<f64> {
        None
    }

    /// 上次失败原因（非停止/缺媒体）。
    fn last_error(&self) -> Option<String> {
        None
    }

    /// 上次成功合并实际写出的容器扩展名（不带点，如 `mkv`）。
    fn output_container(&self) -> Option<String> {
        None
    }

    fn output_kind(&self) -> OutputKind {
        OutputKind::Remuxed
    }

    fn set_segment_info(&self, _info: BTreeMap<String, SegmentInfo>) {}

    fn set_keep_original_format(&self, _keep: bool) {}
}
