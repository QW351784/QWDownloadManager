//! 逐行移植自 JDownloader 2 `src/org/jdownloader/controlling/ffmpeg/FFmpeg.java`：
//! `moveFile` 之外的 `demux`/`mux`/`demuxAudio` 编排、同名输入输出保护、`PATH_LENGTH`
//! 临时文件重试、目标文件 mtime 保留与 `demuxAudio` 多音轨抽取（返回 1..N 输出文件）。
//! `runCommand` 进程执行部分通过 `FfmpegCommandRunner` 注入；`SystemFfmpegRunner` 提供
//! 阻塞 `std::process::Command` 实现（stdout/stderr 线程读取、进度解析、本地地址移除代理环境变量、
//! 60 秒无输出终止）。
//! 上游 Copyright (C) 2009 JD-Team support@jdownloader.org（GPL-3.0，按 AGPL-3.0-or-later 兼容移植）。

use std::collections::HashMap;
use std::collections::HashSet;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::mpsc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use super::ffmpeg::{
    check_ffmpeg_exit, codec_to_container, fill_command, flag_supported_in_outputs,
    is_localhost_command_line, parse_audio_streams, parse_ffmpeg_duration_ms,
    parse_ffmpeg_progress_time_ms, supported_flags_for_type_from_outputs, FfmpegCommands,
    FfmpegErrorKind, FfmpegException, FfmpegFlag, FfmpegFlagType,
};
use super::plugin_progress::{FfmpegProgress, PluginProgress};
use super::unique_alltime_id::UniqueAlltimeID;

/// 对应 `AbstractFFmpegBinary.runCommand` 的子进程执行抽象。
pub trait FfmpegCommandRunner {
    fn run_command(
        &mut self,
        progress: Option<&FfmpegProgress>,
        command_line: &[String],
    ) -> Result<String, FfmpegException>;
}

/// 阻塞 `std::process::Command` 的 `runCommand` 实现。
#[derive(Clone, Copy, Debug, Default)]
pub struct SystemFfmpegRunner {
    /// 对应 `getLastUpdateTimestampTimeout()` 默认 60 秒。
    pub inactivity_timeout: Option<Duration>,
}

impl SystemFfmpegRunner {
    pub fn new() -> Self {
        Self {
            inactivity_timeout: None,
        }
    }

    pub fn with_inactivity_timeout(timeout: Duration) -> Self {
        Self {
            inactivity_timeout: Some(timeout),
        }
    }
}

/// 把 `&mut dyn FfmpegCommandRunner` 适配为泛型 `R: FfmpegCommandRunner` 实现，
/// 供 `GenericVariants::run_post_download` 与宿主插件 trait 方法（对象安全）衔接。
pub struct FfmpegRunnerRef<'a> {
    pub runner: &'a mut dyn FfmpegCommandRunner,
}

impl<'a> FfmpegRunnerRef<'a> {
    pub fn new(runner: &'a mut dyn FfmpegCommandRunner) -> Self {
        Self { runner }
    }
}

impl FfmpegCommandRunner for FfmpegRunnerRef<'_> {
    fn run_command(
        &mut self,
        progress: Option<&FfmpegProgress>,
        command_line: &[String],
    ) -> Result<String, FfmpegException> {
        self.runner.run_command(progress, command_line)
    }
}

impl FfmpegCommandRunner for SystemFfmpegRunner {
    fn run_command(
        &mut self,
        progress: Option<&FfmpegProgress>,
        command_line: &[String],
    ) -> Result<String, FfmpegException> {
        let Some((program, args)) = command_line.split_first() else {
            return Err(FfmpegException::new("empty ffmpeg command"));
        };
        let mut command = Command::new(program);
        command
            .args(args)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        if is_localhost_command_line(command_line) {
            command.env_remove("https_proxy").env_remove("http_proxy");
        }
        let mut child = command
            .spawn()
            .map_err(|error| FfmpegException::new(format!("FFmpeg Failed: {error}")))?;
        let stdout_pipe = child.stdout.take();
        let stderr_pipe = child.stderr.take();
        let stdout_handle = std::thread::spawn(move || {
            let mut bytes = Vec::new();
            if let Some(mut pipe) = stdout_pipe {
                let _ = pipe.read_to_end(&mut bytes);
            }
            String::from_utf8_lossy(&bytes).into_owned()
        });
        let (line_tx, line_rx) = mpsc::channel::<String>();
        let stderr_handle = std::thread::spawn(move || {
            let mut bytes = Vec::new();
            if let Some(mut pipe) = stderr_pipe {
                let mut pending = Vec::new();
                let mut chunk = [0u8; 4096];
                loop {
                    match pipe.read(&mut chunk) {
                        Ok(0) => break,
                        Ok(read) => {
                            bytes.extend_from_slice(&chunk[..read]);
                            for &byte in &chunk[..read] {
                                if byte == b'\n' || byte == b'\r' {
                                    if !pending.is_empty() {
                                        let line = String::from_utf8_lossy(&pending).into_owned();
                                        let _ = line_tx.send(line);
                                        pending.clear();
                                    }
                                } else {
                                    pending.push(byte);
                                }
                            }
                        }
                        Err(_) => break,
                    }
                }
                if !pending.is_empty() {
                    let line = String::from_utf8_lossy(&pending).into_owned();
                    let _ = line_tx.send(line);
                }
            }
            String::from_utf8_lossy(&bytes).into_owned()
        });
        let timeout = self.inactivity_timeout.unwrap_or(Duration::from_secs(60));
        let mut last_duration = -1i64;
        let mut timed_out = false;
        loop {
            match line_rx.recv_timeout(timeout) {
                Ok(line) => {
                    if let Some(duration) = parse_ffmpeg_duration_ms(&line) {
                        last_duration = duration;
                    }
                    if last_duration > 0 {
                        if let (Some(done), Some(progress)) =
                            (parse_ffmpeg_progress_time_ms(&line), progress)
                        {
                            progress.update_values(done, last_duration);
                        }
                    }
                }
                Err(mpsc::RecvTimeoutError::Timeout) => {
                    timed_out = true;
                    let _ = child.kill();
                    break;
                }
                Err(mpsc::RecvTimeoutError::Disconnected) => break,
            }
        }
        let status = child.wait().ok();
        let stdout = stdout_handle.join().unwrap_or_default();
        let stderr = stderr_handle.join().unwrap_or_default();
        if timed_out {
            return Err(FfmpegException::new("FFmpeg does not answer"));
        }
        let exit_code = status.and_then(|status| status.code()).unwrap_or(-1);
        check_ffmpeg_exit(exit_code, &stdout, &stderr)
    }
}

