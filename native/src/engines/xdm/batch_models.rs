//! 逐行移植自 XDM `downloaders/Models.kt` 的 `BatchItem`/`BatchDownloadTaskInfo` 与
//! `downloaders/web/batch/BatchModels.kt`（`BatchFile`/`BatchTaskContext`/分片文件名）。
//!
//! 上游：XDM https://github.com/subhra74/xdm
//! Copyright 2026 Subhra Das Gupta
//! SPDX-License-Identifier: GPL-3.0-or-later WITH AdditionRef-XDM-Android-Official-Store-Builds
//! 本项目按 AGPL-3.0-or-later 兼容方式并入，保留上游版权与许可声明。

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicI64, Ordering};
use std::sync::{Arc, Mutex};

use super::models::{ChunkStatus, HeaderMap};
use super::retry::DownloadError;

/// 上游 `BatchItem`：批量任务里的一条链接。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BatchItem {
    pub url: String,
    /// 批内唯一；除非 `name_from_page`，否则服务器 Content-Disposition 仍可替换它。
    pub file_name: String,
    /// 对应 `BatchDownloadTaskInfo.cookies` 的下标，-1 表示不带 Cookie。
    pub cookie_group: i32,
    /// 浏览器报告的尺寸（若有）。
    pub known_size: Option<i64>,
    /// 页面已经给了文件名（`<a download="…">`），服务器名字不得覆盖。
    pub name_from_page: bool,
    /// 双轨视频：`url` 为纯视频轨，此字段为纯音频轨，合并输出为 `file_name`。
    pub audio_url: Option<String>,
}

impl BatchItem {
    pub fn merged(&self) -> bool {
        self.audio_url.is_some()
    }
}

/// 上游 `BatchDownloadTaskInfo`：一个批量下载任务（全部写入 `<folder>/<name>` 目录）。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BatchDownloadTaskInfo {
    pub id: i64,
    pub name: String,
    /// 批量目录的父目录。
    pub folder: String,
    /// 每个条目都携带的请求头（User-Agent、Referer）。
    pub headers: Option<HeaderMap>,
    /// 链接来源页面。
    pub origin: Option<String>,
    /// 同时下载文件数；0 表示用全局设置。
    pub max_piece: i32,
    /// 去重后的 Cookie 头值，被 `BatchItem.cookie_group` 引用。
    pub cookies: Vec<String>,
    pub items: Vec<BatchItem>,
    /// 合并条目两条轨道的下载目录（`<tempDir>/batch-<id>/`）；上游 `var tempDir: String?`。
    pub temp_dir: Option<String>,
}

impl BatchDownloadTaskInfo {
    /// 上游 `batchFolder = File(folder, name).absolutePath`。
    pub fn batch_folder(&self) -> String {
        let folder = Path::new(&self.folder);
        let joined = if folder.is_absolute() {
            folder.join(&self.name)
        } else {
            std::env::current_dir()
                .unwrap_or_else(|_| PathBuf::from("."))
                .join(folder)
                .join(&self.name)
        };
        joined.to_string_lossy().into_owned()
    }

    /// 上游 `trackFolder = tempDir?.let { File(it, "batch-$id").absolutePath }`。
    pub fn track_folder(&self) -> Option<String> {
        let temp_dir = self.temp_dir.as_deref()?;
        let folder = Path::new(temp_dir);
        let joined = if folder.is_absolute() {
            folder.join(format!("batch-{}", self.id))
        } else {
            std::env::current_dir()
                .unwrap_or_else(|_| PathBuf::from("."))
                .join(folder)
                .join(format!("batch-{}", self.id))
        };
        Some(joined.to_string_lossy().into_owned())
    }
}

/// 上游 `BatchFile`：批量任务中单个条目的进度与状态；合并条目还拥有 `video`/`audio` 两条轨道。
pub struct BatchFile {
    pub index: i32,
    pub downloaded: AtomicI64,
    /// 文件全长；服务器报告前为 -1。
    pub length: AtomicI64,
    status: Mutex<ChunkStatus>,
    error: Mutex<Option<DownloadError>>,
    /// 文件正在/将要保存的名字（首个响应后确定；重名被改时更新）。
    final_name: Mutex<Option<String>>,
    /// 合并条目的视频轨（普通条目为 None），任务启动前设置。
    video: Mutex<Option<Arc<BatchFile>>>,
    /// 合并条目的音频轨（普通条目为 None）。
    audio: Mutex<Option<Arc<BatchFile>>>,
    /// 合并条目的两条轨道正在合并；不持久化，重启后重新合并。
    merging: AtomicBool,
    /// 上游 `BatchFile.serverModified`：首个响应 `Last-Modified` 的 epoch 毫秒。
    server_modified: Mutex<Option<i64>>,
}

