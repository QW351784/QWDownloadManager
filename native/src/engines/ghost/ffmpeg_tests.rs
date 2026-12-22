use super::super::HttpParser;
use super::*;

use std::fs;
use std::net::TcpListener;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;

use tiny_http::{Header, Response, Server, StatusCode};

fn build_track_box(
    handler_type: &[u8; 4],
    timescale: u32,
    sample_count: u32,
    sample_delta: u32,
    sample_size: u32,
    chunk_offsets: &[u32],
    sync_samples: Option<&[u32]>,
) -> Vec<u8> {
    let duration = sample_count * sample_delta;
    let mut tkhd_payload = vec![0u8; 84];
    tkhd_payload[0..4].copy_from_slice(&[0, 0, 0, 3]);
    tkhd_payload[12..16]
        .copy_from_slice(&(if handler_type == b"vide" { 1u32 } else { 2u32 }).to_be_bytes());
    tkhd_payload[20..24].copy_from_slice(&duration.to_be_bytes());
    let tkhd = super::super::ffmpeg_container::build_box(b"tkhd", &tkhd_payload);

    let mut mdhd_payload = vec![0u8; 24];
    mdhd_payload[12..16].copy_from_slice(&timescale.to_be_bytes());
    mdhd_payload[16..20].copy_from_slice(&duration.to_be_bytes());
    let mdhd = super::super::ffmpeg_container::build_box(b"mdhd", &mdhd_payload);

    let mut hdlr_payload = vec![0u8; 8];
    hdlr_payload.extend_from_slice(handler_type);
    hdlr_payload.extend_from_slice(&[0u8; 12]);
    hdlr_payload.extend_from_slice(b"Handler\0");
    let hdlr = super::super::ffmpeg_container::build_box(b"hdlr", &hdlr_payload);

    let mut stsd_payload = vec![0u8; 4];
    stsd_payload.extend_from_slice(&1u32.to_be_bytes());
    stsd_payload.extend_from_slice(&super::super::ffmpeg_container::build_box(
        b"avc1", &[0u8; 78],
    ));
    let stsd = super::super::ffmpeg_container::build_box(b"stsd", &stsd_payload);

    let mut stts_payload = vec![0u8; 4];
    stts_payload.extend_from_slice(&1u32.to_be_bytes());
    stts_payload.extend_from_slice(&sample_count.to_be_bytes());
    stts_payload.extend_from_slice(&sample_delta.to_be_bytes());
    let stts = super::super::ffmpeg_container::build_box(b"stts", &stts_payload);

    let mut stsc_payload = vec![0u8; 4];
    stsc_payload.extend_from_slice(&1u32.to_be_bytes());
    stsc_payload.extend_from_slice(&1u32.to_be_bytes());
    stsc_payload.extend_from_slice(&1u32.to_be_bytes());
    stsc_payload.extend_from_slice(&1u32.to_be_bytes());
    let stsc = super::super::ffmpeg_container::build_box(b"stsc", &stsc_payload);

    let mut stsz_payload = vec![0u8; 4];
    stsz_payload.extend_from_slice(&sample_size.to_be_bytes());
    stsz_payload.extend_from_slice(&sample_count.to_be_bytes());
    let stsz = super::super::ffmpeg_container::build_box(b"stsz", &stsz_payload);

    let mut stco_payload = vec![0u8; 4];
    stco_payload.extend_from_slice(&(chunk_offsets.len() as u32).to_be_bytes());
    for offset in chunk_offsets {
        stco_payload.extend_from_slice(&offset.to_be_bytes());
    }
    let stco = super::super::ffmpeg_container::build_box(b"stco", &stco_payload);

    let mut stbl_children = vec![stsd, stts];
    if let Some(samples) = sync_samples {
        let mut stss_payload = vec![0u8; 4];
        stss_payload.extend_from_slice(&(samples.len() as u32).to_be_bytes());
        for sample in samples {
            stss_payload.extend_from_slice(&sample.to_be_bytes());
        }
        stbl_children.push(super::super::ffmpeg_container::build_box(
            b"stss",
            &stss_payload,
        ));
    }
    stbl_children.extend([stsc, stsz, stco]);
    let mut stbl_payload = Vec::new();
    for child in stbl_children {
        stbl_payload.extend_from_slice(&child);
    }
    let stbl = super::super::ffmpeg_container::build_box(b"stbl", &stbl_payload);
    let minf = super::super::ffmpeg_container::build_box(b"minf", &stbl);
    let mut mdia_payload = Vec::new();
    mdia_payload.extend_from_slice(&mdhd);
    mdia_payload.extend_from_slice(&hdlr);
    mdia_payload.extend_from_slice(&minf);
    let mdia = super::super::ffmpeg_container::build_box(b"mdia", &mdia_payload);
    let mut trak_payload = Vec::new();
    trak_payload.extend_from_slice(&tkhd);
    trak_payload.extend_from_slice(&mdia);
    super::super::ffmpeg_container::build_box(b"trak", &trak_payload)
}

