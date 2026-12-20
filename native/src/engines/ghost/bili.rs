//! 逐行移植自 Ghost Downloader 3 `features/bili_pack/{parse.py,pack.py}` 的纯逻辑部分：
//! `BiliUrl`/`BiliPage`、本地化/节日/收藏夹/合集链接解析、分P选择、收藏夹与合集分页构建、
//! `BilibiliParser` 的匹配/被动匹配，以及短链重定向后的查询参数归一化。
//!
//! 上游：https://github.com/XiaoYouChR/Ghost-Downloader-3 （GPL-3.0）
//! 与本体一致按 AGPL-3.0-or-later 兼容方式移植，保留上游版权。

use std::collections::{HashMap, HashSet};
use std::time::Duration;

use serde_json::Value;
use url::Url;

use super::configure_ghost_client;
use super::task::{TaskError, TaskOptions};

pub const BILI_QUERY_KEYS: &[&str] = &["bvid", "fid", "ctype", "sid", "p"];
pub const SHORT_LINK_HOSTS: &[&str] = &["b23.tv", "bili2233.cn"];

/// 对应上游 `parse.py::BiliUrl`。
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct BiliUrl {
    pub video_id: String,
    pub mid: i64,
    pub season_id: i64,
    pub favorite_id: i64,
    pub selected_pages: Option<Vec<i64>>,
}

/// 对应上游 `task.py::BiliPage` 的文件字段子集（`TaskFile` 的 index/relativePath 保留为 `index`）。
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct BiliPage {
    pub index: usize,
    pub relative_path: String,
    pub cid: i64,
    pub aid: i64,
    pub page_part: String,
    pub page_number: i64,
    pub bvid: String,
    pub episode_title: String,
    pub section_title: String,
    pub cover_url: String,
    pub width: i64,
    pub height: i64,
    pub rotate: i64,
    pub duration: i64,
    pub size: i64,
    pub selected: bool,
    pub downloaded_bytes: i64,
    pub completed: bool,
    pub headers: HashMap<String, String>,
    pub video_url: String,
    pub audio_url: String,
    pub video_size: i64,
    pub audio_size: i64,
    pub start_time: i64,
    pub end_time: i64,
    pub subworker_count: i64,
    pub subtitles: Vec<Value>,
    pub video_streams: Vec<Value>,
    pub audio_streams: Vec<Value>,
}

fn invalid_link() -> TaskError {
    TaskError::new("不是有效的 Bilibili 视频链接")
}

/// 对应 Python `urlparse(url).hostname or ""` 的小写主机名。
pub fn url_host(url: &str) -> String {
    Url::parse(url)
        .ok()
        .and_then(|parsed| parsed.host_str().map(|host| host.to_ascii_lowercase()))
        .unwrap_or_default()
}

pub fn url_path(url: &str) -> String {
    Url::parse(url)
        .map(|parsed| parsed.path().to_string())
        .unwrap_or_default()
}

pub fn url_query(url: &str) -> String {
    Url::parse(url)
        .map(|parsed| parsed.query().unwrap_or("").to_string())
        .unwrap_or_default()
}

/// 对应 Python `urllib.parse.parse_qs(query)`：忽略空值，同名键取第一个。
pub fn parse_qs_first(query: &str, key: &str) -> String {
    for (name, value) in url::form_urlencoded::parse(query.as_bytes()) {
        if name == key && !value.is_empty() {
            return value.into_owned();
        }
    }
    String::new()
}

pub fn is_short_host(host: &str) -> bool {
    SHORT_LINK_HOSTS
        .iter()
        .any(|short| *short == host || host.ends_with(&format!(".{short}")))
}

/// 对应上游 `parse.py::matchShortUrl`。
pub fn match_short_url(url: &str) -> bool {
    is_short_host(&url_host(url))
}

/// 对应 Python `str(value or "")`（仅处理 JSON 字符串/数字/布尔）。
fn text_of(value: Option<&Value>) -> String {
    match value {
        Some(Value::String(text)) => text.clone(),
        Some(Value::Number(number)) => number.to_string(),
        Some(Value::Bool(flag)) => {
            if *flag {
                "True".to_string()
            } else {
                "False".to_string()
            }
        }
        _ => String::new(),
    }
}

/// 对应 Python `int(value or 0)`；无法转换时按 0 处理。
pub fn to_i64(value: Option<&Value>) -> i64 {
    match value {
        Some(Value::Number(number)) => number
            .as_i64()
            .or_else(|| number.as_f64().map(|v| v.trunc() as i64))
            .unwrap_or(0),
        Some(Value::String(text)) => text.trim().parse::<i64>().unwrap_or(0),
        Some(Value::Bool(flag)) => i64::from(*flag),
        _ => 0,
    }
}

