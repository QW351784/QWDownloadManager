//! 逐行移植自 JDownloader 2 `src/org/jdownloader/controlling/ffmpeg/FFprobe.java` 与
//! `ffmpeg/json/{StreamInfo,Stream,Format,Tags,StreamTags}.java` 的纯命令构造、JSON 模型与解析部分。
//! 上游 Copyright (C) 2009 JD-Team support@jdownloader.org（GPL-3.0，按 AGPL-3.0-or-later 兼容移植）。
//! 未移植：`AbstractFFmpegBinary` 管道/进程服务器（`HttpServer`、`initPipe`/`closePipe`）；
//! `isCompatible` 的 Windows 7 以下二进制 SHA-256 黑名单与 `is_available` 已接入，进程执行经
//! `FfmpegCommandRunner` 注入（`Ffprobe`）。

use std::path::Path;

use serde::{Deserialize, Serialize};

use super::ffmpeg_runner::FfmpegCommandRunner;
use super::unique_alltime_id::UniqueAlltimeID;

/// 对应 `FFprobe.getStreamInfo` 命令行固定参数（15 秒 analyze 时长、JSON 输出）。
pub const FFPROBE_LOGLEVEL: &str = "48";
pub const FFPROBE_ANALYZEDURATION_US: &str = "15000000";

/// 对应 `FFprobe.isCompatible()` 的 Windows 7 以下二进制 SHA-256 黑名单。
pub const WINDOWS_PRE7_BLOCKED_FFPROBE_SHA256: [&str; 2] = [
    "d88cc4d2cf122c98e26a3cce9bb0457e97e6445da02b2874b8a407c5fe95c4b8",
    "d740da4d80d7add22c3538918ab35f62725df920fa9631035678330ec6b9b31a",
];

/// 对应 `FFprobe.isCompatible()` 的哈希判定部分（大小写不敏感，仅 Windows 低于 Win7 生效）。
pub fn is_ffprobe_hash_compatible(
    is_windows: bool,
    at_least_windows_7: bool,
    sha256: Option<&str>,
) -> bool {
    if is_windows && !at_least_windows_7 {
        if let Some(sha256) = sha256 {
            if WINDOWS_PRE7_BLOCKED_FFPROBE_SHA256
                .iter()
                .any(|blocked| sha256.eq_ignore_ascii_case(blocked))
            {
                return false;
            }
        }
    }
    true
}

/// 文件路径版本：仅在 Windows 低于 Win7 时读取并计算 SHA-256。
pub fn is_ffprobe_binary_compatible(
    is_windows: bool,
    at_least_windows_7: bool,
    binary_path: &Path,
) -> bool {
    let sha256 = if is_windows && !at_least_windows_7 {
        super::ffmpeg::sha256_file_hex(binary_path)
    } else {
        None
    };
    is_ffprobe_hash_compatible(is_windows, at_least_windows_7, sha256.as_deref())
}

/// 对应 `HttpServer` 运行中时 `FFprobe` 将地址重写到本地代理 HTTP 服务。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FfprobeProxy {
    /// 对应 `server.getServerAddress()`，不含 scheme（如 `127.0.0.1:8080`）。
    pub server_address: String,
    /// 对应 `this.processID = new UniqueAlltimeID().getID()`。
    pub process_id: i64,
}

impl FfprobeProxy {
    pub fn input_url(&self, url: &str) -> String {
        if url.to_ascii_lowercase().ends_with(".m3u8") {
            format!("http://{}/m3u8?id={}", self.server_address, self.process_id)
        } else {
            format!(
                "http://{}/download?id={}&url={}",
                self.server_address,
                self.process_id,
                super::account_controller::java_url_encode(url)
            )
        }
    }
}