pub(crate) fn build_progressive_mp4(faststart: bool, padding_size: usize) -> Vec<u8> {
    let build_box = super::super::ffmpeg_container::build_box;
    let ftyp = build_box(b"ftyp", b"isom\x00\x00\x02\x00isomiso2mp41");
    let sample_count = 10u32;
    let video_sample_size = 1000usize;
    let audio_sample_size = 500usize;
    let stride = video_sample_size + audio_sample_size;

    let mut chunks = Vec::new();
    for i in 0..sample_count {
        let v_tag = format!("VID_{i:02}_");
        chunks.extend_from_slice(v_tag.as_bytes());
        chunks.extend(std::iter::repeat(i as u8).take(video_sample_size - v_tag.len()));
        let a_tag = format!("AUD_{i:02}_");
        chunks.extend_from_slice(a_tag.as_bytes());
        chunks.extend(std::iter::repeat(i as u8).take(audio_sample_size - a_tag.len()));
    }
    if padding_size > 0 {
        chunks.extend(std::iter::repeat(0u8).take(padding_size));
    }
    let mdat = build_box(b"mdat", &chunks);

    let mut mvhd_payload = vec![0u8; 100];
    mvhd_payload[12..16].copy_from_slice(&1000u32.to_be_bytes());
    mvhd_payload[16..20].copy_from_slice(&(sample_count * 1000).to_be_bytes());
    let mvhd = build_box(b"mvhd", &mvhd_payload);

    let make_moov = |mdat_data_start: usize| -> Vec<u8> {
        let v_offsets: Vec<u32> = (0..sample_count)
            .map(|i| (mdat_data_start + i as usize * stride) as u32)
            .collect();
        let a_offsets: Vec<u32> = (0..sample_count)
            .map(|i| (mdat_data_start + i as usize * stride + video_sample_size) as u32)
            .collect();
        let v_trak = build_track_box(
            b"vide",
            1000,
            sample_count,
            1000,
            video_sample_size as u32,
            &v_offsets,
            Some(&[1, 3, 5, 7, 9]),
        );
        let a_trak = build_track_box(
            b"soun",
            1000,
            sample_count,
            1000,
            audio_sample_size as u32,
            &a_offsets,
            None,
        );
        let mut moov_payload = Vec::new();
        moov_payload.extend_from_slice(&mvhd);
        moov_payload.extend_from_slice(&v_trak);
        moov_payload.extend_from_slice(&a_trak);
        build_box(b"moov", &moov_payload)
    };

    if faststart {
        let dummy_moov = make_moov(0);
        let mdat_data_start = ftyp.len() + dummy_moov.len() + 8;
        let moov = make_moov(mdat_data_start);
        let mut out = Vec::new();
        out.extend_from_slice(&ftyp);
        out.extend_from_slice(&moov);
        out.extend_from_slice(&mdat);
        out
    } else {
        let mdat_data_start = ftyp.len() + 8;
        let moov = make_moov(mdat_data_start);
        let mut out = Vec::new();
        out.extend_from_slice(&ftyp);
        out.extend_from_slice(&mdat);
        out.extend_from_slice(&moov);
        out
    }
}

fn parse_byte_range(value: &str, total: usize) -> Option<(usize, usize)> {
    let spec = value.trim().strip_prefix("bytes=")?;
    let (start, end) = spec.split_once('-')?;
    let start = start.parse::<usize>().ok()?;
    let end = if end.is_empty() {
        total.saturating_sub(1)
    } else {
        end.parse::<usize>().ok()?.min(total.saturating_sub(1))
    };
    if start >= total || end < start {
        return None;
    }
    Some((start, end))
}

struct RangeServer {
    port: u16,
    stop: Arc<AtomicBool>,
    handle: Option<thread::JoinHandle<()>>,
}

