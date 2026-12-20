//! 逐行移植自 XDM `media/subtitle/WebVtt.kt` 与 `downloaders/Models.kt::subtitleFileName`：
//! WebVTT 单文件 / HLS 字幕分段转 SRT、`X-TIMESTAMP-MAP` 33 位 PTS 环绕、跨分段时间轴对齐、
//! 重复/拆分字幕合并，以及旁挂字幕文件名生成。
//!
//! 上游：XDM https://github.com/subhra74/xdm
//! Copyright 2026 Subhra Das Gupta
//! SPDX-License-Identifier: GPL-3.0-or-later WITH AdditionRef-XDM-Android-Official-Store-Builds
//! 本项目按 AGPL-3.0-or-later 兼容方式并入，保留上游版权与许可声明。

use std::collections::HashSet;
use std::sync::OnceLock;

use regex::Regex;

const JOIN_GAP_MS: i64 = 40;
const JOIN_WINDOW: usize = 4;

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct Cue {
    pub start_ms: i64,
    pub end_ms: i64,
    pub text: String,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TimestampMap {
    pub mpeg_ts: i64,
    pub local_ms: i64,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Segment {
    pub cues: Vec<Cue>,
    pub map: Option<TimestampMap>,
}

const ZERO_MAP: TimestampMap = TimestampMap {
    mpeg_ts: 0,
    local_ms: 0,
};

/// Java `Math.round(double)`：向正无穷取整 `floor(x + 0.5)`。
fn java_round(value: f64) -> i64 {
    (value + 0.5).floor() as i64
}

/// 对应上游 `WebVtt.toSrt`。
pub fn to_srt(segments: &[String], timeline_start_sec: Option<f64>, hls: bool) -> String {
    format_srt(&merge(&parse_segments(segments, timeline_start_sec, hls)))
}

/// 对应上游 `WebVtt.parseSegments`。
pub fn parse_segments(segments: &[String], timeline_start_sec: Option<f64>, hls: bool) -> Vec<Cue> {
    let parsed: Vec<Segment> = segments.iter().map(|text| parse(text)).collect();
    let origin_ticks = timeline_start_sec
        .map(|seconds| java_round(seconds * 90_000.0))
        .or_else(|| {
            if hls {
                parsed
                    .iter()
                    .find_map(|segment| segment.map.map(|m| m.mpeg_ts))
            } else {
                None
            }
        });
    let mut cues = Vec::new();
    for segment in &parsed {
        let map = if !hls || origin_ticks.is_none() {
            None
        } else if let Some(map) = segment.map {
            Some(map)
        } else if timeline_start_sec.is_some() {
            Some(ZERO_MAP)
        } else {
            None
        };
        for cue in &segment.cues {
            let start = match (map, origin_ticks) {
                (Some(map), Some(origin)) => to_output(cue.start_ms, map, origin),
                _ => cue.start_ms,
            };
            let end = match (map, origin_ticks) {
                (Some(map), Some(origin)) => to_output(cue.end_ms, map, origin),
                _ => cue.end_ms,
            };
            if end <= 0 {
                continue;
            }
            cues.push(Cue {
                start_ms: start.max(0),
                end_ms: end,
                text: cue.text.clone(),
            });
        }
    }
    cues
}

fn to_output(cue_ms: i64, map: TimestampMap, origin_ticks: i64) -> i64 {
    let ticks = wrap33(
        cue_ms
            .saturating_sub(map.local_ms)
            .saturating_mul(90)
            .saturating_add(map.mpeg_ts)
            .saturating_sub(origin_ticks),
    );
    java_round(ticks as f64 / 90.0)
}

/// 对应上游 `WebVtt.merge`：按开始时间排序、去掉完全重复项，并合并跨分段被切开的同一条字幕。
pub fn merge(cues: &[Cue]) -> Vec<Cue> {
    let mut unique: Vec<Cue> = Vec::new();
    let mut seen: HashSet<Cue> = HashSet::new();
    for cue in cues {
        if seen.insert(cue.clone()) {
            unique.push(cue.clone());
        }
    }
    unique.sort_by(|a, b| a.start_ms.cmp(&b.start_ms).then(a.end_ms.cmp(&b.end_ms)));
    let mut out: Vec<Cue> = Vec::new();
    for cue in unique {
        let mut join_at = None;
        if !out.is_empty() {
            let lowest = out.len().saturating_sub(JOIN_WINDOW);
            for index in (lowest..out.len()).rev() {
                if out[index].text == cue.text && cue.start_ms <= out[index].end_ms + JOIN_GAP_MS {
                    join_at = Some(index);
                    break;
                }
            }
        }
        if let Some(index) = join_at {
            let previous = &mut out[index];
            previous.end_ms = previous.end_ms.max(cue.end_ms);
        } else {
            out.push(cue);
        }
    }
    out
}

/// 对应上游 `WebVtt.formatSrt`。
pub fn format_srt(cues: &[Cue]) -> String {
    let mut out = String::new();
    for (index, cue) in cues.iter().enumerate() {
        out.push_str(&(index + 1).to_string());
        out.push_str("\r\n");
        out.push_str(&srt_time(cue.start_ms));
        out.push_str(" --> ");
        out.push_str(&srt_time(cue.end_ms));
        out.push_str("\r\n");
        out.push_str(&cue.text.replace('\n', "\r\n"));
        out.push_str("\r\n\r\n");
    }
    out
}

fn srt_time(ms: i64) -> String {
    let hours = ms / 3_600_000;
    let minutes = ms / 60_000 % 60;
    let seconds = ms / 1000 % 60;
    format!("{hours:02}:{minutes:02}:{seconds:02},{:03}", ms % 1000)
}

/// 对应上游 `WebVtt.parse`。
pub fn parse(text: &str) -> Segment {
    let text = text.strip_prefix('\u{feff}').unwrap_or(text);
    let normalized = text.replace("\r\n", "\n").replace('\r', "\n");
    let lines: Vec<&str> = normalized.split('\n').collect();
    let mut cues = Vec::new();
    let mut map: Option<TimestampMap> = None;
    let mut i = 0usize;
    while i < lines.len() {
        if lines[i].trim().is_empty() {
            i += 1;
            continue;
        }
        let start = i;
        while i < lines.len() && !lines[i].trim().is_empty() {
            i += 1;
        }
        let block = &lines[start..i];
        let first = block[0].trim();
        if start == 0 || first.starts_with("WEBVTT") {
            if let Some(found) = block.iter().find_map(|line| parse_timestamp_map(line)) {
                map = Some(found);
            }
            if !block.iter().any(|line| line.contains("-->")) {
                continue;
            }
        }
        if first.starts_with("NOTE") || first == "STYLE" || first == "REGION" {
            continue;
        }
        let Some(timing) = block.iter().position(|line| line.contains("-->")) else {
            continue;
        };
        let Some((cue_start, cue_end)) = parse_timing(block[timing]) else {
            continue;
        };
        if block.len() <= timing + 1 {
            continue;
        }
        let body = block[timing + 1..]
            .iter()
            .map(|line| clean_text(line))
            .collect::<Vec<_>>()
            .join("\n")
            .trim()
            .to_string();
        if body.is_empty() || cue_end <= cue_start {
            continue;
        }
        cues.push(Cue {
            start_ms: cue_start,
            end_ms: cue_end,
            text: body,
        });
    }
    Segment { cues, map }
}

fn parse_timestamp_map(line: &str) -> Option<TimestampMap> {
    let trimmed = line.trim();
    if !trimmed.starts_with("X-TIMESTAMP-MAP") {
        return None;
    }
    let rest = trimmed
        .split_once('=')
        .map(|(_, value)| value)
        .unwrap_or("");
    let mut mpeg_ts: Option<i64> = None;
    let mut local: Option<i64> = None;
    for part in rest.split(',') {
        let (key, value) = part.split_once(':').unwrap_or((part, ""));
        let key = key.trim();
        let value = value.trim();
        match key {
            "MPEGTS" => mpeg_ts = value.parse::<i64>().ok(),
            "LOCAL" => local = parse_time(value),
            _ => {}
        }
    }
    mpeg_ts.map(|mpeg_ts| TimestampMap {
        mpeg_ts,
        local_ms: local.unwrap_or(0),
    })
}

fn parse_timing(line: &str) -> Option<(i64, i64)> {
    let parts: Vec<&str> = line.split("-->").collect();
    if parts.len() != 2 {
        return None;
    }
    let start = parse_time(parts[0].trim())?;
    // 结束时间后可跟 align:/line:/position: 等设置。
    let end_token = parts[1].trim().split_whitespace().next().unwrap_or("");
    let end = parse_time(end_token)?;
    Some((start, end))
}

/// `hh:mm:ss.ttt` 或 `mm:ss.ttt`（也接受逗号）转毫秒。
pub fn parse_time(value: &str) -> Option<i64> {
    let normalized = value.replace(',', ".");
    let fields: Vec<&str> = normalized.split(':').collect();
    if fields.len() != 2 && fields.len() != 3 {
        return None;
    }
    let hours = if fields.len() == 3 {
        fields[0].parse::<i64>().ok()?
    } else {
        0
    };
    let minutes = fields[fields.len() - 2].parse::<i64>().ok()?;
    let seconds = *fields.last()?;
    let (whole_text, frac_text) = seconds.split_once('.').unwrap_or((seconds, ""));
    let whole = whole_text.parse::<i64>().ok()?;
    let mut frac = frac_text.to_string();
    while frac.len() < 3 {
        frac.push('0');
    }
    let frac: String = frac.chars().take(3).collect();
    let frac = if frac.is_empty() {
        0
    } else {
        frac.parse::<i64>().ok()?
    };
    Some(((hours * 60 + minutes) * 60 + whole) * 1000 + frac)
}

fn tag_regex() -> &'static Regex {
    static PATTERN: OnceLock<Regex> = OnceLock::new();
    PATTERN.get_or_init(|| {
        Regex::new(r"</?([a-zA-Z]+)[^>]*>|<[0-9:.]+>").expect("valid WebVTT tag regex")
    })
}

/// 保留 `<b>`、`<i>`、`<u>`，去掉 voice/class/ruby/karaoke 时间戳标签，并解码常见实体。
fn clean_text(line: &str) -> String {
    let replaced = tag_regex().replace_all(line, |captures: &regex::Captures<'_>| {
        let name = captures
            .get(1)
            .map(|m| m.as_str().to_ascii_lowercase())
            .unwrap_or_default();
        if name == "b" || name == "i" || name == "u" {
            let whole = captures.get(0).map(|m| m.as_str()).unwrap_or("");
            if whole.starts_with("</") {
                format!("</{name}>")
            } else {
                format!("<{name}>")
            }
        } else {
            String::new()
        }
    });
    replaced
        .replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&nbsp;", " ")
        .replace("&lrm;", "\u{200e}")
        .replace("&rlm;", "\u{200f}")
        .replace("&amp;", "&")
        .trim_end()
        .to_string()
}

