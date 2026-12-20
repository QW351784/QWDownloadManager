//! 逐行移植自 Ghost Downloader 3 `features/bili_pack/pack.py` 的解析执行层：
//! `fetchApi`/`fetchView`/`fetchFavorite`、WBI 签名取流、默认画质/弹幕配置接入与
//! `BilibiliParser.parse` 任务构建流程。
//!
//! 上游：https://github.com/XiaoYouChR/Ghost-Downloader-3 （GPL-3.0）
//! 与本体一致按 AGPL-3.0-or-later 兼容方式移植，保留上游版权。

use std::collections::HashMap;
use std::path::PathBuf;
use std::time::Duration;

use serde_json::Value;
use url::Url;

use super::bili::{
    build_favorite_pages, build_pages, fetch_redirect_url, match_favorite_video, match_short_url,
    parse_bili_url, to_https, to_i64, BiliPage, BiliUrl,
};
use super::bili_account::BilibiliAccount;
use super::bili_config::current_bili_config;
use super::bili_stream::{build_size, fetch_playurl, to_stream_url};
use super::bili_task::BilibiliTask;
use super::configure_ghost_client;
use super::filesystem::to_safe_filename;
use super::task::TaskError;

pub const FAVORITE_LIST_API: &str = "https://api.bilibili.com/x/v3/fav/resource/list";
pub const PAGELIST_API: &str = "https://api.bilibili.com/x/player/pagelist";
pub const SEASONS_ARCHIVES_API: &str =
    "https://api.bilibili.com/x/polymer/web-space/seasons_archives_list";
pub const VIEW_API: &str = "https://api.bilibili.com/x/web-interface/view";

fn build_api_client(cookie: &str) -> Result<reqwest::blocking::Client, TaskError> {
    let cookie = cookie.to_string();
    configure_ghost_client(reqwest::blocking::Client::builder())
        .connect_timeout(Duration::from_secs(15))
        .timeout(Duration::from_secs(30))
        .default_headers({
            let mut headers = reqwest::header::HeaderMap::new();
            if !cookie.is_empty() {
                if let Ok(value) = reqwest::header::HeaderValue::from_str(&cookie) {
                    headers.insert(reqwest::header::COOKIE, value);
                }
            }
            headers
        })
        .build()
        .map_err(|error| TaskError::new("Bilibili 接口请求失败").with_param("detail", error))
}

fn truthy(value: Option<&Value>) -> bool {
    match value {
        None | Some(Value::Null) => false,
        Some(Value::Bool(flag)) => *flag,
        Some(Value::String(text)) => !text.is_empty(),
        Some(Value::Number(number)) => number.as_f64().map(|v| v != 0.0).unwrap_or(false),
        Some(Value::Array(items)) => !items.is_empty(),
        Some(Value::Object(map)) => !map.is_empty(),
    }
}

fn text_of(value: Option<&Value>) -> String {
    match value {
        Some(Value::String(text)) => text.clone(),
        Some(Value::Number(number)) => number.to_string(),
        Some(Value::Bool(flag)) => flag.to_string(),
        _ => String::new(),
    }
}

/// 对应上游 `pack.py::fetchApi`。
pub fn fetch_api(client: &reqwest::blocking::Client, api_url: &str) -> Result<Value, TaskError> {
    let response = client
        .get(api_url)
        .header("referer", "https://www.bilibili.com")
        .send()
        .map_err(|error| TaskError::new("Bilibili 接口请求失败").with_param("detail", error))?;
    let status = response.status();
    if status.as_u16() == 412 {
        return Err(TaskError::new(
            "Bilibili 拦截了请求（412 风控），请稍后再试",
        ));
    }
    if !status.is_success() {
        return Err(TaskError::new("Bilibili 接口请求失败").with_param("status", status.as_u16()));
    }
    let payload: Value = response.json().map_err(|error| {
        TaskError::new("解析 Bilibili 接口响应失败").with_param("detail", error)
    })?;
    let code = payload.get("code").and_then(Value::as_i64);
    if let Some(code) = code {
        if code != 0 {
            let message = payload
                .get("message")
                .and_then(Value::as_str)
                .filter(|text| !text.is_empty())
                .unwrap_or("Bilibili 接口返回错误");
            return Err(TaskError::new(message));
        }
    }
    Ok(payload.get("data").cloned().unwrap_or(Value::Null))
}

