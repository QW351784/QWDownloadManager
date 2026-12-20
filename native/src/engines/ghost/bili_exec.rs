//! 逐行移植自 Ghost Downloader 3 `features/bili_pack/task.py` 的步骤执行层：
//! `BilibiliCoverStep`（HttpTaskStep）、`BilibiliVideoStep`/`BilibiliAudioStep`
//! （FFmpegResourceStep + 取流/探测/裁剪）、`BilibiliMergeStep`（FFmpeg 合并/重命名）、
//! `BilibiliSubtitleStep`（字幕列表/SRT 落盘）与 `BilibiliDanmakuStep`（分段抓取/XML/ASS）。
//!
//! 上游：https://github.com/XiaoYouChR/Ghost-Downloader-3 （GPL-3.0）
//! 与本体一致按 AGPL-3.0-or-later 兼容方式移植，保留上游版权。

use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use serde_json::Value;

use super::bili_config::current_bili_config;
use super::bili_danmaku::{fetch_danmaku, to_ass, to_xml, DanmakuFetchOptions, DANMAKU_SEG_API};
use super::bili_stream::{
    fetch_playurl, fetch_subtitle_srt, fetch_subtitles, parse_segment_base_end_byte, probe_size,
};
use super::bili_task::{BiliStep, BiliStepKind, BilibiliTask};
use super::ffmpeg::{FFmpegResourceStep, FFmpegRuntime, FFmpegStep};
use super::filesystem::{delete_placeholder, split_stem_ext};
use super::http::HttpTaskStep;
use super::runner::{RunHooks, RunOutcome};
use super::task::{TaskError, TaskStatus};

fn ensure_parent(path: &Path) -> Result<(), TaskError> {
    if let Some(parent) = path.parent() {
        if !parent.as_os_str().is_empty() {
            fs::create_dir_all(parent).map_err(|error| {
                TaskError::new("无法创建下载目录：{detail}").with_param("detail", error)
            })?;
        }
    }
    Ok(())
}

fn write_text(path: &Path, text: &str, context: &str) -> Result<(), TaskError> {
    ensure_parent(path)?;
    fs::write(path, text.as_bytes()).map_err(|error| {
        TaskError::new(format!("{context}写入失败：{{detail}}")).with_param("detail", error)
    })
}

fn step_selected(step: &BiliStep, selected: &HashSet<usize>) -> bool {
    step.file_index
        .map(|index| selected.contains(&index))
        .unwrap_or(true)
}

fn make_step_hooks(hooks: RunHooks, base_bytes: u64, total_size: u64) -> RunHooks {
    let progress_hooks = hooks.clone();
    RunHooks {
        report_speed: hooks.report_speed.clone(),
        wait_speed_limit: hooks.wait_speed_limit.clone(),
        cancelled: hooks.cancelled.clone(),
        auto_speed_up: hooks.auto_speed_up,
        progress: Arc::new(move |received: u64, speed: u64, step_percent: f64| {
            let overall = base_bytes.saturating_add(received);
            let percent = if total_size > 0 {
                (overall as f64 / total_size as f64 * 100.0).clamp(0.0, 100.0)
            } else {
                step_percent
            };
            (progress_hooks.progress)(overall, speed, percent);
        }),
    }
}

#[derive(Debug)]
struct StepExec {
    outcome: RunOutcome,
    received: u64,
    progress: f64,
    resource: Option<FFmpegResourceStep>,
    resource_role: Option<String>,
}

impl StepExec {
    fn simple(outcome: RunOutcome, received: u64, progress: f64) -> Self {
        Self {
            outcome,
            received,
            progress,
            resource: None,
            resource_role: None,
        }
    }
}

fn run_cover(task: &BilibiliTask, step: &BiliStep, hooks: RunHooks) -> Result<StepExec, TaskError> {
    let path = task.step_output_path(step);
    ensure_parent(&path)?;
    let mut http = HttpTaskStep::new(step.step_index as i32);
    http.base.file_index = step.file_index.map(|index| index as i32);
    http.base.can_pause = step.can_use_range_requests;
    let path_text = path.to_string_lossy().to_string();
    http.base.output_path = path_text.clone();
    http.url = step.url.clone();
    http.file_size = step.file_size;
    http.headers = step.headers.clone();
    http.subworker_count = step.subworker_count.clamp(1, i64::from(u16::MAX)) as u16;
    http.can_use_range_requests = step.can_use_range_requests;
    http.file_path = path_text;
    http.task_output_path = task.output_path();
    let outcome = http.run(hooks)?;
    Ok(StepExec::simple(
        outcome,
        http.base.received_bytes,
        http.base.progress,
    ))
}

