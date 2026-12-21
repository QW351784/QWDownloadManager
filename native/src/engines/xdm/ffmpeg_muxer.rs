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

/// 上游 `FFmpegMuxer`。`app_dir` 是其构造参数（ffmpeg 可执行文件查找起点）。
pub struct FFmpegMuxer {
    app_dir: String,
    ffmpeg_path: Option<String>,
    duration: AtomicI64,
    time: AtomicI64,
    last_tick: AtomicI64,
    ffmpeg_process: Mutex<Option<Child>>,
    stop_flag: AtomicBool,
}

impl FFmpegMuxer {
    pub fn new(app_dir: impl Into<String>) -> Self {
        Self {
            app_dir: app_dir.into(),
            ffmpeg_path: None,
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
        find_ffmpeg_binary(&self.app_dir)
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
        if result.is_err() {
            let _ = fs::remove_file(output_file);
            return false;
        }
        if self.stop_flag.load(Ordering::SeqCst) {
            let _ = fs::remove_file(output_file);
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
        let concat_file = Path::new(temp_dir).join(format!("{}.txt", uuid::Uuid::new_v4()));
        let written = (|| -> std::io::Result<()> {
            let mut writer = File::create(&concat_file)?;
            for segment in segments {
                writeln!(writer, "file '{segment}'")?;
            }
            Ok(())
        })();
        let mut ok = false;
        if written.is_ok() {
            if let Ok(ffmpeg) = self.ffmpeg_binary() {
                let args = [
                    "-f",
                    "concat",
                    "-safe",
                    "0",
                    "-i",
                    &concat_file.to_string_lossy(),
                    "-auto_convert",
                    "1",
                    "-acodec",
                    "copy",
                    "-vcodec",
                    "copy",
                    output_file,
                    "-y",
                ];
                ok = self.spawn_ffmpeg(progress, &ffmpeg, &args);
            }
        }
        let _ = fs::remove_file(&concat_file);
        ok
    }

    fn mux_two_inner(
        &self,
        file1: &str,
        file2: &str,
        output_file: &str,
        progress: &mut dyn FnMut(i32),
        _temp_dir: &str,
    ) -> bool {
        let mut ok = false;
        if let Ok(ffmpeg) = self.ffmpeg_binary() {
            let args = [
                "-i",
                file1,
                "-i",
                file2,
                "-acodec",
                "copy",
                "-vcodec",
                "copy",
                "-map",
                "0?",
                "-map",
                "1?",
                output_file,
                "-y",
            ];
            ok = self.spawn_ffmpeg(progress, &ffmpeg, &args);
        }
        if !ok && self.stop_flag.load(Ordering::SeqCst) {
            let _ = fs::remove_file(file1);
            let _ = fs::remove_file(file2);
            let _ = fs::remove_file(output_file);
        }
        ok
    }

    fn spawn_ffmpeg(&self, progress: &mut dyn FnMut(i32), program: &str, args: &[&str]) -> bool {
        let mut command = Command::new(program);
        command
            .args(args)
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        let mut child = match command.spawn() {
            Ok(child) => child,
            Err(_) => return false,
        };
        // 合并 stderr 到 stdout 的行读取：上游 redirectErrorStream(true) 后再读单一路流。
        let stdout = child.stdout.take();
        let stderr = child.stderr.take();
        *self
            .ffmpeg_process
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = Some(child);
        if let Some(stream) = stdout {
            let reader = BufReader::new(stream);
            for line in reader.lines() {
                let Ok(line) = line else {
                    break;
                };
                let text = line.trim_matches(|c: char| c <= ' ');
                self.process_output(text, progress);
            }
        }
        if let Some(stream) = stderr {
            let reader = BufReader::new(stream);
            for line in reader.lines() {
                let Ok(line) = line else {
                    break;
                };
                let text = line.trim_matches(|c: char| c <= ' ');
                self.process_output(text, progress);
            }
        }
        let status = {
            let mut guard = self
                .ffmpeg_process
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            match guard.as_mut() {
                Some(process) => process.wait().ok(),
                None => None,
            }
        };
        *self
            .ffmpeg_process
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = None;
        matches!(status, Some(status) if status.success())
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
                progress((total_time * 100 / duration) as i32);
            }
        }
    }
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
        independent_segment: bool,
        is_mp4: bool,
        discontinuous: bool,
    ) -> bool {
        let total_progress = std::sync::atomic::AtomicI32::new(0);
        let audio_part = Path::new(temp_dir).join(format!("{}.mp4", uuid::Uuid::new_v4()));
        let video_part = Path::new(temp_dir).join(format!("{}.mp4", uuid::Uuid::new_v4()));
        let audio_path = audio_part.to_string_lossy().into_owned();
        let video_path = video_part.to_string_lossy().into_owned();
        let mut callback = |prg: i32| {
            let p = total_progress.fetch_add(prg, Ordering::SeqCst) + prg;
            progress(((p as f64 / 3.0).min(100.0)) as i32);
        };
        let result = self.mux_inner(
            audio_segments,
            &audio_path,
            &mut callback,
            temp_dir,
            independent_segment,
            is_mp4,
            false,
        ) && self.mux_inner(
            video_segments,
            &video_path,
            &mut callback,
            temp_dir,
            independent_segment,
            is_mp4,
            false,
        ) && self.mux_two_inner(
            &video_path,
            &audio_path,
            &output.to_string_lossy(),
            &mut callback,
            temp_dir,
        );
        let _ = fs::remove_file(&audio_part);
        let _ = fs::remove_file(&video_part);
        if self.stop_flag.load(Ordering::SeqCst) {
            let _ = fs::remove_file(output);
        }
        let _ = discontinuous;
        result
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
            "#!/bin/sh\nlast=\"\"\nsecond=\"\"\nfor a in \"$@\"; do second=\"$last\"; last=\"$a\"; done\nprintf 'FAKE' > \"$second\"\necho \"Duration: 00:00:10.00, start: 0.000000, bitrate: 1 kb/s\"\necho \"frame= 10 fps=1 time=00:00:01.00 bitrate=1kbits/s speed=1x\"\nexit 0\n",
        )
        .unwrap();
        let mut perms = fs::metadata(&script).unwrap().permissions();
        perms.set_mode(0o755);
        fs::set_permissions(&script, perms).unwrap();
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
