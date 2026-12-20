//! 逐行移植自 Ghost Downloader 3 `features/bili_pack/stream.py` 与 `task.py` 的纯数据部分：
//! `toSubtitleUrl`/`toStreamUrl`/`buildSize`/`matchStream`/`matchAudio`/`parseDash`、
//! `probeSize`、字幕 SRT 生成，以及画质/音质档位与字幕选项。
//!
//! 上游：https://github.com/XiaoYouChR/Ghost-Downloader-3 （GPL-3.0）
//! 与本体一致按 AGPL-3.0-or-later 兼容方式移植，保留上游版权。

use std::collections::{HashMap, HashSet};
use std::time::Duration;

use serde_json::Value;

use super::bili::{to_i64, BiliPage};
use super::configure_ghost_client;
use super::task::TaskError;

pub const ALL_DASH_STREAMS: i64 = 4048;
pub const DEFAULT_REFERER: &str = "https://www.bilibili.com";
pub const CODEC_NAMES: &[(i64, &str)] = &[(7, "H.264"), (12, "H.265"), (13, "AV1")];
pub use super::bili_config::{AUDIO_QUALITY_LABELS, AUDIO_QUALITY_VALUES};

/// 对应上游 `stream.py::extractHeader`：大小写不敏感取第一个非空值。
pub fn extract_header(headers: &HashMap<String, String>, name: &str, default: &str) -> String {
    let target = name.to_ascii_lowercase();
    for (key, value) in headers {
        if key.to_ascii_lowercase() == target && !value.is_empty() {
            return value.clone();
        }
    }
    default.to_string()
}

/// 对应上游 `stream.py::toSubtitleUrl`。
pub fn to_subtitle_url(url: &str) -> String {
    let url = url.trim();
    if url.starts_with("//") {
        format!("https:{url}")
    } else {
        url.to_string()
    }
}

fn stream_text(stream: &Value, keys: &[&str]) -> String {
    for key in keys {
        if let Some(Value::String(text)) = stream.get(*key) {
            if !text.is_empty() {
                return text.clone();
            }
        }
    }
    String::new()
}

/// 对应上游 `stream.py::toStreamUrl`。
pub fn to_stream_url(stream: &Value) -> String {
    let primary = stream_text(stream, &["baseUrl", "base_url"]);
    if !primary.is_empty() {
        return primary;
    }
    for key in ["backupUrl", "backup_url"] {
        if let Some(items) = stream.get(key).and_then(Value::as_array) {
            for item in items {
                if let Some(text) = item.as_str() {
                    if !text.is_empty() {
                        return text.to_string();
                    }
                }
            }
        }
    }
    String::new()
}

fn bandwidth_of(stream: &Value) -> i64 {
    to_i64(stream.get("bandwidth"))
}

/// 对应上游 `stream.py::buildSize`：`int(bandwidth or 0) * duration // 8`。
pub fn build_size(stream: Option<&Value>, duration: i64) -> i64 {
    let Some(stream) = stream else {
        return 0;
    };
    if duration <= 0 {
        return 0;
    }
    (i128::from(bandwidth_of(stream)) * i128::from(duration) / 8) as i64
}

/// 对应上游 `stream.py::probeSize`：`Range: bytes=0-0` 并从 `Content-Range` 取总长，失败返回 0。
pub fn probe_size(url: &str, headers: Option<&HashMap<String, String>>) -> i64 {
    if url.is_empty() {
        return 0;
    }
    let Ok(client) = configure_ghost_client(reqwest::blocking::Client::builder())
        .connect_timeout(Duration::from_secs(30))
        .timeout(Duration::from_secs(60))
        .build()
    else {
        return 0;
    };
    let mut request = client.get(url);
    if let Some(headers) = headers {
        for (key, value) in headers {
            if key.eq_ignore_ascii_case("range")
                || key.eq_ignore_ascii_case("accept-encoding")
                || key.eq_ignore_ascii_case("host")
                || key.eq_ignore_ascii_case("content-length")
            {
                continue;
            }
            request = request.header(key.as_str(), value.as_str());
        }
    }
    request = request
        .header("range", "bytes=0-0")
        .header("accept-encoding", "identity");
    let Ok(response) = request.send() else {
        return 0;
    };
    let Some(raw) = response.headers().get("content-range") else {
        return 0;
    };
    let Ok(text) = raw.to_str() else {
        return 0;
    };
    let Some((_, total)) = text.rsplit_once('/') else {
        return 0;
    };
    let total = total.trim();
    if total.is_empty() || total == "*" {
        return 0;
    }
    total
        .parse::<i64>()
        .ok()
        .filter(|size| *size > 0)
        .unwrap_or(0)
}