fn run_resource(
    task: &mut BilibiliTask,
    step: &BiliStep,
    role: &str,
    hooks: RunHooks,
) -> Result<StepExec, TaskError> {
    let Some(file_index) = step.file_index else {
        if role == "video" {
            return Err(TaskError::new("未获取到视频流地址"));
        }
        return Ok(StepExec::simple(RunOutcome::Completed, 0, 100.0));
    };
    let Some(pos) = task.files.iter().position(|page| page.index == file_index) else {
        if role == "video" {
            return Err(TaskError::new("未获取到视频流地址"));
        }
        return Ok(StepExec::simple(RunOutcome::Completed, 0, 100.0));
    };
    let current_url = if role == "video" {
        task.files[pos].video_url.clone()
    } else {
        task.files[pos].audio_url.clone()
    };
    if current_url.is_empty() {
        let config = current_bili_config();
        let qn = if task.requested_qn != 0 {
            task.requested_qn
        } else {
            config.default_quality
        };
        let audio_qn = if task.requested_audio_qn != 0 {
            task.requested_audio_qn
        } else {
            config.default_audio_quality
        };
        let headers = task.files[pos].headers.clone();
        let (_, _, used_qn) = fetch_playurl(&mut task.files[pos], qn, &headers, None, audio_qn)?;
        task.requested_qn = used_qn;
    }
    let (url, page_size, headers, start_time, end_time, probe_end_byte) = {
        let page = &task.files[pos];
        if role == "video" {
            (
                page.video_url.clone(),
                page.video_size,
                page.headers.clone(),
                page.start_time,
                page.end_time,
                parse_segment_base_end_byte(&page.video_streams, &page.video_url),
            )
        } else {
            (
                page.audio_url.clone(),
                page.audio_size,
                page.headers.clone(),
                page.start_time,
                page.end_time,
                parse_segment_base_end_byte(&page.audio_streams, &page.audio_url),
            )
        }
    };
    if url.is_empty() {
        if role == "video" {
            return Err(TaskError::new("未获取到视频流地址"));
        }
        return Ok(StepExec::simple(RunOutcome::Completed, 0, 100.0));
    }
    let mut raw_size = page_size.max(0);
    if start_time == 0 && end_time == 0 {
        let probed = probe_size(&url, Some(&headers));
        raw_size = if probed > 0 { probed } else { 0 };
    }
    let path = task.step_output_path(step);
    ensure_parent(&path)?;
    let mut http = HttpTaskStep::new(step.step_index as i32);
    http.base.file_index = Some(file_index as i32);
    let path_text = path.to_string_lossy().to_string();
    http.base.output_path = path_text.clone();
    http.url = url;
    http.file_size = raw_size;
    http.headers = headers;
    http.subworker_count = step.subworker_count.clamp(1, i64::from(u16::MAX)) as u16;
    http.can_use_range_requests = true;
    http.file_path = path_text;
    http.task_output_path = task.output_path();
    let mut resource = FFmpegResourceStep {
        http,
        role: role.to_string(),
        extension: "m4s".to_string(),
        raw_file_size: raw_size.max(0),
        seg_start_time: 0.0,
        probe_end_byte,
        start_time: start_time as f64,
        end_time: end_time as f64,
        header_data: Vec::new(),
        container_index: None,
        patched_header: Vec::new(),
    };
    let outcome = resource.run(hooks)?;
    let received = resource.http.base.received_bytes;
    let progress = resource.http.base.progress;
    Ok(StepExec {
        outcome,
        received,
        progress,
        resource: Some(resource),
        resource_role: Some(role.to_string()),
    })
}