/// 对应 `org.jdownloader.controlling.ffmpeg.FFmpeg` 的纯编排层。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Ffmpeg {
    pub commands: FfmpegCommands,
    /// 对应 `GeneralSettings.isUseOriginalLastModified()`（默认 false）。
    pub use_original_last_modified: bool,
}

/// 对应 `UniqueAlltimeID.next()`：临时文件名后缀。
fn unique_alltime_id() -> i64 {
    UniqueAlltimeID::next()
}

fn delete_file(path: &Path) {
    let _ = std::fs::remove_file(path);
}

fn file_len(path: &Path) -> i64 {
    std::fs::metadata(path)
        .map(|metadata| metadata.len() as i64)
        .unwrap_or(0)
}

fn file_modified_secs(path: &Path) -> Option<i64> {
    let modified = std::fs::metadata(path).ok()?.modified().ok()?;
    let duration = modified.duration_since(UNIX_EPOCH).ok()?;
    let secs = duration.as_secs().min(i64::MAX as u64) as i64;
    (secs > 0).then_some(secs)
}

impl Ffmpeg {
    pub fn new(binary_path: impl Into<String>) -> Self {
        Self {
            commands: FfmpegCommands::new(binary_path),
            use_original_last_modified: false,
        }
    }

    /// 对应 `getFullPath()`。
    pub fn get_full_path(&self) -> &str {
        &self.commands.binary_path
    }

    /// 对应 `AbstractFFmpegBinary.getFullPath()` 的路径校验/规范化分支（保留原字符串 getter）。
    pub fn resolve_full_path(&self, resource_dir: Option<&Path>) -> Option<String> {
        super::ffmpeg_setup::resolve_binary_full_path(self.get_full_path(), resource_dir)
    }

    /// 对应 `isAvailable()`：本地二进制路径存在且为文件。
    pub fn is_available(&self) -> bool {
        Path::new(self.get_full_path()).is_file()
    }

    fn execute_flag_command<R: FfmpegCommandRunner>(
        &self,
        flag_type: FfmpegFlagType,
        runner: &mut R,
    ) -> Option<(String, String)> {
        let mut command_line = vec![self.get_full_path().to_string()];
        command_line.extend(flag_type.command_args().iter().map(|arg| arg.to_string()));
        match runner.run_command(None, &command_line) {
            Ok(stdout) => Some((stdout, String::new())),
            Err(error) if error.stdout.is_some() || error.stderr.is_some() => Some((
                error.stdout.unwrap_or_default(),
                error.stderr.unwrap_or_default(),
            )),
            Err(_) => None,
        }
    }

    /// 对应 `AbstractFFmpegBinary.getSupported(FLAGTYPE)`：运行 `-codecs`/`-formats`/无参命令，
    /// 按对应类型的 FLAG 正则匹配 stdout/stderr；路径不存在或执行失败返回 None。
    pub fn get_supported<R: FfmpegCommandRunner>(
        &self,
        flag_type: FfmpegFlagType,
        runner: &mut R,
    ) -> Option<HashSet<FfmpegFlag>> {
        if !self.is_available() {
            return None;
        }
        let (stdout, stderr) = self.execute_flag_command(flag_type, runner)?;
        Some(supported_flags_for_type_from_outputs(
            flag_type,
            &[&stdout, &stderr],
        ))
    }

