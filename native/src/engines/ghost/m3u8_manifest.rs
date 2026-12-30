//! 逐行移植自 Ghost Downloader 3 `features/m3u8_pack/manifest.py`
//! （GPL-3.0，按 AGPL-3.0-or-later 兼容方式移植，保留上游版权）。
//!
//! 覆盖 HLS 主/媒体清单、DASH MPD（含命名空间/多 Period/DRM）、Microsoft
//! Smooth Streaming 清单解析，以及上游的视频/音频/字幕候选排序、标签格式化与
//! N_m3u8DL-RE 选择器生成。XML 解析为轻量本地 DOM（等价 ElementTree 的
//! localName 语义），不引入额外依赖。

use std::collections::{BTreeSet, HashMap, HashSet};

use once_cell::sync::Lazy;
use regex::Regex;
use url::Url;

use super::task::TaskError;

#[derive(Clone, Debug, PartialEq, Eq, Default)]
pub struct MediaTrack {
    pub selector: String,
    pub label: String,
    pub bandwidth: i64,
}

#[derive(Clone, Debug, PartialEq, Eq, Default)]
pub struct SubtitleTrack {
    pub language: String,
    pub name: String,
    pub selector: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Default)]
pub struct DrmInfo {
    pub systems: Vec<String>,
    pub kids: Vec<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Default)]
pub struct Manifest {
    pub is_live: bool,
    pub duration: i64,
    pub videos: Vec<MediaTrack>,
    pub audios: Vec<MediaTrack>,
    pub subtitles: Vec<SubtitleTrack>,
    pub drm: DrmInfo,
    pub variant_uri: String,
}

#[derive(Clone, Debug, PartialEq, Default)]
pub struct VideoCandidate {
    pub width: i64,
    pub height: i64,
    pub bandwidth: i64,
    pub frame_rate: Option<f64>,
    pub codecs: String,
    pub selector_codecs: String,
    pub raw_range: String,
    pub display_range: String,
    pub rep_id: String,
    pub period_id: String,
    pub period_index: usize,
    pub has_selector_res: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, Default)]
pub struct AudioCandidate {
    pub group_id: String,
    pub rep_id: String,
    pub language: String,
    pub selector_language: String,
    pub name: String,
    pub codecs: String,
    pub channels: String,
    pub bandwidth: i64,
    pub role: String,
    pub period_id: String,
    pub period_index: usize,
    pub is_default: bool,
    pub is_auto_select: bool,
}

const ISO_UNIT_SECONDS: &[(&str, f64)] = &[
    ("years", 365.0 * 86400.0),
    ("months", 30.0 * 86400.0),
    ("weeks", 7.0 * 86400.0),
    ("days", 86400.0),
    ("hours", 3600.0),
    ("minutes", 60.0),
    ("seconds", 1.0),
];
const ZERO_KID: &str = "00000000000000000000000000000000";
const AUDIO_CODEC_PREFIXES: &[&str] = &[
    "mp4a", "ec-3", "ec+3", "eac3", "ac-3", "ac3", "opus", "flac", "vorbis", "alac", "dts",
];
const VIDEO_CODECS: &[(&[&str], &str)] = &[
    (&["dvh1", "dvhe", "dav1"], "Dolby Vision"),
    (&["avc1", "avc3", "h264"], "H.264"),
    (&["hvc1", "hev1", "hevc", "h265"], "HEVC"),
    (&["av01", "av1"], "AV1"),
    (&["vp09", "vp9"], "VP9"),
    (&["vp08", "vp8"], "VP8"),
    (&["wvc1", "vc-1"], "VC-1"),
    (&["mp4v"], "MPEG-4"),
];
const AUDIO_CODECS: &[(&[&str], &str)] = &[
    (&["mp4a.40.34"], "MP3"),
    (&["mp4a", "aacl", "aach", "aacp", "aac"], "AAC"),
    (&["ec-3", "ec+3", "eac3", "dec3"], "E-AC-3"),
    (&["ac-3", "ac3", "dac3"], "AC-3"),
    (&["opus"], "Opus"),
    (&["flac"], "FLAC"),
    (&["alac"], "ALAC"),
    (&["vorbis"], "Vorbis"),
    (&["dts"], "DTS"),
];
const CHANNEL_LABELS: &[(&str, &str)] = &[("1", "1.0"), ("2", "2.0"), ("6", "5.1"), ("8", "7.1")];
const RANGE_LABELS: &[(&str, &str)] = &[
    ("PQ", "HDR"),
    ("HDR", "HDR"),
    ("HDR10", "HDR"),
    ("HLG", "HLG"),
];
const SMOOTH_AUDIO_TAGS: &[(&str, &str)] = &[("255", "AAC"), ("8192", "AC-3")];
const DASH_ROLE_PRIORITY: &[&str] = &["main", "alternate", "dub", "commentary", "description"];
const DASH_SUBTITLE_ROLE_PRIORITY: &[&str] = &[
    "subtitle",
    "forced-subtitle",
    "caption",
    "main",
    "alternate",
    "dub",
    "commentary",
    "description",
];
const HLS_AUDIO_FIELDS: &[(&str, &str)] = &[
    ("id", "groupId"),
    ("lang", "language"),
    ("name", "name"),
    ("channel", "channels"),
];
const SMOOTH_AUDIO_FIELDS: &[(&str, &str)] = &[
    ("id", "groupId"),
    ("lang", "selectorLanguage"),
    ("channel", "channels"),
];

