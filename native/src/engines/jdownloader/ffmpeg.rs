//! 逐行移植自 JDownloader 2 `src/org/jdownloader/controlling/ffmpeg/FFMpegException.java` 与
//! `AbstractFFmpegBinary.java` 的纯命令/格式解析部分（`fillCommand`、`requiresAdtstoAsc`、
//! `getDefaultFormatByFileName`、`formatStringToMilliseconds`、`demuxAudio` 音频流正则、
//! `codecToContainer`、`isLocalhost`）以及 `AbstractFFmpegBinary` 的 `FLAGTYPE`/`FLAG`
//! 能力标志（OPUS/VORBIS/AV1/WEBM/DASH/HLS 正则与输出判定）。
//! 上游 Copyright (C) 2009 JD-Team support@jdownloader.org（GPL-3.0，按 AGPL-3.0-or-later 兼容移植）。
//! 未移植：进程启动/管道/进度解析/下载代理管道与 FFmpegSetup 配置读写（由执行层按需注入）。

use std::collections::HashMap;
use std::collections::HashSet;
use std::fmt;
use std::io;
use std::path::Path;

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

/// 对应 `AbstractFFmpegBinary.FLAGTYPE`。
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum FfmpegFlagType {
    Lib,
    Format,
    Codec,
}

impl FfmpegFlagType {
    pub const ALL: [FfmpegFlagType; 3] = [
        FfmpegFlagType::Lib,
        FfmpegFlagType::Format,
        FfmpegFlagType::Codec,
    ];

    /// 对应 `getSupported(flagType)` 传给 `execute` 的参数（LIB 无参）。
    pub fn command_args(self) -> &'static [&'static str] {
        match self {
            FfmpegFlagType::Codec => &["-codecs"],
            FfmpegFlagType::Format => &["-formats"],
            FfmpegFlagType::Lib => &[],
        }
    }
}

/// 对应 `AbstractFFmpegBinary.FLAG`（声明顺序、类型与正则原样保留）。
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum FfmpegFlag {
    Opus,
    Vorbis,
    Av1,
    Webm,
    Dash,
    Hls,
}

impl FfmpegFlag {
    pub const ALL: [FfmpegFlag; 6] = [
        FfmpegFlag::Opus,
        FfmpegFlag::Vorbis,
        FfmpegFlag::Av1,
        FfmpegFlag::Webm,
        FfmpegFlag::Dash,
        FfmpegFlag::Hls,
    ];

    pub fn get_type(self) -> FfmpegFlagType {
        match self {
            FfmpegFlag::Opus | FfmpegFlag::Vorbis | FfmpegFlag::Av1 => FfmpegFlagType::Codec,
            FfmpegFlag::Webm | FfmpegFlag::Dash | FfmpegFlag::Hls => FfmpegFlagType::Format,
        }
    }

    pub fn pattern(self) -> &'static str {
        match self {
            FfmpegFlag::Opus => r"D.A...\s*opus",
            FfmpegFlag::Vorbis => r"D.A...\s*vorbis",
            FfmpegFlag::Av1 => r"D.V...\s*av1",
            FfmpegFlag::Webm => r"E\s*(webm|matroska,webm)",
            FfmpegFlag::Dash => r"E\s*dash",
            FfmpegFlag::Hls => r"D\s*(hls|applehttp)",
        }
    }

    /// 对应 `FLAG.isSupported(String)`：Java `Pattern.matcher(string).find()`（非锚定搜索）。
    pub fn is_supported(self, output: &str) -> bool {
        regex::Regex::new(self.pattern())
            .expect("ffmpeg flag pattern")
            .is_match(output)
    }
}

/// 对应 `getSupported(flagType)` 的输出判定部分：只检查该类型的输出是否命中任一 FLAG。
pub fn supported_flags_for_type_from_outputs(
    flag_type: FfmpegFlagType,
    outputs: &[&str],
) -> HashSet<FfmpegFlag> {
    let mut supported = HashSet::new();
    for flag in FfmpegFlag::ALL {
        if flag.get_type() != flag_type {
            continue;
        }
        if outputs.iter().any(|output| flag.is_supported(output)) {
            supported.insert(flag);
        }
    }
    supported
}