/// 对应上游 `stream.py::matchStream`。
pub fn match_stream(
    streams: &[Value],
    quality: Option<i64>,
    accept_quality: &[i64],
    alternative_quality: &str,
) -> Result<Value, TaskError> {
    if streams.is_empty() {
        return Err(TaskError::new("Bilibili 返回结果中不存在可用的媒体流"));
    }
    if let Some(quality) = quality {
        if !accept_quality.is_empty() {
            let mut target_quality = quality;
            if !accept_quality.contains(&target_quality) {
                target_quality = if alternative_quality == "max" {
                    *accept_quality.iter().max().unwrap_or(&target_quality)
                } else {
                    *accept_quality.iter().min().unwrap_or(&target_quality)
                };
            }
            for stream in streams {
                if to_i64(stream.get("id")) == target_quality && !to_stream_url(stream).is_empty() {
                    return Ok(stream.clone());
                }
            }
        }
    }
    for stream in streams {
        if !to_stream_url(stream).is_empty() {
            return Ok(stream.clone());
        }
    }
    Err(TaskError::new("未找到可用的媒体流"))
}

/// 对应上游 `stream.py::matchAudio`。
pub fn match_audio(
    streams: &[Value],
    quality: i64,
    alternative_quality: &str,
) -> Result<Value, TaskError> {
    let playable: Vec<&Value> = streams
        .iter()
        .filter(|stream| !to_stream_url(stream).is_empty())
        .collect();
    if playable.is_empty() {
        return Err(TaskError::new("未找到可用的媒体流"));
    }
    if let Some(preferred) = playable
        .iter()
        .find(|stream| to_i64(stream.get("id")) == quality)
    {
        return Ok((*preferred).clone());
    }
    let want_max = alternative_quality == "max";
    let mut selected = playable[0];
    for stream in playable.iter().skip(1) {
        let current = bandwidth_of(stream);
        let best = bandwidth_of(selected);
        if (want_max && current > best) || (!want_max && current < best) {
            selected = stream;
        }
    }
    Ok(selected.clone())
}

/// 对应上游 `stream.py::parseDash`：选出视频/音频流并写回 `BiliPage`。
pub fn parse_dash(
    page: &mut BiliPage,
    dash: &Value,
    qn: i64,
    accept_quality: &[i64],
    audio_qn: i64,
    alternative_quality: &str,
) -> Result<(), TaskError> {
    let video_streams: Vec<Value> = dash
        .get("video")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let mut audio_streams: Vec<Value> = Vec::new();
    if let Some(items) = dash.get("audio").and_then(Value::as_array) {
        audio_streams.extend(items.iter().cloned());
    }
    if let Some(items) = dash
        .get("dolby")
        .and_then(|dolby| dolby.get("audio"))
        .and_then(Value::as_array)
    {
        audio_streams.extend(items.iter().cloned());
    }
    if let Some(flac) = dash.get("flac").and_then(|flac| flac.get("audio")) {
        if flac.as_object().map(|map| !map.is_empty()).unwrap_or(true) && !flac.is_null() {
            audio_streams.push(flac.clone());
        }
    }
    audio_streams.sort_by(|left, right| bandwidth_of(right).cmp(&bandwidth_of(left)));

    if video_streams.is_empty() {
        return Err(TaskError::new("Bilibili 返回结果中不存在可用的媒体流"));
    }
    let video = match_stream(
        &video_streams,
        Some(qn),
        accept_quality,
        alternative_quality,
    )?;
    let audio = if audio_streams.is_empty() {
        None
    } else {
        Some(match_audio(&audio_streams, audio_qn, alternative_quality)?)
    };
    page.video_url = to_stream_url(&video);
    page.audio_url = audio.as_ref().map(to_stream_url).unwrap_or_default();
    page.video_streams = video_streams;
    page.audio_streams = audio_streams;
    page.video_size = build_size(Some(&video), page.duration);
    page.audio_size = audio
        .as_ref()
        .map(|stream| build_size(Some(stream), page.duration))
        .unwrap_or(0);
    Ok(())
}

/// 对应上游 `stream.py::toSrtTime`。
pub fn to_srt_time(seconds: f64) -> String {
    let total_ms = (seconds * 1000.0).round_ties_even() as i64;
    let total_seconds = total_ms.div_euclid(1000);
    let millis = total_ms.rem_euclid(1000);
    let hours = total_seconds / 3600;
    let minutes = (total_seconds % 3600) / 60;
    let secs = total_seconds % 60;
    format!("{hours:02}:{minutes:02}:{secs:02},{millis:03}")
}

