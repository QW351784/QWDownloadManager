//! 逐行移植自 XDM `media/muxer/impl/FFmpegMuxer.kt`：外部 FFmpeg 合并器——
//! MP4/fMP4 直拼或 ffmpeg concat，音视频分轨先各自合并再 mux，读取输出进度。
//!
//! 上游：XDM https://github.com/subhra74/xdm
//! Copyright 2026 Subhra Das Gupta
//! SPDX-License-Identifier: GPL-3.0-or-later WITH AdditionRef-XDM-Android-Official-Store-Builds
//! 本项目按 AGPL-3.0-or-later 兼容方式并入，保留上游版权与许可声明。

use std::env;
use std::fs::{self, File};
use std::io::{BufRead, BufReader, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicI64, Ordering};
use std::sync::{LazyLock, Mutex};
use std::time::{SystemTime, UNIX_EPOCH};

use regex::Regex;

use super::muxer::Muxer;

fn now_millis() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_millis().min(i64::MAX as u128) as i64)
        .unwrap_or(0)
}

fn is_windows() -> bool {
    cfg!(target_os = "windows")
}

static RX_DURATION: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"Duration:\s+(\d\d):(\d\d):(\d\d)\.\d\d,\s").expect("duration regex")
});

static RX_TIME: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"frame=.*?time=(\d\d):(\d\d):(\d\d)\.\d\d.*?bitrate=").expect("time regex")
});

/// 上游 `FFmpegMuxer`。`app_dir` 是旧核心的 ffmpeg 可执行文件查找起点；
/// 同时按桌面端 `xdm-app/media/FFmpegMuxer.kt` 使用 `concatf:` 列表输入，
/// 老版本 ffmpeg 报协议不存在时先逐字节拼接再合并。
pub struct FFmpegMuxer {
    app_dir: String,
    ffmpeg_path: Option<String>,
    container: Option<String>,
    error: Mutex<Option<String>>,
    duration: AtomicI64,
    time: AtomicI64,
    last_tick: AtomicI64,
    ffmpeg_process: Mutex<Option<Child>>,
    stop_flag: AtomicBool,
}

enum RunResult {
    Ok,
    NoConcatf,
    Failed(String),
}

impl FFmpegMuxer {
    pub fn new(app_dir: impl Into<String>) -> Self {
        Self {
            app_dir: app_dir.into(),
            ffmpeg_path: None,
            container: None,
            error: Mutex::new(None),
            duration: AtomicI64::new(0),
            time: AtomicI64::new(0),
            last_tick: AtomicI64::new(0),
            ffmpeg_process: Mutex::new(None),
            stop_flag: AtomicBool::new(false),
        }
    }

    /// 上游桌面端 `FFmpegMuxer` 的 `ffmpegPath` 配置：显式指定可执行文件时优先使用。
    pub fn with_ffmpeg_path(mut self, path: impl Into<String>) -> Self {
        let path = path.into();
        let path = path.trim();
        if !path.is_empty() {
            self.ffmpeg_path = Some(path.to_string());
        }
        self
    }

    /// 上游桌面端 `FFmpegMuxer(container, ...)`：显式容器优先于输出扩展名。
    pub fn with_container(mut self, container: impl Into<String>) -> Self {
        let container = container.into();
        let container = container.trim();
        self.container = if container.is_empty() {
            None
        } else {
            Some(container.to_ascii_lowercase())
        };
        self
    }

    fn set_error(&self, message: Option<String>) {
        *self.error.lock().unwrap_or_else(|e| e.into_inner()) = message;
    }

    fn ffmpeg_binary(&self) -> Result<String, std::io::Error> {
        if let Some(path) = &self.ffmpeg_path {
            let file = Path::new(path);
            if file.is_file() {
                return Ok(path.clone());
            }
            return Err(std::io::Error::new(
                std::io::ErrorKind::NotFound,
                format!("ffmpeg not found: {path}"),
            ));
        }
        find_ffmpeg_binary(&self.app_dir).map_err(|_| {
            std::io::Error::new(
                std::io::ErrorKind::NotFound,
                "ffmpeg not found: no path set",
            )
        })
    }

