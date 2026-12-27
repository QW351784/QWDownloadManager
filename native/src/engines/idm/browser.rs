//! IDM 浏览器接管协议：Chrome/Edge/Firefox 原生消息帧、右键“使用 IDM 下载”、
//! “下载本页全部链接”与站点抓取器（HTML 链接/媒体提取）。

use std::collections::BTreeMap;

use regex::Regex;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use super::config::IdmConfig;
use super::{IdmTaskSpec, IDM_COMPAT_VERSION};

/// 浏览器原生消息单帧上限（Chrome 规定 host→browser 1MB，browser→host 4GB；
/// 这里统一保守限制 8MB，防止异常扩展打爆内存）。
pub const MAX_NATIVE_MESSAGE: usize = 8 * 1024 * 1024;
/// 单次批量最多接收链接数。
pub const MAX_BATCH_LINKS: usize = 2000;

/// 浏览器原生消息帧编码：4 字节本机字节序长度 + UTF-8 JSON。
pub fn encode_native_message(message: &Value) -> Vec<u8> {
    let payload = serde_json::to_vec(message).unwrap_or_else(|_| b"{}".to_vec());
    let mut frame = Vec::with_capacity(payload.len() + 4);
    frame.extend_from_slice(&(payload.len() as u32).to_ne_bytes());
    frame.extend_from_slice(&payload);
    frame
}

/// 解出一帧完整消息，返回 `(json, consumed)`；数据不足时返回 `Ok(None)`。
pub fn decode_native_message(bytes: &[u8]) -> Result<Option<(Value, usize)>, String> {
    if bytes.len() < 4 {
        return Ok(None);
    }
    let length = u32::from_ne_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]) as usize;
    if length == 0 || length > MAX_NATIVE_MESSAGE {
        return Err(format!("原生消息长度非法：{length}"));
    }
    if bytes.len() < 4 + length {
        return Ok(None);
    }
    let payload = &bytes[4..4 + length];
    let value: Value =
        serde_json::from_slice(payload).map_err(|error| format!("原生消息 JSON 错误：{error}"))?;
    Ok(Some((value, 4 + length)))
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BrowserLink {
    #[serde(default)]
    pub url: String,
    #[serde(default)]
    pub filename: String,
    #[serde(default)]
    pub referrer: String,
    #[serde(default)]
    pub cookies: String,
    #[serde(default)]
    pub headers: BTreeMap<String, String>,
    #[serde(default)]
    pub media_type: String,
    #[serde(default)]
    pub size: u64,
    #[serde(default)]
    pub description: String,
}