/// 对应 `getSupportedFlags()` 的纯输出判定：按 `FfmpegFlagType::ALL` 顺序给出每类 stdout/stderr。
pub fn supported_flags_from_outputs(flag_outputs: &[(&str, &str); 3]) -> HashSet<FfmpegFlag> {
    let mut supported = HashSet::new();
    for (index, flag_type) in FfmpegFlagType::ALL.iter().enumerate() {
        let (stdout, stderr) = flag_outputs[index];
        supported.extend(supported_flags_for_type_from_outputs(
            *flag_type,
            &[stdout, stderr],
        ));
    }
    supported
}

/// 对应 `isSupported(FLAG)` 的多输出判定：stdout/stderr 任一命中即 true。
pub fn flag_supported_in_outputs(flag: FfmpegFlag, stdout: &str, stderr: &str) -> bool {
    flag.is_supported(stdout) || flag.is_supported(stderr)
}

/// 对应 `FFmpegSetup` 的 `@DefaultStringArrayValue` 默认命令（按 `FFmpeg.java` 调用顺序）。
pub const DEFAULT_MUX_TO_MP4_COMMAND: &[&str] = &[
    "-i", "%video", "-i", "%audio", "-map", "0:0", "-c:v", "copy", "-map", "1:0", "-c:a", "copy",
    "-f", "mp4", "%out", "-y",
];
pub const DEFAULT_MUX_TO_MKV_COMMAND: &[&str] = &[
    "-i", "%video", "-i", "%audio", "-map", "0:0", "-c:v", "copy", "-map", "1:0", "-c:a", "copy",
    "-f", "matroska", "%out", "-y",
];
pub const DEFAULT_MUX_TO_WEBM_COMMAND: &[&str] = &[
    "-i", "%video", "-i", "%audio", "-map", "0:0", "-c:v", "copy", "-map", "1:0", "-c:a", "copy",
    "-f", "webm", "%out", "-y",
];
pub const DEFAULT_DASH2_M4A_COMMAND: &[&str] =
    &["-i", "%audio", "-f", "mp4", "-c:a", "copy", "%out", "-y"];
pub const DEFAULT_DASH2_AAC_COMMAND: &[&str] =
    &["-i", "%audio", "-f", "adts", "-c:a", "copy", "%out", "-y"];
pub const DEFAULT_DEMUX2_AAC_COMMAND: &[&str] = &[
    "-i", "%audio", "-vn", "-f", "adts", "-c:a", "copy", "%out", "-y",
];
pub const DEFAULT_DEMUX2_M4A_COMMAND: &[&str] = &[
    "-i", "%audio", "-vn", "-f", "mp4", "-c:a", "copy", "%out", "-y",
];
pub const DEFAULT_DEMUX2_MP3_COMMAND: &[&str] = &[
    "-i", "%audio", "-vn", "-f", "mp3", "-c:a", "copy", "%out", "-y",
];
pub const DEFAULT_DEMUX_AND_CONVERT2_OGG_COMMAND: &[&str] = &[
    "-i",
    "%audio",
    "-vn",
    "-f",
    "ogg",
    "-acodec",
    "libvorbis",
    "-aq",
    "4",
    "%out",
    "-y",
];
pub const DEFAULT_DEMUX_GENERIC_COMMAND: &[&str] = &[
    "-i", "%audio", "%map", "-acodec", "copy", "-vn", "%out", "-y",
];
pub const DEFAULT_DASH2_OPUS_AUDIO_COMMAND: &[&str] =
    &["-i", "%audio", "-f", "opus", "-c:a", "copy", "%out", "-y"];
pub const DEFAULT_DASH2_OGG_AUDIO_COMMAND: &[&str] =
    &["-i", "%audio", "-f", "ogg", "-c:a", "copy", "%out", "-y"];