/// 对应 `FFprobe.getStreamInfo(String)` 的完整命令行：
/// `<fullPath> -loglevel 48 -show_format -show_streams -analyzeduration 15000000 -of json -i <input>`。
/// `proxy` 仅在对应上游 `server != null && server.isRunning()` 时传入。
pub fn ffprobe_command_line(
    full_path: &str,
    url: &str,
    proxy: Option<&FfprobeProxy>,
) -> Vec<String> {
    let input = match proxy {
        Some(proxy) => proxy.input_url(url),
        None => url.to_string(),
    };
    vec![
        full_path.to_string(),
        "-loglevel".to_string(),
        FFPROBE_LOGLEVEL.to_string(),
        "-show_format".to_string(),
        "-show_streams".to_string(),
        "-analyzeduration".to_string(),
        FFPROBE_ANALYZEDURATION_US.to_string(),
        "-of".to_string(),
        "json".to_string(),
        "-i".to_string(),
        input,
    ]
}

/// 对应 `ffmpeg/json/Tags.java`。
#[derive(Clone, Debug, Default, Deserialize, Serialize, PartialEq, Eq)]
#[serde(default)]
pub struct FfprobeTags {
    pub major_brand: Option<String>,
    pub minor_version: Option<String>,
    pub compatible_brands: Option<String>,
    pub creation_time: Option<String>,
    pub title: Option<String>,
    pub artist: Option<String>,
    pub album: Option<String>,
}

/// 对应 `ffmpeg/json/StreamTags.java`。
#[derive(Clone, Debug, Default, Deserialize, Serialize, PartialEq, Eq)]
#[serde(default)]
pub struct FfprobeStreamTags {
    pub creation_time: Option<String>,
    pub language: Option<String>,
    pub handler_name: Option<String>,
}

/// 对应 `ffmpeg/json/Format.java`（含 `parseDuration`/`parseBitrate`/`parseSize` 容错）。
#[derive(Clone, Debug, Default, Deserialize, Serialize, PartialEq, Eq)]
#[serde(default)]
pub struct FfprobeFormat {
    pub tags: Option<FfprobeTags>,
    pub nb_streams: i32,
    pub format_name: Option<String>,
    pub format_long_name: Option<String>,
    pub duration: Option<String>,
    pub size: Option<String>,
    pub bit_rate: Option<String>,
}

impl FfprobeFormat {
    pub fn get_tags(&self) -> Option<&FfprobeTags> {
        self.tags.as_ref()
    }

    pub fn get_nb_streams(&self) -> i32 {
        self.nb_streams
    }

    pub fn get_format_name(&self) -> Option<&str> {
        self.format_name.as_deref()
    }

    pub fn get_format_long_name(&self) -> Option<&str> {
        self.format_long_name.as_deref()
    }

    pub fn get_duration(&self) -> Option<&str> {
        self.duration.as_deref()
    }

    pub fn get_size(&self) -> Option<&str> {
        self.size.as_deref()
    }

    pub fn get_bit_rate(&self) -> Option<&str> {
        self.bit_rate.as_deref()
    }

    /// 对应 `Format.parseDuration()`：秒字符串×1000 截断为毫秒，失败返回 -1。
    pub fn parse_duration(&self) -> i64 {
        self.duration
            .as_deref()
            .and_then(|value| value.parse::<f64>().ok())
            .map(|value| (value * 1000.0) as i64)
            .unwrap_or(-1)
    }

    pub fn parse_bitrate(&self) -> i32 {
        self.bit_rate
            .as_deref()
            .and_then(|value| value.parse::<i32>().ok())
            .unwrap_or(-1)
    }

    pub fn parse_size(&self) -> i64 {
        self.size
            .as_deref()
            .and_then(|value| value.parse::<i64>().ok())
            .unwrap_or(-1)
    }
}