fn run_merge(
    task: &BilibiliTask,
    step: &BiliStep,
    resources: &HashMap<(usize, String), FFmpegResourceStep>,
    hooks: RunHooks,
    runtime: &FFmpegRuntime,
) -> Result<RunOutcome, TaskError> {
    let file_index = step.file_index.unwrap_or(0);
    let video_path = task.to_resource_path(step.file_index, "video");
    let audio_path = task.to_resource_path(step.file_index, "audio");
    let mut sources: Vec<PathBuf> = Vec::new();
    if video_path.exists() {
        sources.push(video_path.clone());
    }
    if audio_path.exists() {
        sources.push(audio_path.clone());
    }
    let output_path = task.to_file_path(step.file_index);
    if sources.is_empty() {
        delete_placeholder(&output_path);
        return Ok(RunOutcome::Completed);
    }
    ensure_parent(&output_path)?;
    let page = task.page_by_index(file_index);
    let start_time = page.map(|page| page.start_time).unwrap_or(0);
    let end_time = page.map(|page| page.end_time).unwrap_or(0);
    let trimmed = start_time != 0 || end_time != 0;

    let mut ffmpeg = FFmpegStep::new(step.step_index as i32);
    ffmpeg.base.file_index = Some(file_index as i32);
    ffmpeg.base.can_pause = false;
    let output_text = output_path.to_string_lossy().to_string();
    ffmpeg.base.output_path = output_text;
    ffmpeg.resource_video_path = video_path;
    ffmpeg.resource_audio_path = Some(audio_path);
    ffmpeg.start_time = start_time as f64;
    ffmpeg.end_time = end_time as f64;
    ffmpeg.should_delete_source = true;

    if trimmed || sources.len() == 2 {
        let mut resource_steps: Vec<&FFmpegResourceStep> = Vec::new();
        if let Some(video) = resources.get(&(file_index, "video".to_string())) {
            resource_steps.push(video);
        }
        if let Some(audio) = resources.get(&(file_index, "audio".to_string())) {
            resource_steps.push(audio);
        }
        ffmpeg.run(&resource_steps, &hooks, runtime)
    } else {
        let source = &sources[0];
        if output_path.exists() {
            let _ = fs::remove_file(&output_path);
        }
        fs::rename(source, &output_path).map_err(|error| {
            TaskError::new("合并媒体文件失败（{detail}）").with_param("detail", error)
        })?;
        Ok(RunOutcome::Completed)
    }
}

fn run_subtitle(
    task: &mut BilibiliTask,
    step: &BiliStep,
    language: &str,
) -> Result<RunOutcome, TaskError> {
    let output_path = task.step_output_path(step);
    let Some(file_index) = step.file_index else {
        delete_placeholder(&output_path);
        return Ok(RunOutcome::Completed);
    };
    let Some(pos) = task.files.iter().position(|page| page.index == file_index) else {
        delete_placeholder(&output_path);
        return Ok(RunOutcome::Completed);
    };
    let (cid, aid, bvid, headers, has_subtitles) = {
        let page = &task.files[pos];
        (
            page.cid,
            page.aid,
            page.bvid.clone(),
            page.headers.clone(),
            !page.subtitles.is_empty(),
        )
    };
    if !has_subtitles {
        let subtitles = fetch_subtitles(cid, aid, &bvid, &headers)?;
        task.files[pos].subtitles = subtitles;
    }
    let url = task.files[pos]
        .subtitles
        .iter()
        .find(|item| item.get("lan").and_then(Value::as_str) == Some(language))
        .and_then(|item| item.get("subtitle_url").and_then(Value::as_str))
        .unwrap_or("")
        .to_string();
    let srt = if url.is_empty() {
        String::new()
    } else {
        fetch_subtitle_srt(&url, Some(&headers))?
    };
    if srt.is_empty() {
        delete_placeholder(&output_path);
        return Ok(RunOutcome::Completed);
    }
    write_text(&output_path, &srt, "字幕")?;
    Ok(RunOutcome::Completed)
}

