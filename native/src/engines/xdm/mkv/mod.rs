//! XDM `media/muxer/transmux/mkv/` 逐行移植模块（当前先放置上游 `MkvWriter.kt` 末尾的
//! `TrackLostException`，供 `OggWriter` 使用；EBML/Matroska 随后搬入）。
//!
//! 上游：XDM https://github.com/subhra74/xdm
//! Copyright 2026 Subhra Das Gupta
//! SPDX-License-Identifier: GPL-3.0-or-later WITH AdditionRef-XDM-Android-Official-Store-Builds
//! 本项目按 AGPL-3.0-or-later 兼容方式并入，保留上游版权与许可声明。

pub mod ebml_reader;
pub mod ebml_writer;
pub mod matroska_demuxer;
pub mod mkv_writer;

pub use ebml_reader::EbmlReader;
pub use ebml_writer::{Ebml, EbmlBuf};
pub use matroska_demuxer::MatroskaDemuxer;
pub use mkv_writer::MkvWriter;

use std::fmt;

/// 上游 `TrackLostException`：容器无法承载当前轨道，调用方应改选其他容器。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TrackLostException(pub String);

impl TrackLostException {
    pub fn new(message: impl Into<String>) -> Self {
        Self(message.into())
    }
}

impl fmt::Display for TrackLostException {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for TrackLostException {}