fn truthy(value: Option<&Value>) -> bool {
    match value {
        None | Some(Value::Null) => false,
        Some(Value::Bool(flag)) => *flag,
        Some(Value::Number(number)) => number.as_f64().map(|v| v != 0.0).unwrap_or(false),
        Some(Value::String(text)) => !text.is_empty(),
        Some(Value::Array(items)) => !items.is_empty(),
        Some(Value::Object(map)) => !map.is_empty(),
    }
}

fn string_field(object: &Value, key: &str) -> String {
    text_of(object.get(key))
}

fn is_digits(text: &str) -> bool {
    !text.is_empty() && text.bytes().all(|byte| byte.is_ascii_digit())
}

fn is_bv_or_av(text: &str) -> bool {
    if let Some(rest) = text.strip_prefix("BV") {
        !rest.is_empty() && rest.bytes().all(|byte| byte.is_ascii_alphanumeric())
    } else if let Some(rest) = text.strip_prefix("av") {
        is_digits(rest)
    } else {
        false
    }
}

/// 从 `/video/` 后面的片段读取 `BV[a-zA-Z0-9]+` 或 `av\d+` 前缀。
fn take_video_id(rest: &str) -> Option<String> {
    if let Some(body) = rest.strip_prefix("BV") {
        let count = body
            .bytes()
            .take_while(|byte| byte.is_ascii_alphanumeric())
            .count();
        if count > 0 {
            return Some(format!("BV{}", &body[..count]));
        }
        return None;
    }
    if let Some(body) = rest.strip_prefix("av") {
        let count = body
            .bytes()
            .take_while(|byte| byte.is_ascii_digit())
            .count();
        if count > 0 {
            return Some(format!("av{}", &body[..count]));
        }
    }
    None
}

/// 对应正则 `(?:/[^/]+)?/video/(BV[a-zA-Z0-9]+|av\d+)` 的括号捕获。
fn match_video_path(path: &str) -> Option<String> {
    if let Some(rest) = path.strip_prefix("/video/") {
        return take_video_id(rest);
    }
    let rest = path.strip_prefix('/')?;
    let mut parts = rest.splitn(2, '/');
    let _first = parts.next()?;
    let tail = parts.next()?;
    let tail = tail.strip_prefix("video/")?;
    take_video_id(tail)
}

fn take_digits(rest: &str) -> Option<(i64, &str)> {
    let count = rest
        .bytes()
        .take_while(|byte| byte.is_ascii_digit())
        .count();
    if count == 0 {
        return None;
    }
    let value = rest[..count].parse::<i64>().ok()?;
    Some((value, &rest[count..]))
}

/// 对应上游 `parse.py::parsePageSpec`。
pub fn parse_page_spec(query: &str) -> Result<Option<Vec<i64>>, TaskError> {
    let page_param = parse_qs_first(query, "p");
    let page_param = page_param.trim();
    if page_param.is_empty() {
        return Ok(None);
    }
    let mut selected = Vec::new();
    for part in page_param.split(',') {
        let part = part.trim();
        if let Some((left, right)) = part.split_once('-') {
            let mut start = left.trim().parse::<i64>().map_err(|_| invalid_link())?;
            let mut end = right.trim().parse::<i64>().map_err(|_| invalid_link())?;
            if start > end {
                std::mem::swap(&mut start, &mut end);
            }
            selected.extend(start..=end);
        } else {
            selected.push(part.parse::<i64>().map_err(|_| invalid_link())?);
        }
    }
    Ok(Some(selected))
}

/// 对应上游 `parse.py::parseBiliUrl`。
pub fn parse_bili_url(url: &str) -> Result<BiliUrl, TaskError> {
    let parsed = Url::parse(url).map_err(|_| invalid_link())?;
    let path = parsed.path();
    let query = parsed.query().unwrap_or("");

    if let Some(video_id) = match_video_path(path) {
        return Ok(BiliUrl {
            video_id,
            selected_pages: parse_page_spec(query)?,
            ..BiliUrl::default()
        });
    }

    if let Some(rest) = path.strip_prefix("/festival/") {
        if rest
            .split('/')
            .next()
            .map(|part| !part.is_empty())
            .unwrap_or(false)
        {
            let bvid = parse_qs_first(query, "bvid");
            if is_bv_or_av(&bvid) {
                return Ok(BiliUrl {
                    video_id: bvid,
                    selected_pages: parse_page_spec(query)?,
                    ..BiliUrl::default()
                });
            }
        }
    }

    if let Some(rest) = path.strip_prefix('/') {
        if let Some((mid, tail)) = take_digits(rest) {
            if let Some(rest) = tail.strip_prefix("/lists/") {
                if let Some((season_id, _)) = take_digits(rest) {
                    return Ok(BiliUrl {
                        mid,
                        season_id,
                        ..BiliUrl::default()
                    });
                }
            }
        }
    }
    if let Some(rest) = path.strip_prefix('/') {
        if let Some((mid, tail)) = take_digits(rest) {
            if tail.starts_with("/favlist") {
                let fid = parse_qs_first(query, "fid");
                if is_digits(&fid) {
                    let fid_value = fid.parse::<i64>().unwrap_or(0);
                    if parse_qs_first(query, "ctype") == "21" {
                        return Ok(BiliUrl {
                            mid,
                            season_id: fid_value,
                            ..BiliUrl::default()
                        });
                    }
                    return Ok(BiliUrl {
                        favorite_id: fid_value,
                        ..BiliUrl::default()
                    });
                }
            }
        }
    }

    for prefix in ["/list/ml", "/medialist/detail/ml"] {
        if let Some(rest) = path.strip_prefix(prefix) {
            if let Some((favorite_id, _)) = take_digits(rest) {
                return Ok(BiliUrl {
                    favorite_id,
                    ..BiliUrl::default()
                });
            }
        }
    }

    if let Some(rest) = path.strip_prefix('/') {
        if let Some((mid, tail)) = take_digits(rest) {
            if tail.starts_with("/channel/collectiondetail") {
                let sid = parse_qs_first(query, "sid");
                if is_digits(&sid) {
                    return Ok(BiliUrl {
                        mid,
                        season_id: sid.parse::<i64>().unwrap_or(0),
                        ..BiliUrl::default()
                    });
                }
            }
        }
    }

    Err(invalid_link())
}