/// 对应 `ffmpeg/json/Stream.java`（含 duration/bitrate/sample_rate/frame_rate/pixel_aspect 解析）。
#[derive(Clone, Debug, Default, Deserialize, Serialize, PartialEq, Eq)]
#[serde(default)]
pub struct FfprobeStream {
    pub channels: i32,
    pub tags: Option<FfprobeStreamTags>,
    pub codec_name: Option<String>,
    pub codec_long_name: Option<String>,
    pub sample_aspect_ratio: Option<String>,
    pub codec_time_base: Option<String>,
    pub codec_tag_string: Option<String>,
    pub is_avc: Option<String>,
    pub index: i32,
    pub level: i32,
    pub r_frame_rate: Option<String>,
    pub avg_frame_rate: Option<String>,
    pub display_aspect_ratio: Option<String>,
    pub profile: Option<String>,
    pub width: i32,
    pub height: i32,
    pub codec_type: Option<String>,
    pub sample_rate: Option<String>,
    pub duration: Option<String>,
    pub bit_rate: Option<String>,
}

impl FfprobeStream {
    pub fn get_tags(&self) -> Option<&FfprobeStreamTags> {
        self.tags.as_ref()
    }

    pub fn get_codec_long_name(&self) -> Option<&str> {
        self.codec_long_name.as_deref()
    }

    pub fn get_codec_name(&self) -> Option<&str> {
        self.codec_name.as_deref()
    }

    pub fn get_sample_aspect_ratio(&self) -> Option<&str> {
        self.sample_aspect_ratio.as_deref()
    }

    pub fn get_codec_time_base(&self) -> Option<&str> {
        self.codec_time_base.as_deref()
    }

    pub fn get_codec_tag_string(&self) -> Option<&str> {
        self.codec_tag_string.as_deref()
    }

    pub fn get_is_avc(&self) -> Option<&str> {
        self.is_avc.as_deref()
    }

    pub fn get_r_frame_rate(&self) -> Option<&str> {
        self.r_frame_rate.as_deref()
    }

    pub fn get_avg_frame_rate(&self) -> Option<&str> {
        self.avg_frame_rate.as_deref()
    }

    pub fn get_display_aspect_ratio(&self) -> Option<&str> {
        self.display_aspect_ratio.as_deref()
    }

    pub fn get_profile(&self) -> Option<&str> {
        self.profile.as_deref()
    }

    pub fn get_codec_type(&self) -> Option<&str> {
        self.codec_type.as_deref()
    }

    pub fn get_sample_rate(&self) -> Option<&str> {
        self.sample_rate.as_deref()
    }

    pub fn get_duration(&self) -> Option<&str> {
        self.duration.as_deref()
    }

    pub fn get_bit_rate(&self) -> Option<&str> {
        self.bit_rate.as_deref()
    }

    /// 对应 `Stream.parseDuration()`：double 秒直接截断为 int，失败返回 -1。
    pub fn parse_duration(&self) -> i32 {
        self.duration
            .as_deref()
            .and_then(|value| value.parse::<f64>().ok())
            .map(|value| value as i32)
            .unwrap_or(-1)
    }

    pub fn parse_bitrate(&self) -> i32 {
        self.bit_rate
            .as_deref()
            .and_then(|value| value.parse::<i32>().ok())
            .unwrap_or(-1)
    }

    pub fn parse_sampling_rate(&self) -> i32 {
        self.sample_rate
            .as_deref()
            .and_then(|value| value.parse::<i32>().ok())
            .unwrap_or(-1)
    }

    /// 对应 `Stream.parseFrameRate()`：按 `/` 拆分，两段取两段，否则分母补 1。
    pub fn parse_frame_rate(&self) -> Option<[i32; 2]> {
        let value = self.avg_frame_rate.as_deref()?;
        parse_ratio(value, '/')
    }

    /// 对应 `Stream.parsePixelAspectRatio()`：按 `:` 拆分，两段取两段，否则分母补 1。
    pub fn parse_pixel_aspect_ratio(&self) -> Option<[i32; 2]> {
        let value = self.sample_aspect_ratio.as_deref()?;
        parse_ratio(value, ':')
    }
}

