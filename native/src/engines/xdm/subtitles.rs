//! 逐行移植自 XDM `media/subtitle/Subtitles.kt`：独立字幕文件（`.vtt`/`.ttml`/`.srt`）的
//! 编码解码、格式识别、摘要、转 SRT、BOM 输出与 SRT 文件名。
//!
//! 上游：XDM https://github.com/subhra74/xdm
//! Copyright 2026 Subhra Das Gupta
//! SPDX-License-Identifier: GPL-3.0-or-later WITH AdditionRef-XDM-Android-Official-Store-Builds
//! 本项目按 AGPL-3.0-or-later 兼容方式并入，保留上游版权与许可声明。

use std::sync::OnceLock;

use regex::Regex;

use super::subtitle::{format_srt, merge, parse_segments, Cue};
use super::ttml::{parse_ttml, ttml_language};

const UTF8_BOM: [u8; 3] = [0xEF, 0xBB, 0xBF];

/// 上游 `Subtitles.Format`。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SubtitleFormat {
    Vtt,
    Ttml,
    Srt,
}

impl SubtitleFormat {
    pub fn ext(&self) -> &'static str {
        match self {
            SubtitleFormat::Vtt => "vtt",
            SubtitleFormat::Ttml => "ttml",
            SubtitleFormat::Srt => "srt",
        }
    }

    pub fn mime_type(&self) -> &'static str {
        match self {
            SubtitleFormat::Vtt => "text/vtt",
            SubtitleFormat::Ttml => "application/ttml+xml",
            SubtitleFormat::Srt => "application/x-subrip",
        }
    }

    pub fn convertible(&self) -> bool {
        *self != SubtitleFormat::Srt
    }
}

/// 上游 `Subtitles.Summary`。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SubtitleSummary {
    pub format: SubtitleFormat,
    pub cues: usize,
    pub last_end_ms: i64,
    pub language: Option<String>,
    pub hls_segment: bool,
    pub image_track: bool,
}

fn srt_timing_regex() -> &'static Regex {
    static PATTERN: OnceLock<Regex> = OnceLock::new();
    PATTERN.get_or_init(|| Regex::new(r"\d{1,2}:\d{2}:\d{2},\d{1,3}\s*-->").unwrap())
}

fn ttml_root_regex() -> &'static Regex {
    static PATTERN: OnceLock<Regex> = OnceLock::new();
    PATTERN.get_or_init(|| Regex::new(r"<(\w+:)?tt[\s>]").unwrap())
}

fn image_ref_regex() -> &'static Regex {
    static PATTERN: OnceLock<Regex> = OnceLock::new();
    PATTERN.get_or_init(|| Regex::new(r"(?i)(\.(jpe?g|png|webp|gif|bmp)(\?|#|$))|#xywh=").unwrap())
}

fn vtt_language_regex() -> &'static Regex {
    static PATTERN: OnceLock<Regex> = OnceLock::new();
    PATTERN.get_or_init(|| {
        Regex::new(r"(?im)^\s*Language\s*:\s*([A-Za-z]{2,3}(?:[-_][A-Za-z0-9]{2,8})*)\s*$").unwrap()
    })
}

/// 上游 `Subtitles.decode`：按 UTF-16 BOM 或 UTF-8 解码并去掉 BOM。
pub fn decode_subtitle(bytes: &[u8]) -> String {
    if bytes.len() >= 2 {
        if bytes[0] == 0xFF && bytes[1] == 0xFE {
            let units: Vec<u16> = bytes[2..]
                .chunks_exact(2)
                .map(|pair| u16::from_le_bytes([pair[0], pair[1]]))
                .collect();
            return String::from_utf16_lossy(&units);
        }
        if bytes[0] == 0xFE && bytes[1] == 0xFF {
            let units: Vec<u16> = bytes[2..]
                .chunks_exact(2)
                .map(|pair| u16::from_be_bytes([pair[0], pair[1]]))
                .collect();
            return String::from_utf16_lossy(&units);
        }
    }
    let text = String::from_utf8_lossy(bytes);
    text.strip_prefix('\u{feff}').unwrap_or(&text).to_string()
}

/// 上游 `Subtitles.detect`：仅凭内容识别格式。
pub fn detect_subtitle_format(text: &str) -> Option<SubtitleFormat> {
    let head = text.strip_prefix('\u{feff}').unwrap_or(text).trim_start();
    if head.starts_with("WEBVTT") {
        return Some(SubtitleFormat::Vtt);
    }
    let first_chars: String = head.chars().take(4096).collect();
    if head.starts_with('<') && ttml_root_regex().is_match(&first_chars) {
        return Some(SubtitleFormat::Ttml);
    }
    if srt_timing_regex().is_match(&first_chars) {
        return Some(SubtitleFormat::Srt);
    }
    None
}

