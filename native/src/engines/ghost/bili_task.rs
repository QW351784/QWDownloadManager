//! 逐行移植自 Ghost Downloader 3 `features/bili_pack/task.py` 的任务模型部分：
//! `BilibiliTask` 文件/步骤生成、命名与路径规则、选集/画质/音质/字幕/弹幕设置、
//! `videoTiers`/`audioTiers` 关联的流切换，以及页级编辑辅助函数。
//!
//! 实际 HttpTaskStep/FFmpeg 执行见 `bili_exec.rs`（取流、合并、字幕/弹幕落盘）。
//!
//! 上游：https://github.com/XiaoYouChR/Ghost-Downloader-3 （GPL-3.0）
//! 与本体一致按 AGPL-3.0-or-later 兼容方式移植，保留上游版权。

use std::collections::{HashMap, HashSet};
use std::path::PathBuf;

use serde_json::Value;

use super::bili::{to_i64, BiliPage};
use super::bili_stream::{build_size, to_stream_url};
use super::ffmpeg_container::build_time_suffix;
use super::filesystem::{split_stem_ext, to_safe_filename};
use super::task::TaskStatus;

pub const DANMAKU_OPTIONS: &[(&str, &str)] = &[("ass", "ASS"), ("xml", "XML")];

/// 对应上游 `task.py` 中各类步骤的类型（附带 Subtitle/Danmaku 的参数）。
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum BiliStepKind {
    Cover,
    Video,
    Audio,
    Merge,
    Subtitle { language: String },
    Danmaku { format: String },
}

/// 对应上游 `BilibiliCoverStep`/`BilibiliVideoStep`/`BilibiliAudioStep`/
/// `BilibiliMergeStep`/`BilibiliSubtitleStep`/`BilibiliDanmakuStep` 的公共模型字段。
#[derive(Clone, Debug)]
pub struct BiliStep {
    pub step_index: usize,
    pub file_index: Option<usize>,
    pub kind: BiliStepKind,
    pub url: String,
    pub file_size: i64,
    pub headers: HashMap<String, String>,
    pub can_use_range_requests: bool,
    pub subworker_count: i64,
    pub status: TaskStatus,
    pub progress: f64,
    pub received_bytes: i64,
    pub speed: i64,
}

impl BiliStep {
    fn new(step_index: usize, file_index: Option<usize>, kind: BiliStepKind) -> Self {
        Self {
            step_index,
            file_index,
            kind,
            url: String::new(),
            file_size: 0,
            headers: HashMap::new(),
            can_use_range_requests: false,
            subworker_count: 8,
            status: TaskStatus::Waiting,
            progress: 0.0,
            received_bytes: 0,
            speed: 0,
        }
    }
}

/// 对应上游 `task.py::BilibiliTask`（字段名按 Rust 风格；`_baseName` 等保持语义）。
#[derive(Clone, Debug)]
pub struct BilibiliTask {
    pub name: String,
    pub url: String,
    pub output_folder: PathBuf,
    pub files: Vec<BiliPage>,
    pub cover_url: String,
    pub cover_size: i64,
    pub is_video_enabled: bool,
    pub is_audio_enabled: bool,
    pub is_cover_enabled: bool,
    pub subtitle_languages: Vec<String>,
    pub danmaku_format: String,
    pub requested_qn: i64,
    pub requested_codecid: i64,
    pub requested_audio_qn: i64,
    pub base_name: String,
    pub accept_qualities: Vec<i64>,
    pub quality_labels: Vec<String>,
    pub file_size: i64,
    pub status: TaskStatus,
    pub steps: Vec<BiliStep>,
}

impl Default for BilibiliTask {
    fn default() -> Self {
        Self {
            name: String::new(),
            url: String::new(),
            output_folder: PathBuf::from("."),
            files: Vec::new(),
            cover_url: String::new(),
            cover_size: 0,
            is_video_enabled: true,
            is_audio_enabled: true,
            is_cover_enabled: false,
            subtitle_languages: Vec::new(),
            danmaku_format: String::new(),
            requested_qn: 0,
            requested_codecid: 0,
            requested_audio_qn: 0,
            base_name: String::new(),
            accept_qualities: Vec::new(),
            quality_labels: Vec::new(),
            file_size: 0,
            status: TaskStatus::Waiting,
            steps: Vec::new(),
        }
    }
}

fn is_media_relative_path(path: &str) -> bool {
    [".mp4", ".m4a", ".ass", ".xml"]
        .iter()
        .any(|suffix| path.ends_with(suffix))
}

fn page_suffix_for(files: &[BiliPage], base_name: &str, page: &BiliPage) -> String {
    let mut suffix;
    if !page.episode_title.is_empty() {
        let title = to_safe_filename(
            &page.episode_title,
            if page.bvid.is_empty() {
                "video"
            } else {
                &page.bvid
            },
            200,
        );
        let same = files.iter().filter(|other| other.bvid == page.bvid).count();
        if same > 1 {
            suffix = format!(" - {title} - P{}", page.page_number);
            let trimmed = page.page_part.trim();
            let part = if trimmed.is_empty() {
                String::new()
            } else {
                to_safe_filename(trimmed, "", 200)
            };
            if !part.is_empty() && part != title {
                suffix.push_str(&format!(" {part}"));
            }
        } else {
            suffix = format!(" - {title}");
        }
    } else {
        suffix = format!(" - P{}", page.page_number);
        let part = page.page_part.trim();
        if !part.is_empty() && part != base_name {
            suffix.push_str(&format!(" {}", to_safe_filename(part, part, 200)));
        }
    }
    if page.start_time != 0 || page.end_time != 0 {
        suffix.push_str(&format!(
            " {}",
            build_time_suffix(page.start_time as f64, page.end_time as f64)
        ));
    }
    suffix
}

impl BilibiliTask {
    /// 对应上游 `BilibiliTask.__post_init__`。
    pub fn post_init(&mut self) {
        if self
            .files
            .iter()
            .any(|file| !is_media_relative_path(&file.relative_path))
        {
            if self.base_name.is_empty() {
                self.base_name = split_stem_ext(&self.name).0;
            }
            if self.status == TaskStatus::Completed {
                self.update_names();
            } else {
                self.update();
            }
        }
    }

    pub fn is_output_folder(&self) -> bool {
        self.files.len() > 1
    }

    /// 对应 `BilibiliTask.outputPath`：多文件时输出为不带扩展名的目录路径。
    pub fn output_path(&self) -> PathBuf {
        if self.is_output_folder() {
            self.output_folder.join(split_stem_ext(&self.name).0)
        } else {
            self.output_folder.join(&self.name)
        }
    }

    pub fn to_file_path(&self, file_index: Option<usize>) -> PathBuf {
        if self.is_output_folder() {
            if let Some(index) = file_index {
                if let Some(file) = self.files.iter().find(|file| file.index == index) {
                    return self.output_path().join(&file.relative_path);
                }
            }
        }
        self.output_path()
    }

