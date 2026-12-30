//! 逐行移植自 Ghost Downloader 3 `features/yt_dlp_pack/task.py` 与
//! `features/yt_dlp_pack/choices.py` 的纯选流/菜单部分：
//! `toCodecKey`/`toCodecLabel`、`buildFormatPair`、`buildVideoTiers`、
//! `buildAudioTiers`、`buildSubtitleChoices`、`buildAudioLanguageChoices`。
//!
//! 上游：https://github.com/XiaoYouChR/Ghost-Downloader-3 （GPL-3.0）
//! 与本体一致按 AGPL-3.0-or-later 兼容方式移植，保留上游版权。

use serde_json::Value;

pub const DIRECT_PROTOCOLS: &[&str] = &["https", "http"];
pub const AUTO_VIDEO_CODEC_ORDER: &[(&str, i64)] =
    &[("av1", 4), ("vp9", 3), ("h265", 2), ("h264", 1)];

pub(crate) fn field_str<'a>(fmt: &'a Value, key: &str) -> &'a str {
    fmt.get(key).and_then(Value::as_str).unwrap_or("")
}

pub(crate) fn field_num(fmt: &Value, key: &str) -> f64 {
    fmt.get(key).and_then(Value::as_f64).unwrap_or(0.0)
}

pub(crate) fn field_int(fmt: &Value, key: &str) -> i64 {
    match fmt.get(key) {
        Some(Value::Number(number)) => number
            .as_i64()
            .or_else(|| number.as_f64().map(|value| value as i64))
            .unwrap_or(0),
        Some(Value::String(text)) => text.trim().parse().unwrap_or(0),
        _ => 0,
    }
}

fn first_non_zero(fmt: &Value, first: &str, fallback: &str) -> f64 {
    let value = field_num(fmt, first);
    if value != 0.0 {
        value
    } else {
        field_num(fmt, fallback)
    }
}

/// 对应上游 `toCodecKey`。
pub fn to_codec_key(codec: &str) -> &'static str {
    if codec.is_empty() || codec == "none" {
        return "";
    }
    let codec = codec.to_ascii_lowercase();
    if codec.starts_with("av01") || codec.starts_with("av1") {
        return "av1";
    }
    if codec.starts_with("vp9") || codec.starts_with("vp09") {
        return "vp9";
    }
    if codec.starts_with("hev") || codec.starts_with("hvc") || codec.starts_with("h265") {
        return "h265";
    }
    if codec.starts_with("avc") || codec.starts_with("h264") {
        return "h264";
    }
    if codec == "opus" {
        return "opus";
    }
    if codec.starts_with("mp4a") || codec.starts_with("aac") {
        return "aac";
    }
    ""
}

pub fn to_codec_name(codec: &str) -> &'static str {
    match to_codec_key(codec) {
        "av1" => "AV1",
        "vp9" => "VP9",
        "h265" => "H.265",
        "h264" => "H.264",
        "opus" => "Opus",
        "aac" => "AAC",
        _ => "",
    }
}

pub fn to_codec_label(fmt: &Value) -> String {
    let vcodec = field_str(fmt, "vcodec");
    let vcodec = if vcodec.is_empty() { "none" } else { vcodec };
    let (codec, br) = if vcodec != "none" {
        (to_codec_name(vcodec), first_non_zero(fmt, "vbr", "tbr"))
    } else {
        (
            to_codec_name(field_str(fmt, "acodec")),
            first_non_zero(fmt, "abr", "tbr"),
        )
    };
    let mut parts = Vec::new();
    if !codec.is_empty() {
        parts.push(codec.to_string());
    }
    if br >= 1000.0 {
        parts.push(format!("{:.1}Mbps", br / 1000.0));
    } else if br > 0.0 {
        let rounded = br.round_ties_even().max(1.0) as i64;
        parts.push(format!("{rounded}Kbps"));
    }
    parts.join(", ")
}

/// 对应上游 `parseLanguages`。
pub fn parse_languages(value: &str) -> Vec<String> {
    value
        .split(',')
        .map(str::trim)
        .filter(|item| !item.is_empty())
        .map(ToString::to_string)
        .collect()
}

/// 上游 `YouTubeTask` 中参与选流/菜单的纯数据字段。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct YtDlpTaskOptions {
    pub max_video_height: i64,
    pub video_codec: String,
    pub video_format_id: String,
    pub max_audio_bitrate: i64,
    pub audio_format_id: String,
    pub is_video_enabled: bool,
    pub is_audio_enabled: bool,
    pub audio_languages: String,
}

impl Default for YtDlpTaskOptions {
    fn default() -> Self {
        Self {
            max_video_height: 0,
            video_codec: "auto".to_string(),
            video_format_id: String::new(),
            max_audio_bitrate: 0,
            audio_format_id: String::new(),
            is_video_enabled: true,
            is_audio_enabled: true,
            audio_languages: String::new(),
        }
    }
}

impl YtDlpTaskOptions {
    /// 对应 `YouTubeTask.setVideoFormat`。
    pub fn set_video_format(&mut self, format_id: &str, media_info: Option<&Value>) {
        if format_id.is_empty() {
            return;
        }
        self.video_format_id = format_id.to_string();
        if let Some(info) = media_info {
            if let Some(fmt) = formats_of(info).into_iter().find(|fmt| {
                fmt.get("format_id")
                    .map(|value| value_to_id(value) == format_id)
                    .unwrap_or(false)
            }) {
                let height = field_int(fmt, "height");
                if height > 0 {
                    self.max_video_height = height;
                }
                let codec = to_codec_key(field_str(fmt, "vcodec"));
                if !codec.is_empty() {
                    self.video_codec = codec.to_string();
                }
            }
        }
    }