/// 对应上游 `stream.py::toSrt`。
pub fn to_srt(body: &[Value]) -> String {
    let mut lines: Vec<String> = Vec::new();
    let mut seq = 0;
    for entry in body {
        let content = match entry.get("content") {
            Some(Value::String(text)) => text.trim().to_string(),
            Some(Value::Number(number)) => number.to_string(),
            Some(Value::Bool(flag)) => (if *flag { "True" } else { "False" }).to_string(),
            _ => String::new(),
        };
        if content.is_empty() {
            continue;
        }
        seq += 1;
        let from = entry.get("from").and_then(Value::as_f64).unwrap_or(0.0);
        let to = entry.get("to").and_then(Value::as_f64).unwrap_or(0.0);
        lines.push(seq.to_string());
        lines.push(format!("{} --> {}", to_srt_time(from), to_srt_time(to)));
        lines.push(content);
        lines.push(String::new());
    }
    lines.join("\n")
}

fn codec_name(codecid: i64) -> &'static str {
    CODEC_NAMES
        .iter()
        .find(|(key, _)| *key == codecid)
        .map(|(_, name)| *name)
        .unwrap_or("")
}

/// 对应上游 `task.py::videoTiers`。
pub fn video_tiers(
    page: &BiliPage,
    accept_qualities: &[i64],
    quality_labels: &[String],
) -> Vec<(String, String)> {
    let quality_map: HashMap<i64, &str> = accept_qualities
        .iter()
        .copied()
        .zip(quality_labels.iter().map(String::as_str))
        .collect();
    let mut tiers = Vec::new();
    for stream in &page.video_streams {
        let id = to_i64(stream.get("id"));
        let codecid = to_i64(stream.get("codecid"));
        let kbps = bandwidth_of(stream) as f64 / 1000.0;
        let bitrate = if kbps >= 1000.0 {
            format!("{:.1}Mbps", kbps / 1000.0)
        } else {
            format!("{}Kbps", kbps as i64)
        };
        let codec = codec_name(codecid);
        let fallback = id.to_string();
        let name = quality_map.get(&id).copied().unwrap_or(fallback.as_str());
        tiers.push((
            format!("{id}-{codecid}"),
            format!("{name} ({codec}, {bitrate})"),
        ));
    }
    tiers
}

/// 对应上游 `task.py::audioTiers`。
pub fn audio_tiers(page: &BiliPage) -> Vec<(String, String)> {
    let mut seen = HashSet::new();
    let mut tiers = Vec::new();
    for stream in &page.audio_streams {
        let id = to_i64(stream.get("id"));
        if !seen.insert(id) {
            continue;
        }
        let fallback = id.to_string();
        let name = AUDIO_QUALITY_VALUES
            .iter()
            .position(|value| *value == id)
            .map(|index| AUDIO_QUALITY_LABELS[index])
            .unwrap_or(fallback.as_str());
        let kbps = bandwidth_of(stream) / 1000;
        tiers.push((id.to_string(), format!("{name} ({kbps}Kbps)")));
    }
    tiers
}

/// 对应上游 `task.py::currentVideoTier`。
pub fn current_video_tier(page: &BiliPage) -> String {
    page.video_streams
        .iter()
        .find(|stream| to_stream_url(stream) == page.video_url)
        .map(|stream| {
            format!(
                "{}-{}",
                to_i64(stream.get("id")),
                to_i64(stream.get("codecid"))
            )
        })
        .unwrap_or_default()
}

/// 对应上游 `task.py::currentAudioTier`。
pub fn current_audio_tier(page: &BiliPage) -> String {
    page.audio_streams
        .iter()
        .find(|stream| to_stream_url(stream) == page.audio_url)
        .map(|stream| to_i64(stream.get("id")).to_string())
        .unwrap_or_default()
}

/// 对应上游 `task.py::subtitleChoices`。
pub fn subtitle_choices(pages: &[BiliPage], automatic_label: &str) -> Vec<(String, String)> {
    let mut seen = HashSet::new();
    let mut choices = Vec::new();
    for page in pages {
        for subtitle in &page.subtitles {
            let lan = subtitle
                .get("lan")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string();
            if lan.is_empty() || !seen.insert(lan.clone()) {
                continue;
            }
            let mut label = match subtitle.get("lan_doc") {
                Some(Value::String(text)) => text.clone(),
                Some(other) if !other.is_null() => other.to_string(),
                _ => lan.clone(),
            };
            let is_ai = match subtitle.get("isAi") {
                Some(Value::Bool(flag)) => *flag,
                Some(Value::Number(number)) => number.as_f64().map(|v| v != 0.0).unwrap_or(false),
                _ => false,
            };
            if is_ai {
                label.push_str(automatic_label);
            }
            choices.push((lan, label));
        }
    }
    choices
}