    /// 对应 `AbstractFFmpegBinary.getSupportedFlags()`：依次收集 LIB/FORMAT/CODEC 三类标志；
    /// 任一类执行失败（上游 `execute` 抛 IOException）时整体返回 None。
    pub fn get_supported_flags<R: FfmpegCommandRunner>(
        &self,
        runner: &mut R,
    ) -> Option<HashSet<FfmpegFlag>> {
        if !self.is_available() {
            return None;
        }
        let mut supported = HashSet::new();
        for flag_type in FfmpegFlagType::ALL {
            supported.extend(self.get_supported(flag_type, runner)?);
        }
        Some(supported)
    }

    /// 对应 `AbstractFFmpegBinary.isSupported(FLAG)`：路径不存在或执行失败返回 None，
    /// 否则按对应类型的输出判断是否命中标志（返回 Some(true/false)）。
    pub fn is_supported_flag<R: FfmpegCommandRunner>(
        &self,
        flag: FfmpegFlag,
        runner: &mut R,
    ) -> Option<bool> {
        if !self.is_available() {
            return None;
        }
        let (stdout, stderr) = self.execute_flag_command(flag.get_type(), runner)?;
        Some(flag_supported_in_outputs(flag, &stdout, &stderr))
    }

    fn preserve_mtime(&self, out_file: &Path, source_mtime: Option<i64>) {
        if !self.use_original_last_modified {
            return;
        }
        let Some(source_mtime) = source_mtime.filter(|value| *value > 0) else {
            return;
        };
        let _ = filetime::set_file_mtime(
            out_file,
            filetime::FileTime::from_unix_time(source_mtime, 0),
        );
    }

    fn throw_ffmpeg_exception(error: FfmpegException) -> Result<(), FfmpegException> {
        match error.error {
            FfmpegErrorKind::DiskFull | FfmpegErrorKind::TooOld | FfmpegErrorKind::Incompatible => {
                Err(error)
            }
            _ => Ok(()),
        }
    }

    fn move_file(dest: &Path, source: &Path) -> Result<(), FfmpegException> {
        super::ffmpeg::move_file(dest, source)
            .map_err(|error| FfmpegException::new(error.to_string()))
    }

    /// 对应 `FFmpeg.demux(FFMpegProgress, String out, String audioIn, String[] demuxCommand)`。
    pub fn demux<R: FfmpegCommandRunner>(
        &self,
        runner: &mut R,
        progress: Option<&FfmpegProgress>,
        out: &str,
        audio_in: &str,
        demux_command: &[String],
    ) -> Result<bool, FfmpegException> {
        if out == audio_in {
            return Err(FfmpegException::new(
                "demux failed because input file equals output file!",
            ));
        }
        let last_modified_audio = file_modified_secs(Path::new(audio_in));
        let out_file = Path::new(out);
        let map = HashMap::new();
        let stdout: Option<String> = match runner.run_command(
            progress,
            &fill_command(
                self.get_full_path(),
                Some(out),
                None,
                Some(audio_in),
                &map,
                demux_command,
            ),
        ) {
            Ok(stdout) => Some(stdout),
            Err(error) => {
                Self::throw_ffmpeg_exception(error.clone())?;
                if error.error == FfmpegErrorKind::PathLength {
                    let parent = out_file.parent().unwrap_or_else(|| Path::new("."));
                    let tmp_audio_in =
                        parent.join(format!("ffmpeg_audio_in_{}", unique_alltime_id()));
                    let tmp_out = parent.join(format!("ffmpeg_out{}", unique_alltime_id()));
                    log_info(&format!(
                        "Try special char workaround! Replace In:'{audio_in}' with '{}'",
                        tmp_audio_in.display()
                    ));
                    let mut okay_flag = false;
                    let result = (|| {
                        std::fs::copy(audio_in, &tmp_audio_in)
                            .map_err(|e| FfmpegException::new(e.to_string()))?;
                        let tmp_out_str = tmp_out.to_string_lossy().into_owned();
                        let tmp_audio_str = tmp_audio_in.to_string_lossy().into_owned();
                        let stdout = runner.run_command(
                            progress,
                            &fill_command(
                                self.get_full_path(),
                                Some(&tmp_out_str),
                                None,
                                Some(&tmp_audio_str),
                                &map,
                                demux_command,
                            ),
                        )?;
                        Self::move_file(out_file, &tmp_out)?;
                        okay_flag = true;
                        Ok::<String, FfmpegException>(stdout)
                    })();
                    delete_file(&tmp_audio_in);
                    if !okay_flag {
                        delete_file(&tmp_out);
                    }
                    Some(result?)
                } else {
                    return Err(error);
                }
            }
        };
        if stdout.is_some() && out_file.is_file() {
            self.preserve_mtime(out_file, last_modified_audio);
            Ok(true)
        } else {
            Ok(false)
        }
    }

    /// 对应 `FFmpeg.demuxMp3`。
    pub fn demux_mp3<R: FfmpegCommandRunner>(
        &self,
        runner: &mut R,
        progress: Option<&FfmpegProgress>,
        out: &str,
        audio_in: &str,
    ) -> Result<bool, FfmpegException> {
        self.demux(runner, progress, out, audio_in, &self.commands.demux2_mp3)
    }