fn run_danmaku(
    task: &BilibiliTask,
    step: &BiliStep,
    format: &str,
    hooks: RunHooks,
) -> Result<StepExec, TaskError> {
    let output_path = task.step_output_path(step);
    let page = step.file_index.and_then(|index| task.page_by_index(index));
    let Some(page) = page else {
        if task.has_media() {
            delete_placeholder(&output_path);
            return Ok(StepExec::simple(RunOutcome::Completed, 0, 100.0));
        }
        return Err(TaskError::new("弹幕下载失败"));
    };
    if page.cid == 0 {
        if task.has_media() {
            delete_placeholder(&output_path);
            return Ok(StepExec::simple(RunOutcome::Completed, 0, 100.0));
        }
        return Err(TaskError::new("弹幕下载失败"));
    }
    let cid = page.cid;
    let aid = page.aid;
    let duration = page.duration;
    let start_time = page.start_time;
    let end_time = page.end_time;
    let headers = page.headers.clone();
    let width = page.width;
    let height = page.height;
    let rotate = page.rotate;
    let mut received = 0i64;
    let mut progress = 0.0f64;
    let report_speed = hooks.report_speed.clone();
    let mut on_progress = |done: usize, total: usize, byte_count: usize| {
        if byte_count > 0 {
            received += byte_count as i64;
            (report_speed)(byte_count as u64);
        }
        if total > 0 {
            progress = done as f64 / total as f64 * 100.0;
        }
    };
    let options = DanmakuFetchOptions {
        base_url: DANMAKU_SEG_API,
        cid,
        aid,
        duration,
        start_time,
        end_time,
        headers: &headers,
        sign_params: None,
    };
    let items = fetch_danmaku(&options, Some(&mut on_progress))?;
    if items.is_empty() && task.has_media() {
        delete_placeholder(&output_path);
        return Ok(StepExec::simple(
            RunOutcome::Completed,
            received.max(0) as u64,
            progress,
        ));
    }
    let text = if format == "xml" {
        to_xml(&items, cid)
    } else {
        let title = output_path
            .file_name()
            .map(|name| split_stem_ext(&name.to_string_lossy()).0)
            .unwrap_or_default();
        to_ass(&items, width, height, rotate, &title)
    };
    write_text(&output_path, &text, "弹幕")?;
    Ok(StepExec::simple(
        RunOutcome::Completed,
        received.max(0) as u64,
        progress,
    ))
}

