//! 上游 `features/m3u8_pack/cards.py` 中与 Qt 控件解耦的纯展示逻辑：
//! 裁剪时间文案、字幕摘要、任务卡大小/直播 ETA/状态文案。

use std::collections::HashMap;
use std::path::Path;

use super::m3u8_manifest::DrmInfo;
use super::m3u8_task::{to_readable_size, M3U8Task};
use super::task::TaskStatus;

/// 对应 `cards.py::toTrimTimeText`。
pub fn to_trim_time_text(seconds: i64) -> String {
    let total = seconds.max(0);
    let hours = total / 3600;
    let minutes = (total % 3600) / 60;
    let secs = total % 60;
    if hours > 0 {
        format!("{hours}:{minutes:02}:{secs:02}")
    } else {
        format!("{minutes}:{secs:02}")
    }
}

/// 对应 `SubtitleCard._refreshSummary`：已选语言有标签就显示标签，否则显示语言码；空选显示“不下载”。
pub fn subtitle_summary(task: &M3U8Task, selected: &[String]) -> String {
    let labels: std::collections::HashMap<String, String> =
        task.subtitle_choices().into_iter().collect();
    let names: Vec<String> = selected
        .iter()
        .map(|language| {
            labels
                .get(language)
                .cloned()
                .unwrap_or_else(|| language.clone())
        })
        .collect();
    if names.is_empty() {
        "不下载".to_string()
    } else {
        names.join(", ")
    }
}

/// 对应 `cards.py::toM3u8SizeText`。
pub fn to_m3u8_size_text(task: &M3U8Task, speed: u64, received: u64) -> Option<String> {
    let _ = speed;
    if task.status == TaskStatus::Completed {
        return if task.file_size > 0 {
            Some(to_readable_size(task.file_size as i64))
        } else {
            None
        };
    }
    if task.file_size > 1 {
        return Some(format!(
            "{}/{}",
            to_readable_size(received as i64),
            to_readable_size(task.file_size as i64)
        ));
    }
    if task.status == TaskStatus::Running {
        return Some(format!(
            "{} / {:.1}%",
            to_readable_size(task.main_step.received_bytes as i64),
            task.main_step.progress
        ));
    }
    Some(format!("{}/--", to_readable_size(received as i64)))
}

/// 对应 `cards.py::toLiveEtaText`。
pub fn to_live_eta_text(task: &M3U8Task) -> String {
    let step = &task.main_step;
    let elapsed = if step.live_elapsed.is_empty() {
        "00m00s".to_string()
    } else {
        step.live_elapsed.clone()
    };
    if step.record_limit.is_empty() {
        elapsed
    } else {
        format!("{elapsed} / {}", step.record_limit)
    }
}

/// 对应 `cards.py::toLiveSizeText`。
pub fn to_live_size_text(task: &M3U8Task) -> String {
    if task.main_step.live_status == "Waiting" {
        "等待中".to_string()
    } else {
        "录制中".to_string()
    }
}

/// 对应 `TrackSelectCard` 的选项列表构造：`initial` 不在预置选项里时追加
/// `(initial, initial)` 并选中它；无初始值时选第 0 项。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TrackChoice {
    pub value: String,
    pub label: String,
}

pub fn track_select_choices(choices: &[TrackChoice], initial: &str) -> (Vec<TrackChoice>, usize) {
    let mut list = choices.to_vec();
    if !initial.is_empty() && !list.iter().any(|choice| choice.value == initial) {
        list.push(TrackChoice {
            value: initial.to_string(),
            label: initial.to_string(),
        });
    }
    let selected = if initial.is_empty() {
        0
    } else {
        list.iter()
            .position(|choice| choice.value == initial)
            .unwrap_or(0)
    };
    (list, selected)
}