static HLS_ATTR_RE: Lazy<Regex> =
    Lazy::new(|| Regex::new(r#"([A-Z0-9-]+)=("[^"\r\n]*"|[^",\r\n]+)"#).unwrap());
static RESOLUTION_RE: Lazy<Regex> = Lazy::new(|| Regex::new(r"^(\d+)[xX](\d+)$").unwrap());
static ISO_DURATION_RE: Lazy<Regex> = Lazy::new(|| {
    Regex::new(
        r"(?i)^P(?:(\d+(?:\.\d+)?)Y)?(?:(\d+(?:\.\d+)?)M)?(?:(\d+(?:\.\d+)?)W)?(?:(\d+(?:\.\d+)?)D)?(?:T(?:(\d+(?:\.\d+)?)H)?(?:(\d+(?:\.\d+)?)M)?(?:(\d+(?:\.\d+)?)S)?)?$",
    )
    .unwrap()
});
static AV1_10BIT_RE: Lazy<Regex> =
    Lazy::new(|| Regex::new(r"(?i)\bav01\.\d+\.\d+[mh]?\.10\b").unwrap());

fn invalid_manifest() -> TaskError {
    TaskError::new("不是流媒体清单")
}

fn drm_system_from_uri(value: &str) -> String {
    let mut normalized = value.trim().to_ascii_lowercase();
    if let Some((_, rest)) = normalized.split_once("urn:uuid:") {
        normalized = rest.to_string();
    }
    let key = normalized
        .trim_matches(|c| c == '{' || c == '}')
        .replace('-', "");
    match key.as_str() {
        "edef8ba979d64acea3c827dcd51d21ed" => "Widevine".to_string(),
        "9a04f07998404286ab92e65be0885f95" => "PlayReady".to_string(),
        "94ce86fb07ff4f43adb893d2fa968ca2" => "FairPlay".to_string(),
        "e2719d58a985b3c9781ab030af78d30e" => "ClearKey".to_string(),
        _ => String::new(),
    }
}

fn normalize_kid(raw: &str) -> String {
    let mut cleaned = raw.trim().to_ascii_lowercase();
    if let Some(rest) = cleaned.strip_prefix("0x") {
        cleaned = rest.to_string();
    }
    cleaned = cleaned.replace('-', "");
    if cleaned.len() == 32
        && cleaned != ZERO_KID
        && cleaned
            .chars()
            .all(|ch| ch.is_ascii_digit() || ('a'..='f').contains(&ch))
    {
        cleaned
    } else {
        String::new()
    }
}

fn add_unique(items: &mut Vec<String>, value: &str) {
    if !value.is_empty() && !items.iter().any(|item| item == value) {
        items.push(value.to_string());
    }
}

fn py_round(x: f64) -> i64 {
    if !x.is_finite() {
        return 0;
    }
    let floor = x.floor();
    let diff = x - floor;
    if (diff - 0.5).abs() < 1e-9 {
        let base = floor as i64;
        if base % 2 == 0 {
            base
        } else {
            base + 1
        }
    } else if diff > 0.5 {
        floor as i64 + 1
    } else {
        floor as i64
    }
}

/// Python `re.escape`（3.7+ 特殊字符集合）再按上游把 `:` 转义为 `\:`。
fn escape_selector(value: &str) -> String {
    let special = "()[]{}?*+-|^$\\.&~# \t\n\r\x0b\x0c:";
    let mut out = String::new();
    for ch in value.chars() {
        if special.contains(ch) {
            out.push('\\');
        }
        out.push(ch);
    }
    out
}

pub fn eq_selector(key: &str, value: &str) -> String {
    format!("{key}=\"^{}$\"", escape_selector(value))
}

pub fn bw_selector(bandwidth: i64) -> String {
    let lo = bandwidth / 1000;
    let hi = (bandwidth + 999) / 1000;
    format!("bwMin={lo}:bwMax={hi}")
}

fn parse_int(raw: Option<&str>, default: i64) -> i64 {
    match raw {
        Some(value) if !value.is_empty() => value.trim().parse::<i64>().unwrap_or(default),
        _ => default,
    }
}

fn parse_float(raw: Option<&str>) -> Option<f64> {
    let value = raw?;
    if value.is_empty() {
        return None;
    }
    let parsed = value.trim().parse::<f64>().ok()?;
    if parsed > 0.0 {
        Some(parsed)
    } else {
        None
    }
}

fn parse_frame_rate(raw: Option<&str>) -> Option<f64> {
    let value = raw?;
    if value.is_empty() {
        return None;
    }
    let text = value.trim();
    if let Some((num_text, den_text)) = text.split_once('/') {
        let num = parse_float(Some(num_text));
        let den = parse_float(Some(den_text));
        return match (num, den) {
            (Some(num), Some(den)) => Some(num / den),
            _ => None,
        };
    }
    parse_float(Some(text))
}

fn parse_iso_duration(raw: Option<&str>) -> f64 {
    let Some(raw) = raw else {
        return 0.0;
    };
    let Some(caps) = ISO_DURATION_RE.captures(raw.trim()) else {
        return 0.0;
    };
    let mut total = 0.0;
    let mut any = false;
    for (index, (_, unit_seconds)) in ISO_UNIT_SECONDS.iter().enumerate() {
        if let Some(value) = caps.get(index + 1) {
            if let Ok(parsed) = value.as_str().parse::<f64>() {
                total += parsed * unit_seconds;
                any = true;
            }
        }
    }
    if any {
        total
    } else {
        0.0
    }
}

fn pick_video_codec_token(codecs: &str) -> String {
    let parts: Vec<&str> = codecs
        .split(',')
        .map(|part| part.trim())
        .filter(|part| !part.is_empty())
        .collect();
    for part in &parts {
        let lower = part.to_ascii_lowercase();
        if !AUDIO_CODEC_PREFIXES
            .iter()
            .any(|prefix| lower.starts_with(prefix))
        {
            return (*part).to_string();
        }
    }
    parts.first().copied().unwrap_or("").to_string()
}

fn infer_video_range(codecs: &str) -> String {
    let lowered = codecs.to_ascii_lowercase();
    if lowered.contains("dvh1") || lowered.contains("dvhe") {
        return "DV".to_string();
    }
    if AV1_10BIT_RE.is_match(&lowered) || lowered.contains("vp9.2") || lowered.contains("vp09.02") {
        return "HDR10".to_string();
    }
    String::new()
}

fn format_fps(fps: Option<f64>) -> String {
    let Some(fps) = fps else {
        return String::new();
    };
    if fps <= 0.0 {
        return String::new();
    }
    let rounded = fps.round();
    if (fps - rounded).abs() < 0.01 {
        return format!("{}fps", rounded as i64);
    }
    let mut text = format!("{:.3}", fps);
    while text.ends_with('0') {
        text.pop();
    }
    if text.ends_with('.') {
        text.pop();
    }
    format!("{text}fps")
}

fn format_video_codec(codecs: &str) -> String {
    let token = pick_video_codec_token(codecs);
    if token.is_empty() {
        return String::new();
    }
    let lowered = token.to_ascii_lowercase();
    for (prefixes, label) in VIDEO_CODECS {
        if prefixes.iter().any(|prefix| lowered.starts_with(prefix)) {
            return (*label).to_string();
        }
    }
    token.split('.').next().unwrap_or(&token).to_string()
}

fn format_audio_codec(codecs: &str) -> String {
    let parts: Vec<&str> = codecs
        .split(',')
        .map(|part| part.trim())
        .filter(|part| !part.is_empty())
        .collect();
    if parts.is_empty() {
        return String::new();
    }
    let token = parts
        .iter()
        .copied()
        .find(|part| {
            let lower = part.to_ascii_lowercase();
            AUDIO_CODEC_PREFIXES
                .iter()
                .any(|prefix| lower.starts_with(prefix))
        })
        .unwrap_or(parts[0]);
    let lowered = token.to_ascii_lowercase();
    if lowered == "mp3" {
        return "MP3".to_string();
    }
    for (prefixes, label) in AUDIO_CODECS {
        if prefixes.iter().any(|prefix| lowered.starts_with(prefix)) {
            return (*label).to_string();
        }
    }
    token.split('.').next().unwrap_or(token).to_string()
}

fn format_channels(channels: &str) -> String {
    let text = channels.trim();
    if text.is_empty() {
        return String::new();
    }
    let upper = text.to_ascii_uppercase();
    if upper.contains("/JOC") {
        return "Atmos".to_string();
    }
    let head = upper.split('/').next().unwrap_or("");
    if let Some((_, label)) = CHANNEL_LABELS.iter().find(|(key, _)| *key == head) {
        return (*label).to_string();
    }
    if let Ok(count) = head.parse::<i64>() {
        if count > 0 {
            return format!("{head}ch");
        }
    }
    text.to_string()
}

fn channel_sort_key(channels: &str) -> (i32, i64) {
    let text = channels.trim().to_ascii_uppercase();
    let head = text.split('/').next().unwrap_or("");
    (
        if text.contains("/JOC") { 1 } else { 0 },
        head.parse::<i64>().unwrap_or(0),
    )
}

fn format_bitrate(bandwidth: i64) -> String {
    if bandwidth <= 0 {
        return String::new();
    }
    if bandwidth >= 1_000_000 {
        return format!("{:.1} Mbps", bandwidth as f64 / 1_000_000.0);
    }
    if bandwidth >= 1_000 {
        return format!("{} kbps", py_round(bandwidth as f64 / 1_000.0));
    }
    format!("{bandwidth} bps")
}

fn format_video_label(candidate: &VideoCandidate, is_multi_period: bool) -> String {
    let codec_text = format_video_codec(&candidate.codecs);
    let range_upper = candidate.display_range.to_ascii_uppercase();
    let range_text = if range_upper == "DV" {
        if codec_text == "Dolby Vision" {
            ""
        } else {
            "DV"
        }
    } else {
        RANGE_LABELS
            .iter()
            .find(|(key, _)| *key == range_upper)
            .map(|(_, label)| *label)
            .unwrap_or("")
    };
    let period = if is_multi_period && !candidate.period_id.is_empty() {
        format!("Period {}", candidate.period_id)
    } else {
        String::new()
    };
    [
        format!("{}×{}", candidate.width, candidate.height),
        format_fps(candidate.frame_rate),
        range_text.to_string(),
        codec_text,
        format_bitrate(candidate.bandwidth),
        period,
    ]
    .into_iter()
    .filter(|part| !part.is_empty())
    .collect::<Vec<_>>()
    .join(" · ")
}

fn contains_word(haystack: &str, needle: &str) -> bool {
    if needle.is_empty() {
        return false;
    }
    let is_word = |ch: char| ch.is_alphanumeric() || ch == '_';
    for (index, found) in haystack.match_indices(needle) {
        let before_ok = haystack[..index]
            .chars()
            .next_back()
            .map(|ch| !is_word(ch))
            .unwrap_or(true);
        let after_ok = haystack[index + found.len()..]
            .chars()
            .next()
            .map(|ch| !is_word(ch))
            .unwrap_or(true);
        if before_ok && after_ok {
            return true;
        }
    }
    false
}

fn format_audio_label(candidate: &AudioCandidate, is_multi_period: bool) -> String {
    let title = if !candidate.name.is_empty() && !candidate.language.is_empty() {
        let name_lower = candidate.name.to_ascii_lowercase();
        let lang_lower = candidate.language.to_ascii_lowercase();
        let has_lang =
            name_lower.starts_with(&lang_lower) || contains_word(&name_lower, &lang_lower);
        if has_lang {
            candidate.name.clone()
        } else {
            format!("{} ({})", candidate.name, candidate.language)
        }
    } else if !candidate.name.is_empty() {
        candidate.name.clone()
    } else if !candidate.language.is_empty() {
        candidate.language.clone()
    } else if !candidate.group_id.is_empty() {
        candidate.group_id.clone()
    } else {
        candidate.rep_id.clone()
    };

    let mut role = String::new();
    if !candidate.role.is_empty()
        && !candidate.role.eq_ignore_ascii_case("main")
        && !title
            .to_ascii_lowercase()
            .contains(&candidate.role.to_ascii_lowercase())
    {
        role = candidate.role.clone();
    }
    let period = if is_multi_period && !candidate.period_id.is_empty() {
        format!("Period {}", candidate.period_id)
    } else {
        String::new()
    };
    let joined = [
        title,
        role,
        format_audio_codec(&candidate.codecs),
        format_channels(&candidate.channels),
        format_bitrate(candidate.bandwidth),
        period,
    ]
    .into_iter()
    .filter(|part| !part.is_empty())
    .collect::<Vec<_>>()
    .join(" · ");
    if joined.is_empty() {
        "Audio".to_string()
    } else {
        joined
    }
}

fn parse_hls_attrs(raw: &str) -> HashMap<String, String> {
    let mut attrs = HashMap::new();
    for caps in HLS_ATTR_RE.captures_iter(raw) {
        let key = caps.get(1).map(|m| m.as_str()).unwrap_or("").to_string();
        let value = caps
            .get(2)
            .map(|m| m.as_str().trim_matches('"').to_string())
            .unwrap_or_default();
        attrs.insert(key, value);
    }
    attrs
}

fn collect_hls_drm(
    attrs: &HashMap<String, String>,
    systems: &mut Vec<String>,
    kids: &mut Vec<String>,
) {
    let method = attrs
        .get("METHOD")
        .map(|value| value.trim().to_ascii_uppercase())
        .unwrap_or_default();
    if method.is_empty() || method == "NONE" || method == "AES-128" {
        return;
    }
    let key_format = attrs
        .get("KEYFORMAT")
        .map(|value| value.trim().to_string())
        .unwrap_or_default();
    let key_format_lower = key_format.to_ascii_lowercase();
    let key_uri_lower = attrs
        .get("URI")
        .map(|value| value.trim().to_ascii_lowercase())
        .unwrap_or_default();
    let mut system = drm_system_from_uri(&key_format);
    if system.is_empty() {
        if key_uri_lower.starts_with("skd://")
            || key_format_lower.contains("com.apple.streamingkeydelivery")
        {
            system = "FairPlay".to_string();
        } else if key_format_lower.contains("com.microsoft.playready") {
            system = "PlayReady".to_string();
        } else if method.starts_with("SAMPLE-AES") {
            system = method.clone();
        }
    }
    add_unique(systems, &system);
    let kid = normalize_kid(attrs.get("KEYID").map(String::as_str).unwrap_or(""));
    add_unique(kids, &kid);
}

fn video_attr<'a>(candidate: &'a VideoCandidate, attr: &str) -> &'a str {
    match attr {
        "codecs" => &candidate.selector_codecs,
        "range" => &candidate.raw_range,
        "id" => &candidate.rep_id,
        _ => "",
    }
}

