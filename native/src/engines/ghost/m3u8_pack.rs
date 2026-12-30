//! 上游 `features/m3u8_pack/pack.py` 的逐行移植（解析器与任务构建）。
//!
//! Qt 任务卡片/草稿卡片与 MITM 代理未在此模块；网络请求使用阻塞 reqwest。

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::time::Duration;

use reqwest::blocking::Client;
use reqwest::header::{HeaderMap, HeaderName, HeaderValue, USER_AGENT};
use url::Url;

use super::filesystem::to_safe_filename;
use super::m3u8_config::M3U8Config;
use super::m3u8_manifest::{parse_manifest, update_manifest, Manifest};
use super::m3u8_task::{
    match_default_subtitles, strip_xml_namespace_attrs, M3U8SubtitleStep, M3U8Task, M3U8TaskStep,
    MANIFEST_SUFFIXES,
};
use super::m3u8_vimeo::{build_vimeo_files, match_vimeo_playlist};
use super::pack::disposition_filename;
use super::task::{RemoteFile, TaskError, TaskOptions};

pub const M3U8_PARSER_PRIORITY: i32 = 80;
pub const MEDIA_SUFFIXES: &[&str] = &[
    ".m3u8", ".m3u", ".mpd", ".ismc", ".mp4", ".mkv", ".ts", ".webm", ".m4a", ".m4v", ".vtt",
    ".srt",
];
pub const MANIFEST_CONTENT_TYPES: &[&str] = &[
    "application/vnd.apple.mpegurl",
    "application/x-mpegurl",
    "application/mpegurl",
    "audio/mpegurl",
    "audio/x-mpegurl",
    "application/dash+xml",
    "application/vnd.ms-sstr+xml",
];

fn lower_suffix(path: &Path) -> String {
    path.extension()
        .map(|ext| format!(".{}", ext.to_string_lossy().to_lowercase()))
        .unwrap_or_default()
}

/// 对应 `app.platform.filesystem.localFilePath(url, MANIFEST_SUFFIXES)`。
pub fn local_manifest_path(url: &str) -> Option<PathBuf> {
    let raw = url.trim();
    let path = if let Some(rest) = raw.strip_prefix("file://") {
        let rest = rest.strip_prefix("localhost").unwrap_or(rest);
        PathBuf::from(
            percent_encoding::percent_decode_str(rest)
                .decode_utf8_lossy()
                .into_owned(),
        )
    } else if Url::parse(raw).is_ok() && !raw.starts_with('/') {
        return None;
    } else {
        PathBuf::from(raw)
    };
    if path.is_file() && MANIFEST_SUFFIXES.contains(&lower_suffix(&path).as_str()) {
        Some(path)
    } else {
        None
    }
}

fn url_lower_path(url: &str) -> String {
    let clean = url.split(['?', '#']).next().unwrap_or(url);
    clean.to_lowercase()
}

/// 上游 4.7.3 `toUrlWithQuery`：同源 manifest 的 variant URL 若鉴权失败，
/// 把 manifest URL 中 variant 缺少的 query 参数补过去（不覆盖已有键）。
pub fn to_url_with_query(target_url: &str, source_url: &str) -> String {
    let Ok(source) = Url::parse(source_url) else {
        return target_url.to_string();
    };
    if source.query().unwrap_or("").is_empty() {
        return target_url.to_string();
    }
    let Ok(mut target) = Url::parse(target_url) else {
        return target_url.to_string();
    };
    fn origin(url: &Url) -> (String, String, Option<u16>) {
        let scheme = url.scheme().to_lowercase();
        let port = url.port().or_else(|| match scheme.as_str() {
            "http" => Some(80),
            "https" => Some(443),
            _ => None,
        });
        (
            scheme,
            url.host_str().unwrap_or("").to_lowercase(),
            port,
        )
    }
    if origin(&source) != origin(&target) {
        return target_url.to_string();
    }
    let source_query = source.query().unwrap_or("");
    if target.query().unwrap_or("").is_empty() {
        target.set_query(Some(source_query));
        return target.to_string();
    }
    let existing_keys: std::collections::HashSet<String> = target
        .query_pairs()
        .map(|(key, _)| key.into_owned())
        .collect();
    let extra: Vec<&str> = source_query
        .split('&')
        .filter(|part| !part.is_empty())
        .filter(|part| {
            let key = url::form_urlencoded::parse(part.as_bytes())
                .next()
                .map(|(key, _)| key.into_owned());
            key.map(|key| !existing_keys.contains(&key)).unwrap_or(false)
        })
        .collect();
    if extra.is_empty() {
        return target_url.to_string();
    }
    let query = format!(
        "{}&{}",
        target.query().unwrap_or(""),
        extra.join("&")
    );
    target.set_query(Some(&query));
    target.to_string()
}