    /// 对应 `FFmpeg.demuxAAC`。
    pub fn demux_aac<R: FfmpegCommandRunner>(
        &self,
        runner: &mut R,
        progress: Option<&FfmpegProgress>,
        out: &str,
        audio_in: &str,
    ) -> Result<bool, FfmpegException> {
        self.demux(runner, progress, out, audio_in, &self.commands.demux2_aac)
    }

    /// 对应 `FFmpeg.demuxM4a`。
    pub fn demux_m4a<R: FfmpegCommandRunner>(
        &self,
        runner: &mut R,
        progress: Option<&FfmpegProgress>,
        out: &str,
        audio_in: &str,
    ) -> Result<bool, FfmpegException> {
        self.demux(runner, progress, out, audio_in, &self.commands.demux2_m4a)
    }

    /// 对应 `FFmpeg.generateM4a`。
    pub fn generate_m4a<R: FfmpegCommandRunner>(
        &self,
        runner: &mut R,
        progress: Option<&FfmpegProgress>,
        out: &str,
        audio_in: &str,
    ) -> Result<bool, FfmpegException> {
        self.demux(runner, progress, out, audio_in, &self.commands.dash2_m4a)
    }

    /// 对应 `FFmpeg.generateAac`。
    pub fn generate_aac<R: FfmpegCommandRunner>(
        &self,
        runner: &mut R,
        progress: Option<&FfmpegProgress>,
        out: &str,
        audio_in: &str,
    ) -> Result<bool, FfmpegException> {
        self.demux(runner, progress, out, audio_in, &self.commands.dash2_aac)
    }

    /// 对应 `FFmpeg.generateOpusAudio`。
    pub fn generate_opus_audio<R: FfmpegCommandRunner>(
        &self,
        runner: &mut R,
        progress: Option<&FfmpegProgress>,
        out: &str,
        audio_in: &str,
    ) -> Result<bool, FfmpegException> {
        self.demux(
            runner,
            progress,
            out,
            audio_in,
            &self.commands.dash2_opus_audio,
        )
    }

    /// 对应 `FFmpeg.generateOggAudio`。
    pub fn generate_ogg_audio<R: FfmpegCommandRunner>(
        &self,
        runner: &mut R,
        progress: Option<&FfmpegProgress>,
        out: &str,
        audio_in: &str,
    ) -> Result<bool, FfmpegException> {
        self.demux(
            runner,
            progress,
            out,
            audio_in,
            &self.commands.dash2_ogg_audio,
        )
    }

    /// 对应 `FFmpeg.mux(FFMpegProgress, String out, String videoIn, String audioIn, String[] muxCommand)`。
    pub fn mux<R: FfmpegCommandRunner>(
        &self,
        runner: &mut R,
        progress: Option<&FfmpegProgress>,
        out: &str,
        video_in: &str,
        audio_in: &str,
        mux_command: &[String],
    ) -> Result<bool, FfmpegException> {
        if out == video_in || out == audio_in {
            return Err(FfmpegException::new(
                "demux failed because input file equals output file!",
            ));
        }
        let last_modified_video = file_modified_secs(Path::new(video_in));
        let last_modified_audio = file_modified_secs(Path::new(audio_in));
        let out_file = Path::new(out);
        let map = HashMap::new();
        let stdout: Option<String> = match runner.run_command(
            progress,
            &fill_command(
                self.get_full_path(),
                Some(out),
                Some(video_in),
                Some(audio_in),
                &map,
                mux_command,
            ),
        ) {
            Ok(stdout) => Some(stdout),
            Err(error) => {
                Self::throw_ffmpeg_exception(error.clone())?;
                if error.error == FfmpegErrorKind::PathLength {
                    let parent = out_file.parent().unwrap_or_else(|| Path::new("."));
                    let tmp_audio_in =
                        parent.join(format!("ffmpeg_audio_in_{}", unique_alltime_id()));
                    let tmp_video_in =
                        parent.join(format!("ffmpeg_video_in_{}", unique_alltime_id()));
                    let tmp_out = parent.join(format!("ffmpeg_out{}", unique_alltime_id()));
                    let mut okay_flag = false;
                    let result = (|| {
                        std::fs::copy(video_in, &tmp_video_in)
                            .map_err(|e| FfmpegException::new(e.to_string()))?;
                        std::fs::copy(audio_in, &tmp_audio_in)
                            .map_err(|e| FfmpegException::new(e.to_string()))?;
                        let tmp_out_str = tmp_out.to_string_lossy().into_owned();
                        let tmp_video_str = tmp_video_in.to_string_lossy().into_owned();
                        let tmp_audio_str = tmp_audio_in.to_string_lossy().into_owned();
                        let stdout = runner.run_command(
                            progress,
                            &fill_command(
                                self.get_full_path(),
                                Some(&tmp_out_str),
                                Some(&tmp_video_str),
                                Some(&tmp_audio_str),
                                &map,
                                mux_command,
                            ),
                        )?;
                        Self::move_file(out_file, &tmp_out)?;
                        okay_flag = true;
                        Ok::<String, FfmpegException>(stdout)
                    })();
                    delete_file(&tmp_audio_in);
                    delete_file(&tmp_video_in);
                    if !okay_flag {
                        delete_file(&tmp_out);
                    }
                    Some(result?)
                } else {
                    return Err(error);
                }
            }
        };
        if stdout.is_some() && out_file.is_file() {
            let last_modified = last_modified_video
                .into_iter()
                .chain(last_modified_audio)
                .max();
            self.preserve_mtime(out_file, last_modified);
            Ok(true)
        } else {
            Ok(false)
        }
    }

