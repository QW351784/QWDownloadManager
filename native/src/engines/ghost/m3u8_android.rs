//! 上游 `features/m3u8_pack/android.py` 的逐行移植：任务编辑字段、草稿卡片控制项、
//! 任务状态字段与直播停止。

use std::collections::HashMap;

use serde_json::{json, Value};

use super::m3u8_task::{M3U8Task, M3U8TaskStep};
use super::task::TaskStatus;

fn main_step(task: &M3U8Task) -> Option<&M3U8TaskStep> {
    Some(&task.main_step)
}

/// 对应 `editFields(task)`。
pub fn edit_fields(task: &M3U8Task) -> HashMap<String, Value> {
    let mut fields = HashMap::new();
    let Some(step) = main_step(task) else {
        return fields;
    };
    let headers: serde_json::Map<String, Value> = step
        .headers
        .iter()
        .map(|(k, v)| (k.clone(), Value::String(v.clone())))
        .collect();
    fields.insert("headers".to_string(), Value::Object(headers));
    if task.is_live {
        fields.insert("recordLimit".to_string(), json!(step.record_limit));
    }
    fields.insert("decryptionKeys".to_string(), json!(step.decryption_keys));
    fields.insert(
        "decryptionKeyFile".to_string(),
        json!(step.decryption_key_file),
    );
    fields.insert("muxImports".to_string(), json!(step.mux_imports));
    fields
}

/// 对应 `draftFields(task)`（中文文案与上游 `N(...)` 一致）。
pub fn draft_fields(task: &M3U8Task) -> Value {
    let step = main_step(task);
    let select_video = step
        .map(|s| s.select_video.clone())
        .unwrap_or_else(|| "best".to_string());
    let select_audio = step
        .map(|s| s.select_audio.clone())
        .unwrap_or_else(|| "all".to_string());

    let mut controls: Vec<Value> = Vec::new();
    if task.streams.len() > 1 || !task.audio_tracks.is_empty() {
        let mut options = vec![json!({"key": "best", "label": "最佳画质"})];
        for track in &task.streams {
            options.push(json!({"key": track.selector, "label": track.label}));
        }
        controls.push(json!({
            "id": "video",
            "title": "视频",
            "value": if select_video == "none" { "" } else if select_video.is_empty() { "best" } else { select_video.as_str() },
            "options": options,
            "isOptional": !task.audio_tracks.is_empty() && select_audio != "none",
        }));
    }
    if !task.audio_tracks.is_empty() {
        let mut options = vec![
            json!({"key": "all", "label": "全部音轨"}),
            json!({"key": "best", "label": "最佳音轨"}),
        ];
        for track in &task.audio_tracks {
            options.push(json!({"key": track.selector, "label": track.label}));
        }
        controls.push(json!({
            "id": "audio",
            "title": "音频",
            "value": if select_audio == "none" { "" } else if select_audio.is_empty() { "all" } else { select_audio.as_str() },
            "options": options,
            "isOptional": select_video != "none",
        }));
    }

    let drm_status = if task.has_decryption_key() {
        "ready"
    } else if !task.drm.systems.is_empty() {
        "missing"
    } else {
        ""
    };
    let subtitles: Vec<Value> = task
        .subtitle_choices()
        .into_iter()
        .map(|(key, label)| json!({"key": key, "label": label}))
        .collect();
    json!({
        "controls": controls,
        "subtitles": subtitles,
        "subtitleLanguages": task.subtitle_languages,
        "duration": task.duration,
        "startTime": task.start_time,
        "endTime": task.end_time,
        "summary": task.to_draft_summary("直播"),
        "drmStatus": drm_status,
        "drmSystems": task.drm.systems,
        "drmKids": task.drm.kids,
    })
}

/// 对应 `setControl(task, controlId, value)`。
pub fn set_control(task: &mut M3U8Task, control_id: &str, value: &str) -> Result<(), String> {
    let normalized = if value.is_empty() { "none" } else { value };
    match control_id {
        "video" => {
            task.set_options(&HashMap::from([(
                "selectVideo".to_string(),
                Value::String(normalized.to_string()),
            )]));
            Ok(())
        }
        "audio" => {
            task.set_options(&HashMap::from([(
                "selectAudio".to_string(),
                Value::String(normalized.to_string()),
            )]));
            Ok(())
        }
        _ => Err(format!("Unknown control: {control_id}")),
    }
}