fn audio_attr<'a>(candidate: &'a AudioCandidate, attr: &str) -> &'a str {
    match attr {
        "groupId" => &candidate.group_id,
        "language" => &candidate.language,
        "selectorLanguage" => &candidate.selector_language,
        "name" => &candidate.name,
        "channels" => &candidate.channels,
        "id" => &candidate.rep_id,
        "role" => &candidate.role,
        _ => "",
    }
}

fn distinct_video_attr(remaining: &[&VideoCandidate], attr: &str) -> usize {
    let mut values = HashSet::new();
    for candidate in remaining {
        values.insert(video_attr(candidate, attr).to_string());
    }
    values.len()
}

fn distinct_audio_attr(remaining: &[&AudioCandidate], attr: &str) -> usize {
    let mut values = HashSet::new();
    for candidate in remaining {
        values.insert(audio_attr(candidate, attr).to_string());
    }
    values.len()
}

/// 上游 4.7.3 `BW_SELECTOR_RE`：去掉 `bwMin=N:bwMax=M` 带宽区间选择器。
fn strip_bw_range_selector(selector: &str) -> String {
    let parts: Vec<&str> = selector.split(':').collect();
    let mut kept: Vec<&str> = Vec::with_capacity(parts.len());
    let mut index = 0usize;
    while index < parts.len() {
        let is_range = index + 1 < parts.len()
            && parts[index]
                .strip_prefix("bwMin=")
                .map(|digits| !digits.is_empty() && digits.bytes().all(|b| b.is_ascii_digit()))
                .unwrap_or(false)
            && parts[index + 1]
                .strip_prefix("bwMax=")
                .map(|digits| !digits.is_empty() && digits.bytes().all(|b| b.is_ascii_digit()))
                .unwrap_or(false);
        if is_range {
            index += 2;
            continue;
        }
        kept.push(parts[index]);
        index += 1;
    }
    kept.join(":")
}

/// 上游 `toUniqueTracks`：按 selector 去重并保持顺序；空 selector 按需丢弃。
fn to_unique_tracks(tracks: Vec<MediaTrack>, should_drop_empty: bool) -> Vec<MediaTrack> {
    let mut seen: HashSet<String> = HashSet::new();
    let mut result = Vec::with_capacity(tracks.len());
    for track in tracks {
        if track.selector.is_empty() {
            if !should_drop_empty {
                result.push(track);
            }
            continue;
        }
        if !seen.insert(track.selector.clone()) {
            continue;
        }
        result.push(track);
    }
    result
}

/// 上游 `toLiveTracks`：直播清单移除带宽区间选择器后去重、去空。
fn to_live_tracks(tracks: &[MediaTrack]) -> Vec<MediaTrack> {
    let cleaned: Vec<MediaTrack> = tracks
        .iter()
        .cloned()
        .map(|mut track| {
            track.selector = strip_bw_range_selector(&track.selector);
            track
        })
        .collect();
    to_unique_tracks(cleaned, true)
}

fn build_res_video_tracks(
    candidates: &[VideoCandidate],
    disambiguate_fields: &[(&str, &str)],
    is_live: bool,
) -> Vec<MediaTrack> {
    let mut ordered: Vec<&VideoCandidate> = candidates.iter().collect();
    ordered.sort_by(|a, b| {
        let ka = (a.height, a.width, a.bandwidth, a.frame_rate.unwrap_or(0.0));
        let kb = (b.height, b.width, b.bandwidth, b.frame_rate.unwrap_or(0.0));
        let cmp_float = kb.3.partial_cmp(&ka.3).unwrap_or(std::cmp::Ordering::Equal);
        kb.0.cmp(&ka.0)
            .then_with(|| kb.1.cmp(&ka.1))
            .then_with(|| kb.2.cmp(&ka.2))
            .then(cmp_float)
    });

    let mut by_res: HashMap<(i64, i64), Vec<&VideoCandidate>> = HashMap::new();
    for candidate in &ordered {
        if candidate.has_selector_res {
            by_res
                .entry((candidate.width, candidate.height))
                .or_default()
                .push(candidate);
        }
    }

    let mut tracks = Vec::new();
    for candidate in &ordered {
        let mut remaining: Vec<&VideoCandidate> = if candidate.has_selector_res {
            by_res
                .get(&(candidate.width, candidate.height))
                .cloned()
                .unwrap_or_default()
        } else {
            ordered.clone()
        };
        let mut parts: Vec<String> = if candidate.has_selector_res {
            vec![format!(
                "res=\"^{}x{}$\"",
                candidate.width, candidate.height
            )]
        } else {
            Vec::new()
        };
        if remaining.len() > 1 {
            for (key, attr) in disambiguate_fields {
                let value = video_attr(candidate, attr);
                if remaining.len() > 1
                    && !value.is_empty()
                    && distinct_video_attr(&remaining, attr) > 1
                {
                    parts.push(eq_selector(key, value));
                    remaining = remaining
                        .into_iter()
                        .filter(|item| video_attr(item, attr) == value)
                        .collect();
                }
            }
            let distinct_bandwidths: HashSet<i64> =
                remaining.iter().map(|item| item.bandwidth).collect();
            if !is_live
                && remaining.len() > 1
                && candidate.bandwidth > 0
                && distinct_bandwidths.len() > 1
            {
                parts.push(bw_selector(candidate.bandwidth));
            }
        }
        if parts.is_empty() {
            if !is_live && candidate.bandwidth > 0 {
                parts.push(bw_selector(candidate.bandwidth));
            } else if !candidate.rep_id.is_empty() {
                parts.push(eq_selector("id", &candidate.rep_id));
            }
        }
        tracks.push(MediaTrack {
            selector: parts.join(":"),
            label: format_video_label(candidate, false),
            bandwidth: candidate.bandwidth,
        });
    }
    to_unique_tracks(tracks, is_live)
}

fn pick_audio_selector(
    candidate: &AudioCandidate,
    ordered: &[&AudioCandidate],
    fields: &[(&str, &str)],
    allow_bandwidth: bool,
) -> String {
    let mut parts: Vec<String> = Vec::new();
    let mut remaining: Vec<&AudioCandidate> = ordered.to_vec();
    for (key, attr) in fields {
        let value = audio_attr(candidate, attr);
        if value.is_empty() {
            continue;
        }
        let matching: Vec<&AudioCandidate> = remaining
            .iter()
            .copied()
            .filter(|item| audio_attr(item, attr) == value)
            .collect();
        if matching.len() < remaining.len() {
            parts.push(eq_selector(key, value));
            remaining = matching;
            if remaining.len() == 1 {
                break;
            }
        }
    }
    let distinct_bandwidths: HashSet<i64> = remaining.iter().map(|item| item.bandwidth).collect();
    if remaining.len() > 1
        && allow_bandwidth
        && candidate.bandwidth > 0
        && distinct_bandwidths.len() > 1
    {
        parts.push(bw_selector(candidate.bandwidth));
    }
    if parts.is_empty() {
        let mut pushed = false;
        for (key, attr) in fields {
            let value = audio_attr(candidate, attr);
            if !value.is_empty() {
                parts.push(eq_selector(key, value));
                pushed = true;
                break;
            }
        }
        if !pushed && allow_bandwidth && candidate.bandwidth > 0 {
            parts.push(bw_selector(candidate.bandwidth));
        }
    }
    parts.join(":")
}