    /// 对应 `FFmpeg.muxToMp4`。
    pub fn mux_to_mp4<R: FfmpegCommandRunner>(
        &self,
        runner: &mut R,
        progress: Option<&FfmpegProgress>,
        out: &str,
        video_in: &str,
        audio_in: &str,
    ) -> Result<bool, FfmpegException> {
        self.mux(
            runner,
            progress,
            out,
            video_in,
            audio_in,
            &self.commands.mux_to_mp4,
        )
    }

    /// 对应 `FFmpeg.muxToMkv`。
    pub fn mux_to_mkv<R: FfmpegCommandRunner>(
        &self,
        runner: &mut R,
        progress: Option<&FfmpegProgress>,
        out: &str,
        video_in: &str,
        audio_in: &str,
    ) -> Result<bool, FfmpegException> {
        self.mux(
            runner,
            progress,
            out,
            video_in,
            audio_in,
            &self.commands.mux_to_mkv,
        )
    }

    /// 对应 `FFmpeg.muxToWebm`。
    pub fn mux_to_webm<R: FfmpegCommandRunner>(
        &self,
        runner: &mut R,
        progress: Option<&FfmpegProgress>,
        out: &str,
        video_in: &str,
        audio_in: &str,
    ) -> Result<bool, FfmpegException> {
        self.mux(
            runner,
            progress,
            out,
            video_in,
            audio_in,
            &self.commands.mux_to_webm,
        )
    }

    /// 对应 `FFmpeg.demuxAudio(FFMpegProgress progress, String out, String audioIn)`：
    /// 先 `-i %audio` 触发列出音轨，按 stderr 中 `Stream #0:X... Audio: codec` 逐轨解复用，
    /// 返回 `Some(files)`；首条输出为 `<out>.<container>`（由 `<out>.1.<container>` rename），
    /// 后续为 `<out>.<i>.<container>`。若探测命令未抛异常则返回 `None`（上游行为）。
    pub fn demux_audio<R: FfmpegCommandRunner>(
        &self,
        runner: &mut R,
        progress: Option<&FfmpegProgress>,
        out: &str,
        audio_in: &str,
    ) -> Result<Option<Vec<PathBuf>>, FfmpegException> {
        let last_modified_audio = file_modified_secs(Path::new(audio_in));
        let map = HashMap::new();
        let info_command = fill_command(
            self.get_full_path(),
            Some(out),
            None,
            Some(audio_in),
            &map,
            &["-i".to_string(), "%audio".to_string()],
        );
        let info_error = match runner.run_command(None, &info_command) {
            Ok(_) => return Ok(None),
            Err(error) => error,
        };
        Self::throw_ffmpeg_exception(info_error.clone())?;
        let stderr = info_error.stderr.as_deref().unwrap_or("");
        let audio_streams = parse_audio_streams(stderr);
        let mut ret = Vec::new();
        for (index, (stream_index, codec)) in audio_streams.into_iter().enumerate() {
            let i = index + 1;
            let mut map = HashMap::new();
            map.insert(
                "%map".to_string(),
                vec!["-map".to_string(), format!("0:{stream_index}")],
            );
            let container = codec_to_container(&codec);
            let tempout = format!("{out}.{i}.{container}");
            let tempout_path = PathBuf::from(&tempout);
            let command_result = match runner.run_command(
                progress,
                &fill_command(
                    self.get_full_path(),
                    Some(&tempout),
                    None,
                    Some(audio_in),
                    &map,
                    &self.commands.demux_generic,
                ),
            ) {
                Ok(stdout) => Ok(stdout),
                Err(error1) => {
                    Self::throw_ffmpeg_exception(error1.clone())?;
                    if error1.error == FfmpegErrorKind::PathLength {
                        let parent = tempout_path.parent().unwrap_or_else(|| Path::new("."));
                        let tmp_audio_in =
                            parent.join(format!("ffmpeg_audio_in_{}", unique_alltime_id()));
                        let tmp_out = parent.join(format!("ffmpeg_out{}", unique_alltime_id()));
                        let mut okay_flag = false;
                        let result = (|| {
                            std::fs::copy(audio_in, &tmp_audio_in)
                                .map_err(|e| FfmpegException::new(e.to_string()))?;
                            let tmp_out_str = tmp_out.to_string_lossy().into_owned();
                            let tmp_audio_str = tmp_audio_in.to_string_lossy().into_owned();
                            let stdout = runner.run_command(
                                progress,
                                &fill_command(
                                    self.get_full_path(),
                                    Some(&tmp_out_str),
                                    None,
                                    Some(&tmp_audio_str),
                                    &map,
                                    &self.commands.demux_generic,
                                ),
                            )?;
                            Self::move_file(&tempout_path, &tmp_out)?;
                            okay_flag = true;
                            Ok::<String, FfmpegException>(stdout)
                        })();
                        delete_file(&tmp_audio_in);
                        if !okay_flag {
                            delete_file(&tmp_out);
                        }
                        match result {
                            Ok(stdout) => Ok(stdout),
                            // 与上游一致：内层失败非 PATH_LENGTH 时外层 catch 抛初始 info 的异常。
                            Err(_) => Err(info_error.clone()),
                        }
                    } else {
                        // 上游此处 `throw e`（外层 info 异常），保留该行为。
                        Err(info_error.clone())
                    }
                }
            };
            if command_result.is_ok() {
                if i > 1 {
                    ret.push(tempout_path.clone());
                    self.preserve_mtime(&tempout_path, last_modified_audio);
                } else {
                    let final_path = PathBuf::from(format!("{out}.{container}"));
                    let _ = std::fs::rename(&tempout_path, &final_path);
                    self.preserve_mtime(&final_path, last_modified_audio);
                    ret.push(final_path);
                }
            }
        }
        Ok(Some(ret))
    }
}