impl RangeServer {
    fn start(content: Vec<u8>, content_type: &str, name: &str) -> Self {
        let server = Server::http("127.0.0.1:0").unwrap();
        let addr = server.server_addr().to_ip().unwrap();
        let stop = Arc::new(AtomicBool::new(false));
        let stop_thread = stop.clone();
        let content = Arc::new(content);
        let content_type = content_type.to_string();
        let name = name.to_string();
        let handle = thread::spawn(move || {
            while !stop_thread.load(Ordering::SeqCst) {
                let request = match server.recv_timeout(Duration::from_millis(50)) {
                    Ok(Some(request)) => request,
                    _ => continue,
                };
                let content = content.clone();
                let content_type = content_type.clone();
                let name = name.clone();
                let _ = thread::spawn(move || {
                    let total = content.len();
                    let range = request
                        .headers()
                        .iter()
                        .find(|header| header.field.equiv("Range"))
                        .map(|header| header.value.as_str().to_string());
                    let parsed = match range.as_deref() {
                        Some(value) => parse_byte_range(value, total),
                        None => Some((0, total.saturating_sub(1))),
                    };
                    let Some((start, end)) = parsed else {
                        let mut response =
                            Response::from_data(Vec::new()).with_status_code(StatusCode(416));
                        response.add_header(
                            Header::from_bytes("Content-Range", format!("bytes */{total}"))
                                .unwrap(),
                        );
                        let _ = request.respond(response);
                        return;
                    };
                    let body = content[start..=end].to_vec();
                    let length = body.len();
                    let mut response = Response::from_data(body);
                    if range.is_some() {
                        response = response.with_status_code(StatusCode(206));
                        response.add_header(
                            Header::from_bytes(
                                "Content-Range",
                                format!("bytes {start}-{end}/{total}"),
                            )
                            .unwrap(),
                        );
                    }
                    response = response.with_chunked_threshold(8 * 1024 * 1024);
                    response.add_header(
                        Header::from_bytes("Content-Type", content_type.clone()).unwrap(),
                    );
                    if !name.is_empty() {
                        response.add_header(
                            Header::from_bytes(
                                "Content-Disposition",
                                format!("attachment; filename=\"{name}\""),
                            )
                            .unwrap(),
                        );
                    }
                    response.add_header(Header::from_bytes("Accept-Ranges", "bytes").unwrap());
                    response.add_header(
                        Header::from_bytes("Content-Length", length.to_string()).unwrap(),
                    );
                    let _ = request.respond(response);
                });
            }
        });
        Self {
            port: addr.port(),
            stop,
            handle: Some(handle),
        }
    }

    fn url(&self, path: &str) -> String {
        format!("http://127.0.0.1:{}{}", self.port, path)
    }
}

impl Drop for RangeServer {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }
}

fn parse_video(url: &str, folder: &Path) -> Result<FFmpegTask, TaskError> {
    let mut options = TaskOptions::new(url);
    options.output_folder = folder.to_path_buf();
    let file = probe(&options)?;
    options.file = Some(file);
    assert!(VideoParser::new().match_options(&options));
    VideoParser::new().parse(&options)
}

fn missing_runtime() -> FFmpegRuntime {
    FFmpegRuntime::default().with_overrides("", "")
}

fn run_task(task: &mut FFmpegTask, runtime: &FFmpegRuntime) -> Result<RunOutcome, TaskError> {
    assert_eq!(task.set_status(TaskStatus::Running), TaskStatus::Running);
    task.run_with_runtime(RunHooks::default(), runtime)
}

#[test]
fn parse_video_reads_duration_for_head_and_tail_moov() {
    for (faststart, padding) in [(true, 0usize), (false, 80_000usize)] {
        let mp4 = build_progressive_mp4(faststart, padding);
        let server = RangeServer::start(mp4.clone(), "video/mp4", "v.mp4");
        let dir = tempfile::tempdir().unwrap();
        let task = parse_video(&server.url("/media"), dir.path()).unwrap();
        assert_eq!(task.task.pack_id, "ffmpeg");
        assert_eq!(task.name(), "v.mp4");
        assert_eq!(task.duration, 10);
        assert!(task.can_trim());
        assert_eq!(task.file_size(), mp4.len() as u64);
    }
}

#[test]
fn parse_browser_resource_delegates_to_video_parser() {
    let mp4 = build_progressive_mp4(true, 0);
    let server = RangeServer::start(mp4.clone(), "video/mp4", "v.mp4");
    let dir = tempfile::tempdir().unwrap();
    let mut base = TaskOptions::new(server.url("/media"));
    base.output_folder = dir.path().to_path_buf();
    let mut resource = ResourceTaskOptions::new(base);
    resource.name = "clip.mp4".to_string();
    resource.size = mp4.len() as u64;
    resource.can_use_range_requests = true;

    let parser = VideoParser::new();
    assert!(parser.match_resource(&resource));
    let task = parser.parse_resource(&resource).unwrap();
    assert_eq!(task.name(), "clip.mp4");
    assert_eq!(task.duration, 10);
    assert_eq!(task.file_size(), mp4.len() as u64);
}

