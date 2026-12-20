//! 逐行移植自 XDM `media/muxer/transmux/ContainerWriter.kt`：
//! 容器写出器契约——解复用器把采样字节经 `SampleSink` 流入，写完用累积的 `Track` 收尾。
//!
//! 上游：XDM https://github.com/subhra74/xdm
//! Copyright 2026 Subhra Das Gupta
//! SPDX-License-Identifier: GPL-3.0-or-later WITH AdditionRef-XDM-Android-Official-Store-Builds
//! 本项目按 AGPL-3.0-or-later 兼容方式并入，保留上游版权与许可声明。

use super::es_common::SampleSink;
use super::sample_track::Track;
use super::timeline::presentation_start_for_track;

/// 容器格式写出器（MP4 / Matroska/WebM / Ogg Opus）。
pub trait ContainerWriter: SampleSink {
    /// 流有分段（时间戳重启或跳变）：`finish` 把各段首尾相接。无论此值如何，
    /// 发生回退的轨道都会被修复（见 `Timeline`）。
    fn repair_timeline(&self) -> bool;
    fn set_repair_timeline(&mut self, value: bool);

    /// 调用方对时序被 `RemuxCheck` 拒绝的重封装是否有无损回退（TS 拼接/合并、fMP4 拼接）；
    /// 只在硬问题时询问。默认没有回退；默认 setter 忽略（上游 `remuxCheckFallback` 的默认
    /// setter 为空实现，写出器按需覆盖）。
    fn remux_check_fallback(&mut self) -> Option<&mut dyn FnMut() -> bool> {
        None
    }

    fn set_remux_check_fallback(&mut self, fallback: Option<Box<dyn FnMut() -> bool>>) {
        let _ = fallback;
    }

    /// 写容器结构并完成文件。无媒体或已取消返回 false；I/O 失败抛错（Rust 侧以 panic 或
    /// 写出器内部记录表示），调用方以 `abort` 丢弃半成品输出。
    fn finish(&mut self, tracks: &[Track]) -> bool;

    /// 关闭句柄并删除任何半成品输出。
    fn abort(&mut self);

    /// 轨道自身时间线上成为输出时间零的秒数：默认取任意轨道最早被呈现的采样。
    /// 在 `finish` 之前调用。
    fn presentation_zero(&self, tracks: &[Track]) -> Option<f64> {
        let mut min: Option<f64> = None;
        for track in tracks {
            if track.samples.is_empty() || track.timescale <= 0 {
                continue;
            }
            let value = presentation_start_for_track(track) as f64 / track.timescale as f64;
            min = Some(match min {
                Some(existing) => existing.min(value),
                None => value,
            });
        }
        min
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engines::xdm::sample_codec::Codec;

    struct DummyWriter {
        repair: bool,
        finished: bool,
        aborted: bool,
        bytes: Vec<u8>,
    }

    impl SampleSink for DummyWriter {
        fn write_sample_data(&mut self, data: &[u8], offset: usize, length: usize) -> i64 {
            let start = self.bytes.len() as i64;
            self.bytes.extend_from_slice(&data[offset..offset + length]);
            start
        }
    }

    impl ContainerWriter for DummyWriter {
        fn repair_timeline(&self) -> bool {
            self.repair
        }
        fn set_repair_timeline(&mut self, value: bool) {
            self.repair = value;
        }
        fn finish(&mut self, tracks: &[Track]) -> bool {
            self.finished = !tracks.is_empty();
            self.finished
        }
        fn abort(&mut self) {
            self.aborted = true;
            self.bytes.clear();
        }
    }

    #[test]
    fn default_presentation_zero_is_earliest_presented_sample() {
        let mut video = Track::new(Codec::H264);
        video.timescale = 90_000;
        video.samples.add(0, 1, 90_000, 90_000, true, 1);
        video.samples.add(1, 1, 135_000, 135_000, false, 1);
        let mut audio = Track::new(Codec::Aac);
        audio.timescale = 48_000;
        audio.samples.add(0, 1, 24_000, 24_000, true, 1);
        let empty_video = Track::new(Codec::H265);
        assert_eq!(
            DummyWriter {
                repair: false,
                finished: false,
                aborted: false,
                bytes: vec![],
            }
            .presentation_zero(&[video, audio, empty_video]),
            Some(0.5)
        );
        assert_eq!(
            DummyWriter {
                repair: false,
                finished: false,
                aborted: false,
                bytes: vec![],
            }
            .presentation_zero(&[]),
            None
        );
    }

    #[test]
    fn sample_sink_and_writer_state() {
        let mut writer = DummyWriter {
            repair: false,
            finished: false,
            aborted: false,
            bytes: vec![],
        };
        assert_eq!(writer.write_sample_data(&[1, 2, 3, 4], 1, 2), 0);
        assert_eq!(writer.write_sample_data(&[5, 6], 0, 2), 2);
        assert_eq!(writer.bytes, vec![2, 3, 5, 6]);
        writer.set_repair_timeline(true);
        assert!(writer.repair_timeline());
        assert!(writer.remux_check_fallback().is_none());
        writer.set_remux_check_fallback(Some(Box::new(|| true)));
        assert!(writer.remux_check_fallback().is_none()); // 默认 setter 忽略
        let track = Track::new(Codec::Opus);
        assert!(!writer.finish(&[]));
        assert!(writer.finish(std::slice::from_ref(&track)));
        writer.abort();
        assert!(writer.aborted);
        assert!(writer.bytes.is_empty());
    }
}