/// 对应 `M3U8DraftCard._initWidget` / `_refreshDrmButton` 的展示状态与选择不变量。
#[derive(Clone, Debug, PartialEq)]
pub struct M3U8DraftCardState {
    pub has_audio: bool,
    pub show_video: bool,
    pub has_subtitles: bool,
    pub show_track_bar: bool,
    pub video_options: Vec<TrackChoice>,
    pub audio_options: Vec<TrackChoice>,
    pub selected_video: String,
    pub selected_audio: String,
    pub video_checked: bool,
    pub audio_checked: bool,
    pub audio_enabled: bool,
    pub subtitle_checked: bool,
    pub can_trim: bool,
    pub trim_visible: bool,
    pub range_start: i64,
    pub range_end: i64,
    pub drm_tooltip: Option<String>,
    pub drm_missing_key: bool,
    pub summary: String,
}

pub fn draft_card_state(task: &M3U8Task) -> M3U8DraftCardState {
    let step = &task.main_step;
    let has_audio = !task.audio_tracks.is_empty();
    let show_video = task.streams.len() > 1 || has_audio;
    let subtitle_choices = task.subtitle_choices();
    let has_subtitles = !subtitle_choices.is_empty();

    let mut video_options = vec![TrackChoice {
        value: "best".to_string(),
        label: "最佳画质".to_string(),
    }];
    for track in &task.streams {
        video_options.push(TrackChoice {
            value: track.selector.clone(),
            label: track.label.clone(),
        });
    }
    let mut audio_options = vec![
        TrackChoice {
            value: "all".to_string(),
            label: "全部音轨".to_string(),
        },
        TrackChoice {
            value: "best".to_string(),
            label: "最佳音轨".to_string(),
        },
    ];
    for track in &task.audio_tracks {
        audio_options.push(TrackChoice {
            value: track.selector.clone(),
            label: track.label.clone(),
        });
    }

    let selected_video = if step.select_video.is_empty() {
        "best".to_string()
    } else {
        step.select_video.clone()
    };
    let selected_audio = if step.select_audio.is_empty() {
        "all".to_string()
    } else {
        step.select_audio.clone()
    };
    let (video_checked, audio_checked, audio_enabled) = if has_audio {
        (selected_video != "none", selected_audio != "none", true)
    } else {
        (true, false, false)
    };
    let trim_visible = task.is_trimmed() && task.duration > 0;
    let range_end = if task.end_time == 0 {
        task.duration
    } else {
        task.end_time
    };
    let (drm_tooltip, drm_missing_key) = if task.has_decryption_key() {
        (Some("已附带解密密钥，点击查看或修改".to_string()), false)
    } else if !task.drm.systems.is_empty() {
        (
            Some(format!(
                "检测到 {} 加密，点击填写解密密钥",
                task.drm.systems.join(" / ")
            )),
            true,
        )
    } else {
        (None, false)
    };

    M3U8DraftCardState {
        has_audio,
        show_video,
        has_subtitles,
        show_track_bar: show_video || has_audio || has_subtitles,
        video_options,
        audio_options,
        selected_video,
        selected_audio,
        video_checked,
        audio_checked,
        audio_enabled,
        subtitle_checked: !task.subtitle_languages.is_empty(),
        can_trim: task.duration > 0,
        trim_visible,
        range_start: task.start_time,
        range_end,
        drm_tooltip,
        drm_missing_key,
        summary: task.to_draft_summary("直播"),
    }
}