/// 对应上游 `task.py::parseSegmentBaseEndByte`。
pub fn parse_segment_base_end_byte(streams: &[Value], url: &str) -> i64 {
    for stream in streams {
        if to_stream_url(stream) != url {
            continue;
        }
        let seg_base = stream
            .get("SegmentBase")
            .filter(|value| {
                value
                    .as_object()
                    .map(|map| !map.is_empty())
                    .unwrap_or(false)
            })
            .or_else(|| stream.get("segment_base"));
        let index_range = seg_base
            .and_then(|base| base.get("indexRange").or_else(|| base.get("index_range")))
            .and_then(Value::as_str)
            .unwrap_or("");
        if !index_range.is_empty() && index_range.contains('-') {
            if let Some((_, end)) = index_range.split_once('-') {
                if let Ok(value) = end.trim().parse::<i64>() {
                    return value;
                }
            }
        }
    }
    0
}

pub const PLAYURL_API: &str = "https://api.bilibili.com/x/player/wbi/playurl";
pub const PLAYER_API: &str = "https://api.bilibili.com/x/player/wbi/v2";
pub const BUVID_API: &str = "https://api.bilibili.com/x/frontend/finger/spi";

fn player_client_with(referer: &str, cookie: &str) -> Result<reqwest::blocking::Client, TaskError> {
    configure_ghost_client(reqwest::blocking::Client::builder())
        .connect_timeout(Duration::from_secs(30))
        .timeout(Duration::from_secs(60))
        .default_headers({
            let mut map = reqwest::header::HeaderMap::new();
            if let Ok(value) = reqwest::header::HeaderValue::from_str(referer) {
                map.insert(reqwest::header::REFERER, value);
            }
            if !cookie.is_empty() {
                if let Ok(value) = reqwest::header::HeaderValue::from_str(cookie) {
                    map.insert(reqwest::header::COOKIE, value);
                }
            }
            map
        })
        .build()
        .map_err(|error| TaskError::new("Bilibili 取流请求失败").with_param("detail", error))
}

/// 对应上游 `stream.py::openPlayerClient`：附带 referer/cookie，Cookie 缺少 `buvid3` 时补申请。
pub fn open_player_client(
    headers: &HashMap<String, String>,
) -> Result<(reqwest::blocking::Client, String), TaskError> {
    let mut cookie = extract_header(headers, "cookie", "");
    let referer = extract_header(headers, "referer", DEFAULT_REFERER);
    let client = player_client_with(&referer, &cookie)?;
    if !cookie.is_empty() && !cookie.to_ascii_lowercase().contains("buvid3=") {
        let buvid = fetch_buvid(&client);
        if !buvid.is_empty() {
            cookie = format!("{cookie}; buvid3={buvid}");
            let rebuilt = player_client_with(&referer, &cookie)?;
            return Ok((rebuilt, cookie));
        }
    }
    Ok((client, cookie))
}

/// 对应上游 `stream.py::fetchBuvid`：失败返回空串。
pub fn fetch_buvid(client: &reqwest::blocking::Client) -> String {
    let Ok(response) = client.get(BUVID_API).send() else {
        return String::new();
    };
    let Ok(payload) = response.json::<Value>() else {
        return String::new();
    };
    payload
        .get("data")
        .and_then(|data| data.get("b_3"))
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim()
        .to_string()
}