impl std::fmt::Debug for BatchFile {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("BatchFile")
            .field("index", &self.index)
            .field("downloaded", &self.downloaded.load(Ordering::SeqCst))
            .field("length", &self.length.load(Ordering::SeqCst))
            .field("status", &self.status())
            .field("error", &self.error())
            .field("final_name", &self.final_name())
            .field("merged", &self.merged())
            .field("merging", &self.merging())
            .finish()
    }
}

impl BatchFile {
    pub fn new(index: i32) -> Self {
        Self {
            index,
            downloaded: AtomicI64::new(0),
            length: AtomicI64::new(-1),
            status: Mutex::new(ChunkStatus::Ready),
            error: Mutex::new(None),
            final_name: Mutex::new(None),
            video: Mutex::new(None),
            audio: Mutex::new(None),
            merging: AtomicBool::new(false),
            server_modified: Mutex::new(None),
        }
    }

    pub fn with_values(
        index: i32,
        status: ChunkStatus,
        downloaded: i64,
        length: i64,
        final_name: Option<String>,
        error: Option<DownloadError>,
    ) -> Self {
        Self {
            index,
            downloaded: AtomicI64::new(downloaded),
            length: AtomicI64::new(length),
            status: Mutex::new(status),
            error: Mutex::new(error),
            final_name: Mutex::new(final_name),
            video: Mutex::new(None),
            audio: Mutex::new(None),
            merging: AtomicBool::new(false),
            server_modified: Mutex::new(None),
        }
    }

    pub fn status(&self) -> ChunkStatus {
        *self.status.lock().unwrap_or_else(|e| e.into_inner())
    }

    pub fn set_status(&self, value: ChunkStatus) {
        *self.status.lock().unwrap_or_else(|e| e.into_inner()) = value;
    }

    /// 对应 `AtomicReference.compareAndSet(expect, update)`。
    pub fn compare_and_set_status(&self, expect: ChunkStatus, update: ChunkStatus) -> bool {
        let mut status = self.status.lock().unwrap_or_else(|e| e.into_inner());
        if *status == expect {
            *status = update;
            true
        } else {
            false
        }
    }

    pub fn error(&self) -> Option<DownloadError> {
        *self.error.lock().unwrap_or_else(|e| e.into_inner())
    }

    pub fn set_error(&self, value: Option<DownloadError>) {
        *self.error.lock().unwrap_or_else(|e| e.into_inner()) = value;
    }

    pub fn final_name(&self) -> Option<String> {
        self.final_name
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    pub fn set_final_name(&self, value: Option<String>) {
        *self.final_name.lock().unwrap_or_else(|e| e.into_inner()) = value;
    }

    pub fn video(&self) -> Option<Arc<BatchFile>> {
        self.video.lock().unwrap_or_else(|e| e.into_inner()).clone()
    }

    pub fn audio(&self) -> Option<Arc<BatchFile>> {
        self.audio.lock().unwrap_or_else(|e| e.into_inner()).clone()
    }

    pub fn set_video(&self, value: Option<Arc<BatchFile>>) {
        *self.video.lock().unwrap_or_else(|e| e.into_inner()) = value;
    }

    pub fn set_audio(&self, value: Option<Arc<BatchFile>>) {
        *self.audio.lock().unwrap_or_else(|e| e.into_inner()) = value;
    }

    pub fn set_tracks(&self, video: Arc<BatchFile>, audio: Arc<BatchFile>) {
        self.set_video(Some(video));
        self.set_audio(Some(audio));
    }

    pub fn set_merging(&self, value: bool) {
        self.merging.store(value, Ordering::SeqCst);
    }

    pub fn merging(&self) -> bool {
        self.merging.load(Ordering::SeqCst)
    }

    /// 上游 `BatchFile.serverModified`。
    pub fn server_modified(&self) -> Option<i64> {
        *self.server_modified.lock().unwrap_or_else(|e| e.into_inner())
    }

    pub fn set_server_modified(&self, value: Option<i64>) {
        *self.server_modified.lock().unwrap_or_else(|e| e.into_inner()) = value;
    }

    /// 上游 `merged`：`video != null`。
    pub fn merged(&self) -> bool {
        self.video().is_some()
    }

    /// 上游 `tracks`：普通条目是自身，合并条目是 video 与 audio。
    pub fn tracks(self: &Arc<Self>) -> Vec<Arc<BatchFile>> {
        if self.merged() {
            let mut result = Vec::with_capacity(2);
            if let Some(video) = self.video() {
                result.push(video);
            }
            if let Some(audio) = self.audio() {
                result.push(audio);
            }
            result
        } else {
            vec![self.clone()]
        }
    }

    /// 上游 `bytes`：条目自身的下载字节数，合并条目是两条轨道之和。
    pub fn bytes(self: &Arc<Self>) -> i64 {
        self.tracks()
            .iter()
            .map(|track| track.downloaded.load(Ordering::SeqCst))
            .sum()
    }

    /// 上游 `size`：两条轨道任一未知则为 -1，否则为总和。
    pub fn size(self: &Arc<Self>) -> i64 {
        let lengths: Vec<i64> = self
            .tracks()
            .iter()
            .map(|track| track.length.load(Ordering::SeqCst))
            .collect();
        if lengths.iter().any(|len| *len < 0) {
            -1
        } else {
            lengths.iter().sum()
        }
    }

    /// 上游 `BatchFile.settled`：Finished 或 Skipped 都不会再次下载。
    pub fn settled(&self) -> bool {
        matches!(self.status(), ChunkStatus::Finished | ChunkStatus::Skipped)
    }
}

/// 上游 `BatchTaskContext`：批量任务的续传状态（写入 `<id>.state`，不含 URL 与 Cookie）。
#[derive(Debug)]
pub struct BatchTaskContext {
    pub id: i64,
    /// 文件输出目录（`StorageFolder.location`，桌面端为绝对路径），首次启动时记录且不再重算。
    pub batch_folder: String,
    pub files: Vec<Arc<BatchFile>>,
}

impl BatchTaskContext {
    pub fn finished_count(&self) -> i32 {
        self.files
            .iter()
            .filter(|file| file.status() == ChunkStatus::Finished)
            .count() as i32
    }