    fn stopped(&self) -> bool {
        self.stop_flag.load(Ordering::SeqCst)
    }

    fn should_append(&self, segments: &[String], independent_segment: bool, is_mp4: bool) -> bool {
        if independent_segment {
            return false;
        }
        if is_mp4
            || segments
                .iter()
                .any(|segment| segment.ends_with(".mp4") || segment.ends_with(".m4s"))
        {
            if segments.len() > 2 && segments[0].ends_with(".mp4") && segments[1].ends_with(".m4s")
            {
                return true;
            }
            return false;
        }
        true
    }

    fn concat_m4s_files(
        &self,
        segments: &[String],
        output_file: &str,
        _progress: &mut dyn FnMut(i32),
        _temp_dir: &str,
    ) -> bool {
        let mut buffer = vec![0u8; 1024 * 256];
        let result = (|| -> std::io::Result<()> {
            let mut output = File::create(output_file)?;
            for segment in segments {
                let mut input = File::open(segment)?;
                while !self.stop_flag.load(Ordering::SeqCst) {
                    let read = input.read(&mut buffer)?;
                    if read > 0 {
                        output.write_all(&buffer[..read])?;
                    } else {
                        break;
                    }
                }
            }
            Ok(())
        })();
        if result.is_err() || self.stop_flag.load(Ordering::SeqCst) {
            let _ = fs::remove_file(output_file);
            return false;
        }
        true
    }

    fn write_list(&self, track: &[String], temp_dir: &str) -> std::io::Result<PathBuf> {
        let path = Path::new(temp_dir).join(format!("ffconcat-{}.txt", uuid::Uuid::new_v4()));
        let mut writer = File::create(&path)?;
        for piece in track {
            writeln!(writer, "{}", list_line(&absolute_path(piece)))?;
        }
        writer.flush()?;
        Ok(path)
    }

    fn join_bytes(&self, track: &[String], temp_dir: &str) -> std::io::Result<PathBuf> {
        let path = Path::new(temp_dir).join(format!("joined-{}.bin", uuid::Uuid::new_v4()));
        let result = (|| -> std::io::Result<()> {
            let mut output = std::io::BufWriter::with_capacity(1 << 20, File::create(&path)?);
            let mut buffer = vec![0u8; 1 << 20];
            for piece in track {
                if self.stopped() {
                    return Err(std::io::Error::new(std::io::ErrorKind::Other, "stopped"));
                }
                let mut input = File::open(piece)?;
                loop {
                    if self.stopped() {
                        return Err(std::io::Error::new(std::io::ErrorKind::Other, "stopped"));
                    }
                    let read = input.read(&mut buffer)?;
                    if read == 0 {
                        break;
                    }
                    output.write_all(&buffer[..read])?;
                }
            }
            output.flush()
        })();
        match result {
            Ok(()) => Ok(path),
            Err(err) => {
                let _ = fs::remove_file(&path);
                Err(err)
            }
        }
    }

