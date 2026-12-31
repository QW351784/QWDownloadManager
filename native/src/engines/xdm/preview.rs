//! 逐行移植自 XDM `downloaders/Preview.kt` 与 `HttpDownloader.kt` 的预览辅助：
//! `PreviewStatus` / `PreviewSource` / `FilePreview` / `SegmentPreview`、`readyFromStart`
//! 与 `inOrderWindow`。
//!
//! 上游：XDM https://github.com/subhra74/xdm
//! Copyright 2026 Subhra Das Gupta
//! SPDX-License-Identifier: GPL-3.0-or-later WITH AdditionRef-XDM-Android-Official-Store-Builds
//! 本项目按 AGPL-3.0-or-later 兼容方式并入，保留上游版权与许可声明。

use std::sync::Arc;

use super::models::Chunk;

/// 上游 `SegmentPreview.ENTRY`。
pub const PREVIEW_ENTRY: &str = "index.m3u8";

/// 上游 `PreviewStatus`：运行中的下载能否边下边看。
#[derive(Clone)]
pub enum PreviewStatus {
    Ready(Arc<dyn PreviewSource>),
    /// 还没有任何已知信息，或下载已停止/正在收尾。
    NotReady,
    /// 永远不会支持：总大小未知，或播放器无法读取正在到达的分片。
    Unsupported,
}

/// 上游 `PreviewSource`：本地预览服务读取的对象；任意线程可调用。
pub trait PreviewSource: Send + Sync {
    /// 下载已停止、失败或正在收尾：这里不会再有新的可读数据。
    fn ended(&self) -> bool;

    fn as_file(&self) -> Option<&dyn FilePreview> {
        None
    }

    fn as_segment(&self) -> Option<&dyn SegmentPreview> {
        None
    }
}

/// 上游 `FilePreview`：写入单个文件的 HTTP 下载。
pub trait FilePreview: PreviewSource {
    fn path(&self) -> String;
    fn size(&self) -> i64;
    /// 从文件开头起连续写入的字节数；不加锁语义见上游。
    fn ready_bytes(&self) -> i64;
}

/// 上游 `SegmentPreview`：HLS/DASH 运行中下载生成持续增长的 HLS 播放列表。
pub trait SegmentPreview: PreviewSource {
    fn playlist(&self, name: &str) -> Option<String>;
    fn segment(&self, name: &str) -> Option<SegmentFile>;
    fn key(&self, index: i32) -> Option<Vec<u8>>;
}

/// 上游 `SegmentPreview.SegmentFile`：媒体内容从文件 [offset] 字节处开始。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SegmentFile {
    pub path: String,
    pub offset: i64,
}

/// 上游 `HttpDownloaderTask.readyFromStart`：从 0 开始连续写入到的文件末尾。
/// 分片按 offset 排序，遇到第一个空洞即停止；分片计数只在其字节落盘后增加。
pub fn ready_from_start(mut chunks: Vec<Arc<Chunk>>) -> i64 {
    chunks.sort_by_key(|chunk| chunk.offset);
    let mut end = 0i64;
    for chunk in chunks {
        if chunk.offset > end {
            break;
        }
        end = end.max(chunk.offset + chunk.downloaded());
    }
    end
}

/// 上游 `HttpDownloaderTask.inOrderWindow`：顺序下载时每个连接每次领取的窗口大小，
/// 约为连接带宽的 4 秒，限制在 2 MiB–16 MiB。
pub const MIN_IN_ORDER_WINDOW: i64 = 2 * 1024 * 1024;
pub const MAX_IN_ORDER_WINDOW: i64 = 16 * 1024 * 1024;

pub fn in_order_window(speed: f32, connections: i32) -> i64 {
    let window = (speed / connections.max(1) as f32 * 4.0) as i64;
    window.clamp(MIN_IN_ORDER_WINDOW, MAX_IN_ORDER_WINDOW)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engines::xdm::models::Chunk;

    fn chunk(offset: i64, downloaded: i64) -> Arc<Chunk> {
        Arc::new(Chunk::with_downloaded(offset, offset, 100, downloaded))
    }

    #[test]
    fn ready_from_start_stops_at_the_first_gap() {
        assert_eq!(ready_from_start(vec![]), 0);
        assert_eq!(
            ready_from_start(vec![chunk(0, 40), chunk(100, 100)]),
            40
        );
        assert_eq!(
            ready_from_start(vec![chunk(100, 50), chunk(0, 100), chunk(200, 100)]),
            150
        );
        assert_eq!(ready_from_start(vec![chunk(100, 100)]), 0);
    }

    #[test]
    fn in_order_window_follows_speed_within_limits() {
        let mb = 1024.0 * 1024.0;
        assert_eq!(in_order_window(0.0, 0), 2 * 1024 * 1024);
        assert_eq!(in_order_window(mb, 8), 2 * 1024 * 1024);
        assert_eq!(in_order_window(10.0 * mb, 8), 5 * 1024 * 1024);
        assert_eq!(in_order_window(500.0 * mb, 8), 16 * 1024 * 1024);
    }
}