    /// 对应 `YouTubeTask.setAudioFormat`。
    pub fn set_audio_format(&mut self, format_id: &str, media_info: Option<&Value>) {
        if format_id.is_empty() {
            return;
        }
        self.audio_format_id = format_id.to_string();
        if let Some(info) = media_info {
            if let Some(fmt) = formats_of(info).into_iter().find(|fmt| {
                fmt.get("format_id")
                    .map(|value| value_to_id(value) == format_id)
                    .unwrap_or(false)
            }) {
                let abr = first_non_zero(fmt, "abr", "tbr").round_ties_even() as i64;
                if abr > 0 {
                    self.max_audio_bitrate = abr;
                }
            }
        }
    }
}

pub(crate) fn value_to_id(value: &Value) -> String {
    match value {
        Value::String(text) => text.clone(),
        Value::Number(number) => number.to_string(),
        _ => String::new(),
    }
}

pub(crate) fn formats_of(info: &Value) -> Vec<&Value> {
    info.get("formats")
        .and_then(Value::as_array)
        .map(|items| items.iter().filter(|item| item.is_object()).collect())
        .unwrap_or_default()
}

fn direct_formats(info: &Value) -> Vec<&Value> {
    formats_of(info)
        .into_iter()
        .filter(|fmt| {
            DIRECT_PROTOCOLS.contains(&field_str(fmt, "protocol"))
                && !field_str(fmt, "url").is_empty()
        })
        .collect()
}

fn is_none_codec(fmt: &Value, key: &str) -> bool {
    let value = field_str(fmt, key);
    value.is_empty() || value == "none"
}

/// 上游 `hdrRank`：DV=0、SDR=1、其余(含 HDR10)=2，选流降序时 HDR 优先于 SDR。
fn hdr_rank(fmt: &Value) -> i64 {
    let dynamic_range = {
        let value = field_str(fmt, "dynamic_range");
        if value.is_empty() {
            "SDR".to_string()
        } else {
            value.to_ascii_uppercase()
        }
    };
    if dynamic_range == "DV"
        || dynamic_range.starts_with("DV ")
        || dynamic_range.starts_with("DOLBY")
    {
        0
    } else if dynamic_range == "SDR" {
        1
    } else {
        2
    }
}

fn auto_codec_order(codec: &str) -> i64 {
    AUTO_VIDEO_CODEC_ORDER
        .iter()
        .find(|(key, _)| *key == codec)
        .map(|(_, value)| *value)
        .unwrap_or(0)
}

fn video_key_cmp(a: &Value, b: &Value, task: &YtDlpTaskOptions) -> std::cmp::Ordering {
    let build = |fmt: &Value| {
        let height = field_int(fmt, "height");
        let is_within =
            height > 0 && (task.max_video_height <= 0 || height <= task.max_video_height);
        let res = (
            height > 0,
            is_within,
            if is_within { height } else { -height },
        );
        let fps = field_num(fmt, "fps");
        let hdr = hdr_rank(fmt);
        let codec_key = to_codec_key(field_str(fmt, "vcodec"));
        let codec = if !codec_key.is_empty() && codec_key == task.video_codec {
            10
        } else {
            auto_codec_order(codec_key)
        };
        let bitrate = first_non_zero(fmt, "vbr", "tbr");
        (res, codec, fps, hdr, bitrate)
    };
    let (a_res, a_codec, a_fps, a_hdr, a_br) = build(a);
    let (b_res, b_codec, b_fps, b_hdr, b_br) = build(b);
    let mut order = a_res.cmp(&b_res);
    if order == std::cmp::Ordering::Equal {
        if !task.video_codec.is_empty() && task.video_codec != "auto" {
            order = a_codec.cmp(&b_codec);
            if order == std::cmp::Ordering::Equal {
                order = a_fps.total_cmp(&b_fps);
            }
            if order == std::cmp::Ordering::Equal {
                order = a_hdr.cmp(&b_hdr);
            }
            if order == std::cmp::Ordering::Equal {
                order = a_br.total_cmp(&b_br);
            }
        } else {
            order = a_fps.total_cmp(&b_fps);
            if order == std::cmp::Ordering::Equal {
                order = a_hdr.cmp(&b_hdr);
            }
            if order == std::cmp::Ordering::Equal {
                order = a_codec.cmp(&b_codec);
            }
            if order == std::cmp::Ordering::Equal {
                order = a_br.total_cmp(&b_br);
            }
        }
    }
    order
}

fn audio_key_cmp(a: &Value, b: &Value, task: &YtDlpTaskOptions) -> std::cmp::Ordering {
    let build = |fmt: &Value| {
        let abr = first_non_zero(fmt, "abr", "tbr");
        let is_within = abr > 0.0
            && (task.max_audio_bitrate <= 0 || abr <= task.max_audio_bitrate as f64 * 1.1);
        let ordered_abr = if is_within { abr } else { -abr };
        let codec_order = if task.video_codec == "h264" {
            match to_codec_key(field_str(fmt, "acodec")) {
                "aac" => 2,
                "opus" => 1,
                _ => 0,
            }
        } else {
            match to_codec_key(field_str(fmt, "acodec")) {
                "opus" => 2,
                "aac" => 1,
                _ => 0,
            }
        };
        let tier = if is_within {
            (abr / 32.0).round_ties_even() * 32.0
        } else {
            -abr
        };
        (abr > 0.0, is_within, tier, codec_order, ordered_abr)
    };
    let (a_pos, a_within, a_tier, a_codec, a_abr) = build(a);
    let (b_pos, b_within, b_tier, b_codec, b_abr) = build(b);
    a_pos
        .cmp(&b_pos)
        .then(a_within.cmp(&b_within))
        .then(a_tier.total_cmp(&b_tier))
        .then(a_codec.cmp(&b_codec))
        .then(a_abr.total_cmp(&b_abr))
}