/// 对应上游 `parse.py::toHttps`。
pub fn to_https(url: &str) -> String {
    let url = url.trim();
    if let Some(rest) = url.strip_prefix("http://") {
        format!("https://{rest}")
    } else {
        url.to_string()
    }
}

/// 对应上游 `parse.py::matchFavoriteVideo`。
pub fn match_favorite_video(media: &Value) -> bool {
    let media_type = to_i64(media.get("type"));
    let attr = to_i64(media.get("attr"));
    media_type == 2 && (attr & 1) == 0
}

fn episode_cover(episode: &Value) -> String {
    let arc = episode.get("arc");
    let candidates = [
        arc.and_then(|value| value.get("pic")),
        episode.get("cover"),
        episode.get("pic"),
    ];
    for candidate in candidates {
        if truthy(candidate) {
            return to_https(&text_of(candidate));
        }
    }
    String::new()
}

#[allow(clippy::too_many_arguments)]
pub fn build_page(
    index: usize,
    raw: &Value,
    bvid: &str,
    aid: i64,
    episode_title: &str,
    section_title: &str,
    cover_url: &str,
) -> Result<BiliPage, TaskError> {
    let cid = raw
        .get("cid")
        .and_then(|value| match value {
            Value::Number(number) => number
                .as_i64()
                .or_else(|| number.as_f64().map(|v| v.trunc() as i64)),
            Value::String(text) => text.trim().parse::<i64>().ok(),
            _ => None,
        })
        .ok_or_else(|| TaskError::new("Bilibili 视频分P缺少 cid"))?;
    let page_number = match to_i64(raw.get("page")) {
        0 => index as i64 + 1,
        value => value,
    };
    let dimension = raw.get("dimension");
    let dim_value = |key: &str| -> i64 {
        dimension
            .and_then(|value| value.get(key))
            .map(|value| to_i64(Some(value)))
            .unwrap_or(0)
    };
    let duration = raw
        .get("duration")
        .map(|value| to_i64(Some(value)))
        .unwrap_or(0);
    Ok(BiliPage {
        index,
        relative_path: String::new(),
        cid,
        aid,
        page_part: string_field(raw, "part").trim().to_string(),
        page_number,
        bvid: bvid.to_string(),
        episode_title: episode_title.to_string(),
        section_title: section_title.to_string(),
        cover_url: cover_url.to_string(),
        width: dim_value("width"),
        height: dim_value("height"),
        rotate: dim_value("rotate"),
        duration,
        selected: true,
        subworker_count: 8,
        ..BiliPage::default()
    })
}

/// 对应上游 `parse.py::setVideoSelection`。
pub fn set_video_selection(pages: &mut [BiliPage], selected_pages: Option<&[i64]>) {
    let selected: HashSet<i64> = match selected_pages {
        None => pages.iter().map(|page| page.page_number).collect(),
        Some(values) => values.iter().copied().collect(),
    };
    for page in pages.iter_mut() {
        page.selected = selected.contains(&page.page_number);
    }
}

/// 对应上游 `parse.py::setSeasonSelection`。
pub fn set_season_selection(pages: &mut [BiliPage], bili_url: &BiliUrl, current_bvid: &str) {
    if bili_url.season_id != 0 {
        for page in pages.iter_mut() {
            page.selected = true;
        }
        return;
    }
    let wanted: Option<HashSet<i64>> = bili_url
        .selected_pages
        .as_ref()
        .map(|values| values.iter().copied().collect());
    for page in pages.iter_mut() {
        if page.bvid != current_bvid {
            page.selected = false;
        } else {
            page.selected = match &wanted {
                None => true,
                Some(values) => values.contains(&page.page_number),
            };
        }
    }
}