/// 上游 `Subtitles.cues`：按格式读取字幕 cue（保持文件自身时间轴）。
pub fn subtitle_cues(text: &str, format: SubtitleFormat) -> Vec<Cue> {
    match format {
        SubtitleFormat::Vtt | SubtitleFormat::Srt => {
            parse_segments(&[text.to_string()], None, false)
        }
        SubtitleFormat::Ttml => parse_ttml(text),
    }
}

fn before_first_dash(text: &str) -> &str {
    match text.find("-->") {
        Some(index) => &text[..index],
        None => text,
    }
}

/// 上游 `Subtitles.summarize`：汇总字幕文件信息；不是字幕时返回 `None`。
pub fn summarize_subtitle(text: &str) -> Option<SubtitleSummary> {
    let format = detect_subtitle_format(text)?;
    let cues = subtitle_cues(text, format);
    let language = match format {
        SubtitleFormat::Vtt => {
            let slice: String = text.chars().take(2048).collect();
            let slice = before_first_dash(&slice);
            vtt_language_regex()
                .captures(slice)
                .map(|captures| captures[1].to_string())
        }
        SubtitleFormat::Ttml => ttml_language(text),
        SubtitleFormat::Srt => None,
    };
    let header_chars: String = text.chars().take(1024).collect();
    let header = before_first_dash(&header_chars);
    let last_end_ms = cues.iter().map(|cue| cue.end_ms).max().unwrap_or(0);
    let image_track = !cues.is_empty()
        && cues.iter().all(|cue| {
            cue.text
                .lines()
                .all(|line| image_ref_regex().is_match(line.trim()))
        });
    Some(SubtitleSummary {
        format,
        cues: cues.len(),
        last_end_ms,
        language,
        hls_segment: format == SubtitleFormat::Vtt && header.contains("X-TIMESTAMP-MAP"),
        image_track,
    })
}

/// 上游 `Subtitles.toSrt`：转 SRT；已是 SRT 或非字幕返回 `None`，无 cue 返回空串。
pub fn subtitle_to_srt(text: &str) -> Option<String> {
    let format = detect_subtitle_format(text).filter(SubtitleFormat::convertible)?;
    let cues = subtitle_cues(text, format);
    Some(format_srt(&merge(&cues)))
}

/// 上游 `Subtitles.srtBytes`：UTF-8 带 BOM，避免 Windows 播放器误用 ANSI 代码页。
pub fn srt_bytes(srt: &str) -> Vec<u8> {
    let mut bytes = UTF8_BOM.to_vec();
    bytes.extend_from_slice(srt.as_bytes());
    bytes
}