/// 对应 `_onTrackToggled` + `_onTrackChanged`：没有独立音轨时禁止关闭视频轨。
/// 返回处理后的视频开关状态（调用方据此刷新勾选框），并把选择写回任务。
pub fn apply_draft_track_controls(
    task: &mut M3U8Task,
    video_checked: bool,
    video_value: &str,
    audio_checked: bool,
    audio_value: &str,
) -> bool {
    let mut video_checked = video_checked;
    if task.audio_tracks.is_empty() && !video_checked {
        video_checked = true;
    }
    let mut options: HashMap<String, serde_json::Value> = HashMap::new();
    if task.streams.len() > 1 || !task.audio_tracks.is_empty() {
        let value = if !video_checked {
            "none".to_string()
        } else if video_value.is_empty() {
            "best".to_string()
        } else {
            video_value.to_string()
        };
        options.insert("selectVideo".to_string(), serde_json::json!(value));
    }
    if !task.audio_tracks.is_empty() {
        let value = if !audio_checked {
            "none".to_string()
        } else if audio_value.is_empty() {
            "all".to_string()
        } else {
            audio_value.to_string()
        };
        options.insert("selectAudio".to_string(), serde_json::json!(value));
    }
    if !options.is_empty() {
        task.set_options(&options);
    }
    video_checked
}

/// 对应 `SubtitleCard`：保存当前勾选字幕并生成摘要/options。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SubtitleCardState {
    pub selected: Vec<String>,
    pub summary: String,
}

impl SubtitleCardState {
    pub fn new(task: &M3U8Task) -> Self {
        let selected = task.subtitle_languages.clone();
        let summary = subtitle_summary(task, &selected);
        Self { selected, summary }
    }

    pub fn select(&mut self, task: &M3U8Task, languages: Vec<String>) {
        self.selected = languages;
        self.summary = subtitle_summary(task, &self.selected);
    }

    pub fn reset(&mut self) {
        self.selected.clear();
        self.summary = "不下载".to_string();
    }

    pub fn options(&self) -> serde_json::Value {
        serde_json::json!({"subtitleLanguages": self.selected})
    }
}

/// 对应 `RecordLimitCard`：时/分/秒三个 SpinBox（时 0–99，分秒 0–59），
/// 全零时 options 输出空字符串，否则 `HH:MM:SS`。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RecordLimit {
    pub hours: i64,
    pub minutes: i64,
    pub seconds: i64,
}

impl Default for RecordLimit {
    fn default() -> Self {
        Self {
            hours: 0,
            minutes: 0,
            seconds: 0,
        }
    }
}

impl RecordLimit {
    pub fn parse(initial: &str) -> Self {
        let parts: Vec<&str> = initial.split(':').collect();
        if parts.len() != 3 {
            return Self::default();
        }
        let (Ok(hours), Ok(minutes), Ok(seconds)) = (
            parts[0].parse::<i64>(),
            parts[1].parse::<i64>(),
            parts[2].parse::<i64>(),
        ) else {
            return Self::default();
        };
        Self {
            hours: hours.clamp(0, 99),
            minutes: minutes.clamp(0, 59),
            seconds: seconds.clamp(0, 59),
        }
    }

    pub fn options(&self) -> String {
        if self.hours + self.minutes + self.seconds > 0 {
            format!("{:02}:{:02}:{:02}", self.hours, self.minutes, self.seconds)
        } else {
            String::new()
        }
    }
}

/// 对应 `DecryptionKeyCard`：文本编辑框内容、KEY 文本文件与 DRM 提示。
#[derive(Clone, Debug, PartialEq)]
pub struct DecryptionKeyState {
    pub text: String,
    pub key_text_file: String,
    pub drm: DrmInfo,
}

impl DecryptionKeyState {
    pub fn new(keys: &[String], key_text_file: &str, drm: DrmInfo) -> Self {
        Self {
            text: keys.join("\n"),
            key_text_file: key_text_file.trim().to_string(),
            drm,
        }
    }

    pub fn key_file_name(&self) -> String {
        if self.key_text_file.is_empty() {
            return String::new();
        }
        Path::new(&self.key_text_file)
            .file_name()
            .map(|name| name.to_string_lossy().into_owned())
            .unwrap_or_default()
    }

    pub fn show_fill_kid(&self) -> bool {
        !self.drm.kids.is_empty()
    }

    pub fn show_clear_key_file(&self) -> bool {
        !self.key_text_file.is_empty()
    }