/// 对应上游 `parse.py::buildSeasonPages`。
pub fn build_season_pages(season: &Value) -> Result<Vec<BiliPage>, TaskError> {
    let sections: &[Value] = season
        .get("sections")
        .and_then(Value::as_array)
        .filter(|items| !items.is_empty())
        .map(Vec::as_slice)
        .unwrap_or(&[]);
    let many_sections = sections.len() > 1;
    let mut pages = Vec::new();
    for section in sections {
        let section_title = if many_sections {
            string_field(section, "title").trim().to_string()
        } else {
            String::new()
        };
        let episodes = section
            .get("episodes")
            .and_then(Value::as_array)
            .map(Vec::as_slice)
            .unwrap_or(&[]);
        for episode in episodes {
            let bvid = string_field(episode, "bvid");
            let aid = episode
                .get("aid")
                .map(|value| to_i64(Some(value)))
                .unwrap_or(0);
            let episode_title = string_field(episode, "title").trim().to_string();
            let mut raw_pages: Vec<Value> = episode
                .get("pages")
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default();
            if raw_pages.is_empty() && truthy(episode.get("page")) {
                if let Some(page) = episode.get("page") {
                    raw_pages = vec![page.clone()];
                }
            }
            let cover_url = episode_cover(episode);
            for raw in &raw_pages {
                pages.push(build_page(
                    pages.len(),
                    raw,
                    &bvid,
                    aid,
                    &episode_title,
                    &section_title,
                    &cover_url,
                )?);
            }
        }
    }
    Ok(pages)
}

/// 对应上游 `parse.py::buildPages`。
pub fn build_pages(
    view_data: &Value,
    bili_url: &BiliUrl,
) -> Result<(Vec<BiliPage>, String, String), TaskError> {
    let season = view_data
        .get("ugc_season")
        .filter(|value| truthy(Some(value)));
    if let Some(season) = season {
        let season_title = string_field(season, "title").trim().to_string();
        let title = if season_title.is_empty() {
            "bilibili_video".to_string()
        } else {
            season_title
        };
        let cover = if truthy(season.get("cover")) {
            text_of(season.get("cover"))
        } else {
            text_of(view_data.get("pic"))
        };
        let cover_url = to_https(&cover);
        let mut pages = build_season_pages(season)?;
        let view_bvid = if truthy(view_data.get("bvid")) {
            text_of(view_data.get("bvid"))
        } else {
            bili_url.video_id.clone()
        };
        set_season_selection(&mut pages, bili_url, &view_bvid);
        Ok((pages, title, cover_url))
    } else {
        let title_text = string_field(view_data, "title").trim().to_string();
        let title = if title_text.is_empty() {
            "bilibili_video".to_string()
        } else {
            title_text
        };
        let cover_url = to_https(&text_of(view_data.get("pic")));
        let bvid = if truthy(view_data.get("bvid")) {
            text_of(view_data.get("bvid"))
        } else {
            bili_url.video_id.clone()
        };
        let aid = view_data
            .get("aid")
            .map(|value| to_i64(Some(value)))
            .unwrap_or(0);
        let raw_pages = view_data
            .get("pages")
            .and_then(Value::as_array)
            .map(Vec::as_slice)
            .unwrap_or(&[]);
        let mut pages = Vec::with_capacity(raw_pages.len());
        for (index, raw) in raw_pages.iter().enumerate() {
            pages.push(build_page(index, raw, &bvid, aid, "", "", "")?);
        }
        set_video_selection(&mut pages, bili_url.selected_pages.as_deref());
        Ok((pages, title, cover_url))
    }
}

/// 对应上游 `parse.py::buildFavoritePages`。
pub fn build_favorite_pages(
    medias: &[Value],
    page_lists: &HashMap<String, Vec<Value>>,
) -> Result<Vec<BiliPage>, TaskError> {
    let mut pages = Vec::new();
    for media in medias {
        if !match_favorite_video(media) {
            continue;
        }
        let bvid = text_of(media.get("bvid"));
        let aid = media
            .get("id")
            .map(|value| to_i64(Some(value)))
            .unwrap_or(0);
        let title = string_field(media, "title").trim().to_string();
        let raw_pages: Vec<Value> = match page_lists.get(&bvid) {
            Some(list) if !list.is_empty() => list.clone(),
            _ => {
                let first_cid = media
                    .get("ugc")
                    .and_then(|ugc| ugc.get("first_cid"))
                    .cloned()
                    .unwrap_or(Value::Null);
                vec![serde_json::json!({
                    "cid": first_cid,
                    "page": 1,
                    "part": title,
                    "duration": media.get("duration").cloned().unwrap_or(Value::Null),
                })]
            }
        };
        let cover_url = to_https(&text_of(media.get("cover")));
        for raw in &raw_pages {
            pages.push(build_page(
                pages.len(),
                raw,
                &bvid,
                aid,
                &title,
                "",
                &cover_url,
            )?);
        }
    }
    Ok(pages)
}