fn parse_ratio(value: &str, separator: char) -> Option<[i32; 2]> {
    let parts: Vec<&str> = value.split(separator).collect();
    if parts.len() == 2 || parts.len() == 1 {
        let first = parts[0].parse::<i32>().ok()?;
        let second = if parts.len() == 2 {
            parts[1].parse::<i32>().ok()?
        } else {
            1
        };
        Some([first, second])
    } else {
        // 上游 `sp.length == 2` 为 false 时仍取 sp[0] 与 1。
        let first = parts.first()?.parse::<i32>().ok()?;
        Some([first, 1])
    }
}

/// 对应 `ffmpeg/json/StreamInfo.java`。
#[derive(Clone, Debug, Default, Deserialize, Serialize, PartialEq, Eq)]
#[serde(default)]
pub struct FfprobeStreamInfo {
    pub streams: Vec<FfprobeStream>,
    pub format: Option<FfprobeFormat>,
}

impl FfprobeStreamInfo {
    pub fn get_streams(&self) -> &[FfprobeStream] {
        &self.streams
    }

    pub fn get_format(&self) -> Option<&FfprobeFormat> {
        self.format.as_ref()
    }

    fn get_streams_by_type(&self, codec_type: &str) -> Vec<&FfprobeStream> {
        self.streams
            .iter()
            .filter(|stream| {
                stream
                    .codec_type
                    .as_deref()
                    .map(|value| value.eq_ignore_ascii_case(codec_type))
                    .unwrap_or(false)
            })
            .collect()
    }

    pub fn get_video_streams(&self) -> Vec<&FfprobeStream> {
        self.get_streams_by_type("video")
    }

    pub fn get_audio_streams(&self) -> Vec<&FfprobeStream> {
        self.get_streams_by_type("audio")
    }

    /// 对应 `JSonStorage.restoreFromString(ret, TypeRef<StreamInfo>)`：
    /// JSON 解析失败返回 `None`（上游由调用方 catch 后返回 null）。
    pub fn parse(json: &str) -> Option<Self> {
        serde_json::from_str(json).ok()
    }
}

/// 辅助：将外部 `HashMap` 标签转换为对应 `FfprobeTags`（JSON 中未列字段会忽略）。
pub fn parse_stream_info_json(json: &str) -> Option<FfprobeStreamInfo> {
    FfprobeStreamInfo::parse(json)
}

/// 对应 `FFprobe`：持有 `binaryPathProbe`，`getStreamInfo` 经 `FfmpegCommandRunner`
/// 执行命令行并解析 JSON；任何不可用/执行失败/解析失败按上游返回 `None`。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Ffprobe {
    pub binary_path: String,
}

impl Ffprobe {
    pub fn new(binary_path: impl Into<String>) -> Self {
        Self {
            binary_path: binary_path.into(),
        }
    }

    pub fn get_full_path(&self) -> &str {
        &self.binary_path
    }

    /// 对应 `AbstractFFmpegBinary.getFullPath()` 的路径校验/规范化分支。
    pub fn resolve_full_path(&self, resource_dir: Option<&Path>) -> Option<String> {
        super::ffmpeg_setup::resolve_binary_full_path(self.get_full_path(), resource_dir)
    }

    pub fn is_available(&self) -> bool {
        Path::new(self.get_full_path()).is_file()
    }

    /// 对应 `FFprobe.isCompatible()`：当前平台下（现代 Windows/Linux/macOS）不触发
    /// 预 Win7 哈希黑名单，跨平台判定可用 `is_ffprobe_binary_compatible`。
    pub fn is_compatible(&self) -> bool {
        is_ffprobe_binary_compatible(cfg!(windows), true, Path::new(self.get_full_path()))
    }