#[test]
fn parse_unindexed_video_falls_back_to_plain_http_file() {
    let content = b"not a valid mp4".repeat(200);
    let server = RangeServer::start(content.clone(), "video/mp4", "v.mp4");
    let dir = tempfile::tempdir().unwrap();
    let mut options = TaskOptions::new(server.url("/media"));
    options.output_folder = dir.path().to_path_buf();
    let file = probe(&options).unwrap();
    options.file = Some(file);
    assert!(VideoParser::new().match_options(&options));
    assert!(VideoParser::new().parse(&options).is_err());
    let built = HttpParser::new().parse(&options).unwrap();
    assert_eq!(built.task.name, "v.mp4");
    assert_eq!(built.task.pack_id, "http");
}

#[test]
fn set_time_range_updates_name_and_size() {
    let mp4 = build_progressive_mp4(true, 0);
    let server = RangeServer::start(mp4.clone(), "video/mp4", "v.mp4");
    let dir = tempfile::tempdir().unwrap();
    let mut task = parse_video(&server.url("/media"), dir.path()).unwrap();

    task.set_time_range(3, 6);
    assert!(task.is_trimmed());
    assert!(task.video_step.http.is_range_step);
    assert_eq!(task.name(), "v [00m03s-00m06s].mp4");
    assert!(task.file_size() > 0 && task.file_size() < mp4.len() as u64);
    assert!(task
        .video_step
        .output_path()
        .ends_with(Path::new("v [00m03s-00m06s].mp4.ghd").join("video.mp4")));
    assert_eq!(task.ffmpeg_step.base.output_path.is_empty(), false);

    task.set_name("lecture.mp4");
    assert_eq!(task.base_name, "lecture.mp4");
    assert_eq!(task.name(), "lecture [00m03s-00m06s].mp4");

    task.set_time_range(0, 0);
    assert!(!task.is_trimmed());
    assert_eq!(task.name(), "lecture.mp4");
    assert_eq!(task.file_size(), mp4.len() as u64);
    assert_eq!(task.video_step.http.http_byte_offset, 0);
    assert_eq!(task.video_step.http.file_size, mp4.len() as i64);
    assert!(task.ffmpeg_step.base.output_path.is_empty());
    assert_eq!(
        task.video_step.output_path(),
        dir.path().join("lecture.mp4")
    );
}

#[test]
fn run_untrimmed_video_downloads_directly_without_ffmpeg() {
    let mp4 = build_progressive_mp4(true, 0);
    let server = RangeServer::start(mp4.clone(), "video/mp4", "v.mp4");
    let dir = tempfile::tempdir().unwrap();
    let mut task = parse_video(&server.url("/media"), dir.path()).unwrap();

    let outcome = run_task(&mut task, &missing_runtime()).unwrap();
    assert_eq!(outcome, RunOutcome::Completed);
    assert_eq!(task.status(), TaskStatus::Completed);
    assert_eq!(fs::read(dir.path().join("v.mp4")).unwrap(), mp4);
    assert!(!dir.path().join("v.mp4.ghd").exists());
    assert_eq!(task.current_snapshot().0, 100.0);
}

#[test]
fn run_trimmed_video_without_ffmpeg_fails_with_install_error() {
    let mp4 = build_progressive_mp4(true, 0);
    let server = RangeServer::start(mp4, "video/mp4", "v.mp4");
    let dir = tempfile::tempdir().unwrap();
    let mut task = parse_video(&server.url("/media"), dir.path()).unwrap();
    task.set_time_range(2, 6);

    let error = run_task(&mut task, &missing_runtime()).unwrap_err();
    assert_eq!(task.status(), TaskStatus::Failed);
    assert_eq!(error.params.get("name").map(String::as_str), Some("FFmpeg"));
    let last = task.task.last_error().unwrap();
    assert_eq!(last.params.get("name").map(String::as_str), Some("FFmpeg"));
    assert!(last.to_string().contains("FFmpeg 未安装"));
}