/// 对应上游 `pack.py::BilibiliParser`（priority = 50）的匹配逻辑。
#[derive(Clone, Copy, Debug, Default)]
pub struct BilibiliParser;

impl BilibiliParser {
    pub const PRIORITY: i32 = 50;

    pub fn new() -> Self {
        Self
    }

    /// 对应 `BilibiliParser.match`：`api.` 主机提供流清单等数据，不交给 B 站解析器。
    pub fn match_url(&self, url: &str) -> bool {
        let host = url_host(url);
        if host.starts_with("api.") {
            return false;
        }
        host == "bilibili.com" || host.ends_with(".bilibili.com") || match_short_url(url)
    }

    pub fn match_options(&self, options: &TaskOptions) -> bool {
        self.match_url(&options.url)
    }

    /// 对应上游 `BilibiliParser.parse`（账号状态每次解析新建，WBI 密钥按需拉取）。
    pub fn parse_options(
        &self,
        options: &TaskOptions,
    ) -> Result<super::bili_task::BilibiliTask, TaskError> {
        let mut account = super::bili_account::BilibiliAccount::new();
        super::bili_pack::parse_bili_task(
            &options.url,
            &options.headers,
            options.output_folder.clone(),
            i64::from(options.subworker_count),
            &mut account,
        )
    }

    /// 对应 `BilibiliParser.matchPassive`。
    pub fn match_passive(&self, url: &str) -> bool {
        if !self.match_url(url) {
            return false;
        }
        if match_short_url(url) {
            return !url_path(url).trim_matches('/').is_empty();
        }
        match parse_bili_url(url) {
            Ok(parsed) => {
                !parsed.video_id.is_empty() || parsed.season_id != 0 || parsed.favorite_id != 0
            }
            Err(_) => false,
        }
    }
}

fn host_of_parsed(parsed: &Url) -> String {
    parsed
        .host_str()
        .map(|host| host.to_ascii_lowercase())
        .unwrap_or_default()
}

/// 对应上游 `pack.py::fetchRedirectUrl` 中单步 `Location` 归一化：
/// 跨站（且不是短链）时只保留 `BILI_QUERY_KEYS` 中的查询参数并去掉片段。
pub fn normalize_redirect_url(current: &str, location: &str) -> Result<String, TaskError> {
    let current_url = Url::parse(current).map_err(|_| invalid_link())?;
    let mut next_url = current_url.join(location).map_err(|_| invalid_link())?;
    if host_of_parsed(&next_url) != host_of_parsed(&current_url)
        && !match_short_url(next_url.as_str())
    {
        let pairs: Vec<(String, String)> = next_url
            .query_pairs()
            .filter(|(key, _)| BILI_QUERY_KEYS.contains(&key.as_ref()))
            .map(|(key, value)| (key.into_owned(), value.into_owned()))
            .collect();
        next_url.set_query(None);
        next_url.set_fragment(None);
        if !pairs.is_empty() {
            next_url.query_pairs_mut().extend_pairs(pairs);
        }
        return Ok(next_url.to_string());
    }
    Ok(next_url.to_string())
}