fn build_hls_audio_tracks(candidates: &[AudioCandidate]) -> Vec<MediaTrack> {
    let mut ordered: Vec<&AudioCandidate> = candidates.iter().collect();
    ordered.sort_by(|a, b| {
        let ka = (
            a.is_default,
            a.is_auto_select,
            channel_sort_key(&a.channels),
        );
        let kb = (
            b.is_default,
            b.is_auto_select,
            channel_sort_key(&b.channels),
        );
        kb.0.cmp(&ka.0)
            .then_with(|| kb.1.cmp(&ka.1))
            .then_with(|| kb.2 .0.cmp(&ka.2 .0))
            .then_with(|| kb.2 .1.cmp(&ka.2 .1))
    });
    let labels: Vec<String> = ordered
        .iter()
        .map(|candidate| format_audio_label(candidate, false))
        .collect();
    let mut label_counts: HashMap<String, usize> = HashMap::new();
    for label in &labels {
        *label_counts.entry(label.clone()).or_insert(0) += 1;
    }
    let mut tracks = Vec::new();
    for (candidate, original_label) in ordered.iter().zip(labels.iter()) {
        let mut label = original_label.clone();
        if *label_counts.get(&label).unwrap_or(&0) > 1
            && !candidate.group_id.is_empty()
            && !label.contains(&candidate.group_id)
        {
            label = format!("{label} · {}", candidate.group_id);
        }
        tracks.push(MediaTrack {
            selector: pick_audio_selector(candidate, &ordered, HLS_AUDIO_FIELDS, false),
            label,
            bandwidth: candidate.bandwidth,
        });
    }
    to_unique_tracks(tracks, false)
}

pub fn is_hls_text(text: &str) -> bool {
    let mut chars = text.chars();
    let prefix: String = chars.by_ref().take(7).collect();
    if prefix.to_ascii_uppercase() != "#EXTM3U" {
        return false;
    }
    match chars.next() {
        None => true,
        Some(ch) => matches!(ch, '\r' | '\n' | ' ' | '\t'),
    }
}

pub fn parse_manifest(body: &str, uri: &str) -> Result<Manifest, TaskError> {
    let text =
        body.trim_start_matches(|ch: char| matches!(ch, '\u{feff}' | ' ' | '\t' | '\r' | '\n'));
    if is_hls_text(text) {
        return Ok(parse_hls(text, uri));
    }
    if text.starts_with('<') {
        let root = parse_xml_document(text).map_err(|_| invalid_manifest())?;
        return match root.local_name().as_str() {
            "mpd" => parse_dash_root(&root),
            "smoothstreamingmedia" => parse_smooth_root(&root),
            _ => Err(invalid_manifest()),
        };
    }
    Err(invalid_manifest())
}

pub fn update_manifest(manifest: &Manifest, media_body: &str) -> Result<Manifest, TaskError> {
    let text = media_body
        .trim_start_matches(|ch: char| matches!(ch, '\u{feff}' | ' ' | '\t' | '\r' | '\n'));
    if !is_hls_text(text) {
        return Err(invalid_manifest());
    }
    let media = parse_hls(text, "");
    let mut systems = manifest.drm.systems.clone();
    for system in &media.drm.systems {
        add_unique(&mut systems, system);
    }
    let mut kids = manifest.drm.kids.clone();
    for kid in &media.drm.kids {
        add_unique(&mut kids, kid);
    }
    Ok(Manifest {
        is_live: media.is_live,
        duration: if media.is_live { 0 } else { media.duration },
        videos: if media.is_live {
            to_live_tracks(&manifest.videos)
        } else {
            manifest.videos.clone()
        },
        audios: if media.is_live {
            to_live_tracks(&manifest.audios)
        } else {
            manifest.audios.clone()
        },
        subtitles: manifest.subtitles.clone(),
        drm: DrmInfo { systems, kids },
        variant_uri: manifest.variant_uri.clone(),
    })
}

fn parse_hls(body: &str, uri: &str) -> Manifest {
    let mut has_endlist = false;
    let mut playlist_type = String::new();
    let mut duration_sum = 0.0f64;
    let mut first_variant_uri = String::new();
    let mut pending_stream_inf: Option<HashMap<String, String>> = None;
    let mut should_skip_next_uri = false;

    let mut videos: Vec<VideoCandidate> = Vec::new();
    let mut audios: Vec<AudioCandidate> = Vec::new();
    let mut subtitles: Vec<SubtitleTrack> = Vec::new();
    let mut seen_sub_keys: HashSet<String> = HashSet::new();
    let mut drm_systems: Vec<String> = Vec::new();
    let mut drm_kids: Vec<String> = Vec::new();

    for raw_line in body.lines() {
        let line = raw_line.trim();
        if line.is_empty() {
            continue;
        }
        if line.starts_with('#') {
            if line == "#EXT-X-ENDLIST" || line.starts_with("#EXT-X-ENDLIST:") {
                has_endlist = true;
            } else if let Some(rest) = line.strip_prefix("#EXT-X-PLAYLIST-TYPE:") {
                playlist_type = rest.trim().to_ascii_uppercase();
            } else if let Some(rest) = line.strip_prefix("#EXTINF:") {
                let first = rest.split(',').next().unwrap_or("");
                if let Some(sec) = parse_float(Some(first)) {
                    duration_sum += sec;
                }
            } else if line.starts_with("#EXT-X-SESSION-KEY:") || line.starts_with("#EXT-X-KEY:") {
                if let Some((_, rest)) = line.split_once(':') {
                    let attrs = parse_hls_attrs(rest);
                    collect_hls_drm(&attrs, &mut drm_systems, &mut drm_kids);
                }
            } else if let Some(rest) = line.strip_prefix("#EXT-X-MEDIA:") {
                let attrs = parse_hls_attrs(rest);
                if attrs
                    .get("URI")
                    .map(|value| value.trim())
                    .unwrap_or("")
                    .is_empty()
                {
                    continue;
                }
                let media_type = attrs
                    .get("TYPE")
                    .map(|value| value.trim().to_ascii_uppercase())
                    .unwrap_or_default();
                if media_type == "AUDIO" {
                    audios.push(AudioCandidate {
                        group_id: attrs
                            .get("GROUP-ID")
                            .map(|value| value.trim().to_string())
                            .unwrap_or_default(),
                        language: attrs
                            .get("LANGUAGE")
                            .map(|value| value.trim().to_string())
                            .unwrap_or_default(),
                        name: attrs
                            .get("NAME")
                            .map(|value| value.trim().to_string())
                            .unwrap_or_default(),
                        channels: attrs
                            .get("CHANNELS")
                            .map(|value| value.trim().to_string())
                            .unwrap_or_default(),
                        is_default: attrs
                            .get("DEFAULT")
                            .map(|value| value.trim().eq_ignore_ascii_case("YES"))
                            .unwrap_or(false),
                        is_auto_select: attrs
                            .get("AUTOSELECT")
                            .map(|value| value.trim().eq_ignore_ascii_case("YES"))
                            .unwrap_or(false),
                        ..Default::default()
                    });
                } else if media_type == "SUBTITLES" {
                    let language = attrs
                        .get("LANGUAGE")
                        .map(|value| value.trim().to_string())
                        .unwrap_or_default();
                    let name = attrs
                        .get("NAME")
                        .map(|value| value.trim().to_string())
                        .unwrap_or_default();
                    let key = if !language.is_empty() {
                        language.clone()
                    } else {
                        name.clone()
                    };
                    if key.is_empty() || seen_sub_keys.contains(&key) {
                        continue;
                    }
                    seen_sub_keys.insert(key);
                    let selector = if !language.is_empty() {
                        eq_selector("lang", &language)
                    } else {
                        eq_selector("name", &name)
                    };
                    subtitles.push(SubtitleTrack {
                        language,
                        name,
                        selector,
                    });
                }
            } else if let Some(rest) = line.strip_prefix("#EXT-X-STREAM-INF:") {
                let attrs = parse_hls_attrs(rest);
                if attrs.keys().any(|key| key.starts_with("REQ-")) {
                    pending_stream_inf = None;
                    should_skip_next_uri = true;
                } else {
                    pending_stream_inf = Some(attrs);
                    should_skip_next_uri = false;
                }
            }
            continue;
        }

        if should_skip_next_uri {
            should_skip_next_uri = false;
            continue;
        }
        let Some(attrs) = pending_stream_inf.take() else {
            continue;
        };
        if first_variant_uri.is_empty() {
            first_variant_uri = line.to_string();
        }
        let resolution = attrs
            .get("RESOLUTION")
            .map(|value| value.trim())
            .unwrap_or("");
        let Some(caps) = RESOLUTION_RE.captures(resolution) else {
            continue;
        };
        let width = caps
            .get(1)
            .and_then(|m| m.as_str().parse::<i64>().ok())
            .unwrap_or(0);
        let height = caps
            .get(2)
            .and_then(|m| m.as_str().parse::<i64>().ok())
            .unwrap_or(0);
        if width <= 0 || height <= 0 {
            continue;
        }
        let average_bandwidth = parse_int(attrs.get("AVERAGE-BANDWIDTH").map(String::as_str), 0);
        let bandwidth = if average_bandwidth != 0 {
            average_bandwidth
        } else {
            parse_int(attrs.get("BANDWIDTH").map(String::as_str), 0)
        };
        let raw_codecs = attrs
            .get("CODECS")
            .map(|value| value.trim().to_string())
            .unwrap_or_default();
        let has_audio_group = attrs
            .get("AUDIO")
            .map(|value| !value.trim().is_empty())
            .unwrap_or(false);
        let selector_codecs = if has_audio_group && raw_codecs.contains(',') {
            raw_codecs
                .split(',')
                .next()
                .unwrap_or("")
                .trim()
                .to_string()
        } else {
            raw_codecs.clone()
        };
        let raw_range = attrs
            .get("VIDEO-RANGE")
            .map(|value| value.trim().to_string())
            .unwrap_or_default();
        let display_range = if !raw_range.is_empty() {
            raw_range.to_ascii_uppercase()
        } else {
            infer_video_range(&raw_codecs)
        };
        videos.push(VideoCandidate {
            width,
            height,
            bandwidth,
            frame_rate: parse_float(attrs.get("FRAME-RATE").map(String::as_str)),
            codecs: raw_codecs,
            selector_codecs,
            raw_range,
            display_range,
            has_selector_res: true,
            ..Default::default()
        });
    }

    let (is_live, duration, variant_uri) = if !first_variant_uri.is_empty() {
        let variant = if uri.is_empty() {
            first_variant_uri.clone()
        } else {
            match Url::parse(uri).and_then(|base| base.join(&first_variant_uri)) {
                Ok(joined) => joined.to_string(),
                Err(_) => first_variant_uri.clone(),
            }
        };
        (false, 0, variant)
    } else {
        let is_live = !(has_endlist || playlist_type == "VOD");
        let duration = if is_live { 0 } else { py_round(duration_sum) };
        (is_live, duration, String::new())
    };

    Manifest {
        is_live,
        duration,
        videos: build_res_video_tracks(
            &videos,
            &[("codecs", "codecs"), ("range", "range")],
            is_live,
        ),
        audios: build_hls_audio_tracks(&audios),
        subtitles,
        drm: DrmInfo {
            systems: drm_systems,
            kids: drm_kids,
        },
        variant_uri,
    }
}

