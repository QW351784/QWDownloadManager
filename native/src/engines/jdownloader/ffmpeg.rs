//! 逐行移植自 JDownloader 2 `src/org/jdownloader/controlling/ffmpeg/FFMpegException.java` 与
//! `AbstractFFmpegBinary.java` 的纯命令/格式解析部分（`fillCommand`、`requiresAdtstoAsc`、
//! `getDefaultFormatByFileName`、`formatStringToMilliseconds`、`demuxAudio` 音频流正则、
//! `codecToContainer`、`isLocalhost`）。
//! 上游 Copyright (C) 2009 JD-Team support@jdownloader.org（GPL-3.0，按 AGPL-3.0-or-later 兼容移植）。
//! 未移植：进程启动/管道/进度解析/下载代理管道与 FFmpegSetup 配置读写（由执行层按需注入）。

use std::collections::HashMap;
use std::fmt;

/// 对应 `FFMpegException.ERROR`（声明顺序与 `name()` 一致）。
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum FfmpegErrorKind {
    Incompatible,
    TooOld,
    PathLength,
    Unknown,
    DiskFull,
}

impl FfmpegErrorKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Incompatible => "INCOMPATIBLE",
            Self::TooOld => "TOO_OLD",
            Self::PathLength => "PATH_LENGTH",
            Self::Unknown => "UNKNOWN",
            Self::DiskFull => "DISK_FULL",
        }
    }
}

/// 对应 `org.jdownloader.controlling.ffmpeg.FFMpegException`。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FfmpegException {
    pub message: String,
    pub stdout: Option<String>,
    pub stderr: Option<String>,
    pub error: FfmpegErrorKind,
}

impl FfmpegException {
    pub fn new(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
            stdout: None,
            stderr: None,
            error: FfmpegErrorKind::Unknown,
        }
    }

    pub fn with_outputs(
        message: impl Into<String>,
        stdout: Option<&str>,
        stderr: Option<&str>,
    ) -> Self {
        Self {
            message: message.into(),
            stdout: stdout.map(str::to_string),
            stderr: stderr.map(str::to_string),
            error: FfmpegErrorKind::Unknown,
        }
    }

    /// `error == null` 时归一为 `UNKNOWN`，与上游一致。
    pub fn with_error(
        message: impl Into<String>,
        stdout: Option<&str>,
        stderr: Option<&str>,
        error: Option<FfmpegErrorKind>,
    ) -> Self {
        Self {
            message: message.into(),
            stdout: stdout.map(str::to_string),
            stderr: stderr.map(str::to_string),
            error: error.unwrap_or(FfmpegErrorKind::Unknown),
        }
    }

    pub fn get_error(&self) -> FfmpegErrorKind {
        self.error
    }

    pub fn get_stdout(&self) -> Option<&str> {
        self.stdout.as_deref()
    }

    pub fn get_stderr(&self) -> Option<&str> {
        self.stderr.as_deref()
    }
}

impl fmt::Display for FfmpegException {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for FfmpegException {}

/// 对应 `AbstractFFmpegBinary.DEFAULT_FORMAT_BY_EXTENSION` 的静态映射。
const DEFAULT_FORMAT_BY_EXTENSION: &[(&str, &str)] = &[
    (".mp3", "mp3"),
    (".mp4", "mp4"),
    (".mpg", "mpeg"),
    (".mov", "mov"),
    (".avi", "avi"),
    (".flv", "flv"),
    (".ogg", "ogg"),
    (".opus", "opus"),
    (".mkv", "matroska"),
    (".webm", "webm"),
    (".mpeg", "mpeg"),
    (".aac", "adts"),
    (".wav", "wav"),
    (".m4a", "ipod"),
    (".m4v", "ipod"),
];

/// 对应 `AbstractFFmpegBinary.requiresAdtstoAsc(String)`：format 为 null 返回 false。
pub fn requires_adtsto_asc(format: Option<&str>) -> bool {
    format.is_some_and(|format| {
        ["ipod", "mp4", "m4v", "m4a", "mov", "flv"]
            .iter()
            .any(|value| format.eq_ignore_ascii_case(value))
    })
}

/// 对应 `AbstractFFmpegBinary.getDefaultFormatByFileName(String)`：
/// 从完整文件名开始取最后一个 `.` 后的扩展名转小写查表，未命中则截掉该扩展继续向前查。
pub fn get_default_format_by_file_name(file_name: &str) -> Option<&'static str> {
    let mut check_for_extension = file_name;
    let mut dot_index = check_for_extension.rfind('.');
    while let Some(index) = dot_index {
        if index == 0 {
            break;
        }
        let ext = check_for_extension[index..].to_ascii_lowercase();
        if let Some((_, format)) = DEFAULT_FORMAT_BY_EXTENSION
            .iter()
            .find(|(extension, _)| *extension == ext)
        {
            return Some(format);
        }
        check_for_extension = &check_for_extension[..index];
        dot_index = check_for_extension.rfind('.');
    }
    None
}