/// 对应 `M3U8Parser.match(options)`。
pub fn match_options(options: &TaskOptions, is_probed: bool) -> bool {
    let url = options.url.trim();
    if local_manifest_path(url).is_some() || match_vimeo_playlist(url) {
        return true;
    }
    let lowered = url_lower_path(url);
    if lowered.contains(".m3u")
        || lowered.contains(".mpd")
        || lowered.contains(".ism/manifest")
        || lowered.contains(".ismc")
    {
        return true;
    }
    // 上游 4.7.3：ResourceTaskOptions.name 的后缀属于清单后缀时直接命中，
    // 不再要求先完成 probe。
    if let Some(file) = options.file.as_ref() {
        let suffix = Path::new(&file.name)
            .extension()
            .map(|ext| format!(".{}", ext.to_string_lossy().to_lowercase()))
            .unwrap_or_default();
        if MANIFEST_SUFFIXES.contains(&suffix.as_str()) {
            return true;
        }
    }
    let Some(file) = options.file.as_ref() else {
        return false;
    };
    if !is_probed && file.name.is_empty() && file.content_type.is_empty() {
        return false;
    }
    let suffix = Path::new(&file.name)
        .extension()
        .map(|ext| format!(".{}", ext.to_string_lossy().to_lowercase()))
        .unwrap_or_default();
    MANIFEST_SUFFIXES.contains(&suffix.as_str())
        || MANIFEST_CONTENT_TYPES.contains(&file.content_type.to_ascii_lowercase().as_str())
}

/// 上游 `feature_service` 在匹配解析器前会先把远端文件 probe 成 `TaskOptions.file`。
/// 这里只对“没有扩展名的 http(s) 链接”补一次探测，避免给普通直链任务凭空加请求。
pub fn needs_probe(url: &str) -> bool {
    let url = url.trim();
    if local_manifest_path(url).is_some() || match_vimeo_playlist(url) {
        return false;
    }
    let Ok(parsed) = Url::parse(url) else {
        return false;
    };
    if !matches!(parsed.scheme(), "http" | "https") {
        return false;
    }
    let last = parsed.path().rsplit('/').next().unwrap_or("");
    !last.contains('.')
}

/// 对无扩展名链接 probe 一次；只有探测结果本身是清单类型时才返回文件信息。
pub fn probe_manifest_file(options: &TaskOptions) -> Option<RemoteFile> {
    if !needs_probe(&options.url) {
        return None;
    }
    let file = super::pack::probe(options).ok()?;
    let mut probed = options.clone();
    probed.file = Some(file.clone());
    if match_options(&probed, true) {
        Some(file)
    } else {
        None
    }
}

fn parse_response_headers(headers: &HeaderMap) -> HashMap<String, String> {
    let mut result = HashMap::new();
    for (name, value) in headers {
        result.insert(
            name.as_str().to_ascii_lowercase(),
            String::from_utf8_lossy(value.as_bytes()).into_owned(),
        );
    }
    result
}

