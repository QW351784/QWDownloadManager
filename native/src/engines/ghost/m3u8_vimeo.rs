//! 上游 `features/m3u8_pack/vimeo.py` 的逐行移植。
//!
//! Vimeo 的 playlist.json 把初始化分片放在 Base64 字段里，而 N_m3u8DL-RE 不支持
//! `data:` URI，因此这里把音频/视频轨道重建成磁盘上的 m3u8 + mp4 初始化分片。

use base64::Engine as _;
use serde_json::Value;
use std::collections::HashMap;
use std::path::Path;
use url::Url;

use super::task::TaskError;

fn vimeo_error(message: impl Into<String>) -> TaskError {
    TaskError::new(message)
}

/// 等价 Python `urlparse(url).path`：去掉 scheme/authority/query/fragment，保留原始转义。
fn url_path(url: &str) -> &str {
    let mut rest = url;
    if let Some(pos) = rest.find("://") {
        rest = &rest[pos + 3..];
        rest = match rest.find('/') {
            Some(slash) => &rest[slash..],
            None => "",
        };
    } else if let Some(pos) = rest.find(':') {
        // 无 authority 的 scheme:path
        if !rest[..pos].contains(['/', '?', '#']) {
            rest = &rest[pos + 1..];
        }
    }
    let end = rest.find(['?', '#']).unwrap_or(rest.len());
    &rest[..end]
}

pub fn match_vimeo_playlist(url: &str) -> bool {
    let path = url_path(url);
    path.contains("/v2/playlist/") && path.ends_with("/playlist.json")
}

fn join_url(base: &str, reference: &str) -> String {
    match Url::parse(base).and_then(|url| url.join(reference)) {
        Ok(joined) => joined.to_string(),
        Err(_) => reference.to_string(),
    }
}

fn required_str<'a>(value: &'a Value, key: &str) -> Result<&'a str, TaskError> {
    value
        .get(key)
        .and_then(Value::as_str)
        .ok_or_else(|| vimeo_error(format!("Vimeo 清单缺少字段：{key}")))
}

fn required_f64(value: &Value, key: &str) -> Result<f64, TaskError> {
    value
        .get(key)
        .and_then(Value::as_f64)
        .ok_or_else(|| vimeo_error(format!("Vimeo 清单缺少字段：{key}")))
}

fn required_i64(value: &Value, key: &str) -> Result<i64, TaskError> {
    value
        .get(key)
        .and_then(Value::as_i64)
        .ok_or_else(|| vimeo_error(format!("Vimeo 清单缺少字段：{key}")))
}

fn add_media(
    files: &mut HashMap<String, Vec<u8>>,
    name: &str,
    stream: &Value,
    base_url: &str,
) -> Result<(), TaskError> {
    let segments = stream
        .get("segments")
        .and_then(Value::as_array)
        .ok_or_else(|| vimeo_error("Vimeo 清单缺少字段：segments"))?;
    let mut max_duration = 0.0_f64;
    for segment in segments {
        let start = required_f64(segment, "start")?;
        let end = required_f64(segment, "end")?;
        let duration = end - start;
        if duration > max_duration {
            max_duration = duration;
        }
    }
    let target_duration = max_duration.ceil() as i64;
    let stream_base = required_str(stream, "base_url")?;
    let init_segment = required_str(stream, "init_segment")?;

    let mut lines: Vec<String> = vec![
        "#EXTM3U".to_string(),
        "#EXT-X-VERSION:7".to_string(),
        format!("#EXT-X-TARGETDURATION:{target_duration}"),
        "#EXT-X-PLAYLIST-TYPE:VOD".to_string(),
        format!("#EXT-X-MAP:URI=\"{name}.mp4\""),
    ];
    for segment in segments {
        let start = required_f64(segment, "start")?;
        let end = required_f64(segment, "end")?;
        let segment_url = required_str(segment, "url")?;
        lines.push(format!("#EXTINF:{:.3},", end - start));
        lines.push(format!("{base_url}{stream_base}{segment_url}"));
    }
    lines.push("#EXT-X-ENDLIST".to_string());
    let mut playlist = lines.join("\n").into_bytes();
    playlist.push(b'\n');
    files.insert(format!("{name}.m3u8"), playlist);
    let init_bytes = base64::engine::general_purpose::STANDARD
        .decode(init_segment.trim())
        .map_err(|error| vimeo_error(format!("Vimeo 初始化分片解码失败：{error}")))?;
    files.insert(format!("{name}.mp4"), init_bytes);
    Ok(())
}