/// 对应 `setTrim(task, startTime, endTime)`。
pub fn set_trim(task: &mut M3U8Task, start_time: i64, end_time: i64) {
    task.set_time_range(start_time, end_time);
}

/// 对应 `setSubtitles(task, languages)`（支持 JSON 数组与逗号分隔）。
pub fn set_subtitles(task: &mut M3U8Task, languages: &str) {
    let selected: Vec<String> = if languages.starts_with('[') {
        match serde_json::from_str::<Value>(languages) {
            Ok(Value::Array(items)) => items
                .into_iter()
                .filter_map(|item| match item {
                    Value::String(text) if !text.is_empty() => Some(text),
                    Value::Number(number) => Some(number.to_string()),
                    Value::Bool(flag) => Some(flag.to_string()),
                    _ => None,
                })
                .collect(),
            Ok(_) => Vec::new(),
            Err(_) => languages
                .split(',')
                .filter(|item| !item.is_empty())
                .map(|item| item.to_string())
                .collect(),
        }
    } else {
        languages
            .split(',')
            .filter(|item| !item.is_empty())
            .map(|item| item.to_string())
            .collect()
    };
    task.set_options(&HashMap::from([(
        "subtitleLanguages".to_string(),
        json!(selected),
    )]));
}

/// 将设置/草稿页保存的 JSON 逐任务选项写回任务（轨道、字幕、裁剪、解密、直播、混流）。
pub fn apply_options(task: &mut M3U8Task, options: &Value) {
    let Some(object) = options.as_object() else {
        return;
    };
    let mut updates: HashMap<String, Value> = HashMap::new();
    for key in [
        "headers",
        "selectVideo",
        "selectAudio",
        "recordLimit",
        "decryptionKeys",
        "decryptionKeyFile",
        "muxImports",
        "subtitleLanguages",
    ] {
        if let Some(value) = object.get(key) {
            updates.insert(key.to_string(), value.clone());
        }
    }
    if !updates.is_empty() {
        task.set_options(&updates);
    }
    let start = object.get("startTime").and_then(|v| v.as_i64());
    let end = object.get("endTime").and_then(|v| v.as_i64());
    if start.is_some() || end.is_some() {
        task.set_time_range(start.unwrap_or(0), end.unwrap_or(0));
    }
}

/// 对应 `taskFields(task)`。
pub fn task_fields(task: &M3U8Task) -> Value {
    if !task.is_live {
        return json!({});
    }
    let step = main_step(task);
    let is_running = task.status == TaskStatus::Running;
    let waiting = step.map(|s| s.live_status == "Waiting").unwrap_or(false);
    let status_text = if is_running {
        if waiting {
            "等待中"
        } else {
            "录制中"
        }
    } else {
        ""
    };
    json!({
        "progressMode": if is_running { "indeterminate" } else { "determinate" },
        "statusText": status_text,
        "canStop": is_running && step.is_some(),
        "packFields": {
            "liveElapsed": step.map(|s| s.live_elapsed.clone()).unwrap_or_default(),
            "recordLimit": step.map(|s| s.record_limit.clone()).unwrap_or_default(),
        },
    })
}