impl BrowserLink {
    pub fn new(url: impl Into<String>) -> Self {
        Self {
            url: url.into(),
            ..Self::default()
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BrowserRequest {
    #[serde(default)]
    pub action: String,
    #[serde(default)]
    pub url: String,
    #[serde(default)]
    pub filename: String,
    #[serde(default)]
    pub referrer: String,
    #[serde(default)]
    pub cookies: Value,
    #[serde(default)]
    pub headers: BTreeMap<String, String>,
    #[serde(default)]
    pub user_agent: String,
    #[serde(default)]
    pub page_url: String,
    #[serde(default)]
    pub page_title: String,
    #[serde(default)]
    pub links: Vec<BrowserLink>,
    #[serde(default)]
    pub mime_type: String,
    #[serde(default)]
    pub size: u64,
    #[serde(default)]
    pub media_type: String,
    #[serde(default)]
    pub description: String,
    #[serde(default)]
    pub directory: String,
    #[serde(default)]
    pub category: String,
    #[serde(default)]
    pub queue: String,
    #[serde(default)]
    pub referrer_policy: String,
}

impl BrowserRequest {
    pub fn normalized_action(&self) -> String {
        let action = self.action.trim().to_ascii_lowercase();
        match action.as_str() {
            "" | "download" | "downloadurl" | "download_url" | "idm_download" => "download".into(),
            "batch" | "batchdownload" | "downloadall" | "download_all" | "all" => "batch".into(),
            "grab" | "grabpage" | "grab_page" | "sitegrabber" | "sites" => "grabPage".into(),
            "media" | "downloadmedia" | "download_media" | "video" => "media".into(),
            "ping" | "hello" | "version" => "ping".into(),
            "getconfig" | "get_config" | "option" | "options" => "getConfig".into(),
            other => other.to_string(),
        }
    }
}

/// 把浏览器 cookies（字符串或 [{name,value}] / [[name,value]] 数组）转换为 Cookie 头。
pub fn cookie_header_from_value(value: &Value) -> String {
    match value {
        Value::Null => String::new(),
        Value::String(text) => text.trim().to_string(),
        Value::Array(items) => {
            let mut parts = Vec::new();
            for item in items {
                let pair = match item {
                    Value::String(text) => {
                        let text = text.trim();
                        if text.is_empty() {
                            None
                        } else {
                            Some(text.to_string())
                        }
                    }
                    Value::Array(pair) => {
                        if pair.len() >= 2 {
                            let name = pair[0].as_str().unwrap_or("");
                            let val = pair[1]
                                .as_str()
                                .map(str::to_string)
                                .unwrap_or_else(|| pair[1].to_string());
                            if name.is_empty() {
                                None
                            } else {
                                Some(format!("{name}={val}"))
                            }
                        } else {
                            None
                        }
                    }
                    Value::Object(object) => {
                        let name = object.get("name").and_then(Value::as_str).unwrap_or("");
                        let val = object
                            .get("value")
                            .map(|value| {
                                value
                                    .as_str()
                                    .map(str::to_string)
                                    .unwrap_or_else(|| value.to_string())
                            })
                            .unwrap_or_default();
                        if name.is_empty() {
                            None
                        } else {
                            Some(format!("{name}={val}"))
                        }
                    }
                    _ => None,
                };
                if let Some(pair) = pair {
                    if !parts.contains(&pair) {
                        parts.push(pair);
                    }
                }
            }
            parts.join("; ")
        }
        Value::Object(object) => object
            .iter()
            .filter_map(|(name, value)| {
                let value = value
                    .as_str()
                    .map(str::to_string)
                    .unwrap_or_else(|| value.to_string());
                if name.is_empty() {
                    None
                } else {
                    Some(format!("{name}={value}"))
                }
            })
            .collect::<Vec<_>>()
            .join("; "),
        _ => String::new(),
    }
}

pub fn parse_browser_request(raw: &str) -> Result<BrowserRequest, String> {
    let value: Value =
        serde_json::from_str(raw).map_err(|error| format!("JSON 解析失败：{error}"))?;
    browser_request_from_value(&value)
}

pub fn browser_request_from_value(value: &Value) -> Result<BrowserRequest, String> {
    let object = value
        .as_object()
        .ok_or_else(|| "浏览器消息必须是 JSON 对象".to_string())?;
    // 兼容扩展把主体放在 `data`/`payload` 的写法。
    let source = object
        .get("data")
        .and_then(Value::as_object)
        .or_else(|| object.get("payload").and_then(Value::as_object))
        .unwrap_or(object);
    let mut merged = serde_json::Map::new();
    for (key, item) in object {
        if key != "data" && key != "payload" {
            merged.insert(key.clone(), item.clone());
        }
    }
    for (key, item) in source {
        merged.insert(key.clone(), item.clone());
    }
    // 兼容 `links` 直接写成字符串数组，或 `urls` 简写。
    if let Some(links) = merged.get("links").and_then(Value::as_array) {
        let normalized: Vec<Value> = links
            .iter()
            .filter_map(|item| match item {
                Value::String(url) => Some(json!({"url": url})),
                Value::Object(_) => Some(item.clone()),
                _ => None,
            })
            .collect();
        merged.insert("links".into(), Value::Array(normalized));
    } else if let Some(links) = merged.get("urls").and_then(Value::as_array) {
        let normalized: Vec<Value> = links
            .iter()
            .filter_map(|item| match item {
                Value::String(url) => Some(json!({"url": url})),
                Value::Object(_) => Some(item.clone()),
                _ => None,
            })
            .collect();
        merged.insert("links".into(), Value::Array(normalized));
    }
    let mut request: BrowserRequest = serde_json::from_value(Value::Object(merged))
        .map_err(|error| format!("浏览器消息字段错误：{error}"))?;
    // 兼容 `cookie`（单数）字段名。
    if request.cookies.is_null() {
        if let Some(cookie) = object.get("cookie").or_else(|| source.get("cookie")) {
            request.cookies = cookie.clone();
        }
    }
    if request.links.is_empty() {
        if let Some(links) = object.get("urls").or_else(|| source.get("urls")) {
            if let Some(array) = links.as_array() {
                request.links = array
                    .iter()
                    .filter_map(|item| match item {
                        Value::String(url) => Some(BrowserLink::new(url.clone())),
                        Value::Object(obj) => {
                            serde_json::from_value(Value::Object(obj.clone())).ok()
                        }
                        _ => None,
                    })
                    .collect();
            }
        }
    }
    request.action = request.normalized_action();
    Ok(request)
}

/// IDM 支持的下载协议；拒绝 javascript:/data:/file:/blob: 等非下载协议。
pub fn is_supported_download_url(url: &str) -> bool {
    let trimmed = url.trim();
    let lower = trimmed.to_ascii_lowercase();
    lower.starts_with("http://")
        || lower.starts_with("https://")
        || lower.starts_with("ftp://")
        || lower.starts_with("ftps://")
        || lower.starts_with("magnet:?")
        || lower.starts_with("ed2k://")
}

fn filename_extension(name: &str) -> String {
    std::path::Path::new(name)
        .extension()
        .map(|ext| ext.to_string_lossy().to_lowercase())
        .unwrap_or_default()
}

fn filename_from_url(url: &str) -> String {
    let Ok(parsed) = url::Url::parse(url) else {
        return String::new();
    };
    let last = parsed
        .path_segments()
        .and_then(|mut segs| segs.next_back())
        .unwrap_or("");
    let decoded = percent_encoding::percent_decode_str(last)
        .decode_utf8_lossy()
        .to_string();
    decoded.trim().trim_matches('"').to_string()
}

fn is_html_like(url: &str, mime: &str) -> bool {
    let mime = mime.to_ascii_lowercase();
    if mime.starts_with("text/html") || mime.starts_with("application/xhtml") {
        return true;
    }
    let path = url
        .split(['?', '#'])
        .next()
        .unwrap_or(url)
        .to_ascii_lowercase();
    let ext = filename_extension(&path);
    matches!(
        ext.as_str(),
        "html" | "htm" | "xhtml" | "shtml" | "php" | "asp" | "aspx" | "jsp"
    )
}

/// 下载请求截获判定：协议合法、分类开关开启，页面内容按 `browserSkipHtml` 过滤。
pub fn should_capture(request: &BrowserRequest, config: &IdmConfig) -> bool {
    if !config.enabled || !config.browser_integration {
        return false;
    }
    let url = request.url.trim();
    if !is_supported_download_url(url) {
        return false;
    }
    let ext = if request.filename.is_empty() {
        filename_extension(&filename_from_url(url))
    } else {
        filename_extension(&request.filename)
    };
    if !config.browser_capture_enabled(&ext) {
        return false;
    }
    if config.browser_skip_html && is_html_like(url, &request.mime_type) {
        return false;
    }
    true
}

pub fn browser_request_to_spec(request: &BrowserRequest) -> IdmTaskSpec {
    let filename = if request.filename.trim().is_empty() {
        filename_from_url(&request.url)
    } else {
        request.filename.trim().to_string()
    };
    let cookies = cookie_header_from_value(&request.cookies);
    let mut headers = request.headers.clone();
    if !request.user_agent.trim().is_empty()
        && !headers
            .keys()
            .any(|key| key.eq_ignore_ascii_case("user-agent"))
    {
        headers.insert("User-Agent".into(), request.user_agent.trim().to_string());
    }
    IdmTaskSpec {
        url: request.url.trim().to_string(),
        filename,
        directory: request.directory.clone(),
        category: request.category.clone(),
        queue: request.queue.clone(),
        referrer: request.referrer.clone(),
        cookies,
        headers,
        username: String::new(),
        password: String::new(),
        description: if request.description.is_empty() {
            request.page_title.clone()
        } else {
            request.description.clone()
        },
        size: request.size,
        source: "browser".into(),
    }
}

fn html_attr(tag: &str, name: &str) -> Option<String> {
    let pattern = format!(
        r#"(?is)\b{}\s*=\s*(?:"([^"]*)"|'([^']*)'|([^\s>]+))"#,
        regex::escape(name)
    );
    let re = Regex::new(&pattern).ok()?;
    let caps = re.captures(tag)?;
    let value = caps
        .get(1)
        .or_else(|| caps.get(2))
        .or_else(|| caps.get(3))
        .map(|m| m.as_str().to_string())?;
    Some(decode_html_attr(&value))
}

fn decode_html_attr(text: &str) -> String {
    text.replace("&amp;", "&")
        .replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&quot;", "\"")
        .replace("&#39;", "'")
        .trim()
        .to_string()
}

fn strip_tags(html: &str) -> String {
    let re = Regex::new(r"(?s)<[^>]*>").unwrap();
    decode_html_attr(&re.replace_all(html, " "))
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
}

fn resolve_link(base: Option<&url::Url>, href: &str) -> Option<String> {
    let href = href.trim();
    if href.is_empty()
        || href.starts_with('#')
        || href.to_ascii_lowercase().starts_with("javascript:")
        || href.to_ascii_lowercase().starts_with("mailto:")
        || href.to_ascii_lowercase().starts_with("data:")
        || href.to_ascii_lowercase().starts_with("blob:")
    {
        return None;
    }
    if href.starts_with("http://")
        || href.starts_with("https://")
        || href.starts_with("ftp://")
        || href.starts_with("ftps://")
        || href.starts_with("magnet:?")
    {
        return Some(href.to_string());
    }
    base.and_then(|base| base.join(href).ok())
        .map(|url| url.to_string())
}

/// 网页标题（`<title>`）。
pub fn extract_page_title(html: &str) -> String {
    let re = Regex::new(r"(?is)<title[^>]*>(.*?)</title>").unwrap();
    re.captures(html)
        .and_then(|caps| caps.get(1))
        .map(|m| strip_tags(m.as_str()))
        .unwrap_or_default()
}

/// 站点抓取器：从 HTML 提取 `<a href>`、`<area href>`、`<iframe src>`、`<link href>`、
/// 图片/视频/音频/源码资源，以及 CSS `url(...)`、meta refresh，返回去重后的绝对链接。
pub fn extract_page_links(html: &str, page_url: &str, config: &IdmConfig) -> Vec<BrowserLink> {
    if !config.enabled || !config.browser_integration || !config.browser_site_grabber {
        return Vec::new();
    }
    let base = url::Url::parse(page_url).ok();
    let mut base_url = base.clone();
    // <base href="...">
    if let Ok(base_re) =
        Regex::new(r#"(?is)<base\b[^>]*\bhref\s*=\s*(?:"([^"]*)"|'([^']*)'|([^\s>]+))"#)
    {
        if let Some(caps) = base_re.captures(html) {
            let href = caps
                .get(1)
                .or_else(|| caps.get(2))
                .or_else(|| caps.get(3))
                .map(|m| decode_html_attr(m.as_str()))
                .unwrap_or_default();
            if let Some(base) = &base {
                if let Ok(joined) = base.join(&href) {
                    base_url = Some(joined);
                }
            }
        }
    }
    let base_ref = base_url.as_ref();
    let mut result = Vec::new();
    let mut seen = std::collections::HashSet::new();

    let mut push =
        |href: Option<String>, filename: String, media_type: &str, description: String| {
            let Some(url) = href else { return };
            let url = url.split('#').next().unwrap_or(&url).to_string();
            if !seen.insert(url.clone()) {
                return;
            }
            let name = if filename.trim().is_empty() {
                filename_from_url(&url)
            } else {
                filename.trim().to_string()
            };
            let ext = filename_extension(&name);
            if config.browser_skip_html && is_html_like(&url, "") && media_type != "page" {
                // 站点抓取仍保留页面链（由 UI 决定是否隐藏），仅在明确是 HTML 资源时标记。
            }
            if !config.browser_capture_enabled(&ext) && !ext.is_empty() {
                return;
            }
            result.push(BrowserLink {
                url,
                filename: name,
                media_type: media_type.to_string(),
                description,
                ..BrowserLink::default()
            });
        };

    if let Ok(anchor_re) = Regex::new(r"(?is)<a\b([^>]*)>(.*?)</a>") {
        for caps in anchor_re.captures_iter(html) {
            let tag = caps.get(1).map(|m| m.as_str()).unwrap_or("");
            let href = html_attr(tag, "href").and_then(|href| resolve_link(base_ref, &href));
            let download_name = html_attr(tag, "download").unwrap_or_default();
            let text = strip_tags(caps.get(2).map(|m| m.as_str()).unwrap_or(""));
            let name = if !download_name.is_empty() && !download_name.contains('/') {
                download_name
            } else {
                String::new()
            };
            push(href, name, "page", text);
        }
    }
    if let Ok(area_re) = Regex::new(r"(?is)<area\b([^>]*)>") {
        for caps in area_re.captures_iter(html) {
            let tag = caps.get(1).map(|m| m.as_str()).unwrap_or("");
            let href = html_attr(tag, "href").and_then(|href| resolve_link(base_ref, &href));
            push(
                href,
                html_attr(tag, "download").unwrap_or_default(),
                "page",
                String::new(),
            );
        }
    }
    if let Ok(media_re) = Regex::new(r"(?is)<(img|source|video|audio|embed|iframe)\b([^>]*)>") {
        for caps in media_re.captures_iter(html) {
            let tag_name = caps
                .get(1)
                .map(|m| m.as_str().to_ascii_lowercase())
                .unwrap_or_default();
            let tag = caps.get(2).map(|m| m.as_str()).unwrap_or("");
            let media_kind = match tag_name.as_str() {
                "img" => "image",
                "video" | "source" | "embed" => "video",
                "audio" => "audio",
                "iframe" => "frame",
                _ => "resource",
            };
            for attr in [
                "src",
                "data-src",
                "data-original",
                "data-lazy-src",
                "poster",
            ] {
                if let Some(value) = html_attr(tag, attr) {
                    let href = resolve_link(base_ref, &value);
                    push(href, String::new(), media_kind, String::new());
                }
            }
            if let Some(srcset) = html_attr(tag, "srcset") {
                for part in srcset.split(',') {
                    let candidate = part.trim().split_whitespace().next().unwrap_or("");
                    if !candidate.is_empty() {
                        let href = resolve_link(base_ref, candidate);
                        push(href, String::new(), media_kind, String::new());
                    }
                }
            }
        }
    }
    if let Ok(link_re) = Regex::new(r"(?is)<link\b([^>]*)>") {
        for caps in link_re.captures_iter(html) {
            let tag = caps.get(1).map(|m| m.as_str()).unwrap_or("");
            if let Some(value) = html_attr(tag, "href") {
                let href = resolve_link(base_ref, &value);
                let rel = html_attr(tag, "rel").unwrap_or_default();
                push(href, String::new(), "resource", rel);
            }
        }
    }
    if let Ok(meta_re) = Regex::new(
        r#"(?is)<meta\b[^>]*http-equiv\s*=\s*["']?refresh["']?[^>]*content\s*=\s*["']([^"']*)["']"#,
    ) {
        for caps in meta_re.captures_iter(html) {
            let content = caps.get(1).map(|m| m.as_str()).unwrap_or("");
            if let Some((_, target)) = content.split_once('=') {
                let href = resolve_link(base_ref, target.trim().trim_matches(['"', '\'']));
                push(href, String::new(), "page", "meta refresh".into());
            }
        }
    }
    if let Ok(css_re) = Regex::new(r#"(?is)url\(\s*['"]?([^'")]+)['"]?\s*\)"#) {
        for caps in css_re.captures_iter(html) {
            let value = caps
                .get(1)
                .map(|m| m.as_str().trim().to_string())
                .unwrap_or_default();
            let href = resolve_link(base_ref, &value);
            push(href, String::new(), "resource", "css".into());
        }
    }
    result
}

/// 页面媒体抓取：仅保留 video/audio/图片资源。
pub fn extract_page_media(html: &str, page_url: &str, config: &IdmConfig) -> Vec<BrowserLink> {
    extract_page_links(html, page_url, config)
        .into_iter()
        .filter(|link| matches!(link.media_type.as_str(), "video" | "audio" | "image"))
        .collect()
}

/// 把页面链接按分类过滤（站点抓取器的“隐藏网页”开关）。
pub fn filter_page_links(links: Vec<BrowserLink>, hide_pages: bool) -> Vec<BrowserLink> {
    if !hide_pages {
        return links;
    }
    links
        .into_iter()
        .filter(|link| {
            let ext = filename_extension(&link.filename);
            !matches!(
                ext.as_str(),
                "html" | "htm" | "xhtml" | "shtml" | "php" | "asp" | "aspx" | "jsp"
            )
        })
        .collect()
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum BrowserOutcome {
    Pong(Value),
    Config(Value),
    Tasks(Vec<IdmTaskSpec>),
    PageLinks {
        title: String,
        links: Vec<BrowserLink>,
        media_only: bool,
    },
    NeedPageFetch {
        url: String,
        media_only: bool,
    },
    Ignored {
        reason: String,
    },
}

/// 处理一条浏览器请求；`grabPage`/`media` 需要页面 HTML 时返回 `NeedPageFetch`，
/// 调用方抓取 HTML 后再调用 `complete_page_request`（便于在测试中注入 HTML）。
pub fn handle_browser_request(
    request: &BrowserRequest,
    config: &IdmConfig,
    default_dir: &str,
) -> BrowserOutcome {
    match request.normalized_action().as_str() {
        "ping" => BrowserOutcome::Pong(json!({
            "ok": true,
            "pong": true,
            "version": IDM_COMPAT_VERSION,
            "nativeHost": config.native_host_name,
            "capabilities": ["download", "batchDownload", "grabPage", "media", "clipboard", "ef2", "config"],
        })),
        "getConfig" => BrowserOutcome::Config(json!({
            "enabled": config.enabled,
            "browserIntegration": config.browser_integration,
            "capture": {
                "archives": config.browser_capture_archives,
                "documents": config.browser_capture_documents,
                "music": config.browser_capture_music,
                "programs": config.browser_capture_programs,
                "video": config.browser_capture_video,
            },
            "skipHtml": config.browser_skip_html,
            "silentAdd": config.browser_silent_add,
            "siteGrabber": config.browser_site_grabber,
            "userAgent": config.user_agent,
            "maxConnections": config.max_connections,
            "defaultFolder": if config.default_folder.is_empty() { default_dir.to_string() } else { config.default_folder.clone() },
            "nativeHostName": config.native_host_name,
        })),
        "download" => {
            if !should_capture(request, config) {
                return BrowserOutcome::Ignored {
                    reason: "页面/文件类型被接管规则过滤".into(),
                };
            }
            let mut spec = browser_request_to_spec(request);
            if spec.directory.is_empty() {
                spec.directory = default_dir.to_string();
            }
            if config.unique_filename {
                spec.filename = unique_suggested_name(&spec.filename, &spec.directory);
            }
            BrowserOutcome::Tasks(vec![spec])
        }
        "batch" => {
            if !config.browser_integration {
                return BrowserOutcome::Ignored {
                    reason: "浏览器接管已关闭".into(),
                };
            }
            let base_referrer = if request.referrer.is_empty() {
                &request.page_url
            } else {
                &request.referrer
            };
            let cookies = cookie_header_from_value(&request.cookies);
            let mut tasks = Vec::new();
            let mut seen = std::collections::HashSet::new();
            for link in request.links.iter().take(MAX_BATCH_LINKS) {
                let url = link.url.trim();
                if !is_supported_download_url(url) || !seen.insert(url.to_string()) {
                    continue;
                }
                let mut item = BrowserRequest {
                    action: "download".into(),
                    url: url.to_string(),
                    filename: link.filename.clone(),
                    referrer: if link.referrer.is_empty() {
                        base_referrer.clone()
                    } else {
                        link.referrer.clone()
                    },
                    cookies: if link.cookies.is_empty() {
                        if cookies.is_empty() {
                            Value::Null
                        } else {
                            Value::String(cookies.clone())
                        }
                    } else {
                        Value::String(link.cookies.clone())
                    },
                    headers: {
                        let mut merged = request.headers.clone();
                        merged.extend(link.headers.clone());
                        merged
                    },
                    user_agent: request.user_agent.clone(),
                    mime_type: link.media_type.clone(),
                    description: link.description.clone(),
                    directory: if request.directory.is_empty() {
                        default_dir.to_string()
                    } else {
                        request.directory.clone()
                    },
                    category: request.category.clone(),
                    queue: request.queue.clone(),
                    ..BrowserRequest::default()
                };
                item.action = "download".into();
                if !should_capture(&item, config) {
                    continue;
                }
                let spec = browser_request_to_spec(&item);
                tasks.push(spec);
            }
            if tasks.is_empty() {
                BrowserOutcome::Ignored {
                    reason: "批量列表中没有可接管链接".into(),
                }
            } else {
                BrowserOutcome::Tasks(tasks)
            }
        }
        "grabPage" => {
            if !config.browser_integration || !config.browser_site_grabber {
                return BrowserOutcome::Ignored {
                    reason: "站点抓取器已关闭".into(),
                };
            }
            let url = if request.page_url.is_empty() {
                request.url.clone()
            } else {
                request.page_url.clone()
            };
            if url::Url::parse(&url).is_err() {
                return BrowserOutcome::Ignored {
                    reason: "页面地址无效".into(),
                };
            }
            BrowserOutcome::NeedPageFetch {
                url,
                media_only: false,
            }
        }
        "media" => {
            if !config.browser_integration {
                return BrowserOutcome::Ignored {
                    reason: "浏览器接管已关闭".into(),
                };
            }
            if !request.url.is_empty() && config.enabled {
                // 直接传入媒体地址（右键“下载视频”）。
                if should_capture(request, config) {
                    let mut spec = browser_request_to_spec(request);
                    if spec.directory.is_empty() {
                        spec.directory = default_dir.to_string();
                    }
                    return BrowserOutcome::Tasks(vec![spec]);
                }
            }
            let url = if request.page_url.is_empty() {
                request.url.clone()
            } else {
                request.page_url.clone()
            };
            if url::Url::parse(&url).is_err() {
                return BrowserOutcome::Ignored {
                    reason: "页面地址无效".into(),
                };
            }
            BrowserOutcome::NeedPageFetch {
                url,
                media_only: true,
            }
        }
        other => BrowserOutcome::Ignored {
            reason: format!("未知浏览器动作：{other}"),
        },
    }
}

/// 页面抓取完成后构造结果（由调用方抓取 HTML，或测试注入）。
pub fn complete_page_request(
    request: &BrowserRequest,
    config: &IdmConfig,
    html: &str,
    media_only: bool,
) -> BrowserOutcome {
    let page_url = if request.page_url.is_empty() {
        &request.url
    } else {
        &request.page_url
    };
    let mut links = if media_only {
        extract_page_media(html, page_url, config)
    } else {
        extract_page_links(html, page_url, config)
    };
    if config.browser_skip_html && !media_only {
        if let Ok(mut parsed) = url::Url::parse(page_url) {
            let _ = parsed;
            links.retain(|link| {
                let ext = filename_extension(&link.filename);
                !matches!(ext.as_str(), "html" | "htm" | "xhtml" | "shtml")
            });
        }
    }
    let title = if request.page_title.trim().is_empty() {
        extract_page_title(html)
    } else {
        request.page_title.trim().to_string()
    };
    if links.is_empty() {
        return BrowserOutcome::Ignored {
            reason: "页面中没有匹配的链接".into(),
        };
    }
    BrowserOutcome::PageLinks {
        title,
        links,
        media_only,
    }
}

fn unique_suggested_name(name: &str, dir: &str) -> String {
    if name.trim().is_empty() {
        return String::new();
    }
    let path = std::path::Path::new(dir).join(name);
    if !path.exists() {
        return name.to_string();
    }
    let path_obj = std::path::Path::new(name);
    let stem = path_obj
        .file_stem()
        .map(|s| s.to_string_lossy().to_string())
        .unwrap_or_else(|| name.to_string());
    let ext = path_obj
        .extension()
        .map(|s| format!(".{}", s.to_string_lossy()))
        .unwrap_or_default();
    for index in 1..10_000 {
        let candidate = format!("{stem} ({index}){ext}");
        if !std::path::Path::new(dir).join(&candidate).exists() {
            return candidate;
        }
    }
    name.to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn native_message_roundtrip_and_incomplete() {
        let value = json!({"action":"ping","data":{"x":1}});
        let frame = encode_native_message(&value);
        assert_eq!(decode_native_message(&frame[..2]).unwrap(), None);
        assert_eq!(decode_native_message(&frame[..6]).unwrap(), None);
        let (decoded, used) = decode_native_message(&frame).unwrap().unwrap();
        assert_eq!(decoded["action"], "ping");
        assert_eq!(used, frame.len());
        let mut bad = frame.clone();
        bad[0..4].copy_from_slice(&(MAX_NATIVE_MESSAGE as u32 + 1).to_ne_bytes());
        assert!(decode_native_message(&bad).is_err());
    }

    #[test]
    fn parses_request_variants_and_cookie_formats() {
        let request = parse_browser_request(
            r#"{"action":"downloadAll","pageUrl":"https://example.com/a","cookies":[{"name":"SID","value":"1"},{"name":"lang","value":"zh"}],"links":["https://example.com/a.zip",{"url":"https://example.com/b.mp4","filename":"b.mp4"}],"headers":{"X-A":"1"}}"#,
        )
        .unwrap();
        assert_eq!(request.normalized_action(), "batch");
        assert_eq!(request.links.len(), 2);
        assert_eq!(cookie_header_from_value(&request.cookies), "SID=1; lang=zh");
        assert_eq!(
            cookie_header_from_value(&json!([["a", "b"], ["c", "d"]])),
            "a=b; c=d"
        );
        assert_eq!(cookie_header_from_value(&json!({"a":"1"})), "a=1");
    }

    #[test]
    fn download_request_builds_spec_and_filters_capture_types() {
        let config = IdmConfig::default();
        let request = parse_browser_request(
            r#"{"action":"download","url":"https://example.com/video.mp4?a=1","filename":"clip.mp4","referrer":"https://example.com/","cookie":"SID=x","userAgent":"UA/1","headers":{"Range":"bytes=0-"}}"#,
        )
        .unwrap();
        assert!(should_capture(&request, &config));
        let mut disabled = config.clone();
        disabled.browser_capture_video = false;
        assert!(!should_capture(&request, &disabled));
        let spec = browser_request_to_spec(&request);
        assert_eq!(spec.filename, "clip.mp4");
        assert_eq!(spec.referrer, "https://example.com/");
        assert_eq!(spec.cookies, "SID=x");
        assert_eq!(
            spec.headers.get("User-Agent").map(String::as_str),
            Some("UA/1")
        );
        let html = parse_browser_request(
            r#"{"action":"download","url":"https://example.com/page.html","mimeType":"text/html"}"#,
        )
        .unwrap();
        let mut skip = IdmConfig::default();
        skip.browser_skip_html = true;
        assert!(!should_capture(&html, &skip));
        let js =
            parse_browser_request(r#"{"action":"download","url":"javascript:alert(1)"}"#).unwrap();
        assert!(!should_capture(&js, &config));
    }

    #[test]
    fn extracts_page_links_media_and_resolves_relative_urls() {
        let config = IdmConfig::default();
        let html = r##"<html><head><title>  Demo &amp; Test </title><base href="https://example.com/dir/"><link rel="stylesheet" href="style.css"></head>
        <body><a href="a.zip">A</a><a href="/b.mp4" download="movie.mp4">B</a><a href="javascript:void(0)">x</a>
        <img src="img/pic.png" data-src="lazy.jpg"><video src="v.mp4" poster="cover.jpg"><source srcset="low.webm 1x, high.webm 2x"></video>
        <a href="#top">top</a><a href="https://example.com/a.zip">dup</a>
        <div style="background:url('bg.png')"></div><meta http-equiv="refresh" content="3; url=next.html"></body></html>"##;
        let links = extract_page_links(html, "https://example.com/page.html", &config);
        let urls: Vec<&str> = links.iter().map(|item| item.url.as_str()).collect();
        assert!(urls.contains(&"https://example.com/dir/a.zip"));
        assert!(urls.contains(&"https://example.com/b.mp4"));
        assert!(urls.contains(&"https://example.com/dir/img/pic.png"));
        assert!(urls.contains(&"https://example.com/dir/v.mp4"));
        assert!(urls.contains(&"https://example.com/dir/low.webm"));
        assert!(urls.contains(&"https://example.com/dir/high.webm"));
        assert!(urls.contains(&"https://example.com/dir/style.css"));
        assert!(urls.contains(&"https://example.com/dir/next.html"));
        assert!(!urls.iter().any(|url| url.contains("javascript")));
        assert_eq!(extract_page_title(html), "Demo & Test");
        let media = extract_page_media(html, "https://example.com/page.html", &config);
        assert!(media
            .iter()
            .all(|link| matches!(link.media_type.as_str(), "video" | "audio" | "image")));
        assert!(media.iter().any(|link| link.url.ends_with("high.webm")));
    }

    #[test]
    fn outcomes_for_ping_config_batch_and_grab_page() {
        let config = IdmConfig::default();
        let ping = handle_browser_request(
            &parse_browser_request(r#"{"action":"ping"}"#).unwrap(),
            &config,
            "/downloads",
        );
        assert!(matches!(ping, BrowserOutcome::Pong(value) if value["pong"] == true));
        let config_out = handle_browser_request(
            &parse_browser_request(r#"{"action":"getConfig"}"#).unwrap(),
            &config,
            "/downloads",
        );
        assert!(
            matches!(config_out, BrowserOutcome::Config(value) if value["nativeHostName"] == "com.qwdownloadmanager.idm")
        );
        let batch = handle_browser_request(
            &parse_browser_request(r#"{"action":"batch","pageUrl":"https://a.test/p","links":["https://a.test/1.zip","https://a.test/1.zip","https://a.test/x.html","https://a.test/2.mp4"]}"#).unwrap(),
            &config,
            "/downloads",
        );
        match batch {
            BrowserOutcome::Tasks(tasks) => {
                // 默认 browserSkipHtml=true，x.html 被过滤；重复链接去重后剩 2 条。
                assert_eq!(tasks.len(), 2);
                assert_eq!(tasks[0].referrer, "https://a.test/p");
                assert_eq!(tasks[0].directory, "/downloads");
                assert!(tasks.iter().all(|task| !task.url.ends_with(".html")));
            }
            other => panic!("unexpected {other:?}"),
        }
        let page = handle_browser_request(
            &parse_browser_request(r#"{"action":"grabPage","pageUrl":"https://a.test/page"}"#)
                .unwrap(),
            &config,
            "/downloads",
        );
        assert!(matches!(
            page,
            BrowserOutcome::NeedPageFetch {
                media_only: false,
                ..
            }
        ));
        let done = complete_page_request(
            &parse_browser_request(r#"{"action":"grabPage","pageUrl":"https://a.test/page"}"#)
                .unwrap(),
            &config,
            r#"<title>P</title><a href="x.zip">x</a><a href="y.html">y</a>"#,
            false,
        );
        match done {
            BrowserOutcome::PageLinks { title, links, .. } => {
                assert_eq!(title, "P");
                // 默认 browserSkipHtml=true，y.html 被过滤。
                assert_eq!(links.len(), 1);
                assert!(links[0].url.ends_with("x.zip"));
            }
            other => panic!("unexpected {other:?}"),
        }
    }
}