/// 等价上游 `buildVimeoFiles(body, playlistUrl)`，返回文件名到字节的映射。
pub fn build_vimeo_files(
    body: &str,
    playlist_url: &str,
) -> Result<HashMap<String, Vec<u8>>, TaskError> {
    let playlist: Value = serde_json::from_str(body)
        .map_err(|error| vimeo_error(format!("Vimeo playlist JSON 解析失败：{error}")))?;
    let raw_base = required_str(&playlist, "base_url")?;
    let base_url = join_url(playlist_url, raw_base);
    let mut files: HashMap<String, Vec<u8>> = HashMap::new();

    // 上游只保留一条音轨：下载端默认全选音轨，且优先浏览器可播的 AAC。
    let mut audio: Option<&Value> = None;
    let mut audio_key: Option<(bool, i64)> = None;
    if let Some(items) = playlist.get("audio").and_then(Value::as_array) {
        for item in items {
            let is_aac = item
                .get("codecs")
                .and_then(Value::as_str)
                .map(|codecs| codecs.starts_with("mp4a"))
                .unwrap_or(false);
            let bitrate = item.get("bitrate").and_then(Value::as_i64).unwrap_or(0);
            let key = (is_aac, bitrate);
            if audio_key.map(|current| key > current).unwrap_or(true) {
                audio = Some(item);
                audio_key = Some(key);
            }
        }
    }

    let mut master: Vec<String> = vec![
        "#EXTM3U".to_string(),
        "#EXT-X-VERSION:7".to_string(),
        "#EXT-X-INDEPENDENT-SEGMENTS".to_string(),
    ];
    let mut audio_codecs = String::new();
    let mut audio_bitrate = 0_i64;
    if let Some(audio_stream) = audio {
        add_media(&mut files, "audio", audio_stream, &base_url)?;
        audio_codecs = audio_stream
            .get("codecs")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        audio_bitrate = audio_stream
            .get("bitrate")
            .and_then(Value::as_i64)
            .unwrap_or(0);
        master.push(
            "#EXT-X-MEDIA:TYPE=AUDIO,GROUP-ID=\"audio\",NAME=\"audio\",DEFAULT=YES,AUTOSELECT=YES,URI=\"audio.m3u8\""
                .to_string(),
        );
    }

    let videos = playlist
        .get("video")
        .and_then(Value::as_array)
        .ok_or_else(|| vimeo_error("Vimeo 清单缺少字段：video"))?;
    for (index, video) in videos.iter().enumerate() {
        let name = format!("video-{index}");
        add_media(&mut files, &name, video, &base_url)?;
        let video_codecs = required_str(video, "codecs")?;
        let codecs = if audio.is_none() {
            video_codecs.to_string()
        } else {
            format!("{video_codecs},{audio_codecs}")
        };
        let video_bitrate = required_i64(video, "bitrate")?;
        let bandwidth = video_bitrate + if audio.is_none() { 0 } else { audio_bitrate };
        let width = required_i64(video, "width")?;
        let height = required_i64(video, "height")?;
        let audio_group = if audio.is_none() {
            ""
        } else {
            ",AUDIO=\"audio\""
        };
        master.push(format!(
            "#EXT-X-STREAM-INF:BANDWIDTH={bandwidth},RESOLUTION={width}x{height},CODECS=\"{codecs}\"{audio_group}"
        ));
        master.push(format!("{name}.m3u8"));
    }
    let mut master_bytes = master.join("\n").into_bytes();
    master_bytes.push(b'\n');
    files.insert("master.m3u8".to_string(), master_bytes);
    Ok(files)
}