/// 对应 `FFmpegSetup` 可覆盖的命令配置（默认值来自上游 `@DefaultStringArrayValue`）。
/// `binary_path` 对应 `FFmpeg.getFullPath()`（上游默认由安装器解析，本模型由调用方注入）。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FfmpegCommands {
    pub binary_path: String,
    pub mux_to_mp4: Vec<String>,
    pub mux_to_mkv: Vec<String>,
    pub mux_to_webm: Vec<String>,
    pub dash2_m4a: Vec<String>,
    pub dash2_aac: Vec<String>,
    pub demux2_aac: Vec<String>,
    pub demux2_m4a: Vec<String>,
    pub demux2_mp3: Vec<String>,
    pub demux_and_convert2_ogg: Vec<String>,
    pub demux_generic: Vec<String>,
    pub dash2_opus_audio: Vec<String>,
    pub dash2_ogg_audio: Vec<String>,
}

fn strings(items: &[&str]) -> Vec<String> {
    items.iter().map(|value| (*value).to_string()).collect()
}

impl FfmpegCommands {
    pub fn new(binary_path: impl Into<String>) -> Self {
        Self {
            binary_path: binary_path.into(),
            mux_to_mp4: strings(DEFAULT_MUX_TO_MP4_COMMAND),
            mux_to_mkv: strings(DEFAULT_MUX_TO_MKV_COMMAND),
            mux_to_webm: strings(DEFAULT_MUX_TO_WEBM_COMMAND),
            dash2_m4a: strings(DEFAULT_DASH2_M4A_COMMAND),
            dash2_aac: strings(DEFAULT_DASH2_AAC_COMMAND),
            demux2_aac: strings(DEFAULT_DEMUX2_AAC_COMMAND),
            demux2_m4a: strings(DEFAULT_DEMUX2_M4A_COMMAND),
            demux2_mp3: strings(DEFAULT_DEMUX2_MP3_COMMAND),
            demux_and_convert2_ogg: strings(DEFAULT_DEMUX_AND_CONVERT2_OGG_COMMAND),
            demux_generic: strings(DEFAULT_DEMUX_GENERIC_COMMAND),
            dash2_opus_audio: strings(DEFAULT_DASH2_OPUS_AUDIO_COMMAND),
            dash2_ogg_audio: strings(DEFAULT_DASH2_OGG_AUDIO_COMMAND),
        }
    }
}

impl Default for FfmpegCommands {
    fn default() -> Self {
        Self::new("ffmpeg")
    }
}

fn contains_ignore_case(haystack: &str, needle: &str) -> bool {
    haystack
        .to_ascii_lowercase()
        .contains(&needle.to_ascii_lowercase())
}

/// 对应 `AbstractFFmpegBinary.runCommand` 退出码非 0 时的 stderr 分类（顺序与上游一致）。
pub fn classify_ffmpeg_failure(stdout: &str, stderr: &str) -> FfmpegException {
    if contains_ignore_case(stderr, "No such file or directory")
        || contains_ignore_case(stderr, "Invalid argument")
    {
        FfmpegException::with_error(
            "FFmpeg Failed: path too long?",
            Some(stdout),
            Some(stderr),
            Some(FfmpegErrorKind::PathLength),
        )
    } else if contains_ignore_case(stderr, "Unrecognized option 'c:v'")
        || contains_ignore_case(stderr, "Unrecognized option '-c:v'")
    {
        FfmpegException::with_error(
            "FFmpeg Failed: version too old",
            Some(stdout),
            Some(stderr),
            Some(FfmpegErrorKind::TooOld),
        )
    } else if contains_ignore_case(stderr, "No space left on device")
        && contains_ignore_case(stderr, "Error writing")
    {
        FfmpegException::with_error(
            "FFmpeg Failed: disk full",
            Some(stdout),
            Some(stderr),
            Some(FfmpegErrorKind::DiskFull),
        )
    } else if contains_ignore_case(stderr, ": Protocol not found'")
        || contains_ignore_case(stderr, "Did you mean file:http")
    {
        FfmpegException::with_error(
            "FFmpeg Failed: version does not support http protocol",
            Some(stdout),
            Some(stderr),
            Some(FfmpegErrorKind::Incompatible),
        )
    } else {
        FfmpegException::with_outputs("FFmpeg Failed", Some(stdout), Some(stderr))
    }
}