/// 对应 `stop(task)`：直播任务运行中请求终止当前主步骤进程。
///
/// 本地执行由 `run_main_step` 的取消标志驱动；此处返回是否满足上游触发条件，
/// 供调用方在运行循环里检查并置位取消标志。
pub fn stop(task: &M3U8Task) -> bool {
    task.is_live && task.status == TaskStatus::Running
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engines::ghost::m3u8_manifest::{DrmInfo, MediaTrack};
    use std::path::PathBuf;

    fn sample_task(live: bool) -> M3U8Task {
        let mut task = M3U8Task::new(
            "video.mp4".to_string(),
            "https://example/a.m3u8".to_string(),
            PathBuf::from("/tmp/out"),
            live,
            120,
            vec![MediaTrack {
                selector: "video=1".to_string(),
                label: "1080p".to_string(),
                bandwidth: 1000,
            }],
            vec![MediaTrack {
                selector: "audio=1".to_string(),
                label: "zh".to_string(),
                bandwidth: 100,
            }],
            DrmInfo {
                systems: vec!["Widevine".to_string()],
                kids: vec!["kid1".to_string()],
            },
        );
        task.main_step
            .headers
            .insert("Referer".to_string(), "https://example".to_string());
        task.main_step.decryption_keys = vec!["kid:key".to_string()];
        task.main_step.record_limit = "01:00:00".to_string();
        task.sync_steps();
        task
    }

    #[test]
    fn edit_fields_and_task_fields_match_upstream() {
        let task = sample_task(true);
        let fields = edit_fields(&task);
        assert_eq!(fields["recordLimit"], json!("01:00:00"));
        assert_eq!(fields["headers"]["Referer"], json!("https://example"));
        assert_eq!(fields["decryptionKeys"], json!(["kid:key"]));

        let mut running = sample_task(true);
        running.status = TaskStatus::Running;
        running.main_step.live_status = "Waiting".to_string();
        running.main_step.live_elapsed = "00:10".to_string();
        let view = task_fields(&running);
        assert_eq!(view["progressMode"], json!("indeterminate"));
        assert_eq!(view["statusText"], json!("等待中"));
        assert_eq!(view["canStop"], json!(true));
        assert_eq!(view["packFields"]["liveElapsed"], json!("00:10"));
        assert_eq!(view["packFields"]["recordLimit"], json!("01:00:00"));
        assert!(stop(&running));

        let vod = sample_task(false);
        assert_eq!(task_fields(&vod), json!({}));
        assert!(!stop(&vod));
    }

    #[test]
    fn draft_fields_controls_subtitles_and_drm_status() {
        let mut task = sample_task(false);
        task.main_step.select_video = "none".to_string();
        let draft = draft_fields(&task);
        assert_eq!(draft["controls"][0]["value"], json!(""));
        assert_eq!(draft["controls"][0]["options"][0]["key"], json!("best"));
        assert_eq!(draft["controls"][1]["title"], json!("音频"));
        assert_eq!(draft["drmStatus"], json!("ready"));
        assert_eq!(draft["drmSystems"], json!(["Widevine"]));
        assert!(draft["summary"].as_str().unwrap().starts_with("02:00 · ~"));

        let mut missing = sample_task(false);
        missing.main_step.decryption_keys.clear();
        assert_eq!(draft_fields(&missing)["drmStatus"], json!("missing"));

        // 视频与音频不能同时为 none：当前视频已是 none，清空音频会被还原为 all。
        set_control(&mut task, "audio", "").unwrap();
        assert_eq!(task.main_step.select_audio, "all");
        set_control(&mut task, "video", "video=1").unwrap();
        assert_eq!(task.main_step.select_video, "video=1");
        set_control(&mut task, "audio", "").unwrap();
        assert_eq!(task.main_step.select_audio, "none");
        assert!(set_control(&mut task, "nope", "x").is_err());

        set_trim(&mut task, 10, 30);
        assert_eq!((task.start_time, task.end_time), (10, 30));

        set_subtitles(&mut task, "[\"zh\",\"en\",\"\"]");
        assert_eq!(
            task.subtitle_languages,
            vec!["zh".to_string(), "en".to_string()]
        );
        set_subtitles(&mut task, "ja,en");
        assert_eq!(
            task.subtitle_languages,
            vec!["ja".to_string(), "en".to_string()]
        );
    }
    #[test]
    fn apply_options_writes_controls_subtitles_trim_and_keys() {
        let mut task = sample_task(false);
        let options = json!({
            "selectVideo": "none",
            "selectAudio": "audio=1",
            "subtitleLanguages": ["zh"],
            "startTime": 10,
            "endTime": 40,
            "recordLimit": "00:30:00",
            "decryptionKeys": ["kid:key"],
            "decryptionKeyFile": "/tmp/keys.txt",
            "muxImports": ["path=\"a.m4a\":lang=eng"],
            "headers": {"Referer": "https://example/x"},
        });
        apply_options(&mut task, &options);
        assert_eq!(task.main_step.select_video, "none");
        assert_eq!(task.main_step.select_audio, "audio=1");
        assert_eq!(task.subtitle_languages, vec!["zh".to_string()]);
        assert_eq!((task.start_time, task.end_time), (10, 40));
        assert_eq!(task.main_step.record_limit, "00:30:00");
        assert_eq!(task.main_step.decryption_keys, vec!["kid:key"]);
        assert_eq!(task.main_step.decryption_key_file, "/tmp/keys.txt");
        assert_eq!(task.main_step.mux_imports, vec!["path=\"a.m4a\":lang=eng"]);
        assert_eq!(
            task.main_step.headers.get("Referer").unwrap(),
            "https://example/x"
        );

        apply_options(&mut task, &json!({"startTime": 0, "endTime": 0}));
        assert!(!task.is_trimmed());
        assert_eq!(task.name, "video.mp4");
        apply_options(&mut task, &json!("ignored"));
    }
}