    pub fn to_side_path(&self, file_index: Option<usize>, suffix: &str) -> PathBuf {
        let path = self.to_file_path(file_index);
        let is_folder = self.is_output_folder() && path == self.output_path();
        let file_name = path
            .file_name()
            .map(|name| name.to_string_lossy().to_string())
            .unwrap_or_default();
        let stem = if is_folder {
            file_name
        } else {
            split_stem_ext(&file_name).0
        };
        path.with_file_name(format!("{stem}.{suffix}"))
    }

    pub fn part_path(&self) -> PathBuf {
        PathBuf::from(format!("{}.ghd", self.output_path().display()))
    }

    /// 对应上游 `task.py::toResourcePath`。
    pub fn to_resource_path(&self, file_index: Option<usize>, role: &str) -> PathBuf {
        let side = self.to_side_path(file_index, &format!("{role}.m4s"));
        let file_name = side
            .file_name()
            .map(|name| name.to_string_lossy().to_string())
            .unwrap_or_default();
        self.part_path().join(file_name)
    }

    pub fn page_by_index(&self, file_index: usize) -> Option<&BiliPage> {
        self.files.iter().find(|file| file.index == file_index)
    }

    /// 对应上游 `task.py::pageByIndex` 的可变访问。
    pub fn page_by_index_mut(&mut self, file_index: usize) -> Option<&mut BiliPage> {
        self.files.iter_mut().find(|file| file.index == file_index)
    }

    pub fn has_audio(&self) -> bool {
        self.files
            .iter()
            .any(|file| !file.audio_url.is_empty() || !file.audio_streams.is_empty())
    }

    pub fn has_media(&self) -> bool {
        self.is_video_enabled || self.is_audio_enabled
    }

    pub fn can_select_files(&self) -> bool {
        self.has_media() || !self.danmaku_format.is_empty()
    }

    pub fn has_many_videos(&self) -> bool {
        self.files.iter().any(|file| !file.episode_title.is_empty())
            || self
                .files
                .iter()
                .filter(|file| !file.bvid.is_empty())
                .map(|file| file.bvid.as_str())
                .collect::<HashSet<_>>()
                .len()
                > 1
    }

    /// 对应上游 `videoGroups`：按 bvid（无 bvid 用 `#index`）保序分组，返回文件位置分组。
    pub fn video_groups(&self) -> Vec<Vec<usize>> {
        let mut groups: HashMap<String, Vec<usize>> = HashMap::new();
        let mut order: Vec<String> = Vec::new();
        for (position, page) in self.files.iter().enumerate() {
            let key = if page.bvid.is_empty() {
                format!("#{}", page.index)
            } else {
                page.bvid.clone()
            };
            if !groups.contains_key(&key) {
                order.push(key.clone());
            }
            groups.entry(key).or_default().push(position);
        }
        order
            .into_iter()
            .filter_map(|key| groups.remove(&key))
            .collect()
    }

    /// 对应上游 `videoCounts`。
    pub fn video_counts(&self) -> (usize, usize) {
        let groups = self.video_groups();
        let selected = groups
            .iter()
            .filter(|group| group.iter().any(|position| self.files[*position].selected))
            .count();
        (selected, groups.len())
    }

    /// 对应上游 `toDisplayPath`。
    pub fn to_display_path(&self, file: &BiliPage) -> String {
        let same = self
            .files
            .iter()
            .filter(|other| other.bvid == file.bvid)
            .count();
        let is_episode = !file.episode_title.is_empty() && same == 1;
        let source = if is_episode {
            file.episode_title.as_str()
        } else {
            file.page_part.as_str()
        };
        to_safe_filename(source, &format!("P{}", file.page_number), 200)
    }

    /// 对应上游 `updateNames`。
    pub fn update_names(&mut self) {
        let extension = if self.is_video_enabled {
            "mp4"
        } else if self.is_audio_enabled {
            "m4a"
        } else if !self.danmaku_format.is_empty() {
            self.danmaku_format.as_str()
        } else {
            "m4a"
        }
        .to_string();
        let stem = split_stem_ext(&self.name).0;
        let suffixes: Vec<String> = self
            .files
            .iter()
            .map(|page| page_suffix_for(&self.files, &self.base_name, page))
            .collect();
        for (page, suffix) in self.files.iter_mut().zip(suffixes) {
            let raw = format!("{stem}{suffix}.{extension}");
            page.relative_path =
                to_safe_filename(&raw, &format!("P{}.{}", page.page_number, extension), 200);
        }
    }

    /// 对应上游 `BilibiliTask.setName`（含 `Task.setName` 的文件名清理）。
    pub fn set_name(&mut self, name: &str) {
        let fallback = if self.name.is_empty() {
            "download".to_string()
        } else {
            self.name.clone()
        };
        self.name = to_safe_filename(name, &fallback, 200);
        self.base_name = split_stem_ext(&self.name).0;
        self.update_names();
    }

    fn page_trimmed(&self, file_index: Option<usize>) -> bool {
        file_index
            .and_then(|index| self.page_by_index(index))
            .map(|page| page.start_time != 0 || page.end_time != 0)
            .unwrap_or(false)
    }

    /// 对应各 `Bilibili*Step.outputPath`。
    pub fn step_output_path(&self, step: &BiliStep) -> PathBuf {
        match &step.kind {
            BiliStepKind::Cover => self.to_side_path(step.file_index, "jpg"),
            BiliStepKind::Video => {
                let use_audio = self.is_audio_enabled && (self.has_audio() || self.files.len() > 1);
                let has_trim = self.page_trimmed(step.file_index);
                if use_audio || has_trim {
                    self.to_resource_path(step.file_index, "video")
                } else {
                    self.to_file_path(step.file_index)
                }
            }
            BiliStepKind::Audio => {
                let has_trim = self.page_trimmed(step.file_index);
                if self.is_video_enabled || has_trim {
                    self.to_resource_path(step.file_index, "audio")
                } else {
                    self.to_file_path(step.file_index)
                }
            }
            BiliStepKind::Merge => self.to_file_path(step.file_index),
            BiliStepKind::Subtitle { language } => {
                let safe = to_safe_filename(language, "subtitle", 200);
                self.to_side_path(step.file_index, &format!("{safe}.srt"))
            }
            BiliStepKind::Danmaku { format } => self.to_side_path(step.file_index, format),
        }
    }