#[cfg(unix)]
fn write_fake_ffmpeg(dir: &Path, stderr_line: &str, exit_code: i32) -> String {
    use std::os::unix::fs::PermissionsExt;
    let script = dir.join("fake_ffmpeg");
    let code = exit_code & 0xFF;
    let body = format!("#!/bin/sh\necho '{}' >&2\nexit {}\n", stderr_line, code);
    fs::write(&script, body).unwrap();
    let mut permissions = fs::metadata(&script).unwrap().permissions();
    permissions.set_mode(0o755);
    fs::set_permissions(&script, permissions).unwrap();
    script.to_string_lossy().into_owned()
}

#[cfg(unix)]
#[test]
fn run_merge_failure_reports_expected_error() {
    let cases = [
        (
            -13,
            "[out#0/mp4] Error opening output: Permission denied",
            "无权限写入成品文件",
        ),
        (
            1,
            "Invalid data found when processing input",
            "FFmpeg 合并失败",
        ),
    ];
    let mp4 = build_progressive_mp4(true, 0);
    for (exit_code, stderr_line, expected_prefix) in cases {
        let server = RangeServer::start(mp4.clone(), "video/mp4", "v.mp4");
        let dir = tempfile::tempdir().unwrap();
        let mut task = parse_video(&server.url("/media"), dir.path()).unwrap();
        task.set_time_range(2, 6);
        let script = write_fake_ffmpeg(dir.path(), stderr_line, exit_code);
        let runtime = FFmpegRuntime::default().with_overrides(script.clone(), script);
        assert!(run_task(&mut task, &runtime).is_err());
        assert_eq!(task.status(), TaskStatus::Failed);
        let last = task.task.last_error().unwrap();
        assert!(
            last.message.starts_with(expected_prefix),
            "message={}",
            last.message
        );
    }
}

#[test]
fn relink_same_video_updates_url() {
    let mp4 = build_progressive_mp4(true, 0);
    let server1 = RangeServer::start(mp4.clone(), "video/mp4", "v.mp4");
    let server2 = RangeServer::start(mp4.clone(), "video/mp4", "v.mp4");
    let dir = tempfile::tempdir().unwrap();
    let mut task = parse_video(&server1.url("/media"), dir.path()).unwrap();
    let new_task = parse_video(&server2.url("/media"), dir.path()).unwrap();
    let new_url = new_task.task.url.clone();

    task.relink(&new_task).unwrap();
    assert_eq!(task.task.url, new_url);
    assert_eq!(task.video_step.http.url, new_url);

    let outcome = run_task(&mut task, &missing_runtime()).unwrap();
    assert_eq!(outcome, RunOutcome::Completed);
    assert_eq!(fs::read(dir.path().join("v.mp4")).unwrap(), mp4);
}

#[test]
fn relink_other_video_rejects() {
    let mp4 = build_progressive_mp4(true, 0);
    let other = build_progressive_mp4(true, 1024);
    let server1 = RangeServer::start(mp4, "video/mp4", "v.mp4");
    let server2 = RangeServer::start(other, "video/mp4", "v.mp4");
    let dir = tempfile::tempdir().unwrap();
    let mut task = parse_video(&server1.url("/media"), dir.path()).unwrap();
    let other_task = parse_video(&server2.url("/media"), dir.path()).unwrap();
    let error = task.relink(&other_task).unwrap_err();
    assert!(error.to_string().contains("新链接的内容与原任务不同"));
}

#[test]
fn relink_accepts_http_task_with_same_size() {
    let mp4 = build_progressive_mp4(true, 0);
    let server = RangeServer::start(mp4.clone(), "video/mp4", "v.mp4");
    let dir = tempfile::tempdir().unwrap();
    let mut task = parse_video(&server.url("/media"), dir.path()).unwrap();
    let mut options = TaskOptions::new(server.url("/mirror"));
    options.output_folder = dir.path().to_path_buf();
    options.file = Some(probe(&options).unwrap());
    let http_task = HttpParser::new().parse(&options).unwrap();
    task.relink(&http_task).unwrap();
    assert_eq!(task.task.url, server.url("/mirror"));
    assert!(task.video_index.is_some());
    assert_eq!(
        run_task(&mut task, &missing_runtime()).unwrap(),
        RunOutcome::Completed
    );
    assert_eq!(fs::read(dir.path().join("v.mp4")).unwrap(), mp4);
}