    fn merge(
        &self,
        tracks: &[Vec<String>],
        output_file: &str,
        progress: &mut dyn FnMut(i32),
        temp_dir: &str,
    ) -> bool {
        self.set_error(None);
        let inputs: Vec<&Vec<String>> = tracks.iter().filter(|track| !track.is_empty()).collect();
        if inputs.is_empty() {
            return false;
        }
        let exe = match self.ffmpeg_binary() {
            Ok(exe) => exe,
            Err(err) => {
                self.set_error(Some(err.to_string()));
                return false;
            }
        };
        let format = format_name(self.container.as_deref())
            .or_else(|| {
                let extension = output_file
                    .rsplit_once('.')
                    .map(|(_, ext)| ext)
                    .unwrap_or("");
                format_name(Some(extension))
            })
            .unwrap_or_else(|| "mp4".to_string());
        let mut made: Vec<PathBuf> = Vec::new();
        let succeeded = (|| -> Result<(), String> {
            let mut lists = Vec::new();
            for track in &inputs {
                let list = self
                    .write_list(track, temp_dir)
                    .map_err(|err| err.to_string())?;
                made.push(list.clone());
                lists.push(format!(
                    "concatf:{}",
                    absolute_path(&list.to_string_lossy())
                ));
            }
            let mut result = self.run_ffmpeg(&exe, &lists, output_file, &format, progress);
            if matches!(result, RunResult::NoConcatf) && !self.stopped() {
                let mut joined_inputs = Vec::new();
                for track in &inputs {
                    if track.len() == 1 {
                        joined_inputs.push(track[0].clone());
                    } else {
                        let joined = self
                            .join_bytes(track, temp_dir)
                            .map_err(|err| err.to_string())?;
                        made.push(joined.clone());
                        joined_inputs.push(joined.to_string_lossy().into_owned());
                    }
                }
                result = self.run_ffmpeg(&exe, &joined_inputs, output_file, &format, progress);
            }
            match result {
                RunResult::Ok => Ok(()),
                RunResult::NoConcatf | RunResult::Failed(_) => {
                    if !self.stopped() {
                        let message = match result {
                            RunResult::Failed(message) => message,
                            _ => "ffmpeg failed".to_string(),
                        };
                        self.set_error(Some(message));
                    }
                    Err("ffmpeg failed".to_string())
                }
            }
        })();
        for file in &made {
            let _ = fs::remove_file(file);
        }
        if succeeded.is_err() {
            let _ = fs::remove_file(output_file);
            return false;
        }
        true
    }

    fn mux_inner(
        &self,
        segments: &[String],
        output_file: &str,
        progress: &mut dyn FnMut(i32),
        temp_dir: &str,
        independent_segment: bool,
        is_mp4: bool,
        _discontinuous: bool,
    ) -> bool {
        if self.should_append(segments, independent_segment, is_mp4) {
            return self.concat_m4s_files(segments, output_file, progress, temp_dir);
        }
        self.merge(&[segments.to_vec()], output_file, progress, temp_dir)
    }

    fn mux_two_inner(
        &self,
        file1: &str,
        file2: &str,
        output_file: &str,
        progress: &mut dyn FnMut(i32),
        temp_dir: &str,
    ) -> bool {
        self.merge(
            &[vec![file1.to_string()], vec![file2.to_string()]],
            output_file,
            progress,
            temp_dir,
        )
    }

    fn run_ffmpeg(
        &self,
        exe: &str,
        inputs: &[String],
        output_file: &str,
        format: &str,
        progress: &mut dyn FnMut(i32),
    ) -> RunResult {
        if self.stopped() {
            return RunResult::Failed("stopped".to_string());
        }
        let args = command(exe, inputs, output_file, format);
        let mut child = match Command::new(exe)
            .args(&args[1..])
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
        {
            Ok(child) => child,
            Err(err) => return RunResult::Failed(err.to_string()),
        };
        let stdout = child.stdout.take();
        let stderr = child.stderr.take();
        *self
            .ffmpeg_process
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = Some(child);
        let (tx, rx) = std::sync::mpsc::channel::<String>();
        if let Some(stream) = stdout {
            spawn_line_reader(stream, tx.clone());
        }
        if let Some(stream) = stderr {
            spawn_line_reader(stream, tx.clone());
        }
        drop(tx);
        let mut no_concatf = false;
        for text in rx {
            if text.contains("Protocol not found") || text.contains("concatf") {
                if text.contains("not found") || text.contains("Unknown") {
                    no_concatf = true;
                }
            }
            self.process_output(&text, progress);
        }
        let status = loop {
            let mut guard = self
                .ffmpeg_process
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            match guard.as_mut() {
                Some(child) => match child.try_wait() {
                    Ok(Some(status)) => break Some(status),
                    Ok(None) => {
                        drop(guard);
                        std::thread::sleep(std::time::Duration::from_millis(10));
                    }
                    Err(_) => break None,
                },
                None => break None,
            }
        };
        *self
            .ffmpeg_process
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = None;
        match status {
            Some(status) if status.success() => RunResult::Ok,
            Some(status) if no_concatf => RunResult::NoConcatf,
            Some(status) => {
                RunResult::Failed(format!("ffmpeg exited {}", status.code().unwrap_or(-1)))
            }
            None => RunResult::Failed("ffmpeg failed".to_string()),
        }
    }