    fn add_cover_steps(&mut self, mut step_index: usize) -> usize {
        if !self.is_cover_enabled {
            return step_index;
        }
        let have: HashSet<Option<usize>> = self
            .steps
            .iter()
            .filter(|step| step.kind == BiliStepKind::Cover)
            .map(|step| step.file_index)
            .collect();
        let mut covers: Vec<(String, i64, Option<usize>)> = Vec::new();
        if !self.cover_url.is_empty() {
            covers.push((self.cover_url.clone(), self.cover_size, None));
        }
        if self.has_many_videos() {
            let mut seen: HashSet<String> = HashSet::new();
            for page in &self.files {
                if !page.selected || page.cover_url.is_empty() {
                    continue;
                }
                let key = if page.bvid.is_empty() {
                    format!("#{}", page.index)
                } else {
                    page.bvid.clone()
                };
                if !seen.insert(key) {
                    continue;
                }
                covers.push((page.cover_url.clone(), 0, Some(page.index)));
            }
        }
        let referer = self
            .files
            .iter()
            .find_map(|page| page.headers.get("referer").cloned())
            .unwrap_or_default();
        let mut headers = HashMap::new();
        if !referer.is_empty() {
            headers.insert("referer".to_string(), referer);
        }
        for (url, size, file_index) in covers {
            if have.contains(&file_index) {
                continue;
            }
            step_index += 1;
            let mut step = BiliStep::new(step_index, file_index, BiliStepKind::Cover);
            step.url = url;
            step.file_size = size;
            step.headers = headers.clone();
            step.can_use_range_requests = size > 0;
            step.subworker_count = 1;
            self.steps.push(step);
        }
        step_index
    }

    fn add_file_steps(&mut self, page: &BiliPage, mut step_index: usize) -> usize {
        let use_audio = self.is_audio_enabled && (self.has_audio() || self.files.len() > 1);
        let needs_merge = self.is_video_enabled && use_audio;
        let file_trim = page.start_time != 0 || page.end_time != 0;
        if self.is_video_enabled {
            step_index += 1;
            let mut step = BiliStep::new(step_index, Some(page.index), BiliStepKind::Video);
            step.url = page.video_url.clone();
            step.file_size = page.video_size;
            step.headers = page.headers.clone();
            step.subworker_count = page.subworker_count;
            step.can_use_range_requests = true;
            self.steps.push(step);
        }
        if use_audio {
            step_index += 1;
            let mut step = BiliStep::new(step_index, Some(page.index), BiliStepKind::Audio);
            step.url = page.audio_url.clone();
            step.file_size = page.audio_size;
            step.headers = page.headers.clone();
            step.subworker_count = page.subworker_count;
            step.can_use_range_requests = true;
            self.steps.push(step);
        }
        if needs_merge || file_trim {
            step_index += 1;
            let mut step = BiliStep::new(step_index, Some(page.index), BiliStepKind::Merge);
            step.subworker_count = 8;
            self.steps.push(step);
        }
        if self.has_media() {
            for language in self.subtitle_languages.clone() {
                step_index += 1;
                let mut step = BiliStep::new(
                    step_index,
                    Some(page.index),
                    BiliStepKind::Subtitle { language },
                );
                step.can_use_range_requests = false;
                self.steps.push(step);
            }
        }
        if !self.danmaku_format.is_empty() {
            step_index += 1;
            let mut step = BiliStep::new(
                step_index,
                Some(page.index),
                BiliStepKind::Danmaku {
                    format: self.danmaku_format.clone(),
                },
            );
            step.can_use_range_requests = false;
            self.steps.push(step);
        }
        step_index
    }

    /// 对应上游 `BilibiliTask.update`：重建名称、大小与步骤列表。
    pub fn update(&mut self) {
        self.steps.clear();
        let files_len = self.files.len();
        let time_suffix =
            if files_len == 1 && (self.files[0].start_time != 0 || self.files[0].end_time != 0) {
                format!(
                    " {}",
                    build_time_suffix(
                        self.files[0].start_time as f64,
                        self.files[0].end_time as f64
                    )
                )
            } else {
                String::new()
            };

        if self.is_video_enabled {
            self.name = to_safe_filename(
                &format!("{}{time_suffix}.mp4", self.base_name),
                "video.mp4",
                200,
            );
        } else if self.is_audio_enabled {
            self.name = to_safe_filename(
                &format!("{}{time_suffix}.m4a", self.base_name),
                "audio.m4a",
                200,
            );
        } else if !self.danmaku_format.is_empty() {
            self.name = to_safe_filename(
                &format!("{}{time_suffix}.{}", self.base_name, self.danmaku_format),
                &format!("danmaku.{}", self.danmaku_format),
                200,
            );
        } else if self.is_cover_enabled {
            self.name = to_safe_filename(&format!("{}.jpg", self.base_name), "cover.jpg", 200);
        } else {
            for file in self.files.iter_mut() {
                file.size = 0;
            }
            self.file_size = 0;
            return;
        }
        self.update_names();

        let is_video_enabled = self.is_video_enabled;
        let is_audio_enabled = self.is_audio_enabled;
        for file in self.files.iter_mut() {
            let mut full_size = (if is_video_enabled { file.video_size } else { 0 })
                + (if is_audio_enabled { file.audio_size } else { 0 });
            if (file.start_time != 0 || file.end_time != 0) && file.duration > 0 {
                full_size = (full_size as f64 * (file.end_time - file.start_time) as f64
                    / file.duration as f64) as i64;
            }
            file.size = full_size;
        }
        self.file_size = self
            .files
            .iter()
            .filter(|file| file.selected)
            .map(|file| file.size)
            .sum::<i64>()
            + if self.is_cover_enabled {
                self.cover_size
            } else {
                0
            };

        let mut step_index = 0usize;
        let selected_indexes: Vec<usize> = self
            .files
            .iter()
            .filter(|file| file.selected)
            .map(|file| file.index)
            .collect();
        for file_index in selected_indexes {
            if let Some(page) = self.page_by_index(file_index).cloned() {
                step_index = self.add_file_steps(&page, step_index);
            }
        }
        self.add_cover_steps(step_index);
        self.update_status();
    }

    /// 对应上游 `BilibiliTask.setSelection`（追加新选中文件的步骤、保留已存在步骤）。
    pub fn set_selection(&mut self, selected_indexes: &HashSet<usize>) {
        for file in self.files.iter_mut() {
            file.selected = selected_indexes.contains(&file.index);
        }
        self.file_size = self
            .files
            .iter()
            .filter(|file| file.selected)
            .map(|file| file.size)
            .sum::<i64>();
        if self.is_cover_enabled {
            self.file_size += self.cover_size;
        }
        self.update_status();
        let have: HashSet<usize> = self
            .steps
            .iter()
            .filter_map(|step| step.file_index)
            .collect();
        let mut step_index = self
            .steps
            .iter()
            .map(|step| step.step_index)
            .max()
            .unwrap_or(0);
        let new_files: Vec<BiliPage> = self
            .files
            .iter()
            .filter(|file| file.selected && !have.contains(&file.index))
            .cloned()
            .collect();
        for page in new_files {
            step_index = self.add_file_steps(&page, step_index);
        }
        self.add_cover_steps(step_index);
        self.update_names();
        self.update_status();
    }