// ---------------------------------------------------------------------------
// 轻量 XML DOM（等价 ElementTree 的标签/属性 localName 语义）
// ---------------------------------------------------------------------------

#[derive(Clone, Debug)]
struct XmlElement {
    name: String,
    attrs: Vec<(String, String)>,
    text: String,
    children: Vec<XmlElement>,
}

impl XmlElement {
    fn attr(&self, key: &str) -> Option<&str> {
        self.attrs
            .iter()
            .find(|(name, _)| name == key)
            .map(|(_, value)| value.as_str())
    }

    fn local_name(&self) -> String {
        local_name(&self.name)
    }
}

fn local_name(raw: &str) -> String {
    let without_brace = raw.rsplit_once('}').map(|(_, tail)| tail).unwrap_or(raw);
    let without_colon = without_brace
        .rsplit_once(':')
        .map(|(_, tail)| tail)
        .unwrap_or(without_brace);
    without_colon.to_ascii_lowercase()
}

fn decode_xml_entities(raw: &str) -> String {
    if !raw.contains('&') {
        return raw.to_string();
    }
    let mut out = String::new();
    let bytes = raw.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'&' {
            if let Some(semi) = raw[i..].find(';') {
                let entity = &raw[i + 1..i + semi];
                let decoded = match entity {
                    "amp" => Some('&'),
                    "lt" => Some('<'),
                    "gt" => Some('>'),
                    "quot" => Some('"'),
                    "apos" => Some('\''),
                    _ if entity.starts_with("#x") || entity.starts_with("#X") => {
                        u32::from_str_radix(&entity[2..], 16)
                            .ok()
                            .and_then(char::from_u32)
                    }
                    _ if entity.starts_with('#') => {
                        entity[1..].parse::<u32>().ok().and_then(char::from_u32)
                    }
                    _ => None,
                };
                if let Some(ch) = decoded {
                    out.push(ch);
                    i += semi + 1;
                    continue;
                }
            }
        }
        let ch = raw[i..].chars().next().unwrap();
        out.push(ch);
        i += ch.len_utf8();
    }
    out
}

struct XmlParser<'a> {
    source: &'a str,
    pos: usize,
}

impl<'a> XmlParser<'a> {
    fn new(source: &'a str) -> Self {
        Self { source, pos: 0 }
    }

    fn rest(&self) -> &'a str {
        &self.source[self.pos..]
    }

    fn skip_whitespace(&mut self) {
        while let Some(ch) = self.rest().chars().next() {
            if ch.is_whitespace() {
                self.pos += ch.len_utf8();
            } else {
                break;
            }
        }
    }

    fn skip_until(&mut self, marker: &str) -> Result<(), ()> {
        if let Some(index) = self.rest().find(marker) {
            self.pos += index + marker.len();
            Ok(())
        } else {
            Err(())
        }
    }

    fn skip_doctype(&mut self) -> Result<(), ()> {
        let mut depth = 0i32;
        let mut quote: Option<char> = None;
        let mut offset = 0usize;
        for ch in self.rest().chars() {
            offset += ch.len_utf8();
            if let Some(active) = quote {
                if ch == active {
                    quote = None;
                }
                continue;
            }
            match ch {
                '"' | '\'' => quote = Some(ch),
                '[' => depth += 1,
                ']' => depth -= 1,
                '>' if depth <= 0 => {
                    self.pos += offset;
                    return Ok(());
                }
                _ => {}
            }
        }
        Err(())
    }

    fn skip_misc(&mut self) -> Result<(), ()> {
        loop {
            self.skip_whitespace();
            let rest = self.rest();
            if rest.starts_with("<!--") {
                self.skip_until("-->")?;
            } else if rest.starts_with("<?") {
                self.skip_until("?>")?;
            } else if rest.starts_with("<!DOCTYPE") || rest.starts_with("<!doctype") {
                self.skip_doctype()?;
            } else {
                return Ok(());
            }
        }
    }

    fn parse_document(&mut self) -> Result<XmlElement, ()> {
        self.skip_misc()?;
        if !self.rest().starts_with('<') || self.rest().starts_with("</") {
            return Err(());
        }
        let root = self.parse_element()?;
        self.skip_misc()?;
        if self.pos != self.source.len() {
            return Err(());
        }
        Ok(root)
    }

    fn read_name(&mut self) -> Result<String, ()> {
        let start = self.pos;
        while let Some(ch) = self.rest().chars().next() {
            if ch.is_whitespace() || matches!(ch, '/' | '>' | '=' | '<') {
                break;
            }
            self.pos += ch.len_utf8();
        }
        if self.pos == start {
            Err(())
        } else {
            Ok(self.source[start..self.pos].to_string())
        }
    }

    fn parse_element(&mut self) -> Result<XmlElement, ()> {
        if !self.rest().starts_with('<') {
            return Err(());
        }
        self.pos += 1;
        let name = self.read_name()?;
        let mut attrs: Vec<(String, String)> = Vec::new();
        loop {
            self.skip_whitespace();
            if self.rest().starts_with("/>") {
                self.pos += 2;
                return Ok(XmlElement {
                    name,
                    attrs,
                    text: String::new(),
                    children: Vec::new(),
                });
            }
            if self.rest().starts_with('>') {
                self.pos += 1;
                break;
            }
            let attr_name = self.read_name()?;
            self.skip_whitespace();
            if !self.rest().starts_with('=') {
                return Err(());
            }
            self.pos += 1;
            self.skip_whitespace();
            let quote = self.rest().chars().next().ok_or(())?;
            if quote != '"' && quote != '\'' {
                return Err(());
            }
            self.pos += quote.len_utf8();
            let value_start = self.pos;
            let Some(end_offset) = self.rest().find(quote) else {
                return Err(());
            };
            let value_raw = &self.source[value_start..value_start + end_offset];
            self.pos = value_start + end_offset + quote.len_utf8();
            attrs.push((attr_name, decode_xml_entities(value_raw)));
        }

        let mut element = XmlElement {
            name,
            attrs,
            text: String::new(),
            children: Vec::new(),
        };
        loop {
            if self.rest().is_empty() {
                return Err(());
            }
            if self.rest().starts_with("</") {
                self.pos += 2;
                let close_name = self.read_name()?;
                self.skip_whitespace();
                if !self.rest().starts_with('>') || close_name != element.name {
                    return Err(());
                }
                self.pos += 1;
                return Ok(element);
            }
            if self.rest().starts_with("<!--") {
                self.skip_until("-->")?;
                continue;
            }
            if self.rest().starts_with("<?") {
                self.skip_until("?>")?;
                continue;
            }
            if self.rest().starts_with("<![CDATA[") {
                self.pos += 9;
                let Some(index) = self.rest().find("]]>") else {
                    return Err(());
                };
                element.text.push_str(&self.rest()[..index]);
                self.pos += index + 3;
                continue;
            }
            if self.rest().starts_with("<!") {
                self.skip_doctype()?;
                continue;
            }
            if self.rest().starts_with('<') {
                let child = self.parse_element()?;
                element.children.push(child);
                continue;
            }
            let Some(end_offset) = self.rest().find('<') else {
                return Err(());
            };
            let raw_text = &self.rest()[..end_offset];
            self.pos += end_offset;
            element.text.push_str(&decode_xml_entities(raw_text));
        }
    }
}