/// 对应上游 `stream.py::querySubtitles`。
pub fn query_subtitles(
    client: &reqwest::blocking::Client,
    cid: i64,
    aid: i64,
    bvid: &str,
    sign_params: super::bili_danmaku::SignParams<'_>,
) -> Result<Vec<Value>, TaskError> {
    let mut params: std::collections::BTreeMap<String, String> = std::collections::BTreeMap::new();
    params.insert("cid".to_string(), cid.to_string());
    if aid > 0 {
        params.insert("aid".to_string(), aid.to_string());
    } else if !bvid.is_empty() {
        params.insert("bvid".to_string(), bvid.to_string());
    }
    let signed = sign_params(params);
    let url = format!(
        "{PLAYER_API}?{}",
        super::bili_account::params_to_query(&signed)
    );
    let response = client.get(&url).send().map_err(|error| {
        TaskError::new("获取 Bilibili 字幕列表失败").with_param("detail", error)
    })?;
    let status = response.status();
    if status.as_u16() == 412 {
        return Err(TaskError::new(
            "Bilibili 拦截了字幕请求（412 风控），请稍后再试",
        ));
    }
    if !status.is_success() {
        return Err(
            TaskError::new("获取 Bilibili 字幕列表失败").with_param("status", status.as_u16())
        );
    }
    let payload: Value = response.json().map_err(|error| {
        TaskError::new("解析 Bilibili 字幕列表失败").with_param("detail", error)
    })?;
    let code = payload.get("code").and_then(Value::as_i64).unwrap_or(0);
    if code != 0 {
        let message = payload
            .get("message")
            .and_then(Value::as_str)
            .filter(|text| !text.is_empty())
            .unwrap_or("获取 Bilibili 字幕列表失败");
        return Err(TaskError::new(message));
    }
    let data = payload.get("data").unwrap_or(&Value::Null);
    if let Some(resp_cid) = data.get("cid").and_then(Value::as_i64) {
        if resp_cid != 0 && resp_cid != cid {
            return Err(TaskError::new(format!(
                "字幕响应 cid 不匹配: 期望 {cid}，实际 {resp_cid}"
            )));
        }
    }
    if aid > 0 {
        if let Some(resp_aid) = data.get("aid").and_then(Value::as_i64) {
            if resp_aid != 0 && resp_aid != aid {
                return Err(TaskError::new(format!(
                    "字幕响应 aid 不匹配: 期望 {aid}，实际 {resp_aid}"
                )));
            }
        }
    }
    let resp_bvid = data.get("bvid").and_then(Value::as_str).unwrap_or("");
    if !bvid.is_empty() && !resp_bvid.is_empty() && resp_bvid != bvid {
        return Err(TaskError::new(format!(
            "字幕响应 bvid 不匹配: 期望 {bvid}，实际 {resp_bvid}"
        )));
    }
    let raw_list = data
        .get("subtitle")
        .and_then(|subtitle| subtitle.get("subtitles"))
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let mut subtitles = Vec::new();
    for item in raw_list {
        let lan = item.get("lan").and_then(Value::as_str).unwrap_or("");
        let url = item
            .get("subtitle_url")
            .and_then(Value::as_str)
            .unwrap_or("");
        if lan.is_empty() || url.is_empty() {
            continue;
        }
        let lan_doc = item.get("lan_doc").and_then(Value::as_str).unwrap_or(lan);
        let is_ai = item.get("type").and_then(Value::as_i64).unwrap_or(0) == 1;
        subtitles.push(serde_json::json!({
            "lan": lan,
            "lan_doc": lan_doc,
            "subtitle_url": to_subtitle_url(url),
            "isAi": is_ai,
        }));
    }
    Ok(subtitles)
}

/// 对应上游 `stream.py::fetchSubtitles`：未提供签名回调时即时请求 WBI 密钥。
pub fn fetch_subtitles(
    cid: i64,
    aid: i64,
    bvid: &str,
    headers: &HashMap<String, String>,
) -> Result<Vec<Value>, TaskError> {
    let key = super::bili_account::fetch_wbi_mixin_key()?;
    let sign = |params: std::collections::BTreeMap<String, String>| {
        super::bili_account::sign_wbi_params(&params, &key)
    };
    let (client, _) = open_player_client(headers)?;
    query_subtitles(&client, cid, aid, bvid, &sign)
}

/// 对应上游 `stream.py::fetchSubtitleSrt`。
pub fn fetch_subtitle_srt(
    url: &str,
    headers: Option<&HashMap<String, String>>,
) -> Result<String, TaskError> {
    let url = to_subtitle_url(url);
    if url.is_empty() {
        return Ok(String::new());
    }
    let referer = headers
        .map(|map| extract_header(map, "referer", DEFAULT_REFERER))
        .unwrap_or_else(|| DEFAULT_REFERER.to_string());
    let client = player_client_with(&referer, "")?;
    let response = client
        .get(&url)
        .send()
        .map_err(|error| TaskError::new("字幕下载失败").with_param("detail", error))?;
    if !response.status().is_success() {
        return Err(TaskError::new("字幕下载失败").with_param("status", response.status().as_u16()));
    }
    let payload: Value = response
        .json()
        .map_err(|error| TaskError::new("字幕下载失败").with_param("detail", error))?;
    let body = payload
        .get("body")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    Ok(to_srt(&body))
}