    /// 对应 `FFprobe.getStreamInfo(String)`：
    /// `server_address` 仅在 `HttpServer` 运行中时传入，每次调用分配新的 `processID`。
    /// 需 `isAvailable()` 且 `isCompatible()` 才执行。
    pub fn get_stream_info<R: FfmpegCommandRunner>(
        &self,
        runner: &mut R,
        url: &str,
        server_address: Option<&str>,
    ) -> Option<FfprobeStreamInfo> {
        if !self.is_available() || !self.is_compatible() {
            return None;
        }
        let proxy = server_address.map(|address| FfprobeProxy {
            server_address: address.to_string(),
            process_id: UniqueAlltimeID::new().get_id(),
        });
        let command_line = ffprobe_command_line(self.get_full_path(), url, proxy.as_ref());
        let ret = runner.run_command(None, &command_line).ok()?;
        FfprobeStreamInfo::parse(&ret)
    }

    /// 对应 `FFprobe.getStreamInfo(File dummy)`：`None` 直接返回 `None`。
    pub fn get_stream_info_file<R: FfmpegCommandRunner>(
        &self,
        runner: &mut R,
        file: Option<&Path>,
        server_address: Option<&str>,
    ) -> Option<FfprobeStreamInfo> {
        let file = file?;
        self.get_stream_info(runner, &file.to_string_lossy(), server_address)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const SAMPLE: &str = r#"{
        "streams": [
            {"index":0,"codec_name":"h264","codec_long_name":"H.264 / AVC","codec_type":"video","width":1920,"height":1080,"sample_aspect_ratio":"1:1","avg_frame_rate":"30000/1001","duration":"12.345","bit_rate":"5000000","tags":{"language":"und","handler_name":"VideoHandler"}},
            {"index":1,"codec_name":"aac","codec_type":"audio","channels":2,"sample_rate":"48000","duration":"12.500","bit_rate":"128000"}
        ],
        "format": {"nb_streams":2,"format_name":"mov,mp4,m4a,3gp,3g2,mj2","format_long_name":"QuickTime / MOV","duration":"12.500000","size":"12345678","bit_rate":"7901236","tags":{"major_brand":"isom","minor_version":"512","compatible_brands":"isomiso2avc1mp41","title":"demo"}}
    }"#;

    #[test]
    fn command_line_matches_upstream_direct_url() {
        let args = ffprobe_command_line("/usr/bin/ffprobe", "https://example.com/video.m3u8", None);
        assert_eq!(
            args,
            vec![
                "/usr/bin/ffprobe",
                "-loglevel",
                "48",
                "-show_format",
                "-show_streams",
                "-analyzeduration",
                "15000000",
                "-of",
                "json",
                "-i",
                "https://example.com/video.m3u8"
            ]
        );
    }

    #[test]
    fn command_line_proxy_rewrites_m3u8_and_encodes_url() {
        let proxy = FfprobeProxy {
            server_address: "127.0.0.1:8080".to_string(),
            process_id: 42,
        };
        let hls = ffprobe_command_line(
            "/usr/bin/ffprobe",
            "https://example.com/a/b.M3U8",
            Some(&proxy),
        );
        assert_eq!(hls.last().unwrap(), "http://127.0.0.1:8080/m3u8?id=42");
        let mp4 = ffprobe_command_line(
            "/usr/bin/ffprobe",
            "https://example.com/a b.mp4?x=1&y=~",
            Some(&proxy),
        );
        assert_eq!(
            mp4.last().unwrap(),
            "http://127.0.0.1:8080/download?id=42&url=https%3A%2F%2Fexample.com%2Fa+b.mp4%3Fx%3D1%26y%3D%7E"
        );
    }