fn build_http_client(options: &TaskOptions, config: &M3U8Config) -> Result<Client, TaskError> {
    let mut headers = HeaderMap::new();
    for (key, value) in &options.headers {
        if let (Ok(name), Ok(value)) = (
            HeaderName::from_bytes(key.as_bytes()),
            HeaderValue::from_str(value.trim()),
        ) {
            headers.insert(name, value);
        }
    }
    let user_agent = if !options.user_agent.trim().is_empty() {
        options.user_agent.trim().to_string()
    } else if let Some(value) = options
        .headers
        .iter()
        .find(|(key, _)| key.eq_ignore_ascii_case("user-agent"))
        .map(|(_, value)| value.trim().to_string())
    {
        value
    } else {
        String::new()
    };
    if !user_agent.is_empty() {
        if let Ok(value) = HeaderValue::from_str(&user_agent) {
            headers.insert(USER_AGENT, value);
        }
    }
    crate::engines::ghost::configure_ghost_client(Client::builder())
        .default_headers(headers)
        .timeout(Duration::from_secs(
            config.request_timeout.clamp(5, 600) as u64
        ))
        .build()
        .map_err(|error| {
            TaskError::new("无法创建 HTTP 客户端：{detail}").with_param("detail", error)
        })
}

fn fetch_text(
    client: &Client,
    url: &str,
) -> Result<(String, String, HashMap<String, String>), TaskError> {
    let response = client
        .get(url)
        .send()
        .map_err(|error| TaskError::new("请求失败：{detail}").with_param("detail", error))?;
    let response = response
        .error_for_status()
        .map_err(|error| TaskError::new("请求失败：{detail}").with_param("detail", error))?;
    let final_url = response.url().to_string();
    let headers = parse_response_headers(response.headers());
    let body = response
        .text()
        .map_err(|error| TaskError::new("读取响应失败：{detail}").with_param("detail", error))?;
    Ok((body, final_url, headers))
}

fn query_name(url: &str) -> Option<String> {
    let parsed = Url::parse(url).ok()?;
    for key in ["filename", "file", "name", "title"] {
        if let Some((_, value)) = parsed.query_pairs().find(|(k, _)| k == key) {
            if !value.is_empty() {
                return Some(value.into_owned());
            }
        }
    }
    None
}

fn path_name(url: &str) -> String {
    let Ok(parsed) = Url::parse(url) else {
        return String::new();
    };
    let path = parsed.path();
    if path.is_empty() {
        return String::new();
    }
    let trimmed = path.trim_end_matches('/');
    let mut segments = trimmed.rsplit('/');
    let last = segments.next().unwrap_or("");
    let parent = segments.next().unwrap_or("");
    let raw_name =
        if last.eq_ignore_ascii_case("manifest") && parent.to_lowercase().ends_with(".ism") {
            parent
        } else {
            last
        };
    let decoded = percent_encoding::percent_decode_str(raw_name)
        .decode_utf8_lossy()
        .into_owned();
    if decoded.to_lowercase().ends_with(".ism") {
        decoded[..decoded.len() - 4].to_string()
    } else {
        decoded
    }
}

fn finalize_name(raw: Option<String>, manifest: &Manifest, extension: &str) -> String {
    let mut name = raw.unwrap_or_default();
    if !name.is_empty() {
        let suffix = Path::new(&name)
            .extension()
            .map(|ext| format!(".{}", ext.to_string_lossy()))
            .unwrap_or_default();
        let stem = if MEDIA_SUFFIXES.contains(&suffix.to_lowercase().as_str()) {
            name[..name.len() - suffix.len()].to_string()
        } else {
            name
        };
        name = to_safe_filename(&stem, "stream", 200);
    }
    let _ = manifest;
    if name.is_empty() {
        name = "stream".to_string();
    }
    format!("{name}.{extension}")
}