/// 写盘辅助：按上游文件名把生成的文件落到 `folder`，返回映射键是否使用了安全文件名。
pub fn write_vimeo_files(folder: &Path, files: &HashMap<String, Vec<u8>>) -> std::io::Result<()> {
    std::fs::create_dir_all(folder)?;
    for (name, data) in files {
        std::fs::write(folder.join(name), data)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn match_vimeo_playlist_checks_path_only() {
        assert!(match_vimeo_playlist(
            "https://vod.example/exp=1/clip/psid=1/v2/playlist/av/primary/prot/x/playlist.json?token=1"
        ));
        assert!(!match_vimeo_playlist(
            "https://vod.example/v2/playlist/a/manifest.m3u8"
        ));
        assert!(!match_vimeo_playlist("not a url"));
    }

    #[test]
    fn build_vimeo_files_rebuilds_master_audio_and_video() {
        let init = base64::engine::general_purpose::STANDARD.encode([1u8, 2, 3, 4]);
        let body = format!(
            r#"{{
              "base_url": "../../range/",
              "video": [
                {{"base_url": "v/", "codecs": "avc1.4d401f", "bitrate": 1280, "width": 640, "height": 360,
                  "init_segment": "{init}",
                  "segments": [{{"start": 0.0, "end": 2.5, "url": "v0.ts"}}, {{"start": 2.5, "end": 5.03, "url": "v1.ts"}}]}},
                {{"base_url": "v/", "codecs": "avc1.640028", "bitrate": 2560, "width": 1280, "height": 720,
                  "init_segment": "{init}",
                  "segments": [{{"start": 0.0, "end": 5.03, "url": "v2.ts"}}]}}
              ],
              "audio": [
                {{"base_url": "a/", "codecs": "opus", "bitrate": 9999, "init_segment": "{init}",
                  "segments": [{{"start": 0.0, "end": 5.0, "url": "a0.webm"}}]}},
                {{"base_url": "a/", "codecs": "mp4a.40.2", "bitrate": 128, "init_segment": "{init}",
                  "segments": [{{"start": 0.0, "end": 5.03, "url": "a1.m4a"}}]}}
              ]
            }}"#
        );
        let files = build_vimeo_files(
            &body,
            "https://cdn.example/exp/clip/v2/playlist/av/playlist.json",
        )
        .unwrap();
        let master = String::from_utf8(files["master.m3u8"].clone()).unwrap();
        assert!(master.contains(
            "#EXT-X-STREAM-INF:BANDWIDTH=1408,RESOLUTION=640x360,CODECS=\"avc1.4d401f,mp4a.40.2\",AUDIO=\"audio\""
        ));
        assert!(master.contains("video-1.m3u8"));
        let audio = String::from_utf8(files["audio.m3u8"].clone()).unwrap();
        assert!(audio.contains("#EXT-X-TARGETDURATION:6"));
        assert!(audio.contains("#EXTINF:5.030,"));
        assert!(audio.contains("https://cdn.example/exp/clip/v2/range/a/a1.m4a"));
        assert_eq!(files["audio.mp4"], vec![1, 2, 3, 4]);
        assert!(files.contains_key("video-0.mp4"));
    }

    #[test]
    fn build_vimeo_files_without_audio_keeps_video_codecs() {
        let init = base64::engine::general_purpose::STANDARD.encode([9u8]);
        let body = format!(
            r#"{{"base_url":"https://cdn.example/base/","video":[{{"base_url":"","codecs":"avc1","bitrate":500,"width":320,"height":180,"init_segment":"{init}","segments":[{{"start":1,"end":2,"url":"s"}}]}}]}}"#
        );
        let files = build_vimeo_files(&body, "https://cdn.example/playlist.json").unwrap();
        let master = String::from_utf8(files["master.m3u8"].clone()).unwrap();
        assert!(master.contains("BANDWIDTH=500,RESOLUTION=320x180,CODECS=\"avc1\"\nvideo-0.m3u8"));
        assert!(master.contains("#EXT-X-INDEPENDENT-SEGMENTS"));
        assert!(!master.contains("EXT-X-MEDIA"));
        let media = String::from_utf8(files["video-0.m3u8"].clone()).unwrap();
        assert!(media.contains("#EXTINF:1.000,"));
        assert!(media.contains("https://cdn.example/base/s"));
    }
}