    pub fn drm_hint(&self) -> Option<String> {
        if self.drm.systems.is_empty() {
            None
        } else {
            Some(format!(
                "检测到 {} 加密，请填写 KID:KEY",
                self.drm.systems.join(" / ")
            ))
        }
    }

    pub fn placeholder(&self) -> String {
        if self.drm.kids.is_empty() {
            "KID1:KEY1\nKID2:KEY2".to_string()
        } else {
            self.drm
                .kids
                .iter()
                .map(|kid| format!("{kid}:<KEY>"))
                .collect::<Vec<_>>()
                .join("\n")
        }
    }

    /// 对应 `_onFillKidsClicked`：只补缺失 KID 的空 `KID:` 行。
    pub fn fill_kids(&mut self) -> bool {
        if self.drm.kids.is_empty() {
            return false;
        }
        let existing_lines: Vec<String> = self
            .text
            .lines()
            .map(|line| line.trim().to_string())
            .filter(|line| !line.is_empty())
            .collect();
        let existing_kids: Vec<String> = existing_lines
            .iter()
            .map(|line| {
                line.split_once(':')
                    .map(|(kid, _)| kid)
                    .unwrap_or(line)
                    .trim()
                    .to_lowercase()
            })
            .collect();
        let missing: Vec<String> = self
            .drm
            .kids
            .iter()
            .filter(|kid| !existing_kids.contains(&kid.trim().to_lowercase()))
            .map(|kid| format!("{kid}:"))
            .collect();
        if missing.is_empty() {
            return false;
        }
        let mut lines = existing_lines;
        lines.extend(missing);
        self.text = lines.join("\n");
        true
    }

    pub fn choose_key_file(&mut self, path: &str) {
        self.key_text_file = path.trim().to_string();
    }

    pub fn clear_key_file(&mut self) {
        self.key_text_file.clear();
    }

    /// 对应 `options()`：过滤空行与 `KID:`/`:KEY` 这类缺项行。
    pub fn options(&self) -> (Vec<String>, String) {
        let keys = self
            .text
            .lines()
            .filter_map(|raw| {
                let line = raw.trim();
                if line.is_empty() {
                    return None;
                }
                if let Some((kid, key)) = line.split_once(':') {
                    if kid.trim().is_empty() || key.trim().is_empty() {
                        return None;
                    }
                }
                Some(line.to_string())
            })
            .collect();
        (keys, self.key_text_file.trim().to_string())
    }
}

pub const MUX_IMPORT_PLACEHOLDER: &str = "path=\"aud.m4a\":lang=eng:name=\"Audio\"";

/// 对应 `MuxImportCard`：按行去空白、丢弃空行。
pub fn mux_import_options(lines: &[String]) -> Vec<String> {
    lines
        .iter()
        .map(|line| line.trim().to_string())
        .filter(|line| !line.is_empty())
        .collect()
}