#[cfg(unix)]
#[test]
fn canceling_ffmpeg_process_marks_task_paused() {
    use std::os::unix::fs::PermissionsExt;
    let mp4 = build_progressive_mp4(true, 0);
    let server = RangeServer::start(mp4.clone(), "video/mp4", "v.mp4");
    let dir = tempfile::tempdir().unwrap();
    let mut task = parse_video(&server.url("/media"), dir.path()).unwrap();
    task.set_time_range(2, 6);
    // 预先落好视频资源并标记完成，让测试只覆盖 FFmpeg 子进程取消路径，
    // 避免本地 HTTP 资源下载偶发阻塞吞掉 300ms 取消窗口。
    let video_path = task.video_step.output_path();
    if let Some(parent) = video_path.parent() {
        fs::create_dir_all(parent).unwrap();
    }
    fs::write(&video_path, &mp4).unwrap();
    task.video_step.http.base.set_status(TaskStatus::Completed);
    let script = dir.path().join("slow_ffmpeg");
    // 纯 shell 内建死循环：被 SIGKILL 后不会留下继承 stdout/stderr 的子进程。
    fs::write(&script, "#!/bin/sh\nwhile :; do :; done\n").unwrap();
    let mut permissions = fs::metadata(&script).unwrap().permissions();
    permissions.set_mode(0o755);
    fs::set_permissions(&script, permissions).unwrap();
    let script = script.to_string_lossy().into_owned();
    let runtime = FFmpegRuntime::default().with_overrides(script.clone(), script);
    assert_eq!(task.set_status(TaskStatus::Running), TaskStatus::Running);
    let cancelled = Arc::new(AtomicBool::new(false));
    let cancel_flag = cancelled.clone();
    let setter = thread::spawn(move || {
        thread::sleep(Duration::from_millis(300));
        cancel_flag.store(true, Ordering::SeqCst);
    });
    let hooks = RunHooks {
        cancelled: Arc::new(move || cancelled.load(Ordering::SeqCst)),
        ..Default::default()
    };
    let started = std::time::Instant::now();
    let outcome = task.run_with_runtime(hooks, &runtime).unwrap();
    let _ = setter.join();
    assert_eq!(outcome, RunOutcome::Cancelled);
    assert_eq!(task.status(), TaskStatus::Paused);
    assert!(started.elapsed() < Duration::from_secs(5));
}

#[test]
fn parse_merge_task_probes_duration_and_updates_trim_size() {
    let mp4 = build_progressive_mp4(true, 0);
    let video_server = RangeServer::start(mp4.clone(), "video/mp4", "video.mp4");
    let audio_server = RangeServer::start(mp4.clone(), "video/mp4", "audio.m4a");
    let video_url = video_server.url("/video");
    let audio_url = audio_server.url("/audio");
    let dir = tempfile::tempdir().unwrap();

    let mut base = TaskOptions::new(video_url.clone());
    base.output_folder = dir.path().to_path_buf();
    let mut merge = MergeTaskOptions::new(base);
    let mut video_options = ResourceTaskOptions::new(TaskOptions::new(video_url));
    video_options.name = "movie".to_string();
    video_options.size = mp4.len() as u64;
    video_options.can_use_range_requests = true;
    let mut audio_options = ResourceTaskOptions::new(TaskOptions::new(audio_url));
    audio_options.name = "movie".to_string();
    audio_options.size = mp4.len() as u64;
    audio_options.can_use_range_requests = true;
    merge.video = Some(video_options);
    merge.audio = Some(audio_options);

    let parser = MergeParser::new();
    assert!(parser.match_merge_options(&merge));
    let mut task = parser.parse_merge(&merge).unwrap();
    assert!(task.has_audio());
    assert_eq!(task.duration, 10);
    assert_eq!(task.file_size(), (mp4.len() * 2) as u64);
    assert!(task.ffmpeg_step.base.output_path.ends_with("movie.mp4"));

    task.set_time_range(2, 6);
    assert_eq!(task.name(), "movie [00m02s-00m06s].mp4");
    assert!(task.file_size() > 0 && task.file_size() < (mp4.len() * 2) as u64);
    let video_path = task.video_step.output_path();
    let audio_path = task.audio_step.as_ref().unwrap().output_path();
    assert!(video_path.ends_with(Path::new("movie [00m02s-00m06s].mp4.ghd").join("video.mp4")));
    assert!(audio_path.ends_with(Path::new("movie [00m02s-00m06s].mp4.ghd").join("audio.m4a")));
}

#[test]
fn completed_file_survives_placeholder_cleanup() {
    let mp4 = build_progressive_mp4(true, 0);
    let server = RangeServer::start(mp4.clone(), "video/mp4", "v.mp4");
    let dir = tempfile::tempdir().unwrap();
    let mut task = parse_video(&server.url("/media"), dir.path()).unwrap();
    assert_eq!(
        run_task(&mut task, &missing_runtime()).unwrap(),
        RunOutcome::Completed
    );
    task.task.delete_placeholders();
    assert_eq!(fs::read(dir.path().join("v.mp4")).unwrap(), mp4);
}