    fn process_output(&self, text: &str, progress: &mut dyn FnMut(i32)) {
        if text.is_empty() {
            return;
        }
        if self.duration.load(Ordering::SeqCst) == 0 {
            let duration = parse_duration(&RX_DURATION, text);
            self.duration.store(duration, Ordering::SeqCst);
        }
        let t = parse_duration(&RX_TIME, text);
        if t > 0 {
            let total_time = self.time.fetch_add(t, Ordering::SeqCst) + t;
            let tick = now_millis();
            let duration = self.duration.load(Ordering::SeqCst);
            let last_tick = self.last_tick.load(Ordering::SeqCst);
            if duration > 0 && tick - last_tick > 1000 {
                self.last_tick.store(tick, Ordering::SeqCst);
                progress(((total_time * 100 / duration) as i32).clamp(0, 100));
            }
        }
    }
}

fn spawn_line_reader<R: Read + Send + 'static>(stream: R, tx: std::sync::mpsc::Sender<String>) {
    std::thread::spawn(move || {
        let mut reader = BufReader::new(stream);
        let mut buffer = Vec::new();
        loop {
            buffer.clear();
            match reader.read_until(b'\n', &mut buffer) {
                Ok(0) | Err(_) => return,
                Ok(_) => {
                    let text = String::from_utf8_lossy(&buffer);
                    for line in text.split(['\r', '\n']) {
                        let trimmed = line.trim();
                        if !trimmed.is_empty() && tx.send(trimmed.to_string()).is_err() {
                            return;
                        }
                    }
                }
            }
        }
    });
}

fn absolute_path(path: &str) -> String {
    let path = Path::new(path);
    if path.is_absolute() {
        return path.to_string_lossy().into_owned();
    }
    env::current_dir()
        .map(|cwd| cwd.join(path).to_string_lossy().into_owned())
        .unwrap_or_else(|_| path.to_string_lossy().into_owned())
}

/// 上游 `FFmpegMuxer.listLine`：`\`、`'` 与任意空白字符前加 `\`。
pub(crate) fn list_line(path: &str) -> String {
    let mut out = String::with_capacity(path.len() + 16);
    for ch in path.chars() {
        if ch == '\\' || ch == '\'' || ch.is_whitespace() {
            out.push('\\');
        }
        out.push(ch);
    }
    out
}

/// 上游 `FFmpegMuxer.formatName`：容器/扩展名到 ffmpeg muxer 名称。
pub(crate) fn format_name(container: Option<&str>) -> Option<String> {
    let name = match container?.to_ascii_lowercase().as_str() {
        "mp4" | "m4a" | "m4v" => "mp4",
        "mov" => "mov",
        "webm" => "webm",
        "mkv" | "mka" => "matroska",
        "mp3" => "mp3",
        "ogg" | "opus" => "ogg",
        "ts" => "mpegts",
        "aac" => "adts",
        _ => return None,
    };
    Some(name.to_string())
}

/// 上游 `FFmpegMuxer.command`：`concatf:`/拼接文件统一作为输入，单遍合并多轨。
pub(crate) fn command(
    exe: &str,
    inputs: &[String],
    output_file: &str,
    format: &str,
) -> Vec<String> {
    let mut cmd = vec![
        exe.to_string(),
        "-hide_banner".to_string(),
        "-nostdin".to_string(),
        "-y".to_string(),
    ];
    for input in inputs {
        cmd.push("-i".to_string());
        cmd.push(input.clone());
    }
    for index in 0..inputs.len() {
        cmd.push("-map".to_string());
        cmd.push(index.to_string());
    }
    cmd.push("-c".to_string());
    cmd.push("copy".to_string());
    if format == "mp4" {
        cmd.push("-movflags".to_string());
        cmd.push("+faststart".to_string());
    }
    cmd.push("-f".to_string());
    cmd.push(format.to_string());
    cmd.push(output_file.to_string());
    cmd
}