    pub fn failed_count(&self) -> i32 {
        self.files
            .iter()
            .filter(|file| file.status() == ChunkStatus::Failed)
            .count() as i32
    }

    pub fn skipped_count(&self) -> i32 {
        self.files
            .iter()
            .filter(|file| file.status() == ChunkStatus::Skipped)
            .count() as i32
    }
}

/// 上游 `batchPartName(index)`：未完成条目的分片文件名，只依赖下标。
pub fn batch_part_name(index: i32) -> String {
    format!(".{}.xdm-part", index)
}

/// 上游 `batchPartFile(batchFolder, index)`。
pub fn batch_part_file(batch_folder: &str, index: i32) -> PathBuf {
    Path::new(batch_folder).join(batch_part_name(index))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn batch_item_and_task_derive_folders() {
        let item = BatchItem {
            url: "https://cdn.example.com/v.mp4".into(),
            file_name: "clip.mp4".into(),
            cookie_group: -1,
            known_size: Some(123),
            name_from_page: true,
            audio_url: Some("https://cdn.example.com/a.m4a".into()),
        };
        assert!(item.merged());
        let task = BatchDownloadTaskInfo {
            id: 42,
            name: "Show".into(),
            folder: if cfg!(windows) {
                "C:\\Downloads".into()
            } else {
                "/tmp/downloads".into()
            },
            headers: None,
            origin: None,
            max_piece: 2,
            cookies: vec![],
            items: vec![item],
            temp_dir: Some(if cfg!(windows) {
                "C:\\Temp".into()
            } else {
                "/tmp/scratch".into()
            }),
        };
        let expected_folder = if cfg!(windows) {
            "C:\\Downloads\\Show"
        } else {
            "/tmp/downloads/Show"
        };
        assert_eq!(task.batch_folder(), expected_folder);
        let expected_tracks = if cfg!(windows) {
            "C:\\Temp\\batch-42"
        } else {
            "/tmp/scratch/batch-42"
        };
        assert_eq!(task.track_folder().as_deref(), Some(expected_tracks));
        assert_eq!(batch_part_name(3), ".3.xdm-part");
        assert_eq!(
            batch_part_file("/a/b", 0),
            Path::new("/a/b").join(".0.xdm-part")
        );
    }

    #[test]
    fn merged_file_aggregates_tracks_and_settled_state() {
        let file = Arc::new(BatchFile::new(0));
        let video = Arc::new(BatchFile::new(0));
        let audio = Arc::new(BatchFile::new(0));
        file.set_tracks(video.clone(), audio.clone());
        assert!(file.merged());
        assert_eq!(file.tracks().len(), 2);
        video.downloaded.store(100, Ordering::SeqCst);
        audio.downloaded.store(20, Ordering::SeqCst);
        video.length.store(1000, Ordering::SeqCst);
        audio.length.store(-1, Ordering::SeqCst);
        assert_eq!(file.bytes(), 120);
        assert_eq!(file.size(), -1);
        audio.length.store(200, Ordering::SeqCst);
        assert_eq!(file.size(), 1200);
        assert!(!file.settled());
        file.set_status(ChunkStatus::Skipped);
        assert!(file.settled());
        file.set_status(ChunkStatus::Finished);
        assert!(file.settled());
        assert!(file.compare_and_set_status(ChunkStatus::Finished, ChunkStatus::Ready));
        assert!(!file.compare_and_set_status(ChunkStatus::Finished, ChunkStatus::Ready));
    }
}