/// 对应 `max(iterable, key=...)`：并列时保留首次出现的元素。
fn max_first_by<'a, F>(items: &[&'a Value], mut cmp: F) -> Option<&'a Value>
where
    F: FnMut(&Value, &Value) -> std::cmp::Ordering,
{
    let mut best: Option<&'a Value> = None;
    for item in items {
        match best {
            None => best = Some(item),
            Some(current) => {
                if cmp(item, current) == std::cmp::Ordering::Greater {
                    best = Some(item);
                }
            }
        }
    }
    best
}

/// 对应上游 `buildFormatPair`。`audio_language` 为 Some 时只返回音频。
pub fn build_format_pair(
    info: &Value,
    task: &YtDlpTaskOptions,
    audio_language: Option<&str>,
) -> (Option<Value>, Option<Value>) {
    let formats = direct_formats(info);
    let mut audio_formats: Vec<&Value> = formats
        .iter()
        .copied()
        .filter(|fmt| !is_none_codec(fmt, "acodec") && is_none_codec(fmt, "vcodec"))
        .collect();
    if audio_formats.is_empty() {
        audio_formats = formats
            .iter()
            .copied()
            .filter(|fmt| !is_none_codec(fmt, "acodec"))
            .collect();
    }
    if let Some(language) = audio_language {
        audio_formats.retain(|fmt| field_str(fmt, "language") == language);
    } else {
        let primary_language = parse_languages(&task.audio_languages)
            .into_iter()
            .next()
            .unwrap_or_default();
        if !primary_language.is_empty() {
            let language_formats: Vec<&Value> = audio_formats
                .iter()
                .copied()
                .filter(|fmt| field_str(fmt, "language") == primary_language)
                .collect();
            if !language_formats.is_empty() {
                audio_formats = language_formats;
            } else {
                let original: Vec<&Value> = audio_formats
                    .iter()
                    .copied()
                    .filter(|fmt| field_num(fmt, "language_preference") >= 10.0)
                    .collect();
                if !original.is_empty() {
                    audio_formats = original;
                }
            }
        } else {
            let original: Vec<&Value> = audio_formats
                .iter()
                .copied()
                .filter(|fmt| field_num(fmt, "language_preference") >= 10.0)
                .collect();
            if !original.is_empty() {
                audio_formats = original;
            }
        }
    }

    let mut audio_fmt: Option<&Value> = None;
    if task.is_audio_enabled && !audio_formats.is_empty() {
        if !task.audio_format_id.is_empty() {
            let target = task.audio_format_id.as_str();
            audio_fmt = audio_formats.iter().copied().find(|fmt| {
                fmt.get("format_id")
                    .map(|value| value_to_id(value) == target)
                    .unwrap_or(false)
            });
            if audio_fmt.is_none() {
                let base_id = target.split('-').next().unwrap_or("");
                if !base_id.is_empty() {
                    let prefix_matches: Vec<&Value> = audio_formats
                        .iter()
                        .copied()
                        .filter(|fmt| {
                            fmt.get("format_id")
                                .map(|value| {
                                    value_to_id(value).split('-').next().unwrap_or("") == base_id
                                })
                                .unwrap_or(false)
                        })
                        .collect();
                    if !prefix_matches.is_empty() {
                        audio_fmt = max_first_by(&prefix_matches, |a, b| audio_key_cmp(a, b, task));
                    }
                }
            }
        }
        if audio_fmt.is_none() {
            audio_fmt = max_first_by(&audio_formats, |a, b| audio_key_cmp(a, b, task));
        }
    }

    if audio_language.is_some() || !task.is_video_enabled {
        return (None, audio_fmt.cloned());
    }

    let mut video_formats: Vec<&Value> = formats
        .iter()
        .copied()
        .filter(|fmt| !is_none_codec(fmt, "vcodec") && is_none_codec(fmt, "acodec"))
        .collect();
    if video_formats.is_empty() {
        video_formats = formats
            .iter()
            .copied()
            .filter(|fmt| !is_none_codec(fmt, "vcodec"))
            .collect();
    }

    let mut video_fmt: Option<&Value> = None;
    if !video_formats.is_empty() {
        if !task.video_format_id.is_empty() {
            let target = task.video_format_id.as_str();
            video_fmt = video_formats.iter().copied().find(|fmt| {
                fmt.get("format_id")
                    .map(|value| value_to_id(value) == target)
                    .unwrap_or(false)
            });
        }
        if video_fmt.is_none() {
            video_fmt = max_first_by(&video_formats, |a, b| video_key_cmp(a, b, task));
        }
    }
    (video_fmt.cloned(), audio_fmt.cloned())
}