fn parse_xml_document(source: &str) -> Result<XmlElement, ()> {
    let source = source.strip_prefix('\u{feff}').unwrap_or(source);
    let mut parser = XmlParser::new(source);
    parser.parse_document()
}

fn parse_xml_root(body: &str, expected_tag: &str) -> Result<XmlElement, TaskError> {
    let root = parse_xml_document(body).map_err(|_| invalid_manifest())?;
    if root.local_name() != expected_tag {
        return Err(invalid_manifest());
    }
    Ok(root)
}

fn iter_elements<'a>(root: &'a XmlElement, out: &mut Vec<&'a XmlElement>) {
    out.push(root);
    for child in &root.children {
        iter_elements(child, out);
    }
}

fn read_element_meta(element: &XmlElement) -> (String, BTreeSet<String>, String, String) {
    let mut label = String::new();
    let mut roles: BTreeSet<String> = BTreeSet::new();
    let mut channels = String::new();
    let mut transfer_range = String::new();
    for child in &element.children {
        let name = child.local_name();
        if name == "label" && label.is_empty() {
            label = child.text.trim().to_string();
        } else if name == "role" {
            let value = child
                .attr("value")
                .unwrap_or("")
                .trim()
                .to_ascii_lowercase();
            if !value.is_empty() {
                roles.insert(value);
            }
        } else if name == "audiochannelconfiguration" && channels.is_empty() {
            channels = child.attr("value").unwrap_or("").trim().to_string();
        } else if (name == "supplementalproperty" || name == "essentialproperty")
            && transfer_range.is_empty()
        {
            let scheme = child.attr("schemeIdUri").unwrap_or("").to_ascii_lowercase();
            if scheme.contains("transfercharacteristics") {
                let value = child.attr("value").unwrap_or("").trim();
                if value == "16" {
                    transfer_range = "PQ".to_string();
                } else if value == "18" {
                    transfer_range = "HLG".to_string();
                }
            }
        }
    }
    (label, roles, channels, transfer_range)
}

fn with_period(selector: &str, period_id: &str, is_multi_period: bool) -> String {
    if is_multi_period && !period_id.is_empty() && !selector.is_empty() {
        format!("{selector}:{}", eq_selector("period", period_id))
    } else {
        selector.to_string()
    }
}

fn build_dash_video_selector(
    candidate: &VideoCandidate,
    all_videos: &[VideoCandidate],
    is_multi_period: bool,
    is_live: bool,
) -> String {
    let mut parts: Vec<String> = Vec::new();
    let mut remaining: Vec<&VideoCandidate>;
    if !candidate.rep_id.is_empty() {
        parts.push(eq_selector("id", &candidate.rep_id));
        remaining = all_videos
            .iter()
            .filter(|item| item.rep_id == candidate.rep_id)
            .collect();
    } else {
        parts.push(format!(
            "res=\"^{}x{}$\"",
            candidate.width, candidate.height
        ));
        remaining = all_videos
            .iter()
            .filter(|item| item.width == candidate.width && item.height == candidate.height)
            .collect();
    }
    if is_multi_period && !candidate.period_id.is_empty() {
        parts.push(eq_selector("period", &candidate.period_id));
        remaining = remaining
            .into_iter()
            .filter(|item| item.period_id == candidate.period_id)
            .collect();
    }
    if remaining.len() > 1 {
        if !candidate.rep_id.is_empty() {
            let distinct_dims: HashSet<(i64, i64)> = remaining
                .iter()
                .map(|item| (item.width, item.height))
                .collect();
            if distinct_dims.len() > 1 {
                parts.push(format!(
                    "res=\"^{}x{}$\"",
                    candidate.width, candidate.height
                ));
                remaining = remaining
                    .into_iter()
                    .filter(|item| item.width == candidate.width && item.height == candidate.height)
                    .collect();
            }
        }
        let distinct_bandwidths: HashSet<i64> =
            remaining.iter().map(|item| item.bandwidth).collect();
        if !is_live
            && remaining.len() > 1
            && candidate.bandwidth > 0
            && distinct_bandwidths.len() > 1
        {
            parts.push(bw_selector(candidate.bandwidth));
        }
    }
    parts.join(":")
}

fn build_dash_audio_selector(
    candidate: &AudioCandidate,
    all_audios: &[AudioCandidate],
    is_multi_period: bool,
    is_live: bool,
) -> String {
    let mut parts: Vec<String> = Vec::new();
    let mut remaining: Vec<&AudioCandidate>;
    if !candidate.rep_id.is_empty() {
        parts.push(eq_selector("id", &candidate.rep_id));
        remaining = all_audios
            .iter()
            .filter(|item| item.rep_id == candidate.rep_id)
            .collect();
    } else if !candidate.language.is_empty() {
        parts.push(eq_selector("lang", &candidate.language));
        remaining = all_audios
            .iter()
            .filter(|item| item.language == candidate.language)
            .collect();
    } else if !is_live && candidate.bandwidth > 0 {
        let bw = bw_selector(candidate.bandwidth);
        parts.push(bw.clone());
        remaining = all_audios
            .iter()
            .filter(|item| item.bandwidth > 0 && bw_selector(item.bandwidth) == bw)
            .collect();
    } else if !candidate.role.is_empty() {
        parts.push(eq_selector("role", &candidate.role));
        remaining = all_audios
            .iter()
            .filter(|item| item.role == candidate.role)
            .collect();
    } else {
        return String::new();
    }

    if is_multi_period && !candidate.period_id.is_empty() {
        parts.push(eq_selector("period", &candidate.period_id));
        remaining = remaining
            .into_iter()
            .filter(|item| item.period_id == candidate.period_id)
            .collect();
    }
    if remaining.len() > 1 {
        if !candidate.rep_id.is_empty() && !candidate.language.is_empty() {
            let distinct_langs: HashSet<&str> = remaining
                .iter()
                .map(|item| item.language.as_str())
                .collect();
            if distinct_langs.len() > 1 {
                parts.push(eq_selector("lang", &candidate.language));
                remaining = remaining
                    .into_iter()
                    .filter(|item| item.language == candidate.language)
                    .collect();
            }
        }
        if remaining.len() > 1 && !candidate.channels.is_empty() {
            let distinct_channels: HashSet<&str> = remaining
                .iter()
                .map(|item| item.channels.as_str())
                .collect();
            if distinct_channels.len() > 1 {
                parts.push(eq_selector("channel", &candidate.channels));
                remaining = remaining
                    .into_iter()
                    .filter(|item| item.channels == candidate.channels)
                    .collect();
            }
        }
        if remaining.len() > 1 && !candidate.role.is_empty() && !parts[0].starts_with("role=") {
            let distinct_roles: HashSet<&str> =
                remaining.iter().map(|item| item.role.as_str()).collect();
            if distinct_roles.len() > 1 {
                parts.push(eq_selector("role", &candidate.role));
                remaining = remaining
                    .into_iter()
                    .filter(|item| item.role == candidate.role)
                    .collect();
            }
        }
        let distinct_bandwidths: HashSet<i64> =
            remaining.iter().map(|item| item.bandwidth).collect();
        if !is_live
            && remaining.len() > 1
            && candidate.bandwidth > 0
            && !parts[0].starts_with("bwMin=")
            && distinct_bandwidths.len() > 1
        {
            parts.push(bw_selector(candidate.bandwidth));
        }
    }
    parts.join(":")
}

fn first_role_in_priority(roles: &BTreeSet<String>, priority: &[&str]) -> String {
    for role in priority {
        if roles.contains(*role) {
            return (*role).to_string();
        }
    }
    if let Some(first) = roles.iter().next() {
        return first.clone();
    }
    String::new()
}

fn parse_dash(body: &str) -> Result<Manifest, TaskError> {
    let root = parse_xml_root(body, "mpd")?;
    parse_dash_root(&root)
}