/// 对应 `FFmpeg.isCompatible()` 中的 Windows 7 以下二进制 SHA-256 黑名单
/// （原样保留上游两个小写十六进制摘要，比较时忽略大小写）。
pub const WINDOWS_PRE7_BLOCKED_FFMPEG_SHA256: [&str; 2] = [
    "4d41c2db307db1e6639915aa480b363546ada1990d2fd143680a3673483f3a72",
    "a26f910d561aa3a6a8e2ce70b5dba79e0639fb93eb77b3c2bf1c915901ecbe3e",
];

/// 计算文件 SHA-256（十六进制小写）；读取失败返回 `None`（上游 `Hash.getFileHash` 返回 null）。
pub fn sha256_file_hex(path: &Path) -> Option<String> {
    use sha2::{Digest, Sha256};
    use std::io::Read;
    let mut file = std::fs::File::open(path).ok()?;
    let mut hasher = Sha256::new();
    let mut buffer = [0u8; 64 * 1024];
    loop {
        let read = file.read(&mut buffer).ok()?;
        if read == 0 {
            break;
        }
        hasher.update(&buffer[..read]);
    }
    let digest = hasher.finalize();
    let mut out = String::with_capacity(digest.len() * 2);
    for byte in digest {
        use std::fmt::Write as _;
        let _ = write!(&mut out, "{byte:02x}");
    }
    Some(out)
}

/// 对应 `FFmpeg.isCompatible()`：仅 Windows 且系统低于 Windows 7 时检查二进制 SHA-256，
/// 命中黑名单返回 false；其余情况（含无法读取/计算摘要）返回 true。
pub fn is_ffmpeg_hash_compatible(
    is_windows: bool,
    at_least_windows_7: bool,
    sha256: Option<&str>,
) -> bool {
    if is_windows && !at_least_windows_7 {
        if let Some(sha256) = sha256 {
            if WINDOWS_PRE7_BLOCKED_FFMPEG_SHA256
                .iter()
                .any(|blocked| sha256.eq_ignore_ascii_case(blocked))
            {
                return false;
            }
        }
    }
    true
}

/// 文件路径版本：仅在需要时读取并计算 SHA-256 后沿用 `is_ffmpeg_hash_compatible`。
pub fn is_ffmpeg_binary_compatible(
    is_windows: bool,
    at_least_windows_7: bool,
    binary_path: Option<&Path>,
) -> bool {
    let sha256 = if is_windows && !at_least_windows_7 {
        binary_path.and_then(sha256_file_hex)
    } else {
        None
    };
    is_ffmpeg_hash_compatible(is_windows, at_least_windows_7, sha256.as_deref())
}

/// 对应 `runCommand` 的退出码处理：0 返回 stdout，否则按 stderr 分类抛 `FFmpegException`。
pub fn check_ffmpeg_exit(
    exit_code: i32,
    stdout: &str,
    stderr: &str,
) -> Result<String, FfmpegException> {
    if exit_code == 0 {
        Ok(stdout.to_string())
    } else {
        Err(classify_ffmpeg_failure(stdout, stderr))
    }
}

/// 对应 `runCommand` 中 `Duration\: (.*?).?\d*?\, start` + `formatStringToMilliseconds`。
pub fn parse_ffmpeg_duration_ms(stderr: &str) -> Option<i64> {
    let pattern = regex::Regex::new(r"Duration\: (.*?).?\d*?\, start").expect("duration pattern");
    pattern
        .captures(stderr)
        .map(|captures| format_string_to_milliseconds(&captures[1]))
}

/// 对应 `runCommand` 中 `time=(.*?).?\d*? ` 的 `getColumn(0)` 末项 + `formatStringToMilliseconds`。
pub fn parse_ffmpeg_progress_time_ms(stderr: &str) -> Option<i64> {
    let pattern = regex::Regex::new(r"time=(.*?).?\d*? ").expect("progress time pattern");
    pattern
        .captures_iter(stderr)
        .last()
        .map(|captures| format_string_to_milliseconds(&captures[1]))
}