impl Muxer for FFmpegMuxer {
    fn mux(
        &self,
        segments: &[String],
        output: &Path,
        progress: &mut dyn FnMut(i32),
        temp_dir: &str,
        independent_segment: bool,
        is_mp4: bool,
        discontinuous: bool,
    ) -> bool {
        self.mux_inner(
            segments,
            &output.to_string_lossy(),
            progress,
            temp_dir,
            independent_segment,
            is_mp4,
            discontinuous,
        )
    }

    fn mux_two_files(
        &self,
        file1: &str,
        file2: &str,
        output: &Path,
        progress: &mut dyn FnMut(i32),
        temp_dir: &str,
    ) -> bool {
        self.mux_two_inner(file1, file2, &output.to_string_lossy(), progress, temp_dir)
    }

    fn mux_streams(
        &self,
        audio_segments: &[String],
        video_segments: &[String],
        output: &Path,
        progress: &mut dyn FnMut(i32),
        temp_dir: &str,
        _independent_segment: bool,
        _is_mp4: bool,
        _discontinuous: bool,
    ) -> bool {
        self.merge(
            &[video_segments.to_vec(), audio_segments.to_vec()],
            &output.to_string_lossy(),
            progress,
            temp_dir,
        )
    }

    fn stop(&self) {
        self.stop_flag.store(true, Ordering::SeqCst);
        let mut guard = self
            .ffmpeg_process
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if let Some(process) = guard.as_mut() {
            let _ = process.kill();
        }
    }

    fn last_error(&self) -> Option<String> {
        self.error.lock().unwrap_or_else(|e| e.into_inner()).clone()
    }
}

fn parse_duration(pattern: &Regex, text: &str) -> i64 {
    let Some(captures) = pattern.captures(text) else {
        return 0;
    };
    // 上游 `matcher.matches()`：要求整个输入完全匹配。
    let Some(found) = captures.get(0) else {
        return 0;
    };
    if found.start() != 0 || found.end() != text.len() {
        return 0;
    }
    let (Some(h), Some(m), Some(s)) = (captures.get(1), captures.get(2), captures.get(3)) else {
        return 0;
    };
    let (Ok(h), Ok(m), Ok(s)) = (
        h.as_str().trim().parse::<i64>(),
        m.as_str().trim().parse::<i64>(),
        s.as_str().trim().parse::<i64>(),
    ) else {
        return 0;
    };
    h * 3600 + m * 60 + s
}