/// 对应上游 `buildVideoTiers`。
pub fn build_video_tiers(info: &Value, task: &YtDlpTaskOptions) -> Vec<(String, String)> {
    let formats = direct_formats(info);
    let mut candidates: Vec<Value> = formats
        .iter()
        .copied()
        .filter(|fmt| !is_none_codec(fmt, "vcodec") && is_none_codec(fmt, "acodec"))
        .cloned()
        .collect();
    if candidates.is_empty() {
        candidates = formats
            .iter()
            .copied()
            .filter(|fmt| !is_none_codec(fmt, "vcodec"))
            .cloned()
            .collect();
    }

    let mut best: Vec<((i64, i64, String), Value)> = Vec::new();
    for fmt in &candidates {
        let height = field_int(fmt, "height");
        let format_id = fmt.get("format_id").map(value_to_id).unwrap_or_default();
        if height <= 0 || format_id.is_empty() {
            continue;
        }
        let key = (
            height,
            hdr_rank(fmt),
            to_codec_key(field_str(fmt, "vcodec")).to_string(),
        );
        let score = (field_num(fmt, "fps"), first_non_zero(fmt, "vbr", "tbr"));
        match best.iter_mut().find(|(existing, _)| *existing == key) {
            Some((_, prev)) => {
                let prev_score = (field_num(prev, "fps"), first_non_zero(prev, "vbr", "tbr"));
                if score.0 > prev_score.0 || (score.0 == prev_score.0 && score.1 > prev_score.1) {
                    *prev = (*fmt).clone();
                }
            }
            None => best.push((key, (*fmt).clone())),
        }
    }

    let (matched_video, _) = build_format_pair(info, task, None);
    if let Some(video) = matched_video {
        let height = field_int(&video, "height");
        let format_id = video.get("format_id").and_then(Value::as_str).unwrap_or("");
        if !format_id.is_empty() && height > 0 {
            let key = (
                height,
                hdr_rank(&video),
                to_codec_key(field_str(&video, "vcodec")).to_string(),
            );
            let value_ref = best.iter().position(|(existing, _)| *existing == key);
            match value_ref {
                Some(index) => best[index].1 = video,
                None => best.push((key, video)),
            }
        }
    }

    let tier_order = |fmt: &Value| {
        let height = field_int(fmt, "height");
        let fps = field_num(fmt, "fps");
        let hdr = hdr_rank(fmt);
        let codec_key = to_codec_key(field_str(fmt, "vcodec"));
        let codec = if !codec_key.is_empty() && codec_key == task.video_codec {
            10
        } else {
            auto_codec_order(codec_key)
        };
        let bitrate = first_non_zero(fmt, "vbr", "tbr");
        if !task.video_codec.is_empty() && task.video_codec != "auto" {
            [height as f64, codec as f64, fps, hdr as f64, bitrate]
        } else {
            [height as f64, fps, hdr as f64, codec as f64, bitrate]
        }
    };
    let mut items: Vec<&Value> = best.iter().map(|(_, fmt)| fmt).collect();
    items.sort_by(|a, b| {
        let a_key = tier_order(a);
        let b_key = tier_order(b);
        let mut order = std::cmp::Ordering::Equal;
        for index in 0..5 {
            order = a_key[index].total_cmp(&b_key[index]);
            if order != std::cmp::Ordering::Equal {
                break;
            }
        }
        order.reverse()
    });
    let mut result = Vec::new();
    for fmt in items {
        let height = field_int(fmt, "height");
        let fps = field_num(fmt, "fps");
        let fps_label = if fps > 30.0 {
            format!("{}", fps.round_ties_even() as i64)
        } else {
            String::new()
        };
        let dynamic_range = {
            let value = field_str(fmt, "dynamic_range");
            if value.is_empty() {
                "SDR".to_string()
            } else {
                value.to_ascii_uppercase()
            }
        };
        let hdr_label = if dynamic_range == "DV"
            || dynamic_range.starts_with("DV ")
            || dynamic_range.starts_with("DOLBY")
        {
            " DV"
        } else if dynamic_range == "SDR" {
            ""
        } else {
            " HDR"
        };
        let codec_info = to_codec_label(fmt);
        let label = if !codec_info.is_empty() {
            format!("{height}p{fps_label}{hdr_label} ({codec_info})")
        } else {
            format!("{height}p{fps_label}{hdr_label}")
        };
        result.push((
            fmt.get("format_id").map(value_to_id).unwrap_or_default(),
            label,
        ));
    }
    result
}

/// 对应上游 `buildAudioTiers`。
pub fn build_audio_tiers(info: &Value, task: &YtDlpTaskOptions) -> Vec<(String, String)> {
    let formats = direct_formats(info);
    let mut audio_formats: Vec<Value> = formats
        .iter()
        .copied()
        .filter(|fmt| !is_none_codec(fmt, "acodec") && is_none_codec(fmt, "vcodec"))
        .cloned()
        .collect();
    if audio_formats.is_empty() {
        audio_formats = formats
            .iter()
            .copied()
            .filter(|fmt| !is_none_codec(fmt, "acodec"))
            .cloned()
            .collect();
    }

    let primary_language = parse_languages(&task.audio_languages)
        .into_iter()
        .next()
        .unwrap_or_default();
    if !primary_language.is_empty() {
        let language_formats: Vec<Value> = audio_formats
            .iter()
            .filter(|fmt| field_str(fmt, "language") == primary_language)
            .cloned()
            .collect();
        if !language_formats.is_empty() {
            audio_formats = language_formats;
        } else {
            let original: Vec<Value> = audio_formats
                .iter()
                .filter(|fmt| field_num(fmt, "language_preference") >= 10.0)
                .cloned()
                .collect();
            if !original.is_empty() {
                audio_formats = original;
            }
        }
    } else {
        let original: Vec<Value> = audio_formats
            .iter()
            .filter(|fmt| field_num(fmt, "language_preference") >= 10.0)
            .cloned()
            .collect();
        if !original.is_empty() {
            audio_formats = original;
        }
    }

    let mut best: Vec<((i64, String), Value)> = Vec::new();
    for fmt in &audio_formats {
        let abr = first_non_zero(fmt, "abr", "tbr");
        let format_id = fmt.get("format_id").map(value_to_id).unwrap_or_default();
        if abr <= 0.0 || format_id.is_empty() {
            continue;
        }
        let key = (
            (abr / 16.0).round_ties_even() as i64 * 16,
            to_codec_key(field_str(fmt, "acodec")).to_string(),
        );
        let prev_abr = best
            .iter()
            .find(|(existing, _)| *existing == key)
            .map(|(_, prev)| first_non_zero(prev, "abr", "tbr"));
        match prev_abr {
            Some(prev) if abr <= prev => {}
            Some(_) => {
                let index = best
                    .iter()
                    .position(|(existing, _)| *existing == key)
                    .unwrap();
                best[index].1 = (*fmt).clone();
            }
            None => best.push((key, (*fmt).clone())),
        }
    }

    let (_, matched_audio) = build_format_pair(info, task, None);
    if let Some(audio) = matched_audio {
        let format_id = audio.get("format_id").and_then(Value::as_str).unwrap_or("");
        let matched_abr = first_non_zero(&audio, "abr", "tbr");
        if !format_id.is_empty() && matched_abr > 0.0 {
            let key = (
                (matched_abr / 16.0).round_ties_even() as i64 * 16,
                to_codec_key(field_str(&audio, "acodec")).to_string(),
            );
            let value_ref = best.iter().position(|(existing, _)| *existing == key);
            match value_ref {
                Some(index) => best[index].1 = audio,
                None => best.push((key, audio)),
            }
        }
    }

    let codec_rank = |fmt: &Value| {
        let key = to_codec_key(field_str(fmt, "acodec"));
        if task.video_codec == "h264" {
            match key {
                "aac" => 2,
                "opus" => 1,
                _ => 0,
            }
        } else {
            match key {
                "opus" => 2,
                "aac" => 1,
                _ => 0,
            }
        }
    };
    let mut items: Vec<&Value> = best.iter().map(|(_, fmt)| fmt).collect();
    items.sort_by(|a, b| {
        let a_abr = first_non_zero(a, "abr", "tbr");
        let b_abr = first_non_zero(b, "abr", "tbr");
        let a_tier = (a_abr / 32.0).round_ties_even() as i64 * 32;
        let b_tier = (b_abr / 32.0).round_ties_even() as i64 * 32;
        a_tier
            .cmp(&b_tier)
            .then(codec_rank(a).cmp(&codec_rank(b)))
            .then(a_abr.total_cmp(&b_abr))
            .reverse()
    });
    let mut result = Vec::new();
    for fmt in items {
        let abr = first_non_zero(fmt, "abr", "tbr").round_ties_even().max(1.0) as i64;
        let codec = to_codec_name(field_str(fmt, "acodec"));
        let label = if !codec.is_empty() {
            format!("{abr}Kbps ({codec})")
        } else {
            format!("{abr}Kbps")
        };
        result.push((
            fmt.get("format_id").map(value_to_id).unwrap_or_default(),
            label,
        ));
    }
    result
}