/// 对应上游 `pack.py::fetchFavorite`：分页收集收藏夹媒体列表与多 P 分P 列表。
pub fn fetch_favorite(
    client: &reqwest::blocking::Client,
    favorite_id: i64,
) -> Result<(Vec<BiliPage>, String, String), TaskError> {
    let mut medias: Vec<Value> = Vec::new();
    let mut info = Value::Object(Default::default());
    let mut page_number = 1;
    loop {
        let data = fetch_api(
            client,
            &format!(
                "{FAVORITE_LIST_API}?media_id={favorite_id}&ps=36&pn={page_number}&platform=web"
            ),
        )?;
        if truthy(data.get("info")) {
            info = data.get("info").cloned().unwrap_or(Value::Null);
        }
        if let Some(items) = data.get("medias").and_then(Value::as_array) {
            medias.extend(items.iter().cloned());
        }
        if !truthy(data.get("has_more")) {
            break;
        }
        page_number += 1;
    }
    let mut page_lists: HashMap<String, Vec<Value>> = HashMap::new();
    for media in medias.iter().filter(|media| match_favorite_video(media)) {
        let has_first_cid = media
            .get("ugc")
            .and_then(|ugc| ugc.get("first_cid"))
            .map(|value| truthy(Some(value)))
            .unwrap_or(false);
        let page = to_i64(media.get("page"));
        if page > 1 || !has_first_cid {
            let bvid = text_of(media.get("bvid"));
            let data = fetch_api(client, &format!("{PAGELIST_API}?bvid={bvid}"))?;
            let list = data.as_array().cloned().unwrap_or_default();
            page_lists.insert(bvid, list);
        }
    }
    let pages = build_favorite_pages(&medias, &page_lists)?;
    if pages.is_empty() {
        return Err(TaskError::new("收藏夹中没有可下载的视频"));
    }
    let mut title = text_of(info.get("title")).trim().to_string();
    if title.is_empty() {
        title = "bilibili_favorite".to_string();
    }
    let cover = to_https(&text_of(info.get("cover")));
    Ok((pages, title, cover))
}

/// 对应上游 `pack.py::fetchView`：合集链接先查 seasons_archives_list 取首个 bvid，再查 view。
pub fn fetch_view(
    client: &reqwest::blocking::Client,
    bili_url: &BiliUrl,
) -> Result<Value, TaskError> {
    let mut video_id = bili_url.video_id.clone();
    if video_id.is_empty() && bili_url.season_id != 0 {
        let list_url = format!(
            "{SEASONS_ARCHIVES_API}?mid={}&season_id={}&page_num=1&page_size=1",
            bili_url.mid, bili_url.season_id
        );
        let response = client
            .get(&list_url)
            .header("referer", "https://www.bilibili.com")
            .send()
            .map_err(|error| {
                TaskError::new("获取 Bilibili 合集信息失败").with_param("detail", error)
            })?;
        if !response.status().is_success() {
            return Err(TaskError::new("获取 Bilibili 合集信息失败")
                .with_param("status", response.status().as_u16()));
        }
        let payload: Value = response.json().map_err(|error| {
            TaskError::new("解析 Bilibili 合集信息失败").with_param("detail", error)
        })?;
        let archives = payload
            .get("data")
            .and_then(|data| data.get("archives"))
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        let Some(first) = archives.first() else {
            return Err(TaskError::new("未获取到合集信息"));
        };
        video_id = text_of(first.get("bvid"));
        if video_id.is_empty() {
            return Err(TaskError::new("未获取到合集信息"));
        }
    }
    let view_url = if video_id.starts_with("av") {
        format!("{VIEW_API}?aid={}", &video_id[2..])
    } else {
        format!("{VIEW_API}?bvid={video_id}")
    };
    let response = client.get(&view_url).send().map_err(|error| {
        TaskError::new("获取 Bilibili 视频信息失败").with_param("detail", error)
    })?;
    if !response.status().is_success() {
        return Err(TaskError::new("获取 Bilibili 视频信息失败")
            .with_param("status", response.status().as_u16()));
    }
    let payload: Value = response.json().map_err(|error| {
        TaskError::new("解析 Bilibili 视频信息失败").with_param("detail", error)
    })?;
    let code = payload.get("code").and_then(Value::as_i64);
    if let Some(code) = code {
        if code != 0 {
            let message = payload
                .get("message")
                .and_then(Value::as_str)
                .filter(|text| !text.is_empty())
                .unwrap_or("获取 Bilibili 视频信息失败");
            return Err(TaskError::new(message));
        }
    }
    Ok(payload.get("data").cloned().unwrap_or(Value::Null))
}