/// 解析入口：对应 `M3U8Parser.parse(options)`；`name_override` 对应页面标题或资源名。
pub fn parse_options(
    options: &TaskOptions,
    config: &M3U8Config,
    runtime: &super::m3u8_config::M3U8Runtime,
    name_override: Option<&str>,
) -> Result<M3U8Task, TaskError> {
    let _ = runtime;
    let original_url = options.url.trim().to_string();
    let headers = options.headers.clone();
    let output_folder = options.output_folder.clone();

    let local_path = local_manifest_path(&original_url);
    let mut response_headers: HashMap<String, String> = HashMap::new();
    let mut manifest_url = original_url.clone();
    let mut needs_url_params = false;
    let manifest: Manifest;
    let inline_task: Option<M3U8Task>;

    if let Some(path) = local_path.clone() {
        let body = std::fs::read_to_string(&path).map_err(|error| {
            TaskError::new("读取本地清单失败：{detail}").with_param("detail", error)
        })?;
        let stripped_body = strip_xml_namespace_attrs(&body).to_lowercase();
        if !stripped_body.contains("http://") && !stripped_body.contains("https://") {
            return Err(TaskError::new(
                "该本地清单只含相对段路径, 缺少 base URL 无法下载, 请改用原始在线链接",
            ));
        }
        manifest_url = path.to_string_lossy().to_string();
        manifest = parse_manifest(&body, &manifest_url)?;
        inline_task = None;
    } else {
        let client = build_http_client(options, config)?;
        let is_vimeo = match_vimeo_playlist(&original_url);
        let (body, final_url, fetched_headers) = fetch_text(&client, &original_url)?;
        response_headers = fetched_headers;
        manifest_url = final_url.clone();
        if is_vimeo {
            let files = build_vimeo_files(&body, &manifest_url)?;
            let master_text = String::from_utf8(files["master.m3u8"].clone())
                .map_err(|error| TaskError::new(error.to_string()))?;
            let mut parsed = parse_manifest(&master_text, "")?;
            if let Some(variant) = files.get(&parsed.variant_uri) {
                let variant_text = String::from_utf8(variant.clone())
                    .map_err(|error| TaskError::new(error.to_string()))?;
                parsed = update_manifest(&parsed, &variant_text)?;
            }
            manifest = parsed;
            inline_task = None;
        } else {
            let mut parsed = parse_manifest(&body, &manifest_url)?;
            let variant = parsed.variant_uri.clone();
            if variant.to_lowercase().starts_with("http://")
                || variant.to_lowercase().starts_with("https://")
            {
                if let Ok(mut response) = client.get(&variant).send() {
                    if matches!(response.status().as_u16(), 401 | 403) {
                        let with_query = to_url_with_query(&variant, &manifest_url);
                        if with_query != variant {
                            if let Ok(retried) = client.get(&with_query).send() {
                                needs_url_params = retried.status().as_u16() < 400;
                                response = retried;
                            }
                        }
                    }
                    if response.status().as_u16() < 400 {
                        if let Ok(variant_body) = response.text() {
                            if let Ok(updated) = update_manifest(&parsed, &variant_body) {
                                parsed = updated;
                            }
                        }
                    }
                }
            }
            manifest = parsed;
            inline_task = None;
        }
    }
    let _ = inline_task;

    let extension = if manifest.is_live {
        "ts".to_string()
    } else {
        config.output_format.clone()
    };
    let mut name = name_override
        .map(|value| value.trim().to_string())
        .unwrap_or_default();
    if name.is_empty() {
        let cd = response_headers
            .get("content-disposition")
            .cloned()
            .unwrap_or_default();
        if !cd.is_empty() {
            name = disposition_filename(&cd);
        }
    }
    if name.is_empty() {
        if let Some(path) = &local_path {
            name = path
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_default();
        } else {
            if let Some(value) = query_name(&manifest_url) {
                name = value;
            }
            if name.is_empty() {
                name = path_name(&manifest_url);
            }
        }
    }
    let final_name = finalize_name(Some(name), &manifest, &extension);

    let mut task = M3U8Task::new(
        &final_name,
        &original_url,
        output_folder,
        manifest.is_live,
        manifest.duration,
        manifest.videos.clone(),
        manifest.audios.clone(),
        manifest.drm.clone(),
    );
    let step_options = |step: &mut M3U8TaskStep| {
        step.headers = headers.clone();
        step.subtitle_format = config.subtitle_format.clone();
        step.select_video = "best".to_string();
        step.select_audio = config.default_audio_selection.clone();
        step.decryption_key_file = config.decryption_key_file.to_string_lossy().to_string();
        step.should_append_url_params = needs_url_params;
    };
    step_options(&mut task.main_step);
    if !manifest.is_live {
        let mut subtitles: Vec<M3U8SubtitleStep> = Vec::new();
        for (index, sub) in manifest.subtitles.iter().enumerate() {
            let mut sub_step = M3U8SubtitleStep::new((index + 2) as i32);
            sub_step.language = sub.language.clone();
            sub_step.name = sub.name.clone();
            sub_step.selector = sub.selector.clone();
            step_options(&mut sub_step.base);
            subtitles.push(sub_step);
        }
        task.subtitle_languages = match_default_subtitles(&config.subtitle_languages, &subtitles);
        task.subtitle_steps = subtitles;
    }
    task.sync_steps();
    task.update_status();
    Ok(task)
}