    /// 对应上游 `setVideoQuality`。
    pub fn set_video_quality(&mut self, qn: i64, codecid: i64) {
        self.requested_qn = qn;
        self.requested_codecid = codecid;
        let mut template: Option<Value> = None;
        for page in self.files.iter_mut() {
            let found = page
                .video_streams
                .iter()
                .find(|stream| {
                    to_i64(stream.get("id")) == qn
                        && to_i64(stream.get("codecid")) == codecid
                        && !to_stream_url(stream).is_empty()
                })
                .cloned();
            if let Some(stream) = found {
                page.video_url = to_stream_url(&stream);
                page.video_size = build_size(Some(&stream), page.duration);
                template = Some(stream);
            }
        }
        if let Some(template) = template {
            let duration_template = template.clone();
            for page in self.files.iter_mut() {
                if page.video_streams.is_empty() {
                    page.video_url.clear();
                    page.video_size = build_size(Some(&duration_template), page.duration);
                }
            }
        }
        self.update();
    }

    /// 对应上游 `setAudioQuality`。
    pub fn set_audio_quality(&mut self, qn: i64) {
        self.requested_audio_qn = qn;
        let mut template: Option<Value> = None;
        for page in self.files.iter_mut() {
            let found = page
                .audio_streams
                .iter()
                .find(|stream| to_i64(stream.get("id")) == qn && !to_stream_url(stream).is_empty())
                .cloned();
            if let Some(stream) = found {
                page.audio_url = to_stream_url(&stream);
                page.audio_size = build_size(Some(&stream), page.duration);
                template = Some(stream);
            }
        }
        if let Some(template) = template {
            let duration_template = template.clone();
            for page in self.files.iter_mut() {
                if page.audio_streams.is_empty() {
                    page.audio_url.clear();
                    page.audio_size = build_size(Some(&duration_template), page.duration);
                }
            }
        }
        self.update();
    }

    pub fn set_subtitle_languages(&mut self, languages: Vec<String>) {
        self.subtitle_languages = languages;
        self.update();
    }

    pub fn set_danmaku_format(&mut self, fmt: &str) {
        self.danmaku_format = if matches!(fmt, "ass" | "xml") {
            fmt.to_string()
        } else {
            String::new()
        };
        self.update();
    }

    /// 导出草稿卡片可编辑的选项（与 `apply_options_json` 互逆）。
    pub fn to_options_json(&self) -> Value {
        let pages: Vec<Value> = self
            .files
            .iter()
            .map(|page| {
                serde_json::json!({
                    "index": page.index,
                    "selected": page.selected,
                    "episodeTitle": page.episode_title,
                    "pagePart": page.page_part,
                    "startTime": page.start_time,
                    "endTime": page.end_time,
                })
            })
            .collect();
        serde_json::json!({
            "videoEnabled": self.is_video_enabled,
            "audioEnabled": self.is_audio_enabled,
            "coverEnabled": self.is_cover_enabled,
            "subtitleLanguages": self.subtitle_languages,
            "danmakuFormat": self.danmaku_format,
            "videoQuality": self.requested_qn,
            "videoCodecid": self.requested_codecid,
            "audioQuality": self.requested_audio_qn,
            "baseName": self.base_name,
            "acceptQualities": self.accept_qualities,
            "qualityLabels": self.quality_labels,
            "pages": pages,
        })
    }