/// 对应 `AbstractFFmpegBinary.formatStringToMilliseconds(String)`：
/// 取第一个 `(\d+):(\d+):(\d+)`，换算为毫秒；无匹配返回 0。
pub fn format_string_to_milliseconds(text: &str) -> i64 {
    let pattern = regex::Regex::new(r"(\d+):(\d+):(\d+)").expect("duration regex");
    let Some(captures) = pattern.captures(text) else {
        return 0;
    };
    let (Ok(hours), Ok(minutes), Ok(seconds)) = (
        captures[1].parse::<i64>(),
        captures[2].parse::<i64>(),
        captures[3].parse::<i64>(),
    ) else {
        return 0;
    };
    hours
        .saturating_mul(60 * 60 * 1000)
        .saturating_add(minutes.saturating_mul(60 * 1000))
        .saturating_add(seconds.saturating_mul(1000))
}

fn windows_long_path_prefix(path: &str) -> String {
    if path.len() > 259 {
        format!("\\\\?\\{path}")
    } else {
        path.to_string()
    }
}

fn fill_command_for_platform(
    full_path: &str,
    out: Option<&str>,
    video_in: Option<&str>,
    audio_in: Option<&str>,
    map: &HashMap<String, Vec<String>>,
    mc: &[String],
    windows: bool,
) -> Vec<String> {
    let mut command_line = Vec::with_capacity(mc.len() + 1);
    command_line.push(full_path.to_string());
    let mut video_in = video_in.map(str::to_string);
    let mut audio_in = audio_in.map(str::to_string);
    let mut out = out.map(str::to_string);
    if windows {
        if let Some(value) = video_in.take() {
            video_in = Some(windows_long_path_prefix(&value));
        }
        if let Some(value) = audio_in.take() {
            audio_in = Some(windows_long_path_prefix(&value));
        }
        if let Some(value) = out.take() {
            out = Some(windows_long_path_prefix(&value));
        }
    }
    'main: for item in mc {
        let mut param = item.clone();
        param = param.replace("%video", video_in.as_deref().unwrap_or(""));
        param = param.replace("%audio", audio_in.as_deref().unwrap_or(""));
        param = param.replace("%out", out.as_deref().unwrap_or(""));
        if let Some(values) = map.get(&param) {
            command_line.extend(values.iter().cloned());
            continue 'main;
        }
        command_line.push(param);
    }
    command_line
}

/// 对应 `AbstractFFmpegBinary.fillCommand(String out, String videoIn, String audioIn,
/// HashMap<String, String[]> map, String... mc)`。
///
/// 说明：Java 在 `%out` 占位符存在且 `out == null` 时会抛 `NullPointerException`；
/// 本实现按 video/audio 相同方式用空串替换，避免在纯模型层 panic。
pub fn fill_command(
    full_path: &str,
    out: Option<&str>,
    video_in: Option<&str>,
    audio_in: Option<&str>,
    map: &HashMap<String, Vec<String>>,
    mc: &[String],
) -> Vec<String> {
    fill_command_for_platform(full_path, out, video_in, audio_in, map, mc, cfg!(windows))
}

/// 测试用：显式指定是否按 Windows 路径长度规则加 `\\?\` 前缀。
pub fn fill_command_with_platform(
    full_path: &str,
    out: Option<&str>,
    video_in: Option<&str>,
    audio_in: Option<&str>,
    map: &HashMap<String, Vec<String>>,
    mc: &[String],
    windows: bool,
) -> Vec<String> {
    fill_command_for_platform(full_path, out, video_in, audio_in, map, mc, windows)
}

/// 对应 `FFmpeg.codecToContainer(String)`：仅 `aac` 映射为 `m4a`，其余原样返回。
pub fn codec_to_container(codec: &str) -> &str {
    if codec == "aac" {
        "m4a"
    } else {
        codec
    }
}

/// 对应 `FFmpeg.demuxAudio` 中解析 stderr 的正则
/// `Stream \#0\:(\d+)[^\:]*\: Audio\: ([\w\d]+)`，返回 `(stream_index, codec)`。
pub fn parse_audio_streams(stderr: &str) -> Vec<(String, String)> {
    let pattern = regex::Regex::new(r"Stream \#0\:(\d+)[^\:]*\: Audio\: ([\w\d]+)")
        .expect("audio stream regex");
    pattern
        .captures_iter(stderr)
        .map(|captures| (captures[1].to_string(), captures[2].to_string()))
        .collect()
}