fn normalize_referer(url: &str) -> String {
    let Ok(mut parsed) = Url::parse(url) else {
        return url.to_string();
    };
    let host = parsed.host_str().unwrap_or("").to_ascii_lowercase();
    if host == "bilibili.com" {
        return url.to_string();
    }
    let _ = parsed.set_host(Some("www.bilibili.com"));
    parsed.set_port(None).ok();
    let _ = parsed.set_username("");
    let _ = parsed.set_password(None);
    parsed.to_string()
}

/// 对应上游 `BilibiliParser.parse`：解析链接/收藏夹/合集 → 补全下载请求头 → 默认画质取流 →
/// 用首个选中页的模板流为其余分P估算大小 → 可选封面 HEAD → 生成 `BilibiliTask`。
pub fn parse_bili_task(
    url: &str,
    headers: &HashMap<String, String>,
    output_folder: PathBuf,
    subworker_count: i64,
    account: &mut BilibiliAccount,
) -> Result<BilibiliTask, TaskError> {
    account.fetch_wbi_keys()?;
    let config = current_bili_config();
    let cookie = account.cookie();
    let client = build_api_client(&cookie)?;
    let mut url = url.to_string();
    if match_short_url(&url) {
        url = fetch_redirect_url(&url)?;
    }
    let bili_url = parse_bili_url(&url)?;
    let (mut parsed_pages, title, cover_url) = if bili_url.favorite_id != 0 {
        fetch_favorite(&client, bili_url.favorite_id)?
    } else if !bili_url.video_id.is_empty() || bili_url.season_id != 0 {
        let view_data = fetch_view(&client, &bili_url)?;
        build_pages(&view_data, &bili_url)?
    } else {
        return Err(TaskError::new("不是有效的 Bilibili 视频链接"));
    };
    if parsed_pages.is_empty() {
        return Err(TaskError::new("未获取到视频分P信息"));
    }

    let referer = normalize_referer(&url);
    let mut download_headers = headers.clone();
    download_headers.insert("referer".to_string(), referer);
    if !cookie.is_empty() {
        download_headers.insert("cookie".to_string(), cookie);
    }
    let danmaku_format = if config.default_danmaku == "none" {
        String::new()
    } else {
        config.default_danmaku.clone()
    };
    let base_name = to_safe_filename(&title, "bilibili_video", 200);
    for page in parsed_pages.iter_mut() {
        page.headers = download_headers.clone();
        page.subworker_count = subworker_count;
    }
    let template_pos = parsed_pages
        .iter()
        .position(|page| page.selected)
        .unwrap_or(0);
    let template_headers = parsed_pages[template_pos].headers.clone();
    let sign = |params: std::collections::BTreeMap<String, String>| account.sign_params(&params);
    let (accept_quality, accept_description, requested_quality) = fetch_playurl(
        &mut parsed_pages[template_pos],
        config.default_quality,
        &template_headers,
        Some(&sign),
        config.default_audio_quality,
    )?;
    let template_cookie = parsed_pages[template_pos]
        .headers
        .get("cookie")
        .cloned()
        .unwrap_or_default();
    for page in parsed_pages.iter_mut() {
        page.headers
            .insert("cookie".to_string(), template_cookie.clone());
    }
    let template = &parsed_pages[template_pos];
    let video_stream = template
        .video_streams
        .iter()
        .find(|stream| to_stream_url(stream) == template.video_url)
        .cloned();
    let audio_stream = template
        .audio_streams
        .iter()
        .find(|stream| to_stream_url(stream) == template.audio_url)
        .cloned();
    for (position, page) in parsed_pages.iter_mut().enumerate() {
        if position == template_pos {
            continue;
        }
        page.video_size = build_size(video_stream.as_ref(), page.duration);
        page.audio_size = build_size(audio_stream.as_ref(), page.duration);
    }

    let mut cover_size = 0i64;
    if !cover_url.is_empty() {
        if let Ok(response) = client.head(&cover_url).send() {
            if let Some(length) = response
                .headers()
                .get("content-length")
                .and_then(|value| value.to_str().ok())
                .and_then(|text| text.trim().parse::<i64>().ok())
            {
                cover_size = length;
            }
        }
    }

    let mut task = BilibiliTask {
        name: format!("{base_name}.mp4"),
        url: url.clone(),
        output_folder,
        files: parsed_pages,
        cover_url,
        cover_size,
        danmaku_format,
        requested_qn: requested_quality,
        requested_audio_qn: config.default_audio_quality,
        base_name,
        accept_qualities: accept_quality,
        quality_labels: accept_description,
        ..BilibiliTask::default()
    };
    task.post_init();
    task.update();
    Ok(task)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::thread;

    #[test]
    fn fetch_api_handles_success_code_and_412() {
        let server = tiny_http::Server::http("127.0.0.1:0").unwrap();
        let addr = format!("http://{}", server.server_addr().to_ip().unwrap());
        let handle = thread::spawn(move || {
            if let Ok(Some(request)) = server.recv_timeout(Duration::from_secs(5)) {
                let _ = request.respond(
                    tiny_http::Response::from_string(r#"{"code":0,"data":{"ok":true}}"#)
                        .with_header(
                            tiny_http::Header::from_bytes(
                                &b"Content-Type"[..],
                                &b"application/json"[..],
                            )
                            .unwrap(),
                        ),
                );
            }
        });
        let client = build_api_client("").unwrap();
        let data = fetch_api(&client, &addr).unwrap();
        assert_eq!(data["ok"], Value::Bool(true));
        handle.join().unwrap();

        let server = tiny_http::Server::http("127.0.0.1:0").unwrap();
        let addr = format!("http://{}", server.server_addr().to_ip().unwrap());
        let handle = thread::spawn(move || {
            if let Ok(Some(request)) = server.recv_timeout(Duration::from_secs(5)) {
                let _ = request.respond(tiny_http::Response::from_string("").with_status_code(412));
            }
        });
        let error = fetch_api(&client, &addr).unwrap_err();
        assert_eq!(
            error.to_string(),
            "Bilibili 拦截了请求（412 风控），请稍后再试"
        );
        handle.join().unwrap();

        let server = tiny_http::Server::http("127.0.0.1:0").unwrap();
        let addr = format!("http://{}", server.server_addr().to_ip().unwrap());
        let handle = thread::spawn(move || {
            if let Ok(Some(request)) = server.recv_timeout(Duration::from_secs(5)) {
                let _ = request.respond(
                    tiny_http::Response::from_string(
                        r#"{"code":-400,"message":"请求错误","data":null}"#,
                    )
                    .with_header(
                        tiny_http::Header::from_bytes(
                            &b"Content-Type"[..],
                            &b"application/json"[..],
                        )
                        .unwrap(),
                    ),
                );
            }
        });
        let error = fetch_api(&client, &addr).unwrap_err();
        assert_eq!(error.to_string(), "请求错误");
        handle.join().unwrap();
    }

    #[test]
    fn view_and_favorite_text_helpers_and_referer_normalization() {
        let mut headers = HashMap::new();
        headers.insert("referer".to_string(), "old".to_string());
        assert_eq!(
            normalize_referer("https://www.bilibili.com/video/BV1?p=2"),
            "https://www.bilibili.com/video/BV1?p=2"
        );
        assert_eq!(
            normalize_referer("https://b23.tv/abc"),
            "https://www.bilibili.com/abc"
        );
        assert_eq!(
            normalize_referer("http://user:pass@space.bilibili.com:8080/123/lists/4?type=season"),
            "http://www.bilibili.com/123/lists/4?type=season"
        );

        let _ = headers;
        let view = serde_json::json!({"title": "T"});
        assert_eq!(text_of(view.get("title")), "T");
        assert!(truthy(view.get("title")));
        assert!(!truthy(view.get("missing")));
    }
}