/// 对应上游 `pack.py::fetchRedirectUrl`：最多跟随 5 跳重定向，跨站归一时只保留 B 站查询键。
pub fn fetch_redirect_url(url: &str) -> Result<String, TaskError> {
    let client = configure_ghost_client(reqwest::blocking::Client::builder())
        .connect_timeout(Duration::from_secs(15))
        .timeout(Duration::from_secs(30))
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .map_err(|error| TaskError::new("Bilibili 重定向请求失败").with_param("detail", error))?;
    let mut current = url.to_string();
    for _ in 0..5 {
        let response = client.get(&current).send().map_err(|error| {
            TaskError::new("Bilibili 重定向请求失败").with_param("detail", error)
        })?;
        let location = response
            .headers()
            .get("location")
            .and_then(|value| value.to_str().ok())
            .unwrap_or("")
            .to_string();
        drop(response);
        if location.is_empty() {
            return Err(invalid_link());
        }
        let current_parsed = Url::parse(&current).map_err(|_| invalid_link())?;
        let next = current_parsed.join(&location).map_err(|_| invalid_link())?;
        if host_of_parsed(&next) != host_of_parsed(&current_parsed)
            && !match_short_url(next.as_str())
        {
            return normalize_redirect_url(&current, &location);
        }
        current = next.to_string();
    }
    Err(invalid_link())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    const FAVORITE_SAMPLE: &str = include_str!("../../../tests/fixtures/bilibili_favorite.json");

    #[test]
    fn parses_video_and_page_list_links() {
        let bili_url = parse_bili_url("https://www.bilibili.com/video/BV1eugW6DEYT/").unwrap();
        assert_eq!(bili_url.video_id, "BV1eugW6DEYT");
        assert_eq!(bili_url.season_id, 0);
        assert_eq!(bili_url.selected_pages, None);

        let bili_url =
            parse_bili_url("https://www.bilibili.com/video/BV1eugW6DEYT/?p=1,3,5-7").unwrap();
        assert_eq!(bili_url.video_id, "BV1eugW6DEYT");
        assert_eq!(bili_url.selected_pages, Some(vec![1, 3, 5, 6, 7]));

        let bili_url = parse_bili_url("https://www.bilibili.com/video/av12345").unwrap();
        assert_eq!(bili_url.video_id, "av12345");
    }

    #[test]
    fn parses_localized_and_festival_links() {
        let bili_url =
            parse_bili_url("https://www.bilibili.com/zh-Hans/video/BV1HFWy6sEd6?p=1").unwrap();
        assert_eq!(bili_url.video_id, "BV1HFWy6sEd6");
        assert_eq!(bili_url.selected_pages, Some(vec![1]));
        for url in [
            "https://www.bilibili.com/zh-Hant/video/BV1HFWy6sEd6/",
            "https://www.bilibili.com/en/video/BV1HFWy6sEd6",
            "https://www.bilibili.com/s/video/BV1HFWy6sEd6",
        ] {
            let parsed = parse_bili_url(url).unwrap();
            assert_eq!(parsed.video_id, "BV1HFWy6sEd6");
            assert_eq!(parsed.selected_pages, None);
        }

        let festival = parse_bili_url(
            "https://www.bilibili.com/festival/27kaoyanshangan?bvid=BV1MRsH6GERU&spm_id_from=333.337.search-card.all.click&p=1",
        )
        .unwrap();
        assert_eq!(festival.video_id, "BV1MRsH6GERU");
        assert_eq!(festival.selected_pages, Some(vec![1]));
        assert!(parse_bili_url("https://www.bilibili.com/festival/27kaoyanshangan").is_err());
    }

    #[test]
    fn parses_favorite_season_and_collection_links() {
        assert_eq!(
            parse_bili_url("https://space.bilibili.com/437313511/favlist?fid=478029911")
                .unwrap()
                .favorite_id,
            478029911
        );
        assert_eq!(
            parse_bili_url("https://www.bilibili.com/list/ml478029911")
                .unwrap()
                .favorite_id,
            478029911
        );
        assert_eq!(
            parse_bili_url("https://www.bilibili.com/medialist/detail/ml478029911")
                .unwrap()
                .favorite_id,
            478029911
        );
        let collected =
            parse_bili_url("https://space.bilibili.com/437313511/favlist?fid=1094155&ctype=21")
                .unwrap();
        assert_eq!((collected.favorite_id, collected.season_id), (0, 1094155));

        let list =
            parse_bili_url("https://space.bilibili.com/1992978115/lists/4831253?type=season")
                .unwrap();
        assert_eq!(list.mid, 1992978115);
        assert_eq!(list.season_id, 4831253);
        assert_eq!(list.video_id, "");
        assert_eq!(list.selected_pages, None);

        let collection = parse_bili_url(
            "https://space.bilibili.com/1992978115/channel/collectiondetail?sid=4831253",
        )
        .unwrap();
        assert_eq!(collection.mid, 1992978115);
        assert_eq!(collection.season_id, 4831253);

        assert!(parse_bili_url("https://live.bilibili.com/123").is_err());
    }

    #[test]
    fn builds_favorite_pages_skips_invalid_and_expands_pages() {
        let sample: Value = serde_json::from_str(FAVORITE_SAMPLE).unwrap();
        let medias = sample["medias"].as_array().unwrap();
        let mut page_lists = HashMap::new();
        for (key, value) in sample["pageLists"].as_object().unwrap() {
            page_lists.insert(key.clone(), value.as_array().cloned().unwrap_or_default());
        }
        let pages = build_favorite_pages(medias, &page_lists).unwrap();
        let mut expected = vec!["BV1p3ivB8EZA".to_string(), "BV1PW4y1G7WG".to_string()];
        expected.extend(vec!["BV1sx411N7ms".to_string(); 14]);
        assert_eq!(
            pages
                .iter()
                .map(|page| page.bvid.clone())
                .collect::<Vec<_>>(),
            expected
        );
        assert_eq!(pages[0].cid, 35163146510);
        assert_eq!(pages[0].aid, medias[0]["id"].as_i64().unwrap());
        assert_eq!(
            pages[0].episode_title,
            "【中配】为什么Rust教程总喜欢自我吹嘘？ Tsoding - Tsoding Highlights"
        );
        assert_eq!(
            pages[2..5]
                .iter()
                .map(|page| page.page_part.clone())
                .collect::<Vec<_>>(),
            vec!["至少还有你", "好久不见", "隐形的翅膀"]
        );
        assert!(pages.iter().all(|page| page.selected));
    }

    fn build_raw_page(cid: i64, page: i64, part: &str, duration: i64) -> Value {
        json!({"cid": cid, "page": page, "part": part, "duration": duration})
    }

    fn build_episode(bvid: &str, title: &str, pages: &[Value]) -> Value {
        json!({
            "bvid": bvid,
            "title": title,
            "cid": pages[0]["cid"],
            "page": pages[0],
            "pages": pages,
            "arc": {"pic": format!("http://i0.hdslb.com/bfs/{bvid}.jpg")},
        })
    }

    fn build_season_view(current_bvid: &str, extra_section: bool) -> Value {
        let mut sections = vec![json!({
            "title": "正片",
            "episodes": [
                build_episode("BV1aaa", "第一集", &[build_raw_page(11, 1, "p1", 10)]),
                build_episode("BV2bbb", "第二集", &[build_raw_page(21, 1, "上", 10), build_raw_page(22, 2, "下", 10)]),
                build_episode("BV3ccc", "第三集", &[build_raw_page(31, 1, "p1", 10)]),
            ],
        })];
        if extra_section {
            sections.push(json!({
                "title": "花絮",
                "episodes": [
                    build_episode("BV4ddd", "花絮1", &[build_raw_page(41, 1, "p1", 10)]),
                ],
            }));
        }
        let current = sections
            .iter()
            .flat_map(|section| section["episodes"].as_array().unwrap())
            .find(|episode| episode["bvid"] == current_bvid)
            .unwrap()
            .clone();
        json!({
            "title": current["title"],
            "pic": "http://i0.hdslb.com/bfs/video.jpg",
            "bvid": current_bvid,
            "pages": current["pages"],
            "ugc_season": {
                "id": 9,
                "title": "原神",
                "cover": "http://i0.hdslb.com/bfs/season.jpg",
                "sections": sections,
            },
        })
    }

    #[test]
    fn builds_video_pages_and_selection() {
        let view_data = json!({
            "aid": 80433022,
            "title": "三P稿件",
            "pic": "http://i0.hdslb.com/bfs/cover.jpg",
            "bvid": "BV1xxx",
            "pages": [
                {"cid": 11, "page": 1, "part": "开场", "duration": 10, "dimension": {"width": 1920, "height": 1080, "rotate": 0}},
                {"cid": 12, "page": 2, "part": "正片", "duration": 10, "dimension": {"width": 1920, "height": 1080, "rotate": 1}},
                {"cid": 13, "page": 3, "part": "彩蛋", "duration": 10},
            ],
        });
        let (pages, title, cover_url) = build_pages(
            &view_data,
            &BiliUrl {
                video_id: "BV1xxx".to_string(),
                ..BiliUrl::default()
            },
        )
        .unwrap();
        assert_eq!(title, "三P稿件");
        assert_eq!(cover_url, "https://i0.hdslb.com/bfs/cover.jpg");
        assert_eq!(
            pages
                .iter()
                .map(|page| page.page_number)
                .collect::<Vec<_>>(),
            vec![1, 2, 3]
        );
        assert_eq!(
            pages.iter().map(|page| page.cid).collect::<Vec<_>>(),
            vec![11, 12, 13]
        );
        assert!(pages.iter().all(|page| page.aid == 80433022));
        assert_eq!(
            (pages[0].width, pages[0].height, pages[0].rotate),
            (1920, 1080, 0)
        );
        assert_eq!(
            (pages[1].width, pages[1].height, pages[1].rotate),
            (1920, 1080, 1)
        );
        assert_eq!(
            (pages[2].width, pages[2].height, pages[2].rotate),
            (0, 0, 0)
        );
        assert_eq!(
            pages
                .iter()
                .map(|page| page.page_part.clone())
                .collect::<Vec<_>>(),
            vec!["开场", "正片", "彩蛋"]
        );
        assert_eq!(
            pages.iter().map(|page| page.index).collect::<Vec<_>>(),
            vec![0, 1, 2]
        );
        assert!(pages.iter().all(|page| page.selected));
        assert!(pages.iter().all(|page| page.bvid == "BV1xxx"));
        assert!(pages.iter().all(|page| page.episode_title.is_empty()));

        let (pages, _, _) = build_pages(
            &view_data,
            &BiliUrl {
                video_id: "BV1xxx".to_string(),
                selected_pages: Some(vec![2]),
                ..BiliUrl::default()
            },
        )
        .unwrap();
        assert_eq!(
            pages.iter().map(|page| page.selected).collect::<Vec<_>>(),
            vec![false, true, false]
        );
    }

    #[test]
    fn builds_season_pages_and_selection() {
        let view_data = build_season_view("BV2bbb", false);
        let (pages, title, cover_url) = build_pages(
            &view_data,
            &BiliUrl {
                video_id: "BV2bbb".to_string(),
                ..BiliUrl::default()
            },
        )
        .unwrap();
        assert_eq!(title, "原神");
        assert_eq!(cover_url, "https://i0.hdslb.com/bfs/season.jpg");
        assert_eq!(
            pages
                .iter()
                .map(|page| page.bvid.clone())
                .collect::<Vec<_>>(),
            vec!["BV1aaa", "BV2bbb", "BV2bbb", "BV3ccc"]
        );
        assert_eq!(
            pages
                .iter()
                .map(|page| page.page_number)
                .collect::<Vec<_>>(),
            vec![1, 1, 2, 1]
        );
        assert_eq!(
            pages.iter().map(|page| page.index).collect::<Vec<_>>(),
            vec![0, 1, 2, 3]
        );
        assert_eq!(
            pages
                .iter()
                .map(|page| page.episode_title.clone())
                .collect::<Vec<_>>(),
            vec!["第一集", "第二集", "第二集", "第三集"]
        );
        assert_eq!(
            pages.iter().map(|page| page.selected).collect::<Vec<_>>(),
            vec![false, true, true, false]
        );
        assert!(pages.iter().all(|page| page.section_title.is_empty()));
        assert_eq!(pages[0].cover_url, "https://i0.hdslb.com/bfs/BV1aaa.jpg");
        assert_eq!(pages[1].cover_url, pages[2].cover_url);
        assert_eq!(pages[1].cover_url, "https://i0.hdslb.com/bfs/BV2bbb.jpg");

        let (pages, _, _) = build_pages(
            &view_data,
            &BiliUrl {
                video_id: "BV2bbb".to_string(),
                selected_pages: Some(vec![2]),
                ..BiliUrl::default()
            },
        )
        .unwrap();
        assert_eq!(
            pages.iter().map(|page| page.selected).collect::<Vec<_>>(),
            vec![false, false, true, false]
        );

        let (pages, _, _) = build_pages(
            &view_data,
            &BiliUrl {
                mid: 1,
                season_id: 9,
                ..BiliUrl::default()
            },
        )
        .unwrap();
        assert_eq!(pages.len(), 4);
        assert!(pages.iter().all(|page| page.selected));

        let extra = build_season_view("BV1aaa", true);
        let (pages, _, _) = build_pages(
            &extra,
            &BiliUrl {
                video_id: "BV1aaa".to_string(),
                ..BiliUrl::default()
            },
        )
        .unwrap();
        assert_eq!(
            pages
                .iter()
                .map(|page| page.section_title.clone())
                .collect::<Vec<_>>(),
            vec!["正片", "正片", "正片", "正片", "花絮"]
        );
    }

    #[test]
    fn parser_matches_hosts_short_links_and_passive_forms() {
        let parser = BilibiliParser::new();
        assert!(parser.match_url("https://www.bilibili.com/video/BV1eugW6DEYT/"));
        assert!(!parser
            .match_url("https://api.live.bilibili.com/xlive/play-gateway/master/url?cid=719260"));
        assert!(parser.match_url("https://b23.tv/eRp4567"));
        assert!(parser.match_url("https://bili2233.cn/MrsyO7B"));
        assert!(parser.match_url("https://b23.tv/"));
        assert!(parser.match_passive("https://b23.tv/eRp4567"));
        assert!(parser.match_passive("https://bili2233.cn/MrsyO7B"));
        assert!(!parser.match_passive("https://b23.tv/"));
        assert!(!parser.match_passive("https://bili2233.cn/"));
        assert!(parser.match_passive("https://www.bilibili.com/zh-Hans/video/BV1HFWy6sEd6?p=1"));
        assert!(parser.match_passive(
            "https://www.bilibili.com/festival/27kaoyanshangan?bvid=BV1MRsH6GERU&p=1"
        ));
        assert!(!parser.match_passive("https://www.bilibili.com/festival/27kaoyanshangan"));
    }

    #[test]
    fn redirect_normalization_keeps_bili_query_and_strips_tracking() {
        assert_eq!(
            normalize_redirect_url(
                "http://127.0.0.1:1/?code=video",
                "https://www.bilibili.com/zh-Hans/video/BV1HFWy6sEd6?buvid=1&p=1&share_source=COPY#reply"
            )
            .unwrap(),
            "https://www.bilibili.com/zh-Hans/video/BV1HFWy6sEd6?p=1"
        );
        assert_eq!(
            parse_bili_url("https://www.bilibili.com/zh-Hans/video/BV1HFWy6sEd6?p=1").unwrap(),
            BiliUrl {
                video_id: "BV1HFWy6sEd6".to_string(),
                selected_pages: Some(vec![1]),
                ..BiliUrl::default()
            }
        );
        assert_eq!(
            normalize_redirect_url(
                "http://127.0.0.1:1/?code=festival",
                "https://www.bilibili.com/festival/27kaoyanshangan?bvid=BV1MRsH6GERU&buvid=1&p=2#reply"
            )
            .unwrap(),
            "https://www.bilibili.com/festival/27kaoyanshangan?bvid=BV1MRsH6GERU&p=2"
        );
        assert_eq!(
            normalize_redirect_url(
                "http://127.0.0.1:1/?code=fav",
                "https://space.bilibili.com/437313511/favlist?fid=1094155&ctype=21&share_source=COPY"
            )
            .unwrap(),
            "https://space.bilibili.com/437313511/favlist?fid=1094155&ctype=21"
        );
    }
}