/// 上游 `Subtitles.srtFileName`：替换扩展名为 `.srt`。
pub fn srt_file_name(file_name: &str) -> String {
    let base = match file_name.rfind('.') {
        Some(dot) if dot > 0 => &file_name[..dot],
        _ => file_name,
    };
    format!("{base}.srt")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_vtt() -> String {
        r#"WEBVTT
Language: pt-BR

NOTE a comment

1
00:00:01.000 --> 00:00:02.500 align:start
<v Roger>Hello</v> <i>there</i>

00:01:00.000 --> 00:01:03.000
Second
line"#
            .to_string()
    }

    #[test]
    fn detect_by_content() {
        assert_eq!(
            detect_subtitle_format("\u{feff}WEBVTT\n\n00:00.000 --> 00:01.000\nx"),
            Some(SubtitleFormat::Vtt)
        );
        assert_eq!(
            detect_subtitle_format(
                "<?xml version=\"1.0\"?>\n<tt xmlns=\"http://www.w3.org/ns/ttml\"></tt>"
            ),
            Some(SubtitleFormat::Ttml)
        );
        assert_eq!(
            detect_subtitle_format("<tt:tt xmlns:tt=\"http://www.w3.org/ns/ttml\"/>"),
            Some(SubtitleFormat::Ttml)
        );
        assert_eq!(
            detect_subtitle_format("1\r\n00:00:01,000 --> 00:00:02,000\r\nHi\r\n"),
            Some(SubtitleFormat::Srt)
        );
        assert_eq!(
            detect_subtitle_format("<html><body>not found</body></html>"),
            None
        );
        assert_eq!(detect_subtitle_format("{\"events\":[]}"), None);
    }

    #[test]
    fn summarize_vtt_file() {
        let summary = summarize_subtitle(&sample_vtt()).unwrap();
        assert_eq!(summary.format, SubtitleFormat::Vtt);
        assert_eq!(summary.cues, 2);
        assert_eq!(summary.last_end_ms, 63_000);
        assert_eq!(summary.language.as_deref(), Some("pt-BR"));
        assert!(!summary.hls_segment);
        assert!(!summary.image_track);
    }

    #[test]
    fn summarize_hls_segment_is_marked() {
        let seg = "WEBVTT\nX-TIMESTAMP-MAP=MPEGTS:900000,LOCAL:00:00:00.000\n\n00:00:10.000 --> 00:00:12.000\nHi\n";
        assert!(summarize_subtitle(seg).unwrap().hls_segment);
    }

    #[test]
    fn summarize_thumbnail_track_is_marked() {
        let thumbs = "WEBVTT\n\n00:00:00.000 --> 00:00:05.000\nsprite-0.jpg#xywh=0,0,160,90\n\n00:00:05.000 --> 00:00:10.000\nhttps://cdn.example.com/thumbs/sprite-0.jpg#xywh=160,0,160,90";
        assert!(summarize_subtitle(thumbs).unwrap().image_track);
        assert!(!summarize_subtitle(&sample_vtt()).unwrap().image_track);
    }

    #[test]
    fn vtt_to_srt_keeps_times_and_basic_styling() {
        let srt = subtitle_to_srt(&sample_vtt()).unwrap();
        assert_eq!(
            srt,
            "1\r\n00:00:01,000 --> 00:00:02,500\r\nHello <i>there</i>\r\n\r\n2\r\n00:01:00,000 --> 00:01:03,000\r\nSecond\r\nline\r\n\r\n"
        );
    }

    #[test]
    fn srt_is_not_converted_again() {
        let srt = "1\n00:00:01,000 --> 00:00:02,000\nHi\n";
        assert_eq!(subtitle_to_srt(srt), None);
        assert_eq!(summarize_subtitle(srt).unwrap().cues, 1);
    }

    #[test]
    fn ttml_to_srt_clock_times_spans_and_breaks() {
        let ttml = r#"<?xml version="1.0" encoding="UTF-8"?>
<tt xmlns="http://www.w3.org/ns/ttml" xmlns:tts="http://www.w3.org/ns/ttml#styling" xml:lang="de">
  <body><div>
    <p begin="00:00:01.500" end="00:00:03.000">Erste<br/>Zeile</p>
    <p begin="00:00:04.000" dur="2s"><span tts:fontStyle="italic">kursiv</span>   und
       normal</p>
  </div></body>
</tt>"#;
        assert_eq!(
            summarize_subtitle(ttml).unwrap().language.as_deref(),
            Some("de")
        );
        assert_eq!(
            subtitle_to_srt(ttml).unwrap(),
            "1\r\n00:00:01,500 --> 00:00:03,000\r\nErste\r\nZeile\r\n\r\n2\r\n00:00:04,000 --> 00:00:06,000\r\n<i>kursiv</i> und normal\r\n\r\n"
        );
    }

    #[test]
    fn decode_handles_boms_and_utf16() {
        let mut utf8 = UTF8_BOM.to_vec();
        utf8.extend_from_slice(b"WEBVTT");
        assert_eq!(decode_subtitle(&utf8), "WEBVTT");
        let mut utf16 = vec![0xFF, 0xFE];
        for unit in "WEBVTT".encode_utf16() {
            utf16.extend_from_slice(&unit.to_le_bytes());
        }
        assert_eq!(decode_subtitle(&utf16), "WEBVTT");
        let mut utf16be = vec![0xFE, 0xFF];
        for unit in "WEBVTT".encode_utf16() {
            utf16be.extend_from_slice(&unit.to_be_bytes());
        }
        assert_eq!(decode_subtitle(&utf16be), "WEBVTT");
    }

    #[test]
    fn srt_file_name_replaces_the_extension() {
        assert_eq!(srt_file_name("movie.en.vtt"), "movie.en.srt");
        assert_eq!(srt_file_name("movie"), "movie.srt");
        assert_eq!(srt_file_name("a.srt"), "a.srt");
    }

    #[test]
    fn srt_bytes_start_with_bom() {
        let bytes = srt_bytes("1\r\n");
        assert_eq!(&bytes[..3], &UTF8_BOM);
        assert_eq!(&bytes[3..], b"1\r\n");
    }
}