/// 执行 `BilibiliTask` 的待办步骤（视频/音频下载 → 合并/裁剪 → 字幕 → 弹幕 → 封面），
/// 与上游通用 `Task.run` 的串行步骤语义一致；遇到暂停/取消返回 `Cancelled` 并保留 `.ghd`。
pub fn run_bilibili_task(
    task: &mut BilibiliTask,
    hooks: RunHooks,
    runtime: &FFmpegRuntime,
) -> Result<RunOutcome, TaskError> {
    let mut resources: HashMap<(usize, String), FFmpegResourceStep> = HashMap::new();
    loop {
        let selected: HashSet<usize> = task
            .files
            .iter()
            .filter(|file| file.selected)
            .map(|file| file.index)
            .collect();
        let pending = task.steps.iter().position(|step| {
            step_selected(step, &selected) && step.status != TaskStatus::Completed
        });
        let Some(position) = pending else {
            task.update_status();
            break;
        };
        task.status = TaskStatus::Running;
        task.steps[position].status = TaskStatus::Running;
        let snapshot = task.steps[position].clone();
        let base_bytes: u64 = task
            .steps
            .iter()
            .filter(|step| step_selected(step, &selected) && step.status == TaskStatus::Completed)
            .map(|step| step.received_bytes.max(0) as u64)
            .sum();
        let total_size = task.file_size.max(0) as u64;
        let step_hooks = make_step_hooks(hooks.clone(), base_bytes, total_size);

        let result = match &snapshot.kind {
            BiliStepKind::Cover => run_cover(task, &snapshot, step_hooks),
            BiliStepKind::Video => run_resource(task, &snapshot, "video", step_hooks),
            BiliStepKind::Audio => run_resource(task, &snapshot, "audio", step_hooks),
            BiliStepKind::Merge => run_merge(task, &snapshot, &resources, step_hooks, runtime)
                .map(|outcome| StepExec::simple(outcome, snapshot.file_size.max(0) as u64, 100.0)),
            BiliStepKind::Subtitle { language } => run_subtitle(task, &snapshot, language)
                .map(|outcome| StepExec::simple(outcome, 0, 100.0)),
            BiliStepKind::Danmaku { format } => run_danmaku(task, &snapshot, format, step_hooks),
        };

        match result {
            Ok(exec) => match exec.outcome {
                RunOutcome::Completed => {
                    let step = &mut task.steps[position];
                    step.status = TaskStatus::Completed;
                    step.received_bytes = if exec.received > 0 {
                        exec.received as i64
                    } else {
                        snapshot.file_size.max(0)
                    };
                    step.progress = if exec.progress > 0.0 {
                        exec.progress
                    } else {
                        100.0
                    };
                    step.speed = 0;
                    if let Some(resource) = exec.resource {
                        if let (Some(file_index), Some(role)) =
                            (snapshot.file_index, exec.resource_role.clone())
                        {
                            resources.insert((file_index, role), resource);
                        }
                    }
                    if matches!(snapshot.kind, BiliStepKind::Merge) {
                        if let Some(file_index) = snapshot.file_index {
                            resources.remove(&(file_index, "video".to_string()));
                            resources.remove(&(file_index, "audio".to_string()));
                        }
                    }
                    task.update_status();
                }
                RunOutcome::Cancelled => {
                    task.steps[position].status = TaskStatus::Paused;
                    task.steps[position].speed = 0;
                    task.status = TaskStatus::Paused;
                    task.update_status();
                    return Ok(RunOutcome::Cancelled);
                }
            },
            Err(error) => {
                task.steps[position].status = TaskStatus::Failed;
                task.steps[position].speed = 0;
                task.update_status();
                return Err(error);
            }
        }
    }
    task.update_status();
    if task.status == TaskStatus::Completed {
        Ok(RunOutcome::Completed)
    } else {
        // 没有待办步骤但状态未完成（例如全部页面取消勾选）时仍按完成返回，与上游空跑一致。
        Ok(RunOutcome::Completed)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engines::ghost::bili::BiliPage;
    use crate::engines::ghost::bili_task::BilibiliTask;
    use std::thread;
    use std::time::Duration;

    fn page(index: usize) -> BiliPage {
        BiliPage {
            index,
            relative_path: format!("p{index}"),
            selected: true,
            subworker_count: 8,
            page_number: index as i64 + 1,
            ..BiliPage::default()
        }
    }

    fn serve_range_once(
        content: Vec<u8>,
    ) -> (
        String,
        Arc<std::sync::atomic::AtomicBool>,
        thread::JoinHandle<()>,
    ) {
        let server = tiny_http::Server::http("127.0.0.1:0").unwrap();
        let addr = format!("http://{}", server.server_addr().to_ip().unwrap());
        let total = content.len();
        let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let stop_thread = stop.clone();
        let handle = thread::spawn(move || {
            while !stop_thread.load(std::sync::atomic::Ordering::Relaxed) {
                let Ok(Some(request)) = server.recv_timeout(Duration::from_millis(100)) else {
                    continue;
                };
                let range = request
                    .headers()
                    .iter()
                    .find(|h| h.field.equiv("Range"))
                    .map(|h| h.value.as_str().to_string());
                if let Some(range) = range {
                    let spec = range.trim_start_matches("bytes=");
                    let (first, last) = spec.split_once('-').unwrap_or(("0", ""));
                    let start: usize = first.parse().unwrap_or(0);
                    let end = if last.is_empty() {
                        total.saturating_sub(1)
                    } else {
                        last.parse().unwrap_or(total.saturating_sub(1))
                    };
                    let end = end.min(total.saturating_sub(1));
                    if start > end || start >= total {
                        let _ = request.respond(
                            tiny_http::Response::from_string("")
                                .with_status_code(416)
                                .with_header(
                                    tiny_http::Header::from_bytes(
                                        &b"Content-Range"[..],
                                        format!("bytes */{total}").as_bytes(),
                                    )
                                    .unwrap(),
                                ),
                        );
                        continue;
                    }
                    let slice = content[start..=end].to_vec();
                    let _ = request.respond(
                        tiny_http::Response::from_data(slice)
                            .with_status_code(206)
                            .with_header(
                                tiny_http::Header::from_bytes(
                                    &b"Content-Range"[..],
                                    format!("bytes {start}-{end}/{total}").as_bytes(),
                                )
                                .unwrap(),
                            ),
                    );
                } else {
                    let _ = request.respond(
                        tiny_http::Response::from_data(content.clone()).with_header(
                            tiny_http::Header::from_bytes(&b"Accept-Ranges"[..], &b"bytes"[..])
                                .unwrap(),
                        ),
                    );
                }
            }
        });
        (addr, stop, handle)
    }

    #[test]
    fn runs_cover_and_audio_only_task() {
        let (addr, stop, handle) = serve_range_once(b"0123456789".to_vec());
        let mut page = page(0);
        page.audio_url = addr.clone();
        page.audio_size = 10;
        let mut task = BilibiliTask::default();
        task.name = "audio.m4a".to_string();
        task.base_name = "audio".to_string();
        task.is_video_enabled = false;
        task.is_audio_enabled = true;
        task.is_cover_enabled = true;
        task.cover_url = format!("{addr}/cover");
        task.cover_size = 10;
        task.files = vec![page];
        task.update();
        let out = task.output_folder.join("audio.m4a");
        let dir = std::env::temp_dir().join(format!("qw-bili-exec-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        task.output_folder = dir.clone();
        task.update();
        let hooks = RunHooks::default();
        let outcome = run_bilibili_task(&mut task, hooks, &FFmpegRuntime::new(&dir)).unwrap();
        assert_eq!(outcome, RunOutcome::Completed);
        assert_eq!(fs::read(dir.join("audio.m4a")).unwrap(), b"0123456789");
        assert_eq!(fs::read(dir.join("audio.jpg")).unwrap(), b"0123456789");
        stop.store(true, std::sync::atomic::Ordering::Relaxed);
        let _ = handle.join();
        let _ = out;
    }

    #[test]
    fn merge_renames_single_video_source() {
        let dir = std::env::temp_dir().join(format!("qw-bili-merge-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let mut page = page(0);
        page.video_url = "https://example.invalid/v".to_string();
        let mut task = BilibiliTask::default();
        task.name = "video.mp4".to_string();
        task.base_name = "video".to_string();
        task.is_video_enabled = true;
        task.is_audio_enabled = false;
        task.output_folder = dir.clone();
        task.files = vec![page];
        task.update();
        // 没有音频且不裁剪时不会生成 Merge；手动构造一个 Merge 步骤验证单源重命名。
        let merge = BiliStep {
            step_index: 1,
            file_index: Some(0),
            kind: BiliStepKind::Merge,
            url: String::new(),
            file_size: 0,
            headers: HashMap::new(),
            can_use_range_requests: false,
            subworker_count: 8,
            status: TaskStatus::Running,
            progress: 0.0,
            received_bytes: 0,
            speed: 0,
        };
        task.steps = vec![merge];
        let source = task.to_resource_path(Some(0), "video");
        fs::create_dir_all(source.parent().unwrap()).unwrap();
        fs::write(&source, b"video-bytes").unwrap();
        let outcome = run_merge(
            &task,
            &task.steps[0],
            &HashMap::new(),
            RunHooks::default(),
            &FFmpegRuntime::new(&dir),
        )
        .unwrap();
        assert_eq!(outcome, RunOutcome::Completed);
        assert_eq!(fs::read(dir.join("video.mp4")).unwrap(), b"video-bytes");
        assert!(!source.exists());
    }

    #[test]
    fn danmaku_without_cid_cleans_or_errors() {
        let dir = std::env::temp_dir().join(format!("qw-bili-dm-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let mut task = BilibiliTask::default();
        task.name = "v.ass".to_string();
        task.base_name = "v".to_string();
        task.is_video_enabled = false;
        task.is_audio_enabled = false;
        task.danmaku_format = "ass".to_string();
        task.output_folder = dir.clone();
        task.files = vec![page(0)];
        task.update();
        // 文件存在但为空占位；无 cid 且没有媒体时应当报错（上游“弹幕下载失败”）。
        let step = task.steps[0].clone();
        let error = run_danmaku(&task, &step, "ass", RunHooks::default()).unwrap_err();
        assert_eq!(error.to_string(), "弹幕下载失败");
    }
}