fn parse_dash_root(root: &XmlElement) -> Result<Manifest, TaskError> {
    let is_live = root
        .attr("type")
        .map(|value| value.trim().eq_ignore_ascii_case("dynamic"))
        .unwrap_or(false);
    let periods: Vec<&XmlElement> = root
        .children
        .iter()
        .filter(|child| child.local_name() == "period")
        .collect();
    let duration = if is_live {
        0
    } else {
        let mut total_seconds = parse_iso_duration(root.attr("mediaPresentationDuration"));
        if total_seconds <= 0.0 {
            total_seconds = periods
                .iter()
                .map(|period| parse_iso_duration(period.attr("duration")))
                .sum();
        }
        if total_seconds > 0.0 {
            py_round(total_seconds)
        } else {
            0
        }
    };

    let mut drm_systems: Vec<String> = Vec::new();
    let mut drm_kids: Vec<String> = Vec::new();
    let mut has_generic_cenc = false;
    let mut elements: Vec<&XmlElement> = Vec::new();
    iter_elements(root, &mut elements);
    for element in elements {
        if element.local_name() != "contentprotection" {
            continue;
        }
        let scheme = element.attr("schemeIdUri").unwrap_or("").trim();
        let system = drm_system_from_uri(scheme);
        if !system.is_empty() {
            add_unique(&mut drm_systems, &system);
        } else {
            let value = element
                .attr("value")
                .unwrap_or("")
                .trim()
                .to_ascii_lowercase();
            if scheme.to_ascii_lowercase().contains("mp4protection")
                || matches!(value.as_str(), "cenc" | "cbcs" | "cbc1" | "cens")
            {
                has_generic_cenc = true;
            }
        }
        for (attr_key, attr_val) in &element.attrs {
            if local_name(attr_key) == "default_kid" {
                let kid = normalize_kid(attr_val);
                add_unique(&mut drm_kids, &kid);
            }
        }
    }
    if drm_systems.is_empty() && has_generic_cenc {
        drm_systems.push("DRM".to_string());
    }

    let mut videos: Vec<VideoCandidate> = Vec::new();
    let mut audios: Vec<AudioCandidate> = Vec::new();
    let mut raw_subtitles: Vec<(String, String, String, String, String, usize)> = Vec::new();
    let mut seen_video_keys: HashSet<(String, i64, i64, String)> = HashSet::new();
    let mut seen_audio_keys: HashSet<(String, String, String, String)> = HashSet::new();
    let mut seen_sub_ids: HashSet<String> = HashSet::new();
    let mut seen_sub_keys: HashSet<String> = HashSet::new();

    for (period_index, period) in periods.iter().enumerate() {
        let period_id = period.attr("id").unwrap_or("").trim().to_string();
        for adapt in &period.children {
            if adapt.local_name() != "adaptationset" {
                continue;
            }
            let (adapt_label, adapt_roles, adapt_channels, adapt_range) = read_element_meta(adapt);
            let adapt_content_type = {
                let direct = adapt
                    .attr("contentType")
                    .map(|value| value.trim().to_ascii_lowercase())
                    .unwrap_or_default();
                if !direct.is_empty() {
                    direct
                } else {
                    adapt
                        .children
                        .iter()
                        .find(|child| {
                            child.local_name() == "contentcomponent"
                                && !child
                                    .attr("contentType")
                                    .map(|value| value.trim())
                                    .unwrap_or("")
                                    .is_empty()
                        })
                        .and_then(|child| child.attr("contentType"))
                        .map(|value| value.trim().to_ascii_lowercase())
                        .unwrap_or_default()
                }
            };

            for rep in &adapt.children {
                if rep.local_name() != "representation" {
                    continue;
                }
                let mut attrs: HashMap<String, String> = HashMap::new();
                for (key, value) in &adapt.attrs {
                    attrs.insert(key.clone(), value.clone());
                }
                for (key, value) in &rep.attrs {
                    attrs.insert(key.clone(), value.clone());
                }
                let rep_id = rep.attr("id").unwrap_or("").trim().to_string();
                let (rep_label, rep_roles, rep_channels, rep_range) = read_element_meta(rep);

                let mut content_type = attrs
                    .get("contentType")
                    .map(|value| value.trim().to_ascii_lowercase())
                    .unwrap_or_default();
                if content_type.is_empty() {
                    content_type = adapt_content_type.clone();
                }
                let mime_type = attrs
                    .get("mimeType")
                    .map(|value| value.trim().to_ascii_lowercase())
                    .unwrap_or_default();
                let codecs = attrs
                    .get("codecs")
                    .map(|value| value.trim().to_string())
                    .unwrap_or_default();
                let roles = if !rep_roles.is_empty() {
                    rep_roles.clone()
                } else {
                    adapt_roles.clone()
                };
                let label = if !rep_label.is_empty() {
                    rep_label.clone()
                } else {
                    adapt_label.clone()
                };
                let channels = if !rep_channels.is_empty() {
                    rep_channels.clone()
                } else {
                    adapt_channels.clone()
                };
                let raw_lang = attrs
                    .get("lang")
                    .map(|value| value.trim().to_string())
                    .unwrap_or_default();
                let language = if raw_lang.is_empty()
                    || raw_lang
                        .chars()
                        .all(|ch| ch.is_alphanumeric() || ch == '_' || ch == '-')
                {
                    raw_lang.clone()
                } else {
                    "und".to_string()
                };
                let bandwidth = parse_int(attrs.get("bandwidth").map(String::as_str), 0);

                let is_subtitle = content_type == "text"
                    || mime_type.starts_with("text/")
                    || mime_type.starts_with("application/ttml")
                    || (mime_type == "application/mp4"
                        && (codecs.to_ascii_lowercase().starts_with("stpp")
                            || codecs.to_ascii_lowercase().starts_with("wvtt")))
                    || roles.iter().any(|role| {
                        matches!(role.as_str(), "subtitle" | "forced-subtitle" | "caption")
                    });
                if is_subtitle {
                    let name = if !label.is_empty() {
                        label.clone()
                    } else {
                        language.clone()
                    };
                    let key = if !language.is_empty() {
                        language.clone()
                    } else {
                        name.clone()
                    };
                    if key.is_empty()
                        || seen_sub_keys.contains(&key)
                        || (!rep_id.is_empty() && seen_sub_ids.contains(&rep_id))
                    {
                        continue;
                    }
                    if !rep_id.is_empty() {
                        seen_sub_ids.insert(rep_id.clone());
                    }
                    seen_sub_keys.insert(key);
                    let sub_role = first_role_in_priority(&roles, DASH_SUBTITLE_ROLE_PRIORITY);
                    raw_subtitles.push((
                        language,
                        name,
                        rep_id,
                        sub_role,
                        period_id.clone(),
                        period_index,
                    ));
                    continue;
                }

                let mime_type = mime_type.as_str();
                let mut is_video = content_type == "video"
                    || (content_type.is_empty() && mime_type.starts_with("video"));
                let mut is_audio = content_type == "audio"
                    || (content_type.is_empty() && mime_type.starts_with("audio"));
                if !is_video
                    && !is_audio
                    && content_type.is_empty()
                    && matches!(
                        mime_type,
                        "" | "application/mp4" | "application/octet-stream"
                    )
                {
                    let rep_id_lower = rep_id.to_ascii_lowercase();
                    is_video = rep_id_lower.contains("video");
                    is_audio = !is_video && rep_id_lower.contains("audio");
                }

                if is_video {
                    let width = parse_int(attrs.get("width").map(String::as_str), 0);
                    let height = parse_int(attrs.get("height").map(String::as_str), 0);
                    let video_key = if !rep_id.is_empty() {
                        Some((rep_id.clone(), width, height, codecs.clone()))
                    } else {
                        None
                    };
                    if width <= 0
                        || height <= 0
                        || video_key
                            .as_ref()
                            .map(|key| seen_video_keys.contains(key))
                            .unwrap_or(false)
                    {
                        continue;
                    }
                    if let Some(key) = video_key {
                        seen_video_keys.insert(key);
                    }
                    let supp_codecs = rep
                        .attrs
                        .iter()
                        .chain(adapt.attrs.iter())
                        .find(|(key, _)| local_name(key) == "supplementalcodecs")
                        .map(|(_, value)| value.trim().to_string())
                        .unwrap_or_default();
                    let display_range = if !rep_range.is_empty() {
                        rep_range.clone()
                    } else if !adapt_range.is_empty() {
                        adapt_range.clone()
                    } else {
                        infer_video_range(&format!("{codecs},{supp_codecs}"))
                    };
                    videos.push(VideoCandidate {
                        width,
                        height,
                        bandwidth,
                        frame_rate: parse_frame_rate(attrs.get("frameRate").map(String::as_str)),
                        selector_codecs: codecs.clone(),
                        codecs,
                        display_range,
                        rep_id: rep_id.clone(),
                        period_id: period_id.clone(),
                        period_index,
                        has_selector_res: true,
                        ..Default::default()
                    });
                    continue;
                }
                if is_audio {
                    let audio_key = if !rep_id.is_empty() {
                        Some((
                            rep_id.clone(),
                            language.clone(),
                            codecs.clone(),
                            channels.clone(),
                        ))
                    } else {
                        None
                    };
                    if audio_key
                        .as_ref()
                        .map(|key| seen_audio_keys.contains(key))
                        .unwrap_or(false)
                    {
                        continue;
                    }
                    if let Some(key) = audio_key {
                        seen_audio_keys.insert(key);
                    }
                    let role = first_role_in_priority(&roles, DASH_ROLE_PRIORITY);
                    audios.push(AudioCandidate {
                        rep_id: rep_id.clone(),
                        language: language.clone(),
                        name: label,
                        codecs,
                        channels,
                        bandwidth,
                        role,
                        period_id: period_id.clone(),
                        period_index,
                        ..Default::default()
                    });
                }
            }
        }
    }

    let is_multi_video_period = {
        let indexes: HashSet<usize> = videos.iter().map(|video| video.period_index).collect();
        indexes.len() > 1
    };
    let is_multi_audio_period = {
        let indexes: HashSet<usize> = audios.iter().map(|audio| audio.period_index).collect();
        indexes.len() > 1
    };
    let is_multi_sub_period = {
        let indexes: HashSet<usize> = raw_subtitles.iter().map(|item| item.5).collect();
        indexes.len() > 1
    };

    let mut ordered_videos: Vec<&VideoCandidate> = videos.iter().collect();
    ordered_videos.sort_by(|a, b| {
        let ka = (a.height, a.width, a.bandwidth, a.frame_rate.unwrap_or(0.0));
        let kb = (b.height, b.width, b.bandwidth, b.frame_rate.unwrap_or(0.0));
        kb.0.cmp(&ka.0)
            .then_with(|| kb.1.cmp(&ka.1))
            .then_with(|| kb.2.cmp(&ka.2))
            .then_with(|| kb.3.partial_cmp(&ka.3).unwrap_or(std::cmp::Ordering::Equal))
    });
    let video_tracks = to_unique_tracks(
        ordered_videos
            .iter()
            .map(|video| MediaTrack {
                selector: build_dash_video_selector(
                    video,
                    &videos,
                    is_multi_video_period,
                    is_live,
                ),
                label: format_video_label(video, is_multi_video_period),
                bandwidth: video.bandwidth,
            })
            .collect(),
        is_live,
    );

    let mut ordered_audios: Vec<&AudioCandidate> = audios.iter().collect();
    ordered_audios.sort_by(|a, b| {
        let ka = (
            a.role == "main",
            a.role != "commentary" && a.role != "description",
            channel_sort_key(&a.channels),
            a.bandwidth,
        );
        let kb = (
            b.role == "main",
            b.role != "commentary" && b.role != "description",
            channel_sort_key(&b.channels),
            b.bandwidth,
        );
        kb.0.cmp(&ka.0)
            .then_with(|| kb.1.cmp(&ka.1))
            .then_with(|| kb.2 .0.cmp(&ka.2 .0))
            .then_with(|| kb.2 .1.cmp(&ka.2 .1))
            .then_with(|| kb.3.cmp(&ka.3))
    });
    let audio_tracks = to_unique_tracks(
        ordered_audios
            .iter()
            .map(|audio| MediaTrack {
                selector: build_dash_audio_selector(
                    audio,
                    &audios,
                    is_multi_audio_period,
                    is_live,
                ),
                label: format_audio_label(audio, is_multi_audio_period),
                bandwidth: audio.bandwidth,
            })
            .collect(),
        is_live,
    );

    let mut subtitle_tracks: Vec<SubtitleTrack> = Vec::new();
    for (language, name, rep_id, role, period_id, _) in raw_subtitles {
        let base = if !rep_id.is_empty() {
            eq_selector("id", &rep_id)
        } else if !language.is_empty() {
            eq_selector("lang", &language)
        } else if !role.is_empty() {
            eq_selector("role", &role)
        } else {
            String::new()
        };
        subtitle_tracks.push(SubtitleTrack {
            language,
            name,
            selector: with_period(&base, &period_id, is_multi_sub_period),
        });
    }

    Ok(Manifest {
        is_live,
        duration,
        videos: video_tracks,
        audios: audio_tracks,
        subtitles: subtitle_tracks,
        drm: DrmInfo {
            systems: drm_systems,
            kids: drm_kids,
        },
        variant_uri: String::new(),
    })
}