    #[test]
    fn parses_stream_info_and_filters_case_insensitively() {
        let info = parse_stream_info_json(SAMPLE).unwrap();
        assert_eq!(info.get_streams().len(), 2);
        assert_eq!(info.get_video_streams().len(), 1);
        assert_eq!(info.get_audio_streams().len(), 1);
        let video = info.get_video_streams()[0];
        assert_eq!(video.index, 0);
        assert_eq!(video.get_codec_name(), Some("h264"));
        assert_eq!(video.width, 1920);
        assert_eq!(video.height, 1080);
        assert_eq!(video.get_sample_aspect_ratio(), Some("1:1"));
        assert_eq!(video.parse_frame_rate(), Some([30000, 1001]));
        assert_eq!(video.parse_pixel_aspect_ratio(), Some([1, 1]));
        assert_eq!(video.parse_duration(), 12);
        assert_eq!(video.parse_bitrate(), 5_000_000);
        assert_eq!(
            video
                .get_tags()
                .and_then(|tags| tags.handler_name.as_deref()),
            Some("VideoHandler")
        );
        let audio = info.get_audio_streams()[0];
        assert_eq!(audio.channels, 2);
        assert_eq!(audio.parse_sampling_rate(), 48_000);
        let format = info.get_format().unwrap();
        assert_eq!(format.get_nb_streams(), 2);
        assert_eq!(format.get_format_name(), Some("mov,mp4,m4a,3gp,3g2,mj2"));
        assert_eq!(format.parse_duration(), 12_500);
        assert_eq!(format.parse_size(), 12_345_678);
        assert_eq!(format.parse_bitrate(), 7_901_236);
        assert_eq!(
            format
                .get_tags()
                .and_then(|tags| tags.major_brand.as_deref()),
            Some("isom")
        );
    }

    #[test]
    fn model_parsers_match_upstream_fallbacks() {
        let stream = FfprobeStream {
            avg_frame_rate: Some("25".to_string()),
            sample_aspect_ratio: Some("16:9".to_string()),
            duration: Some("bad".to_string()),
            bit_rate: Some("bad".to_string()),
            ..Default::default()
        };
        assert_eq!(stream.parse_frame_rate(), Some([25, 1]));
        assert_eq!(stream.parse_pixel_aspect_ratio(), Some([16, 9]));
        assert_eq!(stream.parse_duration(), -1);
        assert_eq!(stream.parse_bitrate(), -1);
        assert_eq!(stream.parse_sampling_rate(), -1);
        let weird_ratio = FfprobeStream {
            avg_frame_rate: Some("24/1/extra".to_string()),
            ..Default::default()
        };
        assert_eq!(weird_ratio.parse_frame_rate(), Some([24, 1]));
        let format = FfprobeFormat {
            duration: Some("1.9999".to_string()),
            bit_rate: Some("not-int".to_string()),
            size: Some("not-long".to_string()),
            ..Default::default()
        };
        assert_eq!(format.parse_duration(), 1999);
        assert_eq!(format.parse_bitrate(), -1);
        assert_eq!(format.parse_size(), -1);
        assert_eq!(FfprobeStreamInfo::parse("not json"), None);
        assert_eq!(
            FfprobeStreamInfo::parse("{}"),
            Some(FfprobeStreamInfo::default())
        );
    }

    #[test]
    fn missing_optional_fields_deserialize_with_defaults() {
        let info = FfprobeStreamInfo::parse(
            r#"{"streams":[{"codec_type":"VIDEO"}],"format":{"format_name":"x"}}"#,
        )
        .unwrap();
        assert_eq!(info.get_video_streams().len(), 1);
        assert_eq!(info.get_audio_streams().len(), 0);
        assert_eq!(info.get_format().unwrap().get_format_name(), Some("x"));
        assert_eq!(info.get_format().unwrap().get_nb_streams(), 0);
        assert_eq!(info.get_format().unwrap().parse_duration(), -1);
    }
    struct MockRunner {
        response: Result<String, super::super::ffmpeg::FfmpegException>,
        seen: Vec<Vec<String>>,
    }