fn fetch_playurl_with_sign(
    page: &mut BiliPage,
    qn: i64,
    headers: &HashMap<String, String>,
    sign: super::bili_danmaku::SignParams<'_>,
    audio_qn: i64,
) -> Result<(Vec<i64>, Vec<String>, i64), TaskError> {
    let (client, cookie) = open_player_client(headers)?;
    if !cookie.is_empty() {
        page.headers.insert("cookie".to_string(), cookie);
    }
    let mut params: std::collections::BTreeMap<String, String> = std::collections::BTreeMap::new();
    params.insert("cid".to_string(), page.cid.to_string());
    params.insert("qn".to_string(), qn.to_string());
    params.insert("fnval".to_string(), ALL_DASH_STREAMS.to_string());
    params.insert("fourk".to_string(), "1".to_string());
    if !page.bvid.is_empty() {
        params.insert("bvid".to_string(), page.bvid.clone());
    }
    let signed = sign(params);
    let api_url = format!(
        "{PLAYURL_API}?{}",
        super::bili_account::params_to_query(&signed)
    );
    let response = client.get(&api_url).send().map_err(|error| {
        TaskError::new("获取 Bilibili 音视频流失败").with_param("detail", error)
    })?;
    let status = response.status();
    if status.as_u16() == 412 {
        return Err(TaskError::new(
            "Bilibili 拦截了取流请求（412 风控）。请稍后再试，登录 Cookie 建议带上 buvid3",
        ));
    }
    if !status.is_success() {
        return Err(
            TaskError::new("获取 Bilibili 音视频流失败").with_param("status", status.as_u16())
        );
    }
    let payload: Value = response.json().map_err(|error| {
        TaskError::new("解析 Bilibili 取流响应失败").with_param("detail", error)
    })?;
    let code = payload.get("code").and_then(Value::as_i64).unwrap_or(0);
    if code != 0 {
        if qn != 80 {
            return fetch_playurl_with_sign(page, 80, headers, sign, audio_qn);
        }
        let message = payload
            .get("message")
            .and_then(Value::as_str)
            .filter(|text| !text.is_empty())
            .unwrap_or("获取 Bilibili 音视频流失败");
        return Err(TaskError::new(message));
    }
    let page_data = payload.get("data").unwrap_or(&Value::Null);
    let dash = page_data.get("dash").unwrap_or(&Value::Null);
    let video_streams = dash
        .get("video")
        .and_then(Value::as_array)
        .map(|items| !items.is_empty())
        .unwrap_or(false);
    if !video_streams && qn != 80 {
        return fetch_playurl_with_sign(page, 80, headers, sign, audio_qn);
    }
    let accept_quality: Vec<i64> = page_data
        .get("accept_quality")
        .and_then(Value::as_array)
        .map(|items| items.iter().map(|value| to_i64(Some(value))).collect())
        .unwrap_or_default();
    let accept_description: Vec<String> = page_data
        .get("accept_description")
        .and_then(Value::as_array)
        .map(|items| {
            items
                .iter()
                .map(|value| value.as_str().unwrap_or("").to_string())
                .collect()
        })
        .unwrap_or_default();
    let alternative_quality = super::bili_config::current_bili_config().alternative_quality;
    parse_dash(
        page,
        dash,
        qn,
        &accept_quality,
        audio_qn,
        &alternative_quality,
    )?;
    if page.subtitles.is_empty() {
        let subtitles =
            query_subtitles(&client, page.cid, page.aid, &page.bvid, sign).unwrap_or_default();
        page.subtitles = subtitles;
    }
    Ok((accept_quality, accept_description, qn))
}