    /// 应用草稿卡片保存的选项（对应上游 `BilibiliDraftCard` 中对任务的编辑操作）。
    /// 未提供的字段保持解析结果，返回是否应用了任何可识别字段。
    pub fn apply_options_json(&mut self, options: &Value) -> bool {
        let Some(object) = options.as_object() else {
            return false;
        };
        let mut applied = false;
        if let Some(base) = object
            .get("baseName")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|value| !value.is_empty())
        {
            let fallback = self.base_name.clone();
            self.base_name = to_safe_filename(base, &fallback, 200);
            applied = true;
        }
        if let Some(value) = object.get("videoEnabled").and_then(Value::as_bool) {
            self.is_video_enabled = value;
            applied = true;
        }
        if let Some(value) = object.get("audioEnabled").and_then(Value::as_bool) {
            self.is_audio_enabled = value;
            applied = true;
        }
        if let Some(value) = object.get("coverEnabled").and_then(Value::as_bool) {
            self.is_cover_enabled = value;
            applied = true;
        }
        if let Some(languages) = object.get("subtitleLanguages").and_then(Value::as_array) {
            self.subtitle_languages = languages
                .iter()
                .filter_map(Value::as_str)
                .map(str::trim)
                .filter(|value| !value.is_empty())
                .map(ToString::to_string)
                .collect();
            applied = true;
        }
        if let Some(format) = object.get("danmakuFormat").and_then(Value::as_str) {
            self.danmaku_format = if matches!(format, "ass" | "xml") {
                format.to_string()
            } else {
                String::new()
            };
            applied = true;
        }
        if let Some(pages) = object.get("pages").and_then(Value::as_array) {
            for entry in pages {
                let Some(index) = entry.get("index").and_then(Value::as_i64) else {
                    continue;
                };
                let Some(page) = self.page_by_index_mut(index as usize) else {
                    continue;
                };
                if let Some(selected) = entry.get("selected").and_then(Value::as_bool) {
                    page.selected = selected;
                    applied = true;
                }
                if let Some(title) = entry.get("episodeTitle").and_then(Value::as_str) {
                    page.episode_title = title.trim().to_string();
                    applied = true;
                }
                if let Some(part) = entry.get("pagePart").and_then(Value::as_str) {
                    page.page_part = part.trim().to_string();
                    applied = true;
                }
                if let Some(start) = entry.get("startTime").and_then(Value::as_i64) {
                    page.start_time = start.max(0);
                    applied = true;
                }
                if let Some(end) = entry.get("endTime").and_then(Value::as_i64) {
                    page.end_time = end.max(0);
                    applied = true;
                }
            }
        }
        if let Some(qn) = object
            .get("videoQuality")
            .and_then(Value::as_i64)
            .filter(|value| *value > 0)
        {
            let codecid = object
                .get("videoCodecid")
                .and_then(Value::as_i64)
                .unwrap_or(self.requested_codecid);
            self.set_video_quality(qn, codecid);
            applied = true;
        }
        if let Some(qn) = object
            .get("audioQuality")
            .and_then(Value::as_i64)
            .filter(|value| *value > 0)
        {
            self.set_audio_quality(qn);
            applied = true;
        }
        if applied {
            self.update();
        }
        applied
    }

    /// 导出前端草稿卡片所需的完整视图（选项 + 页面列表 + 可选轨道/字幕）。
    pub fn to_draft_json(&self) -> Value {
        let pages: Vec<Value> = self
            .files
            .iter()
            .map(|page| {
                serde_json::json!({
                    "index": page.index,
                    "selected": page.selected,
                    "bvid": page.bvid,
                    "pagePart": page.page_part,
                    "episodeTitle": page.episode_title,
                    "sectionTitle": page.section_title,
                    "coverUrl": page.cover_url,
                    "width": page.width,
                    "height": page.height,
                    "rotate": page.rotate,
                    "duration": page.duration,
                    "size": page.size,
                    "startTime": page.start_time,
                    "endTime": page.end_time,
                    "displayPath": self.to_display_path(page),
                })
            })
            .collect();
        let pairs = |items: Vec<(String, String)>| -> Vec<Value> {
            items
                .into_iter()
                .map(|(value, label)| serde_json::json!({"value": value, "label": label}))
                .collect()
        };
        let (video_tiers_json, audio_tiers_json, current_video, current_audio) =
            match stream_page_position(self) {
                Some(position) => {
                    let page = &self.files[position];
                    (
                        pairs(super::bili_stream::video_tiers(
                            page,
                            &self.accept_qualities,
                            &self.quality_labels,
                        )),
                        pairs(super::bili_stream::audio_tiers(page)),
                        super::bili_stream::current_video_tier(page),
                        super::bili_stream::current_audio_tier(page),
                    )
                }
                None => (Vec::new(), Vec::new(), String::new(), String::new()),
            };
        let subtitle_choices = pairs(super::bili_stream::subtitle_choices(
            &self.files,
            "（自动生成）",
        ));
        let (selected_count, total_count) = self.video_counts();
        serde_json::json!({
            "name": self.name,
            "url": self.url,
            "fileSize": self.file_size,
            "hasVideo": self.is_video_enabled,
            "hasAudio": self.has_audio(),
            "hasMedia": self.has_media(),
            "canSelectFiles": self.can_select_files(),
            "hasManyVideos": self.has_many_videos(),
            "videoCounts": [selected_count, total_count],
            "hasCover": !self.cover_url.is_empty(),
            "coverUrl": self.cover_url,
            "bili": self.to_options_json(),
            "pages": pages,
            "videoTiers": video_tiers_json,
            "audioTiers": audio_tiers_json,
            "currentVideoTier": current_video,
            "currentAudioTier": current_audio,
            "subtitleChoices": subtitle_choices,
        })
    }

    fn update_files_from_steps(&mut self) {
        if self.files.is_empty() {
            return;
        }
        let mut received: HashMap<usize, i64> = HashMap::new();
        let mut completed: HashMap<usize, bool> = HashMap::new();
        for step in &self.steps {
            let Some(file_index) = step.file_index else {
                continue;
            };
            *received.entry(file_index).or_insert(0) += step.received_bytes;
            let entry = completed.entry(file_index).or_insert(true);
            *entry = *entry && step.status == TaskStatus::Completed;
        }
        for file in self.files.iter_mut() {
            if let Some(value) = received.get(&file.index) {
                file.downloaded_bytes = *value;
                file.completed = *completed.get(&file.index).unwrap_or(&true);
            }
        }
    }

    /// 对应上游 `Task.updateStatus`。
    pub fn update_status(&mut self) -> TaskStatus {
        self.update_files_from_steps();
        let selected_indexes: HashSet<usize> = self
            .files
            .iter()
            .filter(|file| file.selected)
            .map(|file| file.index)
            .collect();
        let statuses: Vec<TaskStatus> = self
            .steps
            .iter()
            .filter(|step| {
                self.files.is_empty()
                    || step.file_index.is_none()
                    || step
                        .file_index
                        .map(|index| selected_indexes.contains(&index))
                        .unwrap_or(true)
            })
            .map(|step| step.status)
            .collect();
        if statuses.is_empty() {
            return self.status;
        }
        if statuses.contains(&TaskStatus::Failed) {
            self.status = TaskStatus::Failed;
        } else if statuses
            .iter()
            .all(|status| *status == TaskStatus::Completed)
        {
            self.status = TaskStatus::Completed;
            if self.file_size <= 0 {
                let received: i64 = self
                    .steps
                    .iter()
                    .filter(|step| {
                        self.files.is_empty()
                            || step.file_index.is_none()
                            || step
                                .file_index
                                .map(|index| selected_indexes.contains(&index))
                                .unwrap_or(true)
                    })
                    .map(|step| step.received_bytes)
                    .sum();
                if received > 0 {
                    self.file_size = received;
                }
            }
        } else if statuses.contains(&TaskStatus::Running) {
            self.status = TaskStatus::Running;
        } else if statuses
            .iter()
            .all(|status| matches!(status, TaskStatus::Paused | TaskStatus::Completed))
        {
            self.status = TaskStatus::Paused;
        } else {
            self.status = TaskStatus::Waiting;
        }
        self.status
    }

    /// 解析器入口：从已探测/接口数据构建页面并生成任务（供后续 `BilibiliParser.parse` 使用）。
    pub fn from_view_data(
        name: &str,
        url: &str,
        output_folder: PathBuf,
        view_data: &Value,
        bili_url: &super::bili::BiliUrl,
        subtitle_languages: Vec<String>,
        danmaku_format: &str,
    ) -> Result<Self, super::task::TaskError> {
        let (pages, title, cover_url) = super::bili::build_pages(view_data, bili_url)?;
        let base_name = super::filesystem::to_safe_filename(&title, "bilibili_video", 200);
        let mut task = BilibiliTask {
            name: format!("{base_name}.mp4"),
            url: url.to_string(),
            output_folder,
            files: pages,
            cover_url,
            subtitle_languages,
            danmaku_format: if matches!(danmaku_format, "ass" | "xml") {
                danmaku_format.to_string()
            } else {
                String::new()
            },
            base_name,
            ..BilibiliTask::default()
        };
        if !name.trim().is_empty() {
            task.set_name(name.trim());
        }
        task.update();
        Ok(task)
    }
}

/// 对应上游 `task.py::setEpisodeTitle`。
pub fn set_episode_title(pages: &mut [BiliPage], name: &str) {
    let name = name.trim();
    if pages.is_empty() || name.is_empty() {
        return;
    }
    for page in pages.iter_mut() {
        page.episode_title = name.to_string();
    }
}

/// 对应上游 `task.py::setTimeRanges`。
pub fn set_time_ranges(pages: &mut [BiliPage], ranges: &HashMap<usize, (i64, i64)>) {
    for page in pages.iter_mut() {
        if let Some((start, end)) = ranges.get(&page.index) {
            page.start_time = *start;
            page.end_time = *end;
        }
    }
}

/// 对应上游 `task.py::setPagePart`。
pub fn set_page_part(page: &mut BiliPage, name: &str) {
    page.page_part = name.trim().to_string();
}