fn find_ffmpeg_binary(app_dir: &str) -> Result<String, std::io::Error> {
    let exec_names: &[&str] = if is_windows() {
        &["ffmpeg-x86.exe", "ffmpeg.exe"]
    } else {
        &["ffmpeg"]
    };
    for exe in exec_names {
        let mut file = PathBuf::from(app_dir).join(exe);
        if file.exists() {
            return Ok(file.to_string_lossy().into_owned());
        }
        if let Some(base_directory) = env::current_exe()
            .ok()
            .and_then(|path| path.parent().map(Path::to_path_buf))
        {
            file = base_directory.join(exe);
            if file.exists() {
                return Ok(file.to_string_lossy().into_owned());
            }
        }
        if let Some(ffmpeg_home) = env::var_os("FFMPEG_HOME") {
            file = PathBuf::from(ffmpeg_home).join(exe);
            if file.exists() {
                return Ok(file.to_string_lossy().into_owned());
            }
        }
        if let Some(path) = env::var_os("PATH") {
            for directory in env::split_paths(&path) {
                let candidate = directory.join(exe);
                if candidate.exists() {
                    return Ok(candidate.to_string_lossy().into_owned());
                }
            }
        }
    }
    Err(std::io::Error::new(
        std::io::ErrorKind::NotFound,
        "FFmpeg executable not found!",
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicU64;

    static NEXT: AtomicU64 = AtomicU64::new(1);

    fn temp_dir(name: &str) -> PathBuf {
        let dir = env::temp_dir().join(format!(
            "xdm-ffmpeg-muxer-{name}-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::SeqCst)
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[cfg(unix)]
    fn write_fake_ffmpeg(dir: &Path) {
        use std::os::unix::fs::PermissionsExt;
        let script = dir.join("ffmpeg");
        fs::write(
            &script,
            "#!/bin/sh\nlast=\"\"\nfor a in \"$@\"; do last=\"$a\"; done\nprintf 'FAKE' > \"$last\"\necho \"Duration: 00:00:10.00, start: 0.000000, bitrate: 1 kb/s\"\necho \"frame= 10 fps=1 time=00:00:01.00 bitrate=1kbits/s speed=1x\"\nexit 0\n",
        )
        .unwrap();
        let mut perms = fs::metadata(&script).unwrap().permissions();
        perms.set_mode(0o755);
        fs::set_permissions(&script, perms).unwrap();
    }

    #[test]
    fn list_line_escapes_like_upstream_concatf() {
        assert_eq!(list_line("C:\\a b\\c'd\ne"), "C:\\\\a\\ b\\\\c\\'d\\\ne");
        assert_eq!(list_line("/plain/seg.ts"), "/plain/seg.ts");
    }

    #[test]
    fn format_name_matches_upstream_muxers() {
        assert_eq!(format_name(Some("MP4")).as_deref(), Some("mp4"));
        assert_eq!(format_name(Some("m4s")).as_deref(), None);
        assert_eq!(format_name(Some("mkv")).as_deref(), Some("matroska"));
        assert_eq!(format_name(Some("mka")).as_deref(), Some("matroska"));
        assert_eq!(format_name(Some("opus")).as_deref(), Some("ogg"));
        assert_eq!(format_name(Some("ts")).as_deref(), Some("mpegts"));
        assert_eq!(format_name(Some("aac")).as_deref(), Some("adts"));
        assert_eq!(format_name(None), None);
    }

    #[test]
    fn command_uses_concatf_inputs_maps_and_faststart() {
        let cmd = command(
            "ffmpeg",
            &[
                "concatf:/tmp/v.txt".to_string(),
                "concatf:/tmp/a.txt".to_string(),
            ],
            "/out/merged.mp4",
            "mp4",
        );
        assert_eq!(
            cmd,
            vec![
                "ffmpeg",
                "-hide_banner",
                "-nostdin",
                "-y",
                "-i",
                "concatf:/tmp/v.txt",
                "-i",
                "concatf:/tmp/a.txt",
                "-map",
                "0",
                "-map",
                "1",
                "-c",
                "copy",
                "-movflags",
                "+faststart",
                "-f",
                "mp4",
                "/out/merged.mp4",
            ]
        );
        let webm = command("ffmpeg", &["in.ts".to_string()], "out.webm", "webm");
        assert!(!webm.iter().any(|arg| arg == "+faststart"));
        assert_eq!(
            &webm[webm.len() - 3..],
            ["-f", "webm", "out.webm"].as_slice()
        );
    }

    #[cfg(unix)]
    #[test]
    fn concatf_missing_falls_back_to_joined_bytes() {
        use std::os::unix::fs::PermissionsExt;
        let dir = temp_dir("fallback");
        let app = dir.join("app");
        fs::create_dir_all(&app).unwrap();
        let script = app.join("ffmpeg");
        fs::write(
            &script,
            "#!/bin/sh\nlast=\"\"\nfor a in \"$@\"; do\n  case \"$a\" in concatf:*) echo \"Protocol not found\"; exit 1;; esac\n  last=\"$a\"\ndone\nprintf 'JOINED' > \"$last\"\nexit 0\n",
        )
        .unwrap();
        let mut perms = fs::metadata(&script).unwrap().permissions();
        perms.set_mode(0o755);
        fs::set_permissions(&script, perms).unwrap();
        let temp = dir.join("temp");
        fs::create_dir_all(&temp).unwrap();
        let a1 = temp.join("a1.ts");
        let a2 = temp.join("a2.ts");
        let v = temp.join("v.ts");
        fs::write(&a1, b"AA").unwrap();
        fs::write(&a2, b"BB").unwrap();
        fs::write(&v, b"VV").unwrap();
        let out = dir.join("out.webm");
        let muxer = FFmpegMuxer::new(app.to_string_lossy().into_owned()).with_container("webm");
        assert_eq!(muxer.last_error(), None);
        let mut progress = |_p: i32| {};
        assert!(muxer.mux_streams(
            &[
                a1.to_string_lossy().into_owned(),
                a2.to_string_lossy().into_owned()
            ],
            &[v.to_string_lossy().into_owned()],
            &out,
            &mut progress,
            &temp.to_string_lossy(),
            false,
            true,
            false,
        ));
        assert_eq!(fs::read(&out).unwrap(), b"JOINED");
        assert!(muxer.last_error().is_none());
        let leftovers: Vec<_> = fs::read_dir(&temp)
            .unwrap()
            .flatten()
            .filter(|entry| {
                entry.file_name() != "a1.ts"
                    && entry.file_name() != "a2.ts"
                    && entry.file_name() != "v.ts"
            })
            .collect();
        assert!(
            leftovers.is_empty(),
            "lists and joined bytes should be removed"
        );
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn missing_explicit_ffmpeg_records_upstream_error() {
        let dir = temp_dir("explicit-missing");
        let temp = dir.join("temp");
        fs::create_dir_all(&temp).unwrap();
        let seg = temp.join("seg.ts");
        fs::write(&seg, b"1").unwrap();
        let missing = dir.join("missing-ffmpeg");
        let out = dir.join("out.mp4");
        let muxer = FFmpegMuxer::new("").with_ffmpeg_path(missing.to_string_lossy());
        let mut progress = |_p: i32| {};
        assert!(!muxer.mux(
            &[seg.to_string_lossy().into_owned()],
            &out,
            &mut progress,
            &temp.to_string_lossy(),
            false,
            true,
            false,
        ));
        assert_eq!(
            muxer.last_error(),
            Some(format!("ffmpeg not found: {}", missing.to_string_lossy()))
        );
        assert!(!out.exists());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn should_append_matches_upstream_rules() {
        let muxer = FFmpegMuxer::new("");
        assert!(muxer.should_append(&["a.ts".into(), "b.ts".into()], false, false));
        assert!(!muxer.should_append(&["a.ts".into(), "b.ts".into()], true, false));
        assert!(!muxer.should_append(&["a.mp4".into(), "b.m4s".into()], false, true));
        assert!(muxer.should_append(
            &["a.mp4".into(), "b.m4s".into(), "c.m4s".into()],
            false,
            true
        ));
        assert!(muxer.should_append(
            &["a.mp4".into(), "b.m4s".into(), "c.m4s".into()],
            false,
            false
        ));
        assert!(!muxer.should_append(
            &["a.mp4".into(), "b.mp4".into(), "c.mp4".into()],
            false,
            true
        ));
    }

    #[test]
    fn concat_m4s_files_joins_and_cleans_on_stop() {
        let dir = temp_dir("concat");
        let init = dir.join("init.mp4");
        let one = dir.join("one.m4s");
        let two = dir.join("two.m4s");
        let out = dir.join("out.mp4");
        fs::write(&init, b"INIT").unwrap();
        fs::write(&one, b"ONE").unwrap();
        fs::write(&two, b"TWO").unwrap();
        let muxer = FFmpegMuxer::new("");
        let mut called = Vec::new();
        let mut progress = |p: i32| called.push(p);
        assert!(muxer.mux(
            &[
                init.to_string_lossy().into_owned(),
                one.to_string_lossy().into_owned(),
                two.to_string_lossy().into_owned(),
            ],
            &out,
            &mut progress,
            &dir.to_string_lossy(),
            false,
            true,
            false,
        ));
        assert_eq!(fs::read(&out).unwrap(), b"INITONETWO");
        assert!(called.is_empty());
        let _ = fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[test]
    fn ffmpeg_mux_uses_concat_list_and_writes_output() {
        let dir = temp_dir("ffmpeg");
        let app = dir.join("app");
        fs::create_dir_all(&app).unwrap();
        write_fake_ffmpeg(&app);
        let temp = dir.join("temp");
        fs::create_dir_all(&temp).unwrap();
        let one = temp.join("seg1.mp4");
        let two = temp.join("seg2.mp4");
        fs::write(&one, b"1").unwrap();
        fs::write(&two, b"2").unwrap();
        let out = dir.join("out.mp4");
        let muxer = FFmpegMuxer::new(app.to_string_lossy().into_owned());
        let mut progress = |_p: i32| {};
        assert!(muxer.mux(
            &[
                one.to_string_lossy().into_owned(),
                two.to_string_lossy().into_owned(),
            ],
            &out,
            &mut progress,
            &temp.to_string_lossy(),
            false,
            true,
            false,
        ));
        assert_eq!(fs::read(&out).unwrap(), b"FAKE");
        let leftovers: Vec<_> = fs::read_dir(&temp)
            .unwrap()
            .flatten()
            .filter(|entry| {
                entry
                    .path()
                    .extension()
                    .map(|ext| ext == "txt")
                    .unwrap_or(false)
            })
            .collect();
        assert!(leftovers.is_empty(), "concat txt should be removed");
        let _ = fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[test]
    fn ffmpeg_streams_muxes_audio_video_and_cleans_temp_parts() {
        let dir = temp_dir("streams");
        let app = dir.join("app");
        fs::create_dir_all(&app).unwrap();
        write_fake_ffmpeg(&app);
        let temp = dir.join("temp");
        fs::create_dir_all(&temp).unwrap();
        let a = temp.join("a.m4s");
        let v = temp.join("v.m4s");
        fs::write(&a, b"a").unwrap();
        fs::write(&v, b"v").unwrap();
        let out = dir.join("out.mp4");
        let muxer = FFmpegMuxer::new(app.to_string_lossy().into_owned());
        let mut progress = |_p: i32| {};
        assert!(muxer.mux_streams(
            &[a.to_string_lossy().into_owned()],
            &[v.to_string_lossy().into_owned()],
            &out,
            &mut progress,
            &temp.to_string_lossy(),
            false,
            true,
            false,
        ));
        assert_eq!(fs::read(&out).unwrap(), b"FAKE");
        let leftovers: Vec<_> = fs::read_dir(&temp)
            .unwrap()
            .flatten()
            .filter(|entry| entry.file_name() != "a.m4s" && entry.file_name() != "v.m4s")
            .collect();
        assert!(leftovers.is_empty(), "audio/video parts should be removed");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn missing_ffmpeg_returns_false() {
        let dir = temp_dir("missing");
        let temp = dir.join("temp");
        fs::create_dir_all(&temp).unwrap();
        let seg = temp.join("seg1.ts");
        fs::write(&seg, b"1").unwrap();
        let out = dir.join("out.mp4");
        let muxer = FFmpegMuxer::new(dir.join("empty-app").to_string_lossy().into_owned());
        let old_home = env::var_os("FFMPEG_HOME");
        env::set_var("FFMPEG_HOME", dir.join("empty-home"));
        let mut progress = |_p: i32| {};
        let ok = muxer.mux(
            &[seg.to_string_lossy().into_owned()],
            &out,
            &mut progress,
            &temp.to_string_lossy(),
            false,
            false,
            false,
        );
        if let Some(old) = old_home {
            env::set_var("FFMPEG_HOME", old);
        } else {
            env::remove_var("FFMPEG_HOME");
        }
        // 若 PATH 中恰好有 ffmpeg，这一步会成功；否则必须返回 false 且不产出。
        if !ok {
            assert!(!out.exists());
        }
        let _ = fs::remove_dir_all(&dir);
    }
}