/// 对应 `M3U8Pack` 静态元信息。
pub const M3U8_PACK_ID: &str = "m3u8";
pub const M3U8_CAPTURED_LINKS: &str = "M3U8 / DASH 流媒体";
pub const M3U8_FILE_TYPES: &[(&[&str], &str, &str)] = &[
    (
        &[".m3u8", ".m3u"],
        "M3U8 播放列表",
        "application/vnd.apple.mpegurl",
    ),
    (&[".mpd"], "DASH 清单", "application/dash+xml"),
    (
        &[".ismc"],
        "Smooth Streaming 清单",
        "application/vnd.ms-sstr+xml",
    ),
];

/// 按扩展名构造上游 `FileType` 列表的简化结构。
pub fn file_type_for(extension: &str) -> Option<(&'static str, &'static str)> {
    let lowered = extension.to_ascii_lowercase();
    for (exts, display_name, mime) in M3U8_FILE_TYPES {
        if exts.contains(&lowered.as_str()) {
            return Some((*display_name, *mime));
        }
    }
    None
}

/// 由 `RemoteFile` 构造用于探测匹配的 `TaskOptions`。
pub fn options_with_file(mut options: TaskOptions, file: RemoteFile) -> TaskOptions {
    options.file = Some(file);
    options
}

#[cfg(test)]
mod tests {
    use super::super::m3u8_manifest::DrmInfo;
    use super::*;

    #[test]
    fn match_options_checks_suffix_query_vimeo_and_probed_file() {
        let mut options = TaskOptions::new("https://example.com/playlist?format=1");
        assert!(!match_options(&options, false));
        options.url = "https://example.com/a.m3u8?token=1".to_string();
        assert!(match_options(&options, false));
        options.url = "https://example.com/manifest.mpd".to_string();
        assert!(match_options(&options, false));
        options.url = "https://example.com/stream.ism/manifest".to_string();
        assert!(match_options(&options, false));
        options.url = "https://cdn.example/exp/clip/v2/playlist/av/playlist.json".to_string();
        assert!(match_options(&options, false));
        options.url = "https://example.com/file.bin".to_string();
        assert!(!match_options(&options, false));
        options.file = Some(RemoteFile::new(
            "file.bin",
            100,
            true,
            "",
            "application/vnd.apple.mpegurl",
        ));
        assert!(match_options(&options, true));
        options.file = Some(RemoteFile::new("x.mpd", 100, true, "", "text/plain"));
        assert!(match_options(&options, true));
    }

    #[test]
    fn needs_probe_only_for_extensionless_http_urls() {
        assert!(needs_probe("https://cdn.example/exp/clip/v2/playlist"));
        assert!(needs_probe("https://cdn.example/live/stream/"));
        assert!(!needs_probe("https://cdn.example/a.m3u8"));
        assert!(!needs_probe("https://cdn.example/video.mp4"));
        assert!(!needs_probe("file:///tmp/master.m3u8"));
    }

    #[test]
    fn probe_manifest_file_skips_urls_with_suffix() {
        let options = TaskOptions::new("https://cdn.example/movie.mp4");
        assert!(probe_manifest_file(&options).is_none());
    }

    #[test]
    fn finalize_name_strips_media_suffix_and_falls_back() {
        let manifest = Manifest {
            is_live: false,
            duration: 0,
            videos: vec![],
            audios: vec![],
            subtitles: vec![],
            drm: DrmInfo::default(),
            variant_uri: String::new(),
        };
        assert_eq!(
            finalize_name(Some("Movie.m3u8".into()), &manifest, "mp4"),
            "Movie.mp4"
        );
        assert_eq!(
            finalize_name(Some("Stream".into()), &manifest, "mkv"),
            "Stream.mkv"
        );
        assert_eq!(finalize_name(None, &manifest, "mp4"), "stream.mp4");
        assert_eq!(
            finalize_name(Some("my.9stream.us".into()), &manifest, "mp4"),
            "my.9stream.us.mp4"
        );
    }