fn wrap33(difference: i64) -> i64 {
    let modulus = 1i64 << 33;
    let mut value = difference % modulus;
    if value >= modulus / 2 {
        value -= modulus;
    }
    if value < -modulus / 2 {
        value += modulus;
    }
    value
}

/// 对应上游 `subtitleFileName`：`movie.mp4` + `en` -> `movie.en.srt`。
pub fn subtitle_file_name(video_file_name: &str, language: &str) -> String {
    let dot = video_file_name.rfind('.').map(|i| i as isize).unwrap_or(-1);
    let base = if dot > 0 {
        &video_file_name[..dot as usize]
    } else {
        video_file_name
    };
    let lang: String = language
        .chars()
        .filter(|c| c.is_alphanumeric() || *c == '-' || *c == '_')
        .collect();
    if lang.is_empty() {
        format!("{base}.srt")
    } else {
        format!("{base}.{lang}.srt")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn dedent(text: &str) -> String {
        let lines: Vec<&str> = text.lines().map(str::trim).collect();
        lines.join("\n")
    }

    fn cues(segments: &[&str], origin: Option<f64>) -> Vec<Cue> {
        let owned: Vec<String> = segments.iter().map(|s| dedent(s)).collect();
        merge(&parse_segments(&owned, origin, true))
    }

    #[test]
    fn plain_file_converts_to_srt() {
        let text = dedent(
            r#"
            WEBVTT

            1
            00:00:01.000 --> 00:00:02.500 align:start line:90%
            Hello

            NOTE a comment --> not a cue

            01:02.000 --> 01:03.000
            <v Bob>Second</v> &amp; <i>more</i>
            line two
            "#,
        );
        let srt = to_srt(&[text], None, true);
        let expected = "1\r\n00:00:01,000 --> 00:00:02,500\r\nHello\r\n\r\n\
2\r\n00:01:02,000 --> 00:01:03,000\r\nSecond & <i>more</i>\r\nline two\r\n\r\n";
        assert_eq!(srt, expected);
    }

    #[test]
    fn timestamp_map_moves_cues_onto_muxed_timeline() {
        let segment = dedent(
            r#"
            WEBVTT
            X-TIMESTAMP-MAP=MPEGTS:900000,LOCAL:00:00:00.000

            00:00:02.000 --> 00:00:03.000
            Two
            "#,
        );
        let two = vec![Cue {
            start_ms: 2000,
            end_ms: 3000,
            text: "Two".into(),
        }];
        assert_eq!(cues(&[&segment], Some(10.0)), two);
        let later = vec![Cue {
            start_ms: 3000,
            end_ms: 4000,
            text: "Two".into(),
        }];
        assert_eq!(cues(&[&segment], Some(9.0)), later);
        assert_eq!(cues(&[&segment], None), two);
    }

    #[test]
    fn hls_without_map_cue_time_is_pts() {
        let segment = dedent(
            r#"
            WEBVTT

            00:00:12.000 --> 00:00:13.000
            Twelve
            "#,
        );
        assert_eq!(
            cues(&[&segment], Some(10.0)),
            vec![Cue {
                start_ms: 2000,
                end_ms: 3000,
                text: "Twelve".into()
            }]
        );
        assert_eq!(
            cues(&[&segment], None),
            vec![Cue {
                start_ms: 12000,
                end_ms: 13000,
                text: "Twelve".into()
            }]
        );
    }

    #[test]
    fn dash_or_plain_file_keeps_times() {
        let vtt = "WEBVTT\n\n00:00:12.000 --> 00:00:13.000\nTwelve\n".to_string();
        let result = merge(&parse_segments(&[vtt], Some(10.0), false));
        assert_eq!(
            result,
            vec![Cue {
                start_ms: 12000,
                end_ms: 13000,
                text: "Twelve".into()
            }]
        );
    }

    #[test]
    fn timestamp_map_with_local_offset() {
        let segment = dedent(
            r#"
            WEBVTT
            X-TIMESTAMP-MAP=LOCAL:00:00:10.000,MPEGTS:900000

            00:00:12.000 --> 00:00:13.000
            Two
            "#,
        );
        assert_eq!(
            cues(&[&segment], Some(10.0)),
            vec![Cue {
                start_ms: 2000,
                end_ms: 3000,
                text: "Two".into()
            }]
        );
    }

    #[test]
    fn timestamp_map_across_33_bit_wrap() {
        let wrap = 1i64 << 33;
        let segment = dedent(
            r#"
            WEBVTT
            X-TIMESTAMP-MAP=MPEGTS:90000,LOCAL:00:00:00.000

            00:00:00.000 --> 00:00:01.000
            After wrap
            "#,
        );
        let origin = (wrap - 90_000) as f64 / 90_000.0;
        assert_eq!(
            cues(&[&segment], Some(origin)),
            vec![Cue {
                start_ms: 2000,
                end_ms: 3000,
                text: "After wrap".into()
            }]
        );
    }

    #[test]
    fn segments_repeated_and_split_cues_are_merged() {
        let a = dedent(
            r#"
            WEBVTT

            00:00:01.000 --> 00:00:02.000
            One

            00:00:05.500 --> 00:00:06.000
            Across
            "#,
        );
        let b = dedent(
            r#"
            WEBVTT

            00:00:05.500 --> 00:00:06.000
            Across

            00:00:06.000 --> 00:00:07.000
            Across

            00:00:07.000 --> 00:00:08.000
            Three
            "#,
        );
        assert_eq!(
            cues(&[&a, &b], None),
            vec![
                Cue {
                    start_ms: 1000,
                    end_ms: 2000,
                    text: "One".into()
                },
                Cue {
                    start_ms: 5500,
                    end_ms: 7000,
                    text: "Across".into()
                },
                Cue {
                    start_ms: 7000,
                    end_ms: 8000,
                    text: "Three".into()
                }
            ]
        );
    }

    #[test]
    fn cue_before_timeline_start_is_clamped_or_dropped() {
        let segment = dedent(
            r#"
            WEBVTT
            X-TIMESTAMP-MAP=MPEGTS:0,LOCAL:00:00:00.000

            00:00:00.000 --> 00:00:00.500
            Gone

            00:00:00.500 --> 00:00:02.000
            Clamped
            "#,
        );
        assert_eq!(
            cues(&[&segment], Some(1.0)),
            vec![Cue {
                start_ms: 0,
                end_ms: 1000,
                text: "Clamped".into()
            }]
        );
    }

    #[test]
    fn no_cues_gives_empty_text() {
        assert_eq!(
            to_srt(&["WEBVTT\n\nNOTE nothing here\n".into()], None, true),
            ""
        );
    }

    #[test]
    fn sidecar_name_follows_video_name() {
        assert_eq!(subtitle_file_name("Movie.mp4", "en"), "Movie.en.srt");
        assert_eq!(
            subtitle_file_name("Movie (1).mkv", "pt-BR"),
            "Movie (1).pt-BR.srt"
        );
        assert_eq!(subtitle_file_name("Movie.mp4", ""), "Movie.srt");
        assert_eq!(subtitle_file_name("a.b.mp4", "../en"), "a.b.en.srt");
    }
}