fn parse_smooth(body: &str) -> Result<Manifest, TaskError> {
    let root = parse_xml_root(body, "smoothstreamingmedia")?;
    parse_smooth_root(&root)
}

fn parse_smooth_root(root: &XmlElement) -> Result<Manifest, TaskError> {
    let is_live = root
        .attr("IsLive")
        .map(|value| value.trim().eq_ignore_ascii_case("true"))
        .unwrap_or(false);
    let duration = if is_live {
        0
    } else {
        let raw_duration = parse_int(root.attr("Duration"), 0);
        let mut time_scale = parse_int(root.attr("TimeScale"), 10_000_000);
        if time_scale <= 0 {
            time_scale = 10_000_000;
        }
        if raw_duration > 0 {
            py_round(raw_duration as f64 / time_scale as f64)
        } else {
            0
        }
    };

    let mut drm_systems: Vec<String> = Vec::new();
    let mut has_protection = false;
    let mut elements: Vec<&XmlElement> = Vec::new();
    iter_elements(root, &mut elements);
    for element in elements {
        let tag = element.local_name();
        if tag == "protection" || tag == "protectionheader" {
            has_protection = true;
        }
        if tag == "protectionheader" {
            for (attr_key, attr_val) in &element.attrs {
                if local_name(attr_key) == "systemid" {
                    let system = drm_system_from_uri(attr_val);
                    add_unique(&mut drm_systems, &system);
                }
            }
        }
    }
    if drm_systems.is_empty() && has_protection {
        drm_systems.push("DRM".to_string());
    }

    let mut videos: Vec<VideoCandidate> = Vec::new();
    let mut audios: Vec<AudioCandidate> = Vec::new();
    let mut subtitles: Vec<SubtitleTrack> = Vec::new();
    let mut seen_sub_keys: HashSet<String> = HashSet::new();

    for stream in &root.children {
        if stream.local_name() != "streamindex" {
            continue;
        }
        let stream_type = stream
            .attr("Type")
            .map(|value| value.trim().to_ascii_lowercase())
            .unwrap_or_default();
        let language = stream
            .attr("Language")
            .map(|value| value.trim().to_string())
            .unwrap_or_default();
        let name = stream
            .attr("Name")
            .map(|value| value.trim().to_string())
            .unwrap_or_default();
        let subtype = stream
            .attr("Subtype")
            .map(|value| value.trim().to_string())
            .unwrap_or_default();

        if stream_type == "video" {
            for ql in &stream.children {
                if ql.local_name() != "qualitylevel" {
                    continue;
                }
                let max_width = parse_int(ql.attr("MaxWidth"), 0);
                let max_height = parse_int(ql.attr("MaxHeight"), 0);
                let width = if max_width != 0 {
                    max_width
                } else {
                    parse_int(ql.attr("Width"), 0)
                };
                let height = if max_height != 0 {
                    max_height
                } else {
                    parse_int(ql.attr("Height"), 0)
                };
                if width <= 0 || height <= 0 {
                    continue;
                }
                let fourcc = ql.attr("FourCC").unwrap_or("").trim().to_string();
                videos.push(VideoCandidate {
                    width,
                    height,
                    bandwidth: parse_int(ql.attr("Bitrate"), 0),
                    codecs: fourcc.clone(),
                    selector_codecs: fourcc.clone(),
                    display_range: infer_video_range(&fourcc),
                    rep_id: name.clone(),
                    has_selector_res: max_width > 0 && max_height > 0,
                    ..Default::default()
                });
            }
        } else if stream_type == "audio" {
            for ql in &stream.children {
                if ql.local_name() != "qualitylevel" {
                    continue;
                }
                let fourcc = ql.attr("FourCC").unwrap_or("").trim().to_string();
                let fourcc = if !fourcc.is_empty() {
                    fourcc
                } else {
                    SMOOTH_AUDIO_TAGS
                        .iter()
                        .find(|(tag, _)| *tag == ql.attr("AudioTag").unwrap_or("").trim())
                        .map(|(_, label)| (*label).to_string())
                        .unwrap_or_default()
                };
                let selector_language = if language.chars().count() == 3 {
                    language.clone()
                } else {
                    String::new()
                };
                audios.push(AudioCandidate {
                    group_id: name.clone(),
                    language: language.clone(),
                    selector_language,
                    codecs: fourcc,
                    channels: ql.attr("Channels").unwrap_or("").trim().to_string(),
                    bandwidth: parse_int(ql.attr("Bitrate"), 0),
                    ..Default::default()
                });
            }
        } else if stream_type == "text" {
            let sub_name = if !name.is_empty() {
                name.clone()
            } else if !language.is_empty() {
                language.clone()
            } else {
                subtype.clone()
            };
            let key = if !language.is_empty() {
                language.clone()
            } else {
                sub_name.clone()
            };
            if key.is_empty() || seen_sub_keys.contains(&key) {
                continue;
            }
            seen_sub_keys.insert(key);
            let selector = if !name.is_empty() {
                eq_selector("id", &name)
            } else if language.chars().count() == 3 {
                eq_selector("lang", &language)
            } else {
                String::new()
            };
            subtitles.push(SubtitleTrack {
                language,
                name: sub_name,
                selector,
            });
        }
    }

    let mut ordered_audios: Vec<&AudioCandidate> = audios.iter().collect();
    ordered_audios.sort_by(|a, b| {
        let ka = (channel_sort_key(&a.channels), a.bandwidth);
        let kb = (channel_sort_key(&b.channels), b.bandwidth);
        kb.0 .0
            .cmp(&ka.0 .0)
            .then_with(|| kb.0 .1.cmp(&ka.0 .1))
            .then_with(|| kb.1.cmp(&ka.1))
    });
    let audio_tracks = to_unique_tracks(
        ordered_audios
            .iter()
            .map(|audio| MediaTrack {
                selector: pick_audio_selector(
                    audio,
                    &ordered_audios,
                    SMOOTH_AUDIO_FIELDS,
                    !is_live,
                ),
                label: format_audio_label(audio, false),
                bandwidth: audio.bandwidth,
            })
            .collect(),
        is_live,
    );

    Ok(Manifest {
        is_live,
        duration,
        videos: build_res_video_tracks(&videos, &[("id", "id")], is_live),
        audios: audio_tracks,
        subtitles,
        drm: DrmInfo {
            systems: drm_systems,
            kids: Vec::new(),
        },
        variant_uri: String::new(),
    })
}

#[cfg(test)]
#[path = "m3u8_manifest_tests.rs"]
mod tests;