    #[test]
    fn path_name_handles_ism_manifest_query_and_encoding() {
        assert_eq!(
            path_name("https://example.com/a/b/Movie%20Name.m3u8?token=1"),
            "Movie Name.m3u8"
        );
        assert_eq!(path_name("https://example.com/a/Show.ism/Manifest"), "Show");
    }

    #[test]
    fn parse_local_manifest_builds_task_with_subtitles() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("master.m3u8");
        // 本地清单需要绝对 URL 才允许解析
        let body = "#EXTM3U\n#EXT-X-MEDIA:TYPE=AUDIO,GROUP-ID=\"aud\",NAME=\"English\",LANGUAGE=\"en\",CHANNELS=\"2\",DEFAULT=YES,AUTOSELECT=YES,URI=\"https://cdn.example/en.m3u8\"\n#EXT-X-MEDIA:TYPE=SUBTITLES,GROUP-ID=\"sub\",NAME=\"zh (auto-generated)\",LANGUAGE=\"zh\",URI=\"https://cdn.example/zh.m3u8\"\n#EXT-X-STREAM-INF:BANDWIDTH=1987031,RESOLUTION=720x1280,CODECS=\"avc1.64001f\",AUDIO=\"aud\",SUBTITLES=\"sub\"\nhttps://cdn.example/720.m3u8\n";
        std::fs::write(&path, body).unwrap();
        let mut options = TaskOptions::new(format!("file://{}", path.display()));
        options.output_folder = dir.path().to_path_buf();
        let config = M3U8Config::default();
        let runtime = super::super::m3u8_config::M3U8Runtime::new(dir.path());
        let task = parse_options(&options, &config, &runtime, None)
            .unwrap_or_else(|e| panic!("parse failed: {e}"));
        assert_eq!(task.name, "master.mp4");
        assert!(!task.is_live);
        assert_eq!(task.streams.len(), 1);
        assert_eq!(task.audio_tracks.len(), 1);
        assert_eq!(task.subtitle_steps.len(), 1);
        assert!(task.subtitle_languages.is_empty());
        assert_eq!(
            task.subtitle_choices(),
            vec![("zh".to_string(), "zh (auto-generated)".to_string())]
        );

        let with_sub = parse_options(
            &options,
            &M3U8Config {
                subtitle_languages: "zh;en".into(),
                ..config
            },
            &runtime,
            None,
        )
        .unwrap();
        assert_eq!(with_sub.subtitle_languages, vec!["zh"]);
        let with_name = parse_options(
            &options,
            &M3U8Config::default(),
            &runtime,
            Some("Nocturne.m3u8"),
        )
        .unwrap();
        assert_eq!(with_name.name, "Nocturne.mp4");
    }

    #[test]
    fn parse_local_manifest_without_base_url_is_rejected() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("relative.m3u8");
        std::fs::write(&path, "#EXTM3U\n#EXTINF:1,\nseg0.ts\n#EXT-X-ENDLIST\n").unwrap();
        let options = TaskOptions::new(format!("file://{}", path.display()));
        let config = M3U8Config::default();
        let runtime = super::super::m3u8_config::M3U8Runtime::new(dir.path());
        let error = parse_options(&options, &config, &runtime, None).unwrap_err();
        assert!(error.to_string().contains("缺少 base URL"));
    }

    #[test]
    fn file_type_metadata_matches_pack() {
        assert_eq!(
            file_type_for(".m3u8"),
            Some(("M3U8 播放列表", "application/vnd.apple.mpegurl"))
        );
        assert_eq!(
            file_type_for(".mpd"),
            Some(("DASH 清单", "application/dash+xml"))
        );
        assert_eq!(
            file_type_for(".ismc"),
            Some(("Smooth Streaming 清单", "application/vnd.ms-sstr+xml"))
        );
        assert_eq!(file_type_for(".txt"), None);
    }
}