fn log_info(_message: &str) {}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;
    use std::rc::Rc;

    type RunnerFn = Box<dyn FnMut(&[String]) -> Result<String, FfmpegException>>;

    struct FakeRunner {
        calls: Rc<RefCell<Vec<Vec<String>>>>,
        func: RunnerFn,
    }

    impl FfmpegCommandRunner for FakeRunner {
        fn run_command(
            &mut self,
            _progress: Option<&FfmpegProgress>,
            command_line: &[String],
        ) -> Result<String, FfmpegException> {
            self.calls.borrow_mut().push(command_line.to_vec());
            (self.func)(command_line)
        }
    }

    fn temp_dir(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "qw_jd_ffmpeg_{}_{}_{}",
            tag,
            std::process::id(),
            unique_alltime_id()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn command_output_path(command: &[String]) -> String {
        // 默认命令模板均把 `%out` 放在 `-y` 前。
        let index = command
            .iter()
            .position(|arg| arg == "-y")
            .and_then(|index| index.checked_sub(1))
            .unwrap_or(command.len() - 1);
        command[index].clone()
    }

    #[test]
    fn ffmpeg_demux_success_and_same_input_output_guard() {
        let dir = temp_dir("demux");
        let input = dir.join("in.mp4");
        std::fs::write(&input, b"input").unwrap();
        let output = dir.join("out.mp3");
        let calls = Rc::new(RefCell::new(Vec::new()));
        let output_for_runner = output.to_string_lossy().into_owned();
        let mut runner = FakeRunner {
            calls: calls.clone(),
            func: Box::new(move |command| {
                let out = command_output_path(command);
                std::fs::write(&out, b"decoded").unwrap();
                assert_eq!(out, output_for_runner);
                Ok("ok".to_string())
            }),
        };
        let ffmpeg = Ffmpeg::new("/opt/ffmpeg");
        let ok = ffmpeg
            .demux_mp3(
                &mut runner,
                None,
                output.to_str().unwrap(),
                input.to_str().unwrap(),
            )
            .unwrap();
        assert!(ok);
        assert_eq!(std::fs::read(&output).unwrap(), b"decoded");
        let calls = calls.borrow();
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0][0], "/opt/ffmpeg");
        assert_eq!(
            &calls[0][1..],
            &[
                "-i".to_string(),
                input.to_string_lossy().into_owned(),
                "-vn".to_string(),
                "-f".to_string(),
                "mp3".to_string(),
                "-c:a".to_string(),
                "copy".to_string(),
                output.to_string_lossy().into_owned(),
                "-y".to_string(),
            ]
        );
        drop(calls);

        let mut never_runner = FakeRunner {
            calls: Rc::new(RefCell::new(Vec::new())),
            func: Box::new(|_| panic!("same input/output must not run")),
        };
        let err = ffmpeg
            .demux_m4a(
                &mut never_runner,
                None,
                input.to_str().unwrap(),
                input.to_str().unwrap(),
            )
            .unwrap_err();
        assert_eq!(
            err.message,
            "demux failed because input file equals output file!"
        );
        crate::engines::jdownloader::cleanup_test_dir(&dir);
    }

    #[test]
    fn ffmpeg_demux_retries_with_temporary_files_on_path_length() {
        let dir = temp_dir("pathlen");
        let input = dir.join("input with special characters.mp4");
        std::fs::write(&input, b"input").unwrap();
        let output = dir.join("out.m4a");
        let output_for_runner = output.to_string_lossy().into_owned();
        let calls = Rc::new(RefCell::new(Vec::new()));
        let mut attempt = 0;
        let mut runner = FakeRunner {
            calls: calls.clone(),
            func: Box::new(move |command| {
                attempt += 1;
                if attempt == 1 {
                    return Err(FfmpegException::with_error(
                        "FFmpeg Failed: path too long?",
                        Some(""),
                        Some("No such file or directory"),
                        Some(FfmpegErrorKind::PathLength),
                    ));
                }
                let out = command_output_path(command);
                assert!(
                    command.iter().any(|arg| arg.contains("ffmpeg_out")),
                    "retry must use ffmpeg_out temp path: {command:?}"
                );
                assert!(
                    command.iter().any(|arg| arg.contains("ffmpeg_audio_in_")),
                    "retry must use ffmpeg_audio_in temp path: {command:?}"
                );
                assert_ne!(out, output_for_runner);
                std::fs::write(&out, b"retry-decoded").unwrap();
                Ok("ok".to_string())
            }),
        };
        let ffmpeg = Ffmpeg::new("ffmpeg");
        let ok = ffmpeg
            .demux_m4a(
                &mut runner,
                None,
                output.to_str().unwrap(),
                input.to_str().unwrap(),
            )
            .unwrap();
        assert!(ok);
        assert_eq!(std::fs::read(&output).unwrap(), b"retry-decoded");
        let calls = calls.borrow();
        assert_eq!(calls.len(), 2);
        let leftovers: Vec<_> = std::fs::read_dir(&dir)
            .unwrap()
            .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
            .filter(|name| name.starts_with("ffmpeg_"))
            .collect();
        // 上游 moveFile 复制后保留 tmpOut，仅清理 tmpAudioIn（okayFlag=true 时不删 tmpOut）。
        assert_eq!(leftovers.len(), 1, "leftovers: {leftovers:?}");
        assert!(leftovers[0].starts_with("ffmpeg_out"));
        assert!(!leftovers
            .iter()
            .any(|name| name.starts_with("ffmpeg_audio_in_")));
        crate::engines::jdownloader::cleanup_test_dir(&dir);
    }

    #[test]
    fn ffmpeg_demux_audio_enumerates_streams_and_renames_first_output() {
        let dir = temp_dir("demux_audio");
        let input = dir.join("in.mkv");
        std::fs::write(&input, b"input").unwrap();
        let out_prefix = dir.join("audio").to_string_lossy().into_owned();
        let calls = Rc::new(RefCell::new(Vec::new()));
        let out_for_runner = out_prefix.clone();
        let mut attempt = 0;
        let mut runner = FakeRunner {
            calls: calls.clone(),
            func: Box::new(move |command| {
                attempt += 1;
                if attempt == 1 {
                    return Err(FfmpegException::with_outputs(
                        "FFmpeg Failed",
                        Some(""),
                        Some(
                            "Stream #0:0[0x1](und): Audio: aac (LC)\nStream #0:2[0x2]: Audio: mp3\nStream #0:3: Video: h264",
                        ),
                    ));
                }
                let out = command_output_path(command);
                assert!(out.starts_with(&out_for_runner));
                std::fs::write(out, format!("track-{attempt}")).unwrap();
                Ok("ok".to_string())
            }),
        };
        let ffmpeg = Ffmpeg::new("ffmpeg");
        let files = ffmpeg
            .demux_audio(&mut runner, None, &out_prefix, input.to_str().unwrap())
            .unwrap()
            .unwrap();
        assert_eq!(
            files,
            vec![
                PathBuf::from(format!("{out_prefix}.m4a")),
                PathBuf::from(format!("{out_prefix}.2.mp3")),
            ]
        );
        assert_eq!(std::fs::read(&files[0]).unwrap(), b"track-2");
        assert_eq!(std::fs::read(&files[1]).unwrap(), b"track-3");
        let calls = calls.borrow();
        assert_eq!(calls.len(), 3);
        assert!(calls[1].windows(2).any(|pair| pair == ["-map", "0:0"]));
        assert!(calls[2].windows(2).any(|pair| pair == ["-map", "0:2"]));
        assert!(calls[1]
            .windows(2)
            .any(|pair| pair[0] == "-map" && pair[1] == "0:0"));
        assert!(calls[2]
            .windows(2)
            .any(|pair| pair[0] == "-map" && pair[1] == "0:2"));
        crate::engines::jdownloader::cleanup_test_dir(&dir);
    }

    #[test]
    fn ffmpeg_mux_retries_and_preserves_mtime_when_enabled() {
        let dir = temp_dir("mux");
        let video = dir.join("v.mp4");
        let audio = dir.join("a.m4a");
        let output = dir.join("out.mp4");
        std::fs::write(&video, b"v").unwrap();
        std::fs::write(&audio, b"a").unwrap();
        filetime::set_file_mtime(&video, filetime::FileTime::from_unix_time(1_600_000_000, 0))
            .unwrap();
        filetime::set_file_mtime(&audio, filetime::FileTime::from_unix_time(1_500_000_000, 0))
            .unwrap();
        let calls = Rc::new(RefCell::new(Vec::new()));
        let mut attempt = 0;
        let mut runner = FakeRunner {
            calls: calls.clone(),
            func: Box::new(move |command| {
                attempt += 1;
                if attempt == 1 {
                    return Err(FfmpegException::with_error(
                        "FFmpeg Failed: path too long?",
                        Some(""),
                        Some("Invalid argument"),
                        Some(FfmpegErrorKind::PathLength),
                    ));
                }
                let out = command_output_path(command);
                std::fs::write(out, b"muxed").unwrap();
                Ok("ok".to_string())
            }),
        };
        let mut ffmpeg = Ffmpeg::new("ffmpeg");
        ffmpeg.use_original_last_modified = true;
        let ok = ffmpeg
            .mux_to_mp4(
                &mut runner,
                None,
                output.to_str().unwrap(),
                video.to_str().unwrap(),
                audio.to_str().unwrap(),
            )
            .unwrap();
        assert!(ok);
        assert_eq!(std::fs::read(&output).unwrap(), b"muxed");
        let calls = calls.borrow();
        assert_eq!(calls.len(), 2);
        assert!(calls[0].windows(2).any(|pair| pair == ["-map", "0:0"]));
        let mtime = std::fs::metadata(&output).unwrap().modified().unwrap();
        assert_eq!(
            mtime,
            UNIX_EPOCH + Duration::from_secs(1_600_000_000),
            "mux uses max(video, audio) mtime when original-last-modified is enabled"
        );
        crate::engines::jdownloader::cleanup_test_dir(&dir);
    }
    #[cfg(unix)]
    #[test]
    fn system_ffmpeg_runner_captures_streams_progress_and_failure() {
        let mut runner = SystemFfmpegRunner::new();
        let progress = FfmpegProgress::new();
        let command = vec![
            "/bin/sh".to_string(),
            "-c".to_string(),
            "printf 'Duration: 00:00:10.00, start: 0\\rframe= 1 time=00:00:02.00 speed=1x\\r' >&2; printf 'hello'".to_string(),
        ];
        let stdout = runner
            .run_command(Some(&progress), &command)
            .expect("script exits 0");
        assert_eq!(stdout, "hello");
        assert_eq!(progress.get_current(), 2_000);
        assert_eq!(progress.get_total(), 10_000);

        let failing = vec![
            "/bin/sh".to_string(),
            "-c".to_string(),
            "printf 'Invalid argument' >&2; exit 1".to_string(),
        ];
        let error = runner.run_command(None, &failing).unwrap_err();
        assert_eq!(error.get_error(), FfmpegErrorKind::PathLength);
        assert!(error.get_stderr().unwrap().contains("Invalid argument"));
    }
    #[test]
    fn ffmpeg_supported_flags_query_runner_and_type_args() {
        let dir = temp_dir("flags");
        let binary = dir.join("ffmpeg");
        std::fs::write(&binary, b"").unwrap();
        let calls = Rc::new(RefCell::new(Vec::new()));
        let runner_calls = calls.clone();
        let mut runner = FakeRunner {
            calls: runner_calls,
            func: Box::new(move |command| match command.last().map(String::as_str) {
                Some("-codecs") => {
                    Ok(" DEA.L. opus  Opus\n DEA.L. vorbis Vorbis\n DEV.L. av1 AV1\n".to_string())
                }
                Some("-formats") => Ok(
                    " DE dash  DASH\n DE matroska,webm WebM\n D  hls,applehttp HLS\n".to_string(),
                ),
                _ => Ok("configuration: --enable-gpl".to_string()),
            }),
        };
        let ffmpeg = Ffmpeg::new(binary.to_string_lossy().into_owned());
        let supported = ffmpeg.get_supported_flags(&mut runner).unwrap();
        assert_eq!(supported.len(), 6);
        assert!(supported.contains(&FfmpegFlag::Opus));
        assert!(supported.contains(&FfmpegFlag::Hls));
        let recorded = calls.borrow();
        assert_eq!(recorded.len(), 3);
        // LIB 无参，随后 FORMAT(-formats)、CODEC(-codecs)，与 FLAGTYPE 声明顺序一致。
        assert_eq!(recorded[0], vec![binary.to_string_lossy().into_owned()]);
        assert_eq!(
            recorded[1],
            vec![
                binary.to_string_lossy().into_owned(),
                "-formats".to_string()
            ]
        );
        assert_eq!(
            recorded[2],
            vec![binary.to_string_lossy().into_owned(), "-codecs".to_string()]
        );
        drop(recorded);
        assert_eq!(
            ffmpeg.is_supported_flag(FfmpegFlag::Opus, &mut runner),
            Some(true)
        );
        assert_eq!(
            ffmpeg.is_supported_flag(FfmpegFlag::Vorbis, &mut runner),
            Some(true)
        );
        assert_eq!(
            ffmpeg.is_supported_flag(FfmpegFlag::Dash, &mut runner),
            Some(true)
        );
        assert_eq!(
            ffmpeg
                .get_supported(FfmpegFlagType::Format, &mut runner)
                .unwrap()
                .len(),
            3
        );
        let missing = Ffmpeg::new("/no/such/ffmpeg");
        assert_eq!(missing.get_supported_flags(&mut runner), None);
        assert_eq!(
            missing.is_supported_flag(FfmpegFlag::Opus, &mut runner),
            None
        );
        assert_eq!(
            missing.get_supported(FfmpegFlagType::Lib, &mut runner),
            None
        );
        crate::engines::jdownloader::cleanup_test_dir(&dir);
    }
}