#[test]
fn fetch_range_rejects_non_range_response() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let handle = thread::spawn(move || {
        if let Ok((mut stream, _)) = listener.accept() {
            let mut buf = [0u8; 2048];
            let _ = std::io::Read::read(&mut stream, &mut buf);
            let _ = std::io::Write::write_all(
                &mut stream,
                b"HTTP/1.1 200 OK\r\nContent-Length: 4\r\nConnection: close\r\n\r\ntest",
            );
        }
    });
    let error = fetch_range(
        &format!("http://127.0.0.1:{port}/x"),
        0,
        4,
        &HashMap::new(),
        "",
        "",
        "",
        true,
    )
    .unwrap_err();
    assert!(error.to_string().contains("服务器拒绝了范围请求"));
    let _ = handle.join();
}

#[test]
fn runtime_overrides_and_missing_paths_are_explicit() {
    let runtime = FFmpegRuntime::default().with_overrides("", "");
    assert!(runtime.path().is_empty());
    assert!(runtime.ffprobe_path().is_empty());
    let custom = FFmpegRuntime::default().with_overrides("/tmp/a", "/tmp/b");
    assert_eq!(custom.path(), "/tmp/a");
    assert_eq!(custom.ffprobe_path(), "/tmp/b");
}

#[test]
fn ffmpeg_task_state_machine_matches_upstream_selection() {
    let mp4 = build_progressive_mp4(true, 0);
    let server = RangeServer::start(mp4.clone(), "video/mp4", "v.mp4");
    let dir = tempfile::tempdir().unwrap();
    let task = parse_video(&server.url("/media"), dir.path()).unwrap();
    assert_eq!(task.task.steps.len(), 2);
    assert_eq!(task.task.steps[0].step_index, 1);
    assert_eq!(task.task.steps[1].step_index, 2);
    assert_eq!(task.current_snapshot().0, 0.0);

    // 未裁剪单视频：FFmpegStep 不参与状态汇总，任务在视频完成后即可结束。
    let mut untrimmed = task.clone();
    assert_eq!(
        untrimmed.set_status(TaskStatus::Running),
        TaskStatus::Running
    );
    assert_eq!(untrimmed.video_step.http.base.status, TaskStatus::Running);
    assert_eq!(untrimmed.ffmpeg_step.base.status, TaskStatus::Waiting);
    assert_eq!(
        untrimmed.set_status(TaskStatus::Completed),
        TaskStatus::Completed
    );
    assert_eq!(untrimmed.task.steps[0].status, TaskStatus::Completed);
    assert_eq!(untrimmed.task.steps[1].status, TaskStatus::Waiting);

    let mut trimmed = task;
    trimmed.set_time_range(1, 2);
    assert_eq!(trimmed.task.steps.len(), 2);
    assert_eq!(trimmed.set_status(TaskStatus::Running), TaskStatus::Running);
    assert_eq!(trimmed.video_step.http.base.status, TaskStatus::Running);
    assert_eq!(trimmed.ffmpeg_step.base.status, TaskStatus::Running);
    assert!(!trimmed.task.can_pause() || trimmed.task.steps[0].can_pause);
    trimmed.reset();
    assert_eq!(trimmed.status(), TaskStatus::Waiting);
    assert_eq!(trimmed.video_step.http.base.status, TaskStatus::Waiting);
}