/// 对应 `FFmpeg.moveFile(File dest, File source)`：源必须存在；目标删除失败且仍存在时报错；
/// 随后把源复制到目标（上游未删除源文件）。
pub fn move_file(dest: &Path, source: &Path) -> io::Result<()> {
    if !source.is_file() {
        return Err(io::Error::new(
            io::ErrorKind::NotFound,
            format!("source:{}", source.display()),
        ));
    }
    if dest.exists() && fs_remove_file(dest).is_err() {
        return Err(io::Error::new(
            io::ErrorKind::Other,
            format!("cannot delete dest:{}", dest.display()),
        ));
    }
    std::fs::copy(source, dest).map(|_| ())
}

fn fs_remove_file(path: &Path) -> io::Result<()> {
    std::fs::remove_file(path)
}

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
    #[test]
    fn ffmpeg_failure_classification_matches_upstream_order() {
        let err = classify_ffmpeg_failure("out", "No such file or directory: /x");
        assert_eq!(err.get_error(), FfmpegErrorKind::PathLength);
        assert_eq!(err.message, "FFmpeg Failed: path too long?");
        assert_eq!(err.get_stdout(), Some("out"));
        assert_eq!(err.get_stderr(), Some("No such file or directory: /x"));

        let err = classify_ffmpeg_failure("", "Unrecognized option '-c:v'");
        assert_eq!(err.get_error(), FfmpegErrorKind::TooOld);
        let err = classify_ffmpeg_failure("", "No space left on device\nError writing frame");
        assert_eq!(err.get_error(), FfmpegErrorKind::DiskFull);
        let err = classify_ffmpeg_failure("", "Did you mean file:http?");
        assert_eq!(err.get_error(), FfmpegErrorKind::Incompatible);
        let err = classify_ffmpeg_failure("out", "something else");
        assert_eq!(err.get_error(), FfmpegErrorKind::Unknown);
        assert_eq!(err.message, "FFmpeg Failed");

        assert_eq!(check_ffmpeg_exit(0, "ok", "").unwrap(), "ok");
        assert_eq!(
            check_ffmpeg_exit(1, "", "Invalid argument")
                .unwrap_err()
                .get_error(),
            FfmpegErrorKind::PathLength
        );
    }

    #[test]
    fn ffmpeg_progress_parsers_and_default_commands_match_upstream() {
        let line = "  Duration: 00:01:23.45, start: 0.000000, bitrate: 1234 kb/s";
        assert_eq!(parse_ffmpeg_duration_ms(line), Some(83_000));
        let progress = "frame= 12 time=00:00:05.67 bitrate=10k time=00:00:07.89 speed=1x";
        assert_eq!(parse_ffmpeg_progress_time_ms(progress), Some(7_000));
        assert_eq!(parse_ffmpeg_duration_ms("no duration"), None);
        assert_eq!(parse_ffmpeg_progress_time_ms("no time"), None);

        let commands = FfmpegCommands::default();
        assert_eq!(commands.binary_path, "ffmpeg");
        assert_eq!(commands.mux_to_mp4, strings(DEFAULT_MUX_TO_MP4_COMMAND));
        assert_eq!(
            commands.demux_generic,
            vec!["-i", "%audio", "%map", "-acodec", "copy", "-vn", "%out", "-y"]
        );
        assert_eq!(
            commands.demux2_mp3,
            vec!["-i", "%audio", "-vn", "-f", "mp3", "-c:a", "copy", "%out", "-y"]
        );
        let custom = FfmpegCommands::new("/opt/ffmpeg");
        assert_eq!(custom.binary_path, "/opt/ffmpeg");
    }

    #[test]
    fn ffmpeg_move_file_matches_upstream_copy_semantics() {
        let base = std::env::temp_dir().join(format!(
            "qw_jd_ffmpeg_move_{}_{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&base).unwrap();
        let source = base.join("source.bin");
        let dest = base.join("dest.bin");
        std::fs::write(&source, b"payload").unwrap();
        std::fs::write(&dest, b"old").unwrap();
        move_file(&dest, &source).unwrap();
        assert_eq!(std::fs::read(&dest).unwrap(), b"payload");
        assert!(source.exists(), "upstream moveFile copies and keeps source");

        let missing = base.join("missing.bin");
        let err = move_file(&dest, &missing).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::NotFound);
        std::fs::remove_dir_all(&base).unwrap();
    }

    #[test]
    fn ffmpeg_binary_compatibility_checks_windows_pre7_hash_blacklist() {
        let blocked = WINDOWS_PRE7_BLOCKED_FFMPEG_SHA256[0];
        let other = WINDOWS_PRE7_BLOCKED_FFMPEG_SHA256[1];
        assert_eq!(WINDOWS_PRE7_BLOCKED_FFMPEG_SHA256.len(), 2);
        assert!(is_ffmpeg_binary_compatible(
            true,
            false,
            Some(Path::new("/no/such/ffmpeg"))
        ));
        // 黑名单摘要比较忽略大小写，命中任一条即不兼容。
        assert!(!is_ffmpeg_hash_compatible(true, false, Some(blocked)));
        assert!(!is_ffmpeg_hash_compatible(
            true,
            false,
            Some(&blocked.to_ascii_uppercase())
        ));
        assert!(!is_ffmpeg_hash_compatible(
            true,
            false,
            Some(&other.to_ascii_uppercase())
        ));
        assert!(is_ffmpeg_hash_compatible(
            true,
            false,
            Some("0000000000000000000000000000000000000000000000000000000000000000")
        ));
        assert!(is_ffmpeg_hash_compatible(true, true, Some(blocked)));
        assert!(is_ffmpeg_hash_compatible(false, false, Some(blocked)));
        assert!(is_ffmpeg_binary_compatible(false, false, None));
        assert!(is_ffmpeg_binary_compatible(true, true, None));
        assert!(is_ffmpeg_binary_compatible(true, false, None));
        assert_eq!(blocked.len(), 64);
        assert_eq!(other.len(), 64);
    }
    #[test]
    fn ffmpeg_flag_patterns_and_output_matching_match_upstream() {
        let codecs = " DEA.L. opus                  Opus (Opus Audio)\n DEA.L. vorbis                Vorbis\n DEV.L. av1                   Alliance for Open Media AV1\n";
        let formats = " DE dash         DASH Muxer\n DE matroska,webm  Matroska / WebM\n D  hls,applehttp HLS Apple HTTP Live Streaming\n";
        assert!(FfmpegFlag::Opus.is_supported(codecs));
        assert!(FfmpegFlag::Vorbis.is_supported(codecs));
        assert!(FfmpegFlag::Av1.is_supported(codecs));
        assert!(FfmpegFlag::Dash.is_supported(formats));
        assert!(FfmpegFlag::Webm.is_supported(formats));
        assert!(FfmpegFlag::Hls.is_supported(formats));
        // 非锚定搜索：上下文中出现即命中；缺 D 的 E 行不能命中 HLS。
        assert!(FfmpegFlag::Hls.is_supported("prefix HLS line:  D  hls  suffix"));
        assert!(!FfmpegFlag::Hls.is_supported(" E  hls"));
        assert!(!FfmpegFlag::Dash.is_supported(" D  hls,applehttp"));
        // stdout/stderr 任一命中即可。
        assert!(flag_supported_in_outputs(FfmpegFlag::Opus, "", codecs));
        assert!(!flag_supported_in_outputs(
            FfmpegFlag::Vorbis,
            "",
            " D  hls"
        ));
        let codec_set = supported_flags_for_type_from_outputs(FfmpegFlagType::Codec, &[codecs, ""]);
        assert_eq!(
            codec_set,
            HashSet::from([FfmpegFlag::Opus, FfmpegFlag::Vorbis, FfmpegFlag::Av1])
        );
        let all = supported_flags_from_outputs(&[("", ""), (formats, ""), ("", codecs)]);
        assert_eq!(all.len(), 6);
        assert!(all.contains(&FfmpegFlag::Webm));
        assert!(all.contains(&FfmpegFlag::Av1));
        assert!(supported_flags_from_outputs(&[("", ""), ("", ""), ("", "")]).is_empty());
    }
}