/// 对应上游 `buildSubtitleChoices`：返回 (choices, 自动字幕语言集合)。
pub fn build_subtitle_choices(
    info: &Value,
    automatic_label: &str,
) -> (Vec<(String, String)>, Vec<String>) {
    let mut choices = Vec::new();
    let mut automatic = Vec::new();
    let mut seen = Vec::new();
    if let Some(subtitles) = info.get("subtitles").and_then(Value::as_object) {
        for language in subtitles.keys() {
            if !seen.contains(language) {
                seen.push(language.clone());
                choices.push((language.clone(), language.clone()));
            }
        }
    }
    if let Some(captions) = info.get("automatic_captions").and_then(Value::as_object) {
        for language in captions.keys() {
            if !seen.contains(language) {
                seen.push(language.clone());
                automatic.push(language.clone());
                choices.push((language.clone(), format!("{language} ({automatic_label})")));
            }
        }
    }
    (choices, automatic)
}

/// 对应上游 `buildAudioLanguageChoices`。
pub fn build_audio_language_choices(info: &Value) -> Vec<(String, String)> {
    let mut seen: Vec<(String, (String, i64))> = Vec::new();
    for fmt in formats_of(info) {
        if is_none_codec(fmt, "acodec") || !is_none_codec(fmt, "vcodec") {
            continue;
        }
        if !DIRECT_PROTOCOLS.contains(&field_str(fmt, "protocol"))
            || field_str(fmt, "url").is_empty()
        {
            continue;
        }
        let language = field_str(fmt, "language");
        if language.is_empty() || seen.iter().any(|(lang, _)| lang == language) {
            continue;
        }
        let note = field_str(fmt, "format_note");
        let display_name = if let Some(comma) = note.find(',') {
            note[..comma].trim().to_string()
        } else {
            note.trim().to_string()
        };
        let preference = field_num(fmt, "language_preference") as i64;
        let display_name = if display_name.is_empty() {
            if preference >= 10 {
                format!("{language} (Original)")
            } else {
                language.to_string()
            }
        } else {
            display_name
        };
        seen.push((language.to_string(), (display_name, preference)));
    }
    if seen.len() <= 1 {
        return Vec::new();
    }
    seen.sort_by(|a, b| b.1 .1.cmp(&a.1 .1).then_with(|| a.1 .0.cmp(&b.1 .0)));
    seen.into_iter()
        .map(|(language, (display_name, _))| (language, display_name))
        .collect()
}

/// 把 yt-dlp 错误信息映射为上游中文提示（`buildExtractError` 的纯文本结果）。
pub const ERROR_HINTS: &[(&str, &str)] = &[
    (
        "is not available in your country",
        "该视频在您所在地区不可用，请尝试配置代理（{detail}）",
    ),
    (
        "video unavailable",
        "视频不可用，可能已被删除或设为私密（{detail}）",
    ),
    (
        "private video",
        "私密视频，需要已授权账号的 Cookie。请通过浏览器扩展下载或在设置中手动导入 Cookie（{detail}）",
    ),
    (
        "members-only",
        "会员专属视频，需要会员账号的 Cookie。请通过浏览器扩展下载或在设置中手动导入 Cookie（{detail}）",
    ),
    (
        "confirm your age",
        "年龄限制视频，需要登录。请通过浏览器扩展下载或在设置中手动导入 Cookie（{detail}）",
    ),
    (
        "confirm you're not a bot",
        "YouTube 需要人机验证。请通过浏览器扩展下载或在设置中手动导入 Cookie（{detail}）",
    ),
    (
        "http error 403",
        "下载被拒绝（403），链接可能已失效（{detail}）",
    ),
];

const AUTH_ERROR_NEEDLES: &[&str] = &[
    "private video",
    "members-only",
    "confirm your age",
    "confirm you're not a bot",
];
const COOKIE_INVALID_NEEDLE: &str = "cookies are no longer valid";
const COOKIE_INVALID_HINT: &str =
    "YouTube Cookie 已失效或受限，请在设置中清除或重新导入 Cookie（{detail}）";