#[cfg(not(windows))]
#[test]
fn ffmpeg_runtime_installs_verified_archive_and_rejects_bad_checksum() {
    use std::io::Write as _;

    fn sha256_hex(bytes: &[u8]) -> String {
        use sha2::{Digest, Sha256};
        Sha256::digest(bytes)
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect()
    }

    let dir = std::env::temp_dir().join(format!(
        "ghost-ffmpeg-runtime-install-{}-{}",
        std::process::id(),
        chrono_free_nonce()
    ));
    let _ = std::fs::remove_dir_all(&dir);
    let runtime = FFmpegRuntime::new(&dir);
    let target = build_asset_target().unwrap();
    let asset_name = format!("ffmpeg-{target}.{}", ffmpeg_archive_extension());

    let script = b"#!/bin/sh\necho ffmpeg\n";
    let mut tar_bytes = Vec::new();
    {
        let mut builder = tar::Builder::new(&mut tar_bytes);
        let mut header = tar::Header::new_gnu();
        header.set_path("ffmpeg").unwrap();
        header.set_size(script.len() as u64);
        header.set_mode(0o755);
        header.set_cksum();
        builder.append(&header, &script[..]).unwrap();
        builder.finish().unwrap();
    }
    let mut gzip = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
    gzip.write_all(&tar_bytes).unwrap();
    let archive_bytes = gzip.finish().unwrap();
    let expected_sha = sha256_hex(&archive_bytes);
    let mut progress_seen = Vec::new();
    let mut fetch = |_tag: &str,
                     asset: &str,
                     path: &Path,
                     progress: &mut dyn FnMut(f64)|
     -> Result<(), TaskError> {
        if asset.ends_with(".sha256") {
            std::fs::write(path, format!("{expected_sha}  {asset_name}\n")).unwrap();
        } else {
            std::fs::write(path, &archive_bytes).unwrap();
            progress(1.0);
        }
        Ok(())
    };
    runtime
        .install_release("v1.0.0", &mut |value| progress_seen.push(value), &mut fetch)
        .unwrap();
    assert_eq!(progress_seen, vec![1.0]);
    assert!(runtime.path().starts_with(&dir.to_string_lossy()[..]));
    assert!(runtime.path().ends_with("ffmpeg"));
    assert!(!runtime
        .ffprobe_path()
        .starts_with(&dir.to_string_lossy()[..]));
    assert!(!dir.join(&asset_name).exists());
    assert!(!dir.join(format!("{asset_name}.sha256")).exists());

    // 校验和不匹配：删除安装包和 sha 文件并返回上游文案。
    let bad_dir = std::env::temp_dir().join(format!(
        "ghost-ffmpeg-runtime-bad-{}-{}",
        std::process::id(),
        chrono_free_nonce()
    ));
    let _ = std::fs::remove_dir_all(&bad_dir);
    let bad_runtime = FFmpegRuntime::new(&bad_dir);
    let mut bad_fetch = |_tag: &str,
                         asset: &str,
                         path: &Path,
                         _progress: &mut dyn FnMut(f64)|
     -> Result<(), TaskError> {
        if asset.ends_with(".sha256") {
            std::fs::write(path, "deadbeef  archive\n").unwrap();
        } else {
            std::fs::write(path, b"corrupted").unwrap();
        }
        Ok(())
    };
    let error = bad_runtime
        .install_release("v1.0.0", &mut |_| {}, &mut bad_fetch)
        .unwrap_err();
    assert_eq!(error.to_string(), "安装包校验失败，可能已损坏，请重试");
    assert!(!bad_dir.join(&asset_name).exists());
    assert!(!bad_dir.join(format!("{asset_name}.sha256")).exists());
    let _ = std::fs::remove_dir_all(&dir);
    let _ = std::fs::remove_dir_all(&bad_dir);
}

fn chrono_free_nonce() -> u128 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|value| value.as_nanos())
        .unwrap_or(0)
}

#[test]
fn ffmpeg_config_json_normalizes_paths_and_roundtrips() {
    let defaults = parse_ffmpeg_config_json("{}");
    assert_eq!(defaults, FFmpegConfig::default());
    assert!(defaults.install_folder.ends_with("GhostDownloader/FFmpeg"));

    let empty = FFmpegConfig {
        install_folder: PathBuf::new(),
    }
    .normalized();
    assert_eq!(empty, defaults);

    let relative = FFmpegConfig {
        install_folder: PathBuf::from("custom/ffmpeg"),
    }
    .normalized();
    assert!(relative.install_folder.is_absolute());
    assert!(relative
        .install_folder
        .ends_with("GhostDownloader/custom/ffmpeg"));

    let absolute = if cfg!(windows) {
        r"C:\opt\qw-ffmpeg"
    } else {
        "/opt/qw-ffmpeg"
    };
    let payload = serde_json::json!({ "install_folder": absolute }).to_string();
    let parsed = parse_ffmpeg_config_json(&payload);
    assert_eq!(parsed.install_folder, PathBuf::from(absolute));
    let json = ffmpeg_config_to_json(&parsed);
    assert_eq!(parse_ffmpeg_config_json(&json), parsed);

    let dir = std::env::temp_dir().join(format!(
        "ghost-ffmpeg-config-{}-{}",
        std::process::id(),
        chrono_free_nonce()
    ));
    let path = dir.join("ghost_ffmpeg_config.json");
    write_ffmpeg_config_file(&path, &parsed).unwrap();
    assert_eq!(read_ffmpeg_config_file(&path), parsed);
    let _ = std::fs::remove_dir_all(&dir);
}