    impl super::super::ffmpeg_runner::FfmpegCommandRunner for MockRunner {
        fn run_command(
            &mut self,
            _progress: Option<&super::super::plugin_progress::FfmpegProgress>,
            command_line: &[String],
        ) -> Result<String, super::super::ffmpeg::FfmpegException> {
            self.seen.push(command_line.to_vec());
            self.response.clone()
        }
    }

    #[test]
    fn ffprobe_wrapper_executes_command_and_parses_json() {
        let dir = std::env::temp_dir().join(format!(
            "qw_ffprobe_wrapper_{}_{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let binary = dir.join("ffprobe");
        std::fs::write(&binary, b"").unwrap();
        let probe = Ffprobe::new(binary.to_string_lossy());
        let mut runner = MockRunner {
            response: Ok(SAMPLE.to_string()),
            seen: Vec::new(),
        };
        let info = probe
            .get_stream_info(
                &mut runner,
                "https://example.com/v.m3u8",
                Some("127.0.0.1:9"),
            )
            .unwrap();
        assert_eq!(info.get_streams().len(), 2);
        assert_eq!(runner.seen.len(), 1);
        let cmd = &runner.seen[0];
        assert_eq!(cmd[0], binary.to_string_lossy());
        let prefix = "http://127.0.0.1:9/m3u8?id=";
        let rewritten = cmd.last().unwrap();
        assert!(rewritten.starts_with(prefix));
        let process_id = &rewritten[prefix.len()..];
        assert!(!process_id.is_empty());
        assert!(process_id.chars().all(|c| c.is_ascii_digit()));

        let mut invalid = MockRunner {
            response: Ok("not json".to_string()),
            seen: Vec::new(),
        };
        assert_eq!(probe.get_stream_info(&mut invalid, "file.mp4", None), None);
        let mut failed = MockRunner {
            response: Err(super::super::ffmpeg::FfmpegException::new("exit 1")),
            seen: Vec::new(),
        };
        assert_eq!(probe.get_stream_info(&mut failed, "file.mp4", None), None);
        assert_eq!(probe.get_stream_info_file(&mut failed, None, None), None);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn ffprobe_wrapper_unavailable_skips_runner() {
        let probe = Ffprobe::new("/nonexistent/ffprobe");
        let mut runner = MockRunner {
            response: Ok(SAMPLE.to_string()),
            seen: Vec::new(),
        };
        assert_eq!(probe.get_stream_info(&mut runner, "x.mp4", None), None);
        assert!(runner.seen.is_empty());
        assert!(!probe.is_available());
        let file = Path::new("/tmp/dummy.mp4");
        assert_eq!(
            probe.get_stream_info_file(&mut runner, Some(file), None),
            None
        );
        assert!(runner.seen.is_empty());
    }

    #[test]
    fn ffprobe_binary_compatibility_matches_windows_pre7_hash_blacklist() {
        let blocked = WINDOWS_PRE7_BLOCKED_FFPROBE_SHA256[0];
        let other = WINDOWS_PRE7_BLOCKED_FFPROBE_SHA256[1];
        assert_eq!(blocked.len(), 64);
        assert_eq!(other.len(), 64);
        assert!(!is_ffprobe_hash_compatible(true, false, Some(blocked)));
        assert!(!is_ffprobe_hash_compatible(
            true,
            false,
            Some(&other.to_ascii_uppercase())
        ));
        assert!(is_ffprobe_hash_compatible(
            true,
            false,
            Some("0000000000000000000000000000000000000000000000000000000000000000")
        ));
        assert!(is_ffprobe_hash_compatible(true, true, Some(blocked)));
        assert!(is_ffprobe_hash_compatible(false, false, Some(blocked)));
        assert!(is_ffprobe_hash_compatible(true, false, None));
        assert!(is_ffprobe_binary_compatible(
            true,
            false,
            Path::new("/no/such/ffprobe")
        ));
        assert!(is_ffprobe_binary_compatible(
            true,
            true,
            Path::new("/no/such/ffprobe")
        ));
    }
}