/// 对应 `M3U8LiveTaskCard._refreshForStatus`：完成且文件存在时显示“录制已结束”。
pub fn live_card_status_text(task: &M3U8Task, is_file_missing: bool) -> Option<String> {
    if task.status == TaskStatus::Completed && !is_file_missing {
        Some("录制已结束".to_string())
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engines::ghost::m3u8_manifest::DrmInfo;
    use std::path::PathBuf;

    fn task() -> M3U8Task {
        M3U8Task::new(
            "video.mp4".to_string(),
            "https://example/a.m3u8".to_string(),
            PathBuf::from("/tmp/out"),
            false,
            10,
            vec![],
            vec![],
            DrmInfo::default(),
        )
    }

    #[test]
    fn trim_time_and_subtitle_summary_match_upstream() {
        assert_eq!(to_trim_time_text(-3), "0:00");
        assert_eq!(to_trim_time_text(65), "1:05");
        assert_eq!(to_trim_time_text(3661), "1:01:01");
        let task = task();
        assert_eq!(subtitle_summary(&task, &[]), "不下载");
        assert_eq!(subtitle_summary(&task, &["zh".to_string()]), "zh");
    }

    #[test]
    fn size_and_live_text_helpers_match_upstream() {
        let mut task = task();
        task.status = TaskStatus::Waiting;
        assert_eq!(to_m3u8_size_text(&task, 0, 2048).unwrap(), "2.00 KB/--");
        task.file_size = 4096;
        assert_eq!(
            to_m3u8_size_text(&task, 0, 1024).unwrap(),
            "1.00 KB/4.00 KB"
        );
        task.status = TaskStatus::Running;
        task.file_size = 0;
        task.main_step.received_bytes = 2048;
        task.main_step.progress = 50.0;
        assert_eq!(to_m3u8_size_text(&task, 0, 0).unwrap(), "2.00 KB / 50.0%");
        task.status = TaskStatus::Completed;
        assert_eq!(to_m3u8_size_text(&task, 0, 0), None);
        task.file_size = 1024;
        assert_eq!(to_m3u8_size_text(&task, 0, 0), Some("1.00 KB".to_string()));

        task.main_step.live_elapsed.clear();
        task.main_step.record_limit.clear();
        assert_eq!(to_live_eta_text(&task), "00m00s");
        task.main_step.live_elapsed = "00m12s".to_string();
        task.main_step.record_limit = "01:00:00".to_string();
        assert_eq!(to_live_eta_text(&task), "00m12s / 01:00:00");
        task.main_step.live_status = "Waiting".to_string();
        assert_eq!(to_live_size_text(&task), "等待中");
        task.main_step.live_status = String::new();
        assert_eq!(to_live_size_text(&task), "录制中");
    }
    #[test]
    fn draft_card_state_and_track_controls_match_upstream() {
        use super::*;
        use crate::engines::ghost::m3u8_manifest::MediaTrack;
        use std::path::PathBuf;
        let mut task = M3U8Task::new(
            "video.mp4".to_string(),
            "https://example/a.m3u8".to_string(),
            PathBuf::from("/tmp/out"),
            false,
            120,
            vec![MediaTrack {
                selector: "video=1".into(),
                label: "1080p".into(),
                bandwidth: 1000,
            }],
            vec![MediaTrack {
                selector: "audio=1".into(),
                label: "zh".into(),
                bandwidth: 100,
            }],
            DrmInfo {
                systems: vec!["Widevine".into()],
                kids: vec!["kid1".into()],
            },
        );
        let state = draft_card_state(&task);
        assert!(state.has_audio && state.show_video && state.show_track_bar);
        assert!(state.video_checked && state.audio_checked && state.audio_enabled);
        assert_eq!(state.selected_video, "best");
        assert_eq!(state.selected_audio, "all");
        assert_eq!(state.video_options.len(), 2);
        assert_eq!(state.audio_options.len(), 3);
        assert_eq!(state.range_end, 120);
        assert!(state.drm_missing_key);
        assert!(state.drm_tooltip.unwrap().contains("Widevine"));

        assert!(!apply_draft_track_controls(
            &mut task, false, "video=1", false, "audio=1"
        ));
        assert_eq!(task.main_step.select_video, "best");
        assert_eq!(task.main_step.select_audio, "none");
        assert!(!apply_draft_track_controls(
            &mut task, false, "video=1", false, "audio=1"
        ));
        assert!(!apply_draft_track_controls(
            &mut task, false, "video=1", true, "audio=1"
        ));
        assert_eq!(task.main_step.select_video, "none");
        assert_eq!(task.main_step.select_audio, "audio=1");

        task.audio_tracks.clear();
        task.streams.push(MediaTrack {
            selector: "video=2".into(),
            label: "720p".into(),
            bandwidth: 500,
        });
        task.main_step.select_video = "none".into();
        assert!(apply_draft_track_controls(
            &mut task, false, "video=1", true, "all"
        ));
        assert_eq!(task.main_step.select_video, "video=1");
        assert!(!draft_card_state(&task).audio_enabled);

        task.main_step.decryption_keys = vec!["kid1:key".into()];
        task.sync_steps();
        assert!(draft_card_state(&task).drm_missing_key == false);
        assert_eq!(
            draft_card_state(&task).drm_tooltip.unwrap(),
            "已附带解密密钥，点击查看或修改"
        );

        let (choices, selected) = track_select_choices(
            &[TrackChoice {
                value: "a".into(),
                label: "A".into(),
            }],
            "custom",
        );
        assert_eq!(choices.len(), 2);
        assert_eq!(selected, 1);
        assert_eq!(
            choices[1],
            TrackChoice {
                value: "custom".into(),
                label: "custom".into()
            }
        );
        let (choices, selected) = track_select_choices(&[], "");
        assert!(choices.is_empty());
        assert_eq!(selected, 0);
    }

    #[test]
    fn card_option_states_match_upstream() {
        use super::*;
        let mut task = task();
        task.subtitle_languages = vec!["zh".into()];
        let mut subtitle = SubtitleCardState::new(&task);
        assert_eq!(subtitle.summary, "zh");
        assert_eq!(
            subtitle.options(),
            serde_json::json!({"subtitleLanguages": ["zh"]})
        );
        subtitle.select(&task, vec!["en".into()]);
        assert_eq!(subtitle.summary, "en");
        subtitle.reset();
        assert_eq!(subtitle.summary, "不下载");
        assert_eq!(subtitle.selected.len(), 0);

        let limit = RecordLimit::parse("01:02:03");
        assert_eq!((limit.hours, limit.minutes, limit.seconds), (1, 2, 3));
        assert_eq!(limit.options(), "01:02:03");
        assert_eq!(RecordLimit::parse("bad").options(), "");
        assert_eq!(RecordLimit::parse("120:70:70").options(), "99:59:59");

        let drm = DrmInfo {
            systems: vec!["Widevine".into(), "FairPlay".into()],
            kids: vec!["KID1".into(), "kid2".into()],
        };
        let mut keys = DecryptionKeyState::new(
            &["kid1:KEY1".into(), "bad:".into(), "plain".into()],
            "/tmp/secret/keys.txt",
            drm.clone(),
        );
        assert_eq!(keys.key_file_name(), "keys.txt");
        assert!(keys.show_fill_kid() && keys.show_clear_key_file());
        assert_eq!(
            keys.drm_hint().unwrap(),
            "检测到 Widevine / FairPlay 加密，请填写 KID:KEY"
        );
        assert_eq!(keys.placeholder(), "KID1:<KEY>\nkid2:<KEY>");
        assert_eq!(
            keys.options().0,
            vec!["kid1:KEY1".to_string(), "plain".to_string()]
        );
        assert_eq!(keys.options().1, "/tmp/secret/keys.txt");
        assert!(keys.fill_kids());
        assert_eq!(keys.text, "kid1:KEY1\nbad:\nplain\nkid2:");
        assert!(!keys.fill_kids());
        keys.clear_key_file();
        assert!(!keys.show_clear_key_file());
        keys.choose_key_file("  /a/b.key  ");
        assert_eq!(keys.key_text_file, "/a/b.key");

        let no_drm = DecryptionKeyState::new(&[], "", DrmInfo::default());
        assert!(!no_drm.show_fill_kid());
        assert_eq!(no_drm.drm_hint(), None);
        assert_eq!(no_drm.placeholder(), "KID1:KEY1\nKID2:KEY2");

        assert_eq!(
            mux_import_options(&[" a ".into(), " ".into(), "b".into()]),
            vec!["a".to_string(), "b".to_string()]
        );
        let mut live = task.clone();
        live.is_live = true;
        live.status = TaskStatus::Completed;
        assert_eq!(live_card_status_text(&live, false).unwrap(), "录制已结束");
        assert_eq!(live_card_status_text(&live, true), None);
    }
}