/// 对应 `AbstractFFmpegBinary.isLocalhost(List<String>)`。
pub fn is_localhost_command_line(command_line: &[String]) -> bool {
    command_line.iter().any(|cmd| {
        let lower = cmd.to_ascii_lowercase();
        lower.contains("127.0.0.1")
            || cmd.contains("[::1]")
            || cmd.contains("[0:0:0:0:0:0:0:1]")
            || lower.contains("localhost")
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ffmpeg_exception_fields_match_upstream() {
        let err = FfmpegException::new("plain");
        assert_eq!(err.get_error(), FfmpegErrorKind::Unknown);
        assert_eq!(err.get_stdout(), None);
        assert_eq!(err.get_stderr(), None);
        assert_eq!(err.to_string(), "plain");

        let err = FfmpegException::with_error(
            "bad path",
            Some("out"),
            Some("err"),
            Some(FfmpegErrorKind::PathLength),
        );
        assert_eq!(err.get_error(), FfmpegErrorKind::PathLength);
        assert_eq!(err.get_stdout(), Some("out"));
        assert_eq!(err.get_stderr(), Some("err"));
        assert_eq!(FfmpegErrorKind::DiskFull.as_str(), "DISK_FULL");
    }

    #[test]
    fn ffmpeg_format_helpers_match_upstream() {
        assert!(requires_adtsto_asc(Some("ipod")));
        assert!(requires_adtsto_asc(Some("MP4")));
        assert!(requires_adtsto_asc(Some("M4A")));
        assert!(requires_adtsto_asc(Some("flv")));
        assert!(!requires_adtsto_asc(Some("matroska")));
        assert!(!requires_adtsto_asc(None));

        assert_eq!(get_default_format_by_file_name("clip.mp4"), Some("mp4"));
        assert_eq!(
            get_default_format_by_file_name("clip.unknown.MKV"),
            Some("matroska")
        );
        assert_eq!(
            get_default_format_by_file_name("clip.unknown.mp4"),
            Some("mp4")
        );
        assert_eq!(get_default_format_by_file_name("clip.txt"), None);
        assert_eq!(get_default_format_by_file_name(".mp4"), None);
        assert_eq!(get_default_format_by_file_name("noext"), None);

        assert_eq!(
            format_string_to_milliseconds("Duration: 12:34:56.78, start: 0"),
            45_296_000
        );
        assert_eq!(format_string_to_milliseconds("00:00:01"), 1_000);
        assert_eq!(format_string_to_milliseconds("no duration"), 0);
    }

    #[test]
    fn ffmpeg_fill_command_placeholders_and_maps_match_upstream() {
        let mut map = HashMap::new();
        map.insert(
            "%map".to_string(),
            vec!["-map".to_string(), "0:1".to_string()],
        );
        let mc = vec![
            "-i".to_string(),
            "%audio".to_string(),
            "%map".to_string(),
            "%out".to_string(),
            "-y".to_string(),
        ];
        let command = fill_command(
            "/usr/bin/ffmpeg",
            Some("/tmp/out.m4a"),
            None,
            Some("/tmp/in.mp4"),
            &map,
            &mc,
        );
        assert_eq!(
            command,
            vec![
                "/usr/bin/ffmpeg",
                "-i",
                "/tmp/in.mp4",
                "-map",
                "0:1",
                "/tmp/out.m4a",
                "-y"
            ]
        );

        let video_and_audio = vec!["%video".to_string(), "%audio".to_string()];
        let command = fill_command(
            "ffmpeg",
            None,
            Some("v.mp4"),
            Some("a.webm"),
            &HashMap::new(),
            &video_and_audio,
        );
        assert_eq!(command, vec!["ffmpeg", "v.mp4", "a.webm"]);

        let long_out = format!("/tmp/{}.m4a", "x".repeat(260));
        let windows_command = fill_command_with_platform(
            "ffmpeg.exe",
            Some(&long_out),
            None,
            None,
            &HashMap::new(),
            &["%out".to_string()],
            true,
        );
        assert_eq!(windows_command[1], format!("\\\\?\\{long_out}"));
        let posix_command = fill_command_with_platform(
            "ffmpeg",
            Some(&long_out),
            None,
            None,
            &HashMap::new(),
            &["%out".to_string()],
            false,
        );
        assert_eq!(posix_command[1], long_out);
    }

    #[test]
    fn ffmpeg_audio_stream_and_localhost_helpers_match_upstream() {
        let stderr = "Stream #0:0[0x1](und): Audio: aac (LC)\nStream #0:2[0x2]: Audio: mp3\nStream #0:3: Video: h264";
        assert_eq!(
            parse_audio_streams(stderr),
            vec![
                ("0".to_string(), "aac".to_string()),
                ("2".to_string(), "mp3".to_string())
            ]
        );
        assert_eq!(codec_to_container("aac"), "m4a");
        assert_eq!(codec_to_container("mp3"), "mp3");

        assert!(is_localhost_command_line(&[
            "ffmpeg".to_string(),
            "http://127.0.0.1:8080/x".to_string()
        ]));
        assert!(is_localhost_command_line(&[
            "ffmpeg".to_string(),
            "http://LOCALHOST/x".to_string()
        ]));
        assert!(is_localhost_command_line(&[
            "ffmpeg".to_string(),
            "http://[::1]/x".to_string()
        ]));
        assert!(!is_localhost_command_line(&[
            "ffmpeg".to_string(),
            "http://example.com/x".to_string()
        ]));
    }
}