/// 上游 `probeFormats` 判断错误是否已有明确中文提示（命中 ERROR_HINTS），
/// 命中时不再尝试无 Cookie 重试。
pub fn has_error_hint(detail: &str) -> bool {
    let lowered = detail.to_lowercase().replace('\u{2019}', "'");
    ERROR_HINTS
        .iter()
        .any(|(needle, _)| lowered.contains(needle))
}

pub fn extract_error_message(detail: &str, warnings: &[String]) -> String {
    // 上游 4.7.3：规范化弯引号，避免 "confirm you’re not a bot" 匹配失败。
    let lowered = detail.to_lowercase().replace('\u{2019}', "'");
    let joined_warnings = warnings.join("\n").to_lowercase();
    if let Some((needle, hint)) = ERROR_HINTS
        .iter()
        .find(|(needle, _)| lowered.contains(needle))
        .copied()
    {
        if AUTH_ERROR_NEEDLES.contains(&needle)
            && joined_warnings.contains(COOKIE_INVALID_NEEDLE)
        {
            return COOKIE_INVALID_HINT.replace("{detail}", detail);
        }
        return hint.replace("{detail}", detail);
    }
    if lowered.contains("requested format is not available") {
        let joined = warnings.join("\n").to_lowercase();
        let warning_hints: &[(&[&str], &str)] = &[
            (
                &["no supported javascript runtime", "error running quickjs"],
                "QuickJS 运行环境异常，请在设置中重新安装 yt-dlp（{detail}）",
            ),
            (
                &[
                    "failed to download challenge solver",
                    "remote component",
                    "n challenge solving failed",
                ],
                "YouTube 解密组件缺失或不可用，请在设置中更新或重新安装 yt-dlp（{detail}）",
            ),
            (
                &["cookies are no longer valid", "forcing sabr"],
                "YouTube Cookie 已失效或受限，请在设置中清除或重新导入 Cookie（{detail}）",
            ),
        ];
        for (needles, hint) in warning_hints {
            if needles.iter().any(|needle| joined.contains(needle)) {
                return hint.replace("{detail}", detail);
            }
        }
        return "请求的格式不可用，请在设置中更新 yt-dlp 后重试（{detail}）"
            .replace("{detail}", detail);
    }
    let detail = if detail.is_empty() { "unknown" } else { detail };
    format!("视频信息提取失败：{detail}")
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn sample_info() -> Value {
        json!({
            "formats": [
                {"format_id":"96","protocol":"m3u8_native","url":"https://cdn.example/96","ext":"mp4","height":2160,"fps":60,"vcodec":"vp9","acodec":"none","vbr":25000},
                {"format_id":"no-url","protocol":"https","ext":"mp4","height":2160,"fps":60,"vcodec":"vp9","acodec":"none","vbr":30000},
                {"format_id":"no-height","protocol":"https","url":"https://cdn.example/nh","ext":"mp4","height":null,"vcodec":"avc1","acodec":"none"},
                {"format_id":"337","protocol":"https","url":"https://cdn.example/337","ext":"webm","height":2160,"fps":60,"dynamic_range":"HDR10","vcodec":"vp09.02.51","acodec":"none","vbr":21400},
                {"format_id":"315","protocol":"https","url":"https://cdn.example/315","ext":"webm","height":2160,"fps":60,"dynamic_range":"SDR","vcodec":"vp9","acodec":"none","vbr":18500},
                {"format_id":"401","protocol":"https","url":"https://cdn.example/401","ext":"mp4","height":2160,"fps":60,"dynamic_range":"SDR","vcodec":"av01.0.13M.08","acodec":"none","vbr":12100},
                {"format_id":"701","protocol":"https","url":"https://cdn.example/701","ext":"mp4","height":2160,"fps":60,"dynamic_range":"DV","vcodec":"av01.0.13M.10","acodec":"none","vbr":19000},
                {"format_id":"303","protocol":"https","url":"https://cdn.example/303","ext":"webm","height":1080,"fps":60,"dynamic_range":"SDR","vcodec":"vp9","acodec":"none","vbr":4800},
                {"format_id":"399","protocol":"https","url":"https://cdn.example/399","ext":"mp4","height":1080,"fps":60,"dynamic_range":"SDR","vcodec":"av01.0.09M.08","acodec":"none","vbr":3100},
                {"format_id":"299","protocol":"https","url":"https://cdn.example/299","ext":"mp4","height":1080,"fps":60,"dynamic_range":"SDR","vcodec":"avc1.64002a","acodec":"none","vbr":4200},
                {"format_id":"136","protocol":"https","url":"https://cdn.example/136","ext":"mp4","height":720,"fps":30,"dynamic_range":"SDR","vcodec":"avc1.4d401f","acodec":"none","vbr":1500},
                {"format_id":"no-abr","protocol":"https","url":"https://cdn.example/na","ext":"webm","vcodec":null,"acodec":"opus","abr":null},
                {"format_id":"141","protocol":"https","url":"https://cdn.example/141","ext":"m4a","vcodec":"none","acodec":"mp4a.40.2","abr":256.0},
                {"format_id":"251","protocol":"https","url":"https://cdn.example/251","ext":"webm","vcodec":"none","acodec":"opus","abr":132.0},
                {"format_id":"140","protocol":"https","url":"https://cdn.example/140","ext":"m4a","vcodec":"none","acodec":"mp4a.40.2","abr":129.5},
                {"format_id":"250","protocol":"https","url":"https://cdn.example/250","ext":"webm","vcodec":"none","acodec":"opus","abr":69.0},
                {"format_id":"139","protocol":"https","url":"https://cdn.example/139","ext":"m4a","vcodec":"none","acodec":"mp4a.40.2","abr":49.0}
            ]
        })
    }

    fn pair_ids(info: &Value, task: &YtDlpTaskOptions) -> (String, String) {
        let (video, audio) = build_format_pair(info, task, None);
        let id = |fmt: Option<Value>| {
            fmt.and_then(|value| value.get("format_id").cloned())
                .and_then(|value| value.as_str().map(ToString::to_string))
                .unwrap_or_default()
        };
        (id(video), id(audio))
    }

    #[test]
    fn format_pair_picks_streams_for_preference() {
        let info = sample_info();
        let cases = vec![
            (
                YtDlpTaskOptions {
                    video_codec: "vp9".into(),
                    ..Default::default()
                },
                ("337", "141"),
            ),
            (
                YtDlpTaskOptions {
                    video_codec: "h264".into(),
                    ..Default::default()
                },
                ("401", "141"),
            ),
            (
                YtDlpTaskOptions {
                    max_video_height: 1080,
                    video_codec: "h264".into(),
                    max_audio_bitrate: 128,
                    ..Default::default()
                },
                ("299", "140"),
            ),
            (
                YtDlpTaskOptions {
                    max_video_height: 1440,
                    video_codec: "auto".into(),
                    ..Default::default()
                },
                ("399", "141"),
            ),
            (
                YtDlpTaskOptions {
                    max_audio_bitrate: 128,
                    video_codec: "auto".into(),
                    ..Default::default()
                },
                ("337", "251"),
            ),
            (
                YtDlpTaskOptions {
                    max_audio_bitrate: 64,
                    video_codec: "auto".into(),
                    ..Default::default()
                },
                ("337", "250"),
            ),
        ];
        for (task, expected) in cases {
            assert_eq!(
                pair_ids(&info, &task),
                (expected.0.into(), expected.1.into())
            );
        }
        // SDR-only 时 vp9 回落到 315；h264 落到 AV1 401（样本中 h264 仅在 1080）。
        let sdr_only = json!({
            "formats": info["formats"].as_array().unwrap().iter()
                .filter(|item| item["format_id"] != "337").cloned().collect::<Vec<_>>()
        });
        let mut vp9 = YtDlpTaskOptions {
            video_codec: "vp9".into(),
            ..Default::default()
        };
        assert_eq!(pair_ids(&sdr_only, &vp9).0, "315");
        vp9.video_codec = "h264".into();
        assert_eq!(pair_ids(&sdr_only, &vp9).0, "401");
    }

    #[test]
    fn format_pair_falls_back_above_height_cap_and_ignores_missing_metrics() {
        let high_only = json!({"formats":[
            {"format_id":"bad","protocol":"https","url":"https://cdn.example/bad","ext":"mp4","height":null,"vcodec":"avc1","acodec":"none"},
            {"format_id":"401","protocol":"https","url":"https://cdn.example/401","ext":"mp4","height":2160,"fps":60,"vcodec":"av01","acodec":"none","vbr":12000},
            {"format_id":"400","protocol":"https","url":"https://cdn.example/400","ext":"mp4","height":1440,"fps":60,"vcodec":"av01","acodec":"none","vbr":6400},
            {"format_id":"bad-a","protocol":"https","url":"https://cdn.example/ba","ext":"webm","vcodec":"none","acodec":"opus","abr":null},
            {"format_id":"251","protocol":"https","url":"https://cdn.example/251","ext":"webm","vcodec":"none","acodec":"opus","abr":128.0}
        ]});
        let task = YtDlpTaskOptions {
            max_video_height: 1080,
            max_audio_bitrate: 64,
            ..Default::default()
        };
        let (video, audio) = build_format_pair(&high_only, &task, None);
        assert_eq!(video.unwrap()["format_id"], "400");
        assert_eq!(audio.unwrap()["format_id"], "251");
    }

    #[test]
    fn format_pair_audio_preference_and_combined_fallback() {
        let info = json!({"formats":[
            {"format_id":"774","protocol":"https","url":"https://cdn.example/774","ext":"webm","vcodec":"none","acodec":"opus","abr":256.0},
            {"format_id":"139","protocol":"https","url":"https://cdn.example/139","ext":"m4a","vcodec":"none","acodec":"mp4a.40.2","abr":48.0}
        ]});
        let task = YtDlpTaskOptions {
            video_codec: "h264".into(),
            is_video_enabled: false,
            ..Default::default()
        };
        assert_eq!(pair_ids(&info, &task).1, "774");

        let combined_only = json!({"formats":[
            {"format_id":"18","protocol":"https","url":"https://cdn.example/18","ext":"mp4","height":360,"vcodec":"avc1.42001E","acodec":"mp4a.40.2","abr":96,"tbr":450}
        ]});
        let audio_only = YtDlpTaskOptions {
            is_video_enabled: false,
            ..Default::default()
        };
        assert_eq!(pair_ids(&combined_only, &audio_only).1, "18");
        assert_eq!(
            to_codec_label(&combined_only["formats"][0]),
            "H.264, 450Kbps"
        );
    }

    #[test]
    fn format_pair_locks_selected_format_and_keeps_audio_codec_across_languages() {
        let info = sample_info();
        let mut task = YtDlpTaskOptions::default();
        task.set_video_format("315", Some(&info));
        task.set_audio_format("140", Some(&info));
        assert_eq!(pair_ids(&info, &task), ("315".into(), "140".into()));

        let other_video = json!({"formats":[
            {"format_id":"313","protocol":"https","url":"https://cdn.example/313","ext":"webm","height":2160,"fps":30,"vcodec":"vp9","acodec":"none","vbr":14000},
            {"format_id":"401","protocol":"https","url":"https://cdn.example/401","ext":"mp4","height":2160,"fps":60,"vcodec":"av01","acodec":"none","vbr":12000}
        ]});
        let (fallback, _) = build_format_pair(&other_video, &task, None);
        assert_eq!(fallback.unwrap()["format_id"], "313");

        let multi_lang = json!({"formats":[
            {"format_id":"140-0","protocol":"https","url":"https://cdn.example/140-0","ext":"m4a","vcodec":"none","acodec":"mp4a.40.2","abr":129.0,"language":"en","language_preference":10},
            {"format_id":"251-0","protocol":"https","url":"https://cdn.example/251-0","ext":"webm","vcodec":"none","acodec":"opus","abr":132.0,"language":"en","language_preference":10},
            {"format_id":"140-1","protocol":"https","url":"https://cdn.example/140-1","ext":"m4a","vcodec":"none","acodec":"mp4a.40.2","abr":129.0,"language":"ja","language_preference":0},
            {"format_id":"251-1","protocol":"https","url":"https://cdn.example/251-1","ext":"webm","vcodec":"none","acodec":"opus","abr":132.0,"language":"ja","language_preference":0}
        ]});
        let lang_task = YtDlpTaskOptions {
            audio_format_id: "140-0".into(),
            audio_languages: "ja".into(),
            is_video_enabled: false,
            ..Default::default()
        };
        assert_eq!(pair_ids(&multi_lang, &lang_task).1, "140-1");
    }

    #[test]
    fn tiers_exclude_invalid_and_align_with_matched_formats() {
        let info = sample_info();
        let task = YtDlpTaskOptions {
            max_video_height: 1080,
            video_codec: "h264".into(),
            max_audio_bitrate: 128,
            ..Default::default()
        };
        let (video, audio) = build_format_pair(&info, &task, None);
        let video_tiers = build_video_tiers(&info, &task);
        let audio_tiers = build_audio_tiers(&info, &task);
        let video_map: std::collections::HashMap<_, _> = video_tiers.iter().cloned().collect();
        let audio_map: std::collections::HashMap<_, _> = audio_tiers.iter().cloned().collect();
        let video_id = video.unwrap()["format_id"].as_str().unwrap().to_string();
        let audio_id = audio.unwrap()["format_id"].as_str().unwrap().to_string();
        assert!(video_map.contains_key(&video_id));
        assert!(audio_map.contains_key(&audio_id));
        assert!(!video_map.contains_key("96"));
        assert!(!video_map.contains_key("no-url"));
        assert!(video_map["337"].contains("HDR"));
        assert!(video_map["701"].contains("DV") && !video_map["701"].contains("HDR"));

        let dubbed = json!({"formats":[
            {"format_id":"140-en","protocol":"https","url":"https://cdn.example/en","ext":"m4a","vcodec":"none","acodec":"mp4a.40.2","abr":128.0,"language":"en","language_preference":10},
            {"format_id":"141-es","protocol":"https","url":"https://cdn.example/es","ext":"m4a","vcodec":"none","acodec":"mp4a.40.2","abr":256.0,"language":"es","language_preference":-1}
        ]});
        let fallback_task = YtDlpTaskOptions {
            audio_languages: "ja".into(),
            is_video_enabled: false,
            ..Default::default()
        };
        let labels: Vec<String> = build_audio_tiers(&dubbed, &fallback_task)
            .into_iter()
            .map(|(id, _)| id)
            .collect();
        assert_eq!(labels, vec!["140-en"]);

        let close_bucket = json!({"formats":[
            {"format_id":"251-hi","protocol":"https","url":"https://cdn.example/hi","ext":"webm","vcodec":"none","acodec":"opus","abr":145.0},
            {"format_id":"251-lo","protocol":"https","url":"https://cdn.example/lo","ext":"webm","vcodec":"none","acodec":"opus","abr":138.0}
        ]});
        let audio_task = YtDlpTaskOptions {
            max_audio_bitrate: 128,
            is_video_enabled: false,
            ..Default::default()
        };
        let (_, matched) = build_format_pair(&close_bucket, &audio_task, None);
        let matched_id = matched.unwrap()["format_id"].as_str().unwrap().to_string();
        assert_eq!(matched_id, "251-lo");
        assert!(build_audio_tiers(&close_bucket, &audio_task)
            .iter()
            .any(|(id, _)| id == &matched_id));
    }

    #[test]
    fn subtitle_audio_language_choices_and_extract_errors() {
        let info = json!({
            "subtitles": {"en": [], "zh-CN": []},
            "automatic_captions": {"en": [], "ja": []},
            "formats": [
                {"format_id":"a","protocol":"https","url":"https://cdn.example/a","vcodec":"none","acodec":"mp4a.40.2","language":"en","language_preference":10,"format_note":"English original, terrible"},
                {"format_id":"b","protocol":"https","url":"https://cdn.example/b","vcodec":"none","acodec":"mp4a.40.2","language":"ja","language_preference":2,"format_note":""},
                {"format_id":"c","protocol":"https","url":"https://cdn.example/c","vcodec":"none","acodec":"mp4a.40.2","language":"fr","language_preference":5,"format_note":"French"}
            ]
        });
        let (choices, auto) = build_subtitle_choices(&info, "自动生成");
        assert_eq!(
            choices,
            vec![
                ("en".to_string(), "en".to_string()),
                ("zh-CN".to_string(), "zh-CN".to_string()),
                ("ja".to_string(), "ja (自动生成)".to_string()),
            ]
        );
        assert_eq!(auto, vec!["ja"]);
        let languages = build_audio_language_choices(&info);
        assert_eq!(
            languages,
            vec![
                ("en".to_string(), "English original".to_string()),
                ("fr".to_string(), "French".to_string()),
                ("ja".to_string(), "ja".to_string()),
            ]
        );
        assert_eq!(
            extract_error_message("ERROR: Video unavailable", &[]),
            "视频不可用，可能已被删除或设为私密（ERROR: Video unavailable）"
        );
        assert_eq!(
            extract_error_message(
                "requested format is not available",
                &["ERROR: no supported JavaScript runtime".to_string()]
            ),
            "QuickJS 运行环境异常，请在设置中重新安装 yt-dlp（requested format is not available）"
        );
        assert_eq!(extract_error_message("boom", &[]), "视频信息提取失败：boom");
    }
}