/// 对应上游 `task.py::setFileName`。
pub fn set_file_name(task: &mut BilibiliTask, index: usize, name: &str) {
    let Some(position) = task.files.iter().position(|page| page.index == index) else {
        return;
    };
    let page = task.files[position].clone();
    let episode: Vec<usize> = task
        .files
        .iter()
        .enumerate()
        .filter(|(_, other)| other.bvid == page.bvid)
        .map(|(pos, _)| pos)
        .collect();
    if !page.episode_title.is_empty() && episode.len() == 1 {
        for pos in episode {
            task.files[pos].episode_title = name.trim().to_string();
        }
    } else {
        set_page_part(&mut task.files[position], name);
    }
    task.update();
}

/// 对应上游 `task.py::audioTiers`/`currentAudioTier` 在任务多页上的首个含流页面定位。
pub fn stream_page_position(task: &BilibiliTask) -> Option<usize> {
    task.files
        .iter()
        .position(|page| !page.video_streams.is_empty() || !page.audio_streams.is_empty())
}

/// 对应上游 `task.py::streamPage` 的页面引用。
pub fn stream_page(task: &BilibiliTask) -> Option<&BiliPage> {
    stream_page_position(task).map(|position| &task.files[position])
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engines::ghost::bili::{parse_bili_url, BiliUrl};
    use crate::engines::ghost::bili_stream::{parse_dash, to_stream_url};
    use serde_json::json;

    fn page(index: usize) -> BiliPage {
        BiliPage {
            index,
            relative_path: format!("p{index}"),
            subworker_count: 8,
            ..BiliPage::default()
        }
    }

    fn task_with(name: &str, files: Vec<BiliPage>) -> BilibiliTask {
        let base = split_stem_ext(name).0;
        BilibiliTask {
            name: name.to_string(),
            url: "https://www.bilibili.com/video/BV1".to_string(),
            output_folder: PathBuf::from("."),
            files,
            base_name: base,
            ..BilibiliTask::default()
        }
    }

    #[test]
    fn update_steps_for_selected_pages_only() {
        let files = (0..4)
            .map(|i| BiliPage {
                index: i,
                relative_path: format!("p{i}"),
                episode_title: format!("集{}", i / 2),
                bvid: format!("BV{}", i / 2),
                selected: i < 2,
                subworker_count: 8,
                ..BiliPage::default()
            })
            .collect();
        let mut task = task_with("合集.mp4", files);
        task.update();
        let file_indexes = |task: &BilibiliTask| -> HashSet<usize> {
            task.steps
                .iter()
                .filter_map(|step| step.file_index)
                .collect()
        };
        assert_eq!(file_indexes(&task), HashSet::from([0, 1]));

        task.set_selection(&HashSet::from([0, 1, 2]));
        assert_eq!(file_indexes(&task), HashSet::from([0, 1, 2]));

        // 取消选中不回删已有步骤，直到 update 重建。
        task.set_selection(&HashSet::from([0]));
        assert_eq!(file_indexes(&task), HashSet::from([0, 1, 2]));

        task.update();
        assert_eq!(file_indexes(&task), HashSet::from([0]));
    }

    #[test]
    fn update_summary_with_one_episode() {
        let mut files = vec![
            BiliPage {
                index: 0,
                relative_path: "a".to_string(),
                episode_title: "游戏王5DS".to_string(),
                bvid: "BV1".to_string(),
                selected: true,
                subworker_count: 8,
                ..BiliPage::default()
            },
            BiliPage {
                index: 1,
                relative_path: "b".to_string(),
                episode_title: "棋魂".to_string(),
                bvid: "BV2".to_string(),
                selected: false,
                subworker_count: 8,
                ..BiliPage::default()
            },
        ];
        let task = task_with("各种番.mp4", files.clone());
        let groups = task.video_groups();
        assert_eq!(
            groups
                .iter()
                .map(|group| group
                    .iter()
                    .map(|pos| files[*pos].bvid.clone())
                    .collect::<Vec<_>>())
                .collect::<Vec<_>>(),
            vec![vec!["BV1".to_string()], vec!["BV2".to_string()]]
        );
        assert_eq!(task.video_counts(), (1, 2));

        files[0].selected = false;
        let mut task = task_with("各种番.mp4", files.clone());
        assert_eq!(task.video_counts(), (0, 2));
        files[0].selected = true;
        files[1].selected = true;
        task.files = files;
        assert_eq!(task.video_counts(), (2, 2));
    }

    #[test]
    fn update_adds_covers_for_season_and_selected_episodes() {
        let files = vec![
            BiliPage {
                index: 0,
                relative_path: "a".to_string(),
                episode_title: "游戏王5DS".to_string(),
                bvid: "BV1".to_string(),
                selected: true,
                cover_url: "https://i0.hdslb.com/bfs/ep1.jpg".to_string(),
                subworker_count: 8,
                ..BiliPage::default()
            },
            BiliPage {
                index: 1,
                relative_path: "b".to_string(),
                episode_title: "棋魂".to_string(),
                bvid: "BV2".to_string(),
                selected: false,
                cover_url: "https://i0.hdslb.com/bfs/ep2.jpg".to_string(),
                subworker_count: 8,
                ..BiliPage::default()
            },
        ];
        let mut task = task_with("各种番.mp4", files);
        task.cover_url = "https://i0.hdslb.com/bfs/season.jpg".to_string();
        task.is_cover_enabled = true;
        task.update();
        let cover_paths = |task: &BilibiliTask| -> Vec<String> {
            task.steps
                .iter()
                .filter(|step| step.kind == BiliStepKind::Cover)
                .map(|step| task.step_output_path(step).to_string_lossy().to_string())
                .collect()
        };
        let covers = cover_paths(&task);
        assert!(covers.iter().any(|p| p.ends_with("各种番.jpg")));
        assert!(covers.iter().any(|p| p.ends_with("各种番 - 游戏王5DS.jpg")));
        assert!(!covers.iter().any(|p| p.contains("棋魂")));

        task.set_selection(&HashSet::from([0, 1]));
        let covers = cover_paths(&task);
        assert!(covers.iter().any(|p| p.ends_with("各种番 - 棋魂.jpg")));

        set_episode_title(&mut task.files[..1], "新标题");
        task.update_names();
        let covers = cover_paths(&task);
        assert!(covers.iter().any(|p| p.ends_with("各种番 - 新标题.jpg")));
        assert!(!covers.iter().any(|p| p.contains("游戏王5DS")));
    }

    #[test]
    fn update_puts_cover_in_output_folder() {
        let mut task = task_with(
            "专武.mp4",
            vec![BiliPage {
                index: 0,
                relative_path: "a".to_string(),
                selected: true,
                subworker_count: 8,
                ..BiliPage::default()
            }],
        );
        task.output_folder = PathBuf::from("/tmp/Downloads");
        task.cover_url = "https://i0.hdslb.com/bfs/cover.jpg".to_string();
        task.is_cover_enabled = true;
        task.update();
        let cover_path = |task: &BilibiliTask| -> PathBuf {
            task.steps
                .iter()
                .find(|step| step.kind == BiliStepKind::Cover)
                .map(|step| task.step_output_path(step))
                .unwrap()
        };
        assert_eq!(cover_path(&task), PathBuf::from("/tmp/Downloads/专武.jpg"));

        task.output_folder = PathBuf::from("/tmp/Downloads/Video");
        assert_eq!(
            cover_path(&task),
            PathBuf::from("/tmp/Downloads/Video/专武.jpg")
        );
        task.set_name("新名字.mp4");
        assert_eq!(
            cover_path(&task),
            PathBuf::from("/tmp/Downloads/Video/新名字.jpg")
        );
    }

    #[test]
    fn update_paths_follow_episode_and_page_names() {
        let mut task = task_with(
            "合集.mp4",
            vec![
                BiliPage {
                    index: 0,
                    relative_path: String::new(),
                    episode_title: "AC/DC 现场".to_string(),
                    bvid: "BV1".to_string(),
                    page_number: 1,
                    selected: true,
                    subworker_count: 8,
                    ..BiliPage::default()
                },
                BiliPage {
                    index: 1,
                    relative_path: String::new(),
                    episode_title: "游戏王".to_string(),
                    bvid: "BV2".to_string(),
                    page_number: 1,
                    page_part: "上".to_string(),
                    selected: true,
                    subworker_count: 8,
                    ..BiliPage::default()
                },
                BiliPage {
                    index: 2,
                    relative_path: String::new(),
                    episode_title: "游戏王".to_string(),
                    bvid: "BV2".to_string(),
                    page_number: 2,
                    selected: true,
                    subworker_count: 8,
                    ..BiliPage::default()
                },
            ],
        );
        task.update();
        assert_eq!(
            task.files
                .iter()
                .map(|page| task.to_display_path(page))
                .collect::<Vec<_>>(),
            vec!["AC_DC 现场", "上", "P2"]
        );
        assert_eq!(
            task.files
                .iter()
                .map(|page| page.relative_path.clone())
                .collect::<Vec<_>>(),
            vec![
                "合集 - AC_DC 现场.mp4",
                "合集 - 游戏王 - P1 上.mp4",
                "合集 - 游戏王 - P2.mp4"
            ]
        );
        set_file_name(&mut task, 2, "下/集");
        assert_eq!(task.files[1].episode_title, "游戏王");
        assert_eq!(task.files[2].episode_title, "游戏王");
        assert_eq!(task.to_display_path(&task.files[2]), "下_集");
        assert_eq!(task.files[2].relative_path, "合集 - 游戏王 - P2 下_集.mp4");
        set_file_name(&mut task, 0, "新名");
        assert_eq!(task.to_display_path(&task.files[0]), "新名");
        assert_eq!(task.files[0].relative_path, "合集 - 新名.mp4");
    }

    #[test]
    fn update_names_after_rename_and_trim() {
        let mut task = task_with(
            "各种番.mp4",
            vec![
                BiliPage {
                    index: 0,
                    relative_path: "a".to_string(),
                    episode_title: "旧名".to_string(),
                    bvid: "BV1".to_string(),
                    selected: true,
                    subworker_count: 8,
                    ..BiliPage::default()
                },
                BiliPage {
                    index: 1,
                    relative_path: "b".to_string(),
                    episode_title: "另一集".to_string(),
                    bvid: "BV2".to_string(),
                    selected: false,
                    subworker_count: 8,
                    ..BiliPage::default()
                },
            ],
        );
        task.update();
        assert_eq!(task.files[0].relative_path, "各种番 - 旧名.mp4");
        task.files[0].episode_title = "新名".to_string();
        task.files[0].start_time = 10;
        task.files[0].end_time = 20;
        task.update_names();
        assert_eq!(
            task.files[0].relative_path,
            "各种番 - 新名 [00m10s-00m20s].mp4"
        );
    }

    #[test]
    fn set_time_range_changes_listed_pages_only() {
        let mut pages = vec![
            BiliPage {
                index: 0,
                start_time: 1,
                end_time: 2,
                subworker_count: 8,
                ..BiliPage::default()
            },
            BiliPage {
                index: 1,
                start_time: 3,
                end_time: 4,
                subworker_count: 8,
                ..BiliPage::default()
            },
            BiliPage {
                index: 2,
                start_time: 5,
                end_time: 6,
                subworker_count: 8,
                ..BiliPage::default()
            },
        ];
        let mut ranges = HashMap::new();
        ranges.insert(0, (10, 20));
        ranges.insert(1, (0, 0));
        set_time_ranges(&mut pages, &ranges);
        assert_eq!((pages[0].start_time, pages[0].end_time), (10, 20));
        assert_eq!((pages[1].start_time, pages[1].end_time), (0, 0));
        assert_eq!((pages[2].start_time, pages[2].end_time), (5, 6));
    }

    #[test]
    fn audio_quality_selection_updates_step_urls_and_danmaku_suffix() {
        let mut page = page(0);
        page.selected = true;
        page.duration = 10;
        parse_dash(
            &mut page,
            &json!({
                "video": [{"id": 126, "codecid": 12, "bandwidth": 8000, "baseUrl": "https://dv"}],
                "audio": [{"id": 30280, "bandwidth": 192000, "baseUrl": "https://a192"}],
                "dolby": {"type": 2, "audio": [{"id": 30250, "bandwidth": 448000, "baseUrl": "https://atmos"}]},
                "flac": {"display": true, "audio": {"id": 30251, "bandwidth": 1000000, "baseUrl": "https://flac"}},
            }),
            126,
            &[126],
            30280,
            "max",
        )
        .unwrap();
        let mut task = task_with("v.mp4", vec![page]);
        task.update();
        assert_eq!(task.steps[0].kind, BiliStepKind::Video);
        assert_eq!(task.steps[1].kind, BiliStepKind::Audio);
        assert_eq!(task.steps[1].url, "https://a192");
        assert_eq!(task.steps[2].kind, BiliStepKind::Merge);

        task.set_audio_quality(30250);
        let audio_url = task
            .steps
            .iter()
            .find(|step| step.kind == BiliStepKind::Audio)
            .unwrap()
            .url
            .clone();
        assert_eq!(audio_url, "https://atmos");
        task.set_audio_quality(30251);
        let audio_url = task
            .steps
            .iter()
            .find(|step| step.kind == BiliStepKind::Audio)
            .unwrap()
            .url
            .clone();
        assert_eq!(audio_url, "https://flac");

        task.is_video_enabled = false;
        task.is_audio_enabled = false;
        task.set_danmaku_format("ass");
        assert_eq!(task.name, "v.ass");
        assert!(task.steps.iter().any(|step| step.kind
            == BiliStepKind::Danmaku {
                format: "ass".to_string()
            }));
        assert_eq!(
            task.step_output_path(
                task.steps
                    .iter()
                    .find(|step| matches!(step.kind, BiliStepKind::Danmaku { .. }))
                    .unwrap()
            ),
            PathBuf::from("./v.ass")
        );
    }

    #[test]
    fn stream_helpers_and_from_view_data_build_task() {
        let view = json!({
            "aid": 1,
            "title": "演示视频",
            "pic": "http://i0.hdslb.com/bfs/cover.jpg",
            "bvid": "BV1xxx",
            "pages": [{"cid": 11, "page": 1, "part": "正片", "duration": 10}],
        });
        let bili_url = parse_bili_url("https://www.bilibili.com/video/BV1xxx").unwrap();
        let task = BilibiliTask::from_view_data(
            "自定义名",
            "https://www.bilibili.com/video/BV1xxx",
            PathBuf::from("/tmp"),
            &view,
            &bili_url,
            vec!["zh-CN".to_string()],
            "xml",
        )
        .unwrap();
        assert_eq!(task.name, "自定义名.mp4");
        assert_eq!(task.base_name, "自定义名");
        assert!(stream_page(&task).is_none());
        // 只有弹幕格式时仍保留页面步骤（字幕步骤也随 hasMedia/字幕语言生成）。
        assert!(task.steps.iter().any(|step| matches!(
            &step.kind,
            BiliStepKind::Subtitle { language } if language == "zh-CN"
        )));
        let _ = BiliUrl::default();
        let _ = to_stream_url(&json!({"baseUrl": "https://v"}));
        let _ = parse_bili_url;
    }

    fn options_task() -> BilibiliTask {
        let page = |index: usize, bvid: &str, selected: bool| BiliPage {
            index,
            relative_path: format!("p{index}.mp4"),
            bvid: bvid.to_string(),
            page_part: format!("P{}", index + 1),
            selected,
            duration: 120,
            subworker_count: 8,
            video_url: "https://v80".to_string(),
            video_streams: vec![
                json!({"id": 80, "codecid": 7, "bandwidth": 2000000, "baseUrl": "https://v80", "codecs": "avc1"}),
                json!({"id": 64, "codecid": 7, "bandwidth": 1000000, "baseUrl": "https://v64", "codecs": "avc1"}),
            ],
            audio_url: "https://a30280".to_string(),
            audio_streams: vec![
                json!({"id": 30280, "bandwidth": 192000, "baseUrl": "https://a30280"}),
                json!({"id": 30216, "bandwidth": 64000, "baseUrl": "https://a30216"}),
            ],
            subtitles: vec![
                json!({"lan": "zh-CN", "lan_doc": "中文", "subtitle_url": "https://sub"}),
            ],
            ..BiliPage::default()
        };
        let mut task = task_with(
            "合集.mp4",
            vec![page(0, "BV1", true), page(1, "BV2", false)],
        );
        task.cover_url = "https://cover".to_string();
        task.cover_size = 123;
        task.accept_qualities = vec![80, 64];
        task.quality_labels = vec!["1080P".to_string(), "720P".to_string()];
        task.requested_qn = 80;
        task.requested_codecid = 7;
        task.requested_audio_qn = 30280;
        task.update();
        task
    }

    #[test]
    fn task_options_round_trip_and_draft_view() {
        let mut task = options_task();
        let draft = task.to_draft_json();
        assert_eq!(draft["videoCounts"], json!([1, 2]));
        assert_eq!(draft["pages"].as_array().unwrap().len(), 2);
        assert_eq!(draft["videoTiers"].as_array().unwrap().len(), 2);
        assert_eq!(draft["videoTiers"][0]["value"], json!("80-7"));
        assert_eq!(draft["audioTiers"][0]["value"], json!("30280"));
        assert_eq!(draft["subtitleChoices"][0]["value"], json!("zh-CN"));
        assert_eq!(draft["currentVideoTier"], json!("80-7"));
        assert_eq!(draft["currentAudioTier"], json!("30280"));
        assert_eq!(draft["hasCover"], json!(true));

        let saved = json!({
            "baseName": "新名字",
            "videoEnabled": true,
            "audioEnabled": false,
            "coverEnabled": true,
            "subtitleLanguages": ["zh-CN"],
            "danmakuFormat": "xml",
            "videoQuality": 64,
            "videoCodecid": 7,
            "audioQuality": 30216,
            "pages": [
                {"index": 0, "selected": false, "episodeTitle": "", "pagePart": "第一集", "startTime": 0, "endTime": 0},
                {"index": 1, "selected": true, "episodeTitle": "标题", "pagePart": "第二集", "startTime": 10, "endTime": 55}
            ]
        });
        assert!(task.apply_options_json(&saved));
        assert_eq!(task.base_name, "新名字");
        assert!(!task.is_audio_enabled);
        assert!(task.is_cover_enabled);
        assert_eq!(task.subtitle_languages, vec!["zh-CN".to_string()]);
        assert_eq!(task.danmaku_format, "xml");
        assert_eq!(task.requested_qn, 64);
        assert_eq!(task.requested_audio_qn, 30216);
        assert_eq!(task.files[0].page_part, "第一集");
        assert!(!task.files[0].selected);
        assert_eq!(task.files[1].episode_title, "标题");
        assert_eq!(task.files[1].start_time, 10);
        assert_eq!(task.files[1].end_time, 55);
        assert_eq!(task.files[1].video_url, "https://v64");
        assert_eq!(task.files[1].audio_url, "https://a30216");
        assert_eq!(task.name, "新名字.mp4");
        // 重建后的步骤只属于选中的第二页，并包含封面/弹幕/字幕步骤。
        assert!(task
            .steps
            .iter()
            .filter_map(|step| step.file_index)
            .all(|index| index == 1));
        assert!(task
            .steps
            .iter()
            .any(|step| step.kind == BiliStepKind::Cover));
        assert!(task
            .steps
            .iter()
            .any(|step| matches!(&step.kind, BiliStepKind::Danmaku { format } if format == "xml")));
        assert!(task.steps.iter().any(
            |step| matches!(&step.kind, BiliStepKind::Subtitle { language } if language == "zh-CN")
        ));

        let exported = task.to_options_json();
        let mut fresh = options_task();
        assert!(fresh.apply_options_json(&exported));
        assert_eq!(fresh.base_name, "新名字");
        assert_eq!(fresh.requested_qn, 64);
        assert_eq!(fresh.requested_audio_qn, 30216);
        assert!(!fresh.files[0].selected);
        assert_eq!(fresh.files[1].start_time, 10);
        assert_eq!(fresh.files[1].end_time, 55);
        assert_eq!(fresh.to_draft_json()["videoCounts"], json!([1, 2]));
        assert!(!fresh.apply_options_json(&json!([])));
    }
}