/// 对应上游 `stream.py::fetchPlayurl`：带 WBI 签名取流、DASH 解析和字幕列表回填；
/// 非 80 画质失败或没有视频流时按上游回退到 qn=80。
pub fn fetch_playurl(
    page: &mut BiliPage,
    qn: i64,
    headers: &HashMap<String, String>,
    sign_params: Option<super::bili_danmaku::SignParams<'_>>,
    audio_qn: i64,
) -> Result<(Vec<i64>, Vec<String>, i64), TaskError> {
    let key = if sign_params.is_none() {
        Some(super::bili_account::fetch_wbi_mixin_key()?)
    } else {
        None
    };
    let fallback = |params: std::collections::BTreeMap<String, String>| {
        super::bili_account::sign_wbi_params(&params, key.as_deref().unwrap_or(""))
    };
    let sign: super::bili_danmaku::SignParams<'_> = match sign_params {
        Some(callback) => callback,
        None => &fallback,
    };
    fetch_playurl_with_sign(page, qn, headers, sign, audio_qn)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn page_with_duration(duration: i64) -> BiliPage {
        BiliPage {
            duration,
            subworker_count: 8,
            ..BiliPage::default()
        }
    }

    #[test]
    fn parses_stream_url_keys_and_builds_sizes() {
        assert_eq!(
            to_stream_url(&json!({"base_url": "https://cdn.example/v"})),
            "https://cdn.example/v"
        );
        assert_eq!(
            to_stream_url(&json!({"baseUrl": "https://cdn.example/v"})),
            "https://cdn.example/v"
        );
        assert_eq!(
            to_stream_url(&json!({"backupUrl": ["", "https://backup/v"]})),
            "https://backup/v"
        );
        assert_eq!(build_size(Some(&json!({"bandwidth": 80000})), 10), 100000);
        assert_eq!(build_size(None, 10), 0);
        assert_eq!(build_size(Some(&json!({"bandwidth": 80000})), 0), 0);
        assert_eq!(
            to_subtitle_url("//example.com/a.json"),
            "https://example.com/a.json"
        );
        assert_eq!(
            to_subtitle_url("https://example.com/a.json"),
            "https://example.com/a.json"
        );
    }

    #[test]
    fn parses_dash_without_audio() {
        let mut page = page_with_duration(10);
        parse_dash(
            &mut page,
            &json!({
                "video": [{"id": 80, "codecid": 7, "bandwidth": 8000, "base_url": "https://v"}],
                "audio": null,
            }),
            80,
            &[80],
            30280,
            "max",
        )
        .unwrap();
        assert_eq!(page.video_url, "https://v");
        assert_eq!(page.audio_url, "");
        assert_eq!(page.audio_size, 0);
        assert_eq!(page.video_size, 10000);
    }

    #[test]
    fn parse_dash_uses_chosen_audio_quality_and_dolby_hires_tracks() {
        let mut page = page_with_duration(10);
        parse_dash(
            &mut page,
            &json!({
                "video": [{"id": 80, "codecid": 7, "bandwidth": 8000, "baseUrl": "https://v"}],
                "audio": [
                    {"id": 30216, "bandwidth": 64000, "baseUrl": "https://a64"},
                    {"id": 30280, "bandwidth": 192000, "baseUrl": "https://a192"},
                    {"id": 30232, "bandwidth": 132000, "baseUrl": "https://a132"},
                ],
                "dolby": {"type": 2, "audio": [{"id": 30250, "bandwidth": 448000, "baseUrl": "https://atmos"}]},
                "flac": {"display": true, "audio": {"id": 30251, "bandwidth": 1000000, "baseUrl": "https://flac"}},
            }),
            80,
            &[80],
            30280,
            "max",
        )
        .unwrap();
        assert_eq!(page.audio_url, "https://a192");
        assert_eq!(
            audio_tiers(&page)
                .into_iter()
                .map(|(value, _)| value)
                .collect::<Vec<_>>(),
            vec!["30251", "30250", "30280", "30232", "30216"]
        );
        assert_eq!(current_audio_tier(&page), "30280");
        assert_eq!(current_video_tier(&page), "80-7");
        let tiers = audio_tiers(&page);
        assert_eq!(tiers[0].1, "Hi-Res (1000Kbps)");
        assert_eq!(tiers[1].1, "杜比全景声 (448Kbps)");
        assert_eq!(tiers[2].1, "192K (192Kbps)");

        // 切换到杜比/Hi-Res 只需匹配对应流 URL（对应 task.setAudioQuality 的流选择数据）。
        page.audio_url = "https://atmos".to_string();
        assert_eq!(current_audio_tier(&page), "30250");
        page.audio_url = "https://flac".to_string();
        assert_eq!(current_audio_tier(&page), "30251");
    }

    #[test]
    fn parse_dash_falls_back_to_best_audio_by_bandwidth() {
        let mut page = page_with_duration(10);
        parse_dash(
            &mut page,
            &json!({
                "video": [{"id": 80, "codecid": 7, "bandwidth": 8000, "baseUrl": "https://v"}],
                "audio": [
                    {"id": 30280, "bandwidth": 192000, "baseUrl": "https://a192"},
                    {"id": 30216, "bandwidth": 64000, "baseUrl": "https://a64"},
                ],
                "dolby": {"type": 2, "audio": [{"id": 30250, "bandwidth": 448000, "baseUrl": "https://atmos"}]},
            }),
            80,
            &[80],
            30251,
            "max",
        )
        .unwrap();
        assert_eq!(page.audio_url, "https://atmos");

        // 画质不在 accept_quality 时按替代策略取最高/最低。
        let streams = vec![
            json!({"id": 80, "bandwidth": 8000, "baseUrl": "https://v80"}),
            json!({"id": 64, "bandwidth": 4000, "baseUrl": "https://v64"}),
        ];
        assert_eq!(
            to_i64(
                match_stream(&streams, Some(126), &[80, 64], "max")
                    .unwrap()
                    .get("id")
            ),
            80
        );
        assert_eq!(
            to_i64(
                match_stream(&streams, Some(126), &[80, 64], "min")
                    .unwrap()
                    .get("id")
            ),
            64
        );
    }

    #[test]
    fn video_tiers_format_codec_and_bitrate_labels() {
        let mut page = page_with_duration(0);
        page.video_streams = vec![
            json!({"id": 126, "codecid": 12, "bandwidth": 21400000, "baseUrl": "https://dv"}),
            json!({"id": 80, "codecid": 7, "bandwidth": 450000, "baseUrl": "https://v"}),
        ];
        page.video_url = "https://dv".to_string();
        let tiers = video_tiers(
            &page,
            &[126, 80],
            &["杜比视界".to_string(), "1080P".to_string()],
        );
        assert_eq!(
            tiers[0],
            (
                "126-12".to_string(),
                "杜比视界 (H.265, 21.4Mbps)".to_string()
            )
        );
        assert_eq!(
            tiers[1],
            ("80-7".to_string(), "1080P (H.264, 450Kbps)".to_string())
        );
        assert_eq!(current_video_tier(&page), "126-12");
    }

    #[test]
    fn subtitle_choices_and_srt_formatting() {
        let page = BiliPage {
            subtitles: vec![
                json!({"lan": "zh-CN", "lan_doc": "中文", "isAi": false}),
                json!({"lan": "en", "lan_doc": "English", "isAi": true}),
                json!({"lan": "zh-CN", "lan_doc": "重复", "isAi": false}),
                json!({"lan": "", "lan_doc": "空"}),
            ],
            ..BiliPage::default()
        };
        assert_eq!(
            subtitle_choices(&[page], "（自动）"),
            vec![
                ("zh-CN".to_string(), "中文".to_string()),
                ("en".to_string(), "English（自动）".to_string())
            ]
        );
        assert_eq!(to_srt_time(3661.5), "01:01:01,500");
        assert_eq!(
            to_srt(&[
                json!({"from": 0.0, "to": 1.5, "content": "  第一句  "}),
                json!({"from": 2.0, "to": 3.0, "content": "   "}),
                json!({"from": 4.0, "to": 5.25, "content": "第二句"}),
            ]),
            "1\n00:00:00,000 --> 00:00:01,500\n第一句\n\n2\n00:00:04,000 --> 00:00:05,250\n第二句\n"
        );
    }

    #[test]
    fn segment_base_index_range_end_is_parsed() {
        let streams = vec![json!({
            "baseUrl": "https://v",
            "SegmentBase": {"indexRange": "0-1023"}
        })];
        assert_eq!(parse_segment_base_end_byte(&streams, "https://v"), 1023);
        let snake = vec![json!({
            "base_url": "https://v",
            "segment_base": {"index_range": "0-2047"}
        })];
        assert_eq!(parse_segment_base_end_byte(&snake, "https://v"), 2047);
        assert_eq!(parse_segment_base_end_byte(&snake, "https://other"), 0);
    }

    #[test]
    fn probe_size_reads_content_range_total() {
        use std::thread;

        let server = tiny_http::Server::http("127.0.0.1:0").unwrap();
        let addr = format!("http://{}", server.server_addr().to_ip().unwrap());
        let handle = thread::spawn(move || {
            if let Ok(Some(request)) = server.recv_timeout(Duration::from_secs(5)) {
                let _ = request.respond(
                    tiny_http::Response::from_string("x")
                        .with_status_code(206)
                        .with_header(
                            tiny_http::Header::from_bytes(
                                &b"Content-Range"[..],
                                &b"bytes 0-0/415000000"[..],
                            )
                            .unwrap(),
                        ),
                );
            }
        });
        let size = probe_size(&addr, None);
        assert_eq!(size, 415000000);
        handle.join().unwrap();

        let server = tiny_http::Server::http("127.0.0.1:0").unwrap();
        let addr = format!("http://{}", server.server_addr().to_ip().unwrap());
        let handle = thread::spawn(move || {
            if let Ok(Some(request)) = server.recv_timeout(Duration::from_secs(5)) {
                let _ = request.respond(
                    tiny_http::Response::from_string("x")
                        .with_status_code(200)
                        .with_header(
                            tiny_http::Header::from_bytes(&b"Content-Length"[..], &b"1"[..])
                                .unwrap(),
                        ),
                );
            }
        });
        assert_eq!(probe_size(&addr, None), 0);
        handle.join().unwrap();
    }
}
