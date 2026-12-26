//! 逐行移植自 JDownloader 2 `src/jd/controlling/linkcrawler/LinkCrawlerDeepInspector.java`
//! 的 `looksLikeDownloadableContent`、`looksLikeMpegURL`、`looksLikeDashURL`、`isTextContent`、
//! `isOtherTextContent`、`isPlainTextContent`、`isHtmlContent` 纯判定部分。
//! 上游 Copyright (C) 2009 JD-Team support@jdownloader.org（GPL-3.0，按 AGPL-3.0-or-later 兼容移植）。
//! 未移植：`deepInspect` 抽象方法与 Swing/GUI 部分；验证插件链由调用方通过回调注入
//! （上游顺序：当前活动插件 `DownloadConnectionVerifier` → `PluginFinder._assignHost(host)` 实例）。

use std::collections::HashSet;

/// `URLConnectionAdapter` 在 `looksLikeDownloadableContent` 中使用的只读快照。
#[derive(Clone, Copy, Debug)]
pub struct DeepInspectConnectionInfo<'a> {
    pub response_code: i32,
    /// `urlConnection.getCompleteContentLength()`（未知时上游为 -1）。
    pub complete_content_length: i64,
    pub content_type: Option<&'a str>,
    /// `urlConnection.getHeaderField("Content-Length")` 原始值是否存在且非空。
    pub content_length_header: Option<&'a str>,
    pub accept_ranges: Option<&'a str>,
    pub etag: Option<&'a str>,
    /// `urlConnection.getURL().getPath()`（不含 query）。
    pub url_path: &'a str,
    /// 响应带 `Content-Disposition` 时为 `Some(完整头值)`（对应 `isContentDisposition()==true`）。
    pub content_disposition: Option<&'a str>,
    /// 对应 `urlConnection.getRange() != null`（仅 206 分支使用）。
    pub has_range: bool,
}

/// 对应 `LinkCrawlerDeepInspector.looksLikeMpegURL`。
pub fn looks_like_mpeg_url(content_type: Option<&str>) -> bool {
    content_type.is_some_and(|content_type| {
        !content_type.is_empty()
            && (content_type.eq_ignore_ascii_case("application/vnd.apple.mpegurl")
                || content_type.eq_ignore_ascii_case("application/x-mpegurl"))
    })
}

/// 对应 `LinkCrawlerDeepInspector.looksLikeDashURL`。
pub fn looks_like_dash_url(content_type: Option<&str>) -> bool {
    content_type
        .is_some_and(|content_type| content_type.eq_ignore_ascii_case("application/dash+xml"))
}

/// 对应 `LinkCrawlerDeepInspector.isHtmlContent`。
pub fn is_html_content(content_type: Option<&str>) -> bool {
    content_type.is_some_and(|content_type| {
        !content_type.is_empty()
            && (content_type.to_ascii_lowercase().contains("text/html")
                || content_type
                    .to_ascii_lowercase()
                    .contains("application/xhtml+xml"))
    })
}

/// 对应 `LinkCrawlerDeepInspector.isPlainTextContent`。
pub fn is_plain_text_content(content_type: Option<&str>) -> bool {
    content_type.is_some_and(|content_type| {
        !content_type.is_empty()
            && (content_type.to_ascii_lowercase().contains("text/plain")
                || content_type.to_ascii_lowercase().contains("plain/text"))
    })
}

/// 对应 `LinkCrawlerDeepInspector.isOtherTextContent`：
/// HTML 先返回 false；否则 `application/(?!vnd)[^ ;]*(json|xml).*` 或 `text/xml.*`。
pub fn is_other_text_content(content_type: Option<&str>) -> bool {
    if is_html_content(content_type) {
        return false;
    }
    let Some(content_type) = content_type else {
        return false;
    };
    if content_type.is_empty() {
        return false;
    }
    let lower = content_type.to_ascii_lowercase();
    if lower.starts_with("text/xml") {
        return true;
    }
    if let Some(rest) = lower.strip_prefix("application/") {
        if !rest.starts_with("vnd") {
            let segment = rest.split([' ', ';']).next().unwrap_or(rest);
            if segment.contains("json") || segment.contains("xml") {
                return true;
            }
        }
    }
    false
}

/// 对应 `LinkCrawlerDeepInspector.isTextContent`。
pub fn is_text_content(content_type: Option<&str>) -> bool {
    is_other_text_content(content_type)
        || is_plain_text_content(content_type)
        || is_html_content(content_type)
}

/// 对应 `new Regex(urlConnection.getURL().getPath(), ".*?/([^/]+)$").getMatch(0)`：
/// 返回最后一个 `/` 后的非空路径段；没有斜杠或末尾为 `/` 时返回 None。
pub fn last_path_segment(url_path: &str) -> Option<&str> {
    let (_, last) = url_path.rsplit_once('/')?;
    (!last.is_empty()).then_some(last)
}

fn is_inline_disposition_header(header: &str) -> bool {
    // `contentDispositionHeader.matches("(?i)^\\s*inline\\s*;?.*")`
    header
        .trim_start()
        .get(..6)
        .is_some_and(|prefix| prefix.eq_ignore_ascii_case("inline"))
}

fn has_strong_etag(etag: &str) -> bool {
    !etag.is_empty() && !etag.trim_start().to_ascii_lowercase().starts_with("w/")
}

/// 对应 `LinkCrawlerDeepInspector.looksLikeDownloadableContent(URLConnectionAdapter)`：
/// 纯判定部分；`verifier` 对应 looksLike=true 后的插件验证链（输入去重集合，返回
/// `Some(true/false)` 覆盖或 `None` 保留 looksLike）。未提供 verifier 等价无插件表态。
pub fn looks_like_downloadable_content(
    connection: &DeepInspectConnectionInfo<'_>,
    mut verifier: Option<&mut dyn FnMut(&mut HashSet<String>) -> Option<bool>>,
) -> bool {
    let mut verified: Option<bool> = None;
    let mut looks_like = false;
    if connection.response_code == 200 || connection.response_code == 206 {
        let complete_content_length = connection.complete_content_length;
        let content_type = connection.content_type;
        let has_content_type = content_type.is_some_and(|value| !value.is_empty());
        let has_content_length = connection
            .content_length_header
            .is_some_and(|value| !value.is_empty());
        let allows_byte_ranges = connection
            .accept_ranges
            .is_some_and(|value| value.contains("bytes"));
        let e_tag = connection.etag;
        let has_etag = e_tag.is_some_and(|value| !value.is_empty());
        let has_strong_etag = e_tag.is_some_and(has_strong_etag);
        let file_path_name = last_path_segment(connection.url_path);
        let size_downloadable_content =
            if file_path_name.is_some_and(|name| name.to_ascii_lowercase().ends_with(".epub")) {
                1024 * 1024
            } else {
                2 * 1024 * 1024
            };
        if let Some(content_disposition_header) = connection.content_disposition {
            let inline_flag = is_inline_disposition_header(content_disposition_header);
            let content_disposition_file_name =
                crate::engines::jdownloader::plugin::get_file_name_from_disposition_header(Some(
                    content_disposition_header,
                ));
            let file_name_is_html = content_disposition_file_name.is_some_and(|name| {
                let lower = name.to_ascii_lowercase();
                lower.ends_with(".html") || lower.ends_with(".htm")
            });
            if inline_flag
                && (file_name_is_html || (has_content_type && is_html_content(content_type)))
            {
                looks_like = false;
            } else {
                looks_like = true;
            }
        } else if complete_content_length == 0 {
            return false;
        } else if has_content_type
            && !is_text_content(content_type)
            && content_matches_media_type(content_type.unwrap_or(""))
        {
            if is_other_text_content(content_type) {
                looks_like = false;
            } else if looks_like_mpeg_url(content_type) {
                looks_like = false;
            } else {
                looks_like = true;
            }
        } else if has_content_type
            && !is_text_content(content_type)
            && content_type.is_some_and(|value| value.eq_ignore_ascii_case("binary/octet-stream"))
        {
            looks_like = true;
        } else if has_content_type && !is_text_content(content_type) && complete_content_length > 0
        {
            looks_like = true;
        } else if !has_content_type && complete_content_length > 0 && has_strong_etag {
            looks_like = true;
        } else if !has_content_type && complete_content_length > 0 && allows_byte_ranges {
            looks_like = true;
        } else if complete_content_length > size_downloadable_content
            && (!has_content_type || !is_text_content(content_type))
        {
            looks_like = true;
        } else if complete_content_length > size_downloadable_content
            && (allows_byte_ranges || (connection.response_code == 206 && connection.has_range))
        {
            looks_like = true;
        } else if file_path_name.is_some_and(|name| name.to_ascii_lowercase().ends_with(".epub"))
            && is_plain_text_content(content_type)
            && (!has_content_length || complete_content_length > size_downloadable_content)
        {
            looks_like = true;
        } else if file_path_name.is_some_and(|name| name.to_ascii_lowercase().ends_with(".srt"))
            && is_plain_text_content(content_type)
            && (!has_content_length || complete_content_length > 512 || has_etag)
        {
            looks_like = true;
        }
    }
    if looks_like {
        if let Some(verifier) = verifier.as_deref_mut() {
            let mut plugins = HashSet::new();
            if let Some(result) = verifier(&mut plugins) {
                verified = Some(result);
            }
        }
    }
    verified.unwrap_or(looks_like)
}

/// `contentType.matches("(?i)^(application|audio|video|image)/.+")`。
fn content_matches_media_type(content_type: &str) -> bool {
    let lower = content_type.to_ascii_lowercase();
    ["application/", "audio/", "video/", "image/"]
        .iter()
        .any(|prefix| {
            lower
                .strip_prefix(prefix)
                .is_some_and(|rest| !rest.is_empty())
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn info<'a>(
        code: i32,
        length: i64,
        content_type: Option<&'a str>,
        disposition: Option<&'a str>,
    ) -> DeepInspectConnectionInfo<'a> {
        DeepInspectConnectionInfo {
            response_code: code,
            complete_content_length: length,
            content_type,
            content_length_header: Some("present"),
            accept_ranges: None,
            etag: None,
            url_path: "/downloads/file.bin",
            content_disposition: disposition,
            has_range: false,
        }
    }

    #[test]
    fn content_type_helpers_match_upstream_regex_semantics() {
        assert!(looks_like_mpeg_url(Some("application/vnd.apple.mpegurl")));
        assert!(looks_like_mpeg_url(Some("APPLICATION/X-MPEGURL")));
        assert!(!looks_like_mpeg_url(Some(
            "application/vnd.apple.mpegurl; charset=utf-8"
        )));
        assert!(!looks_like_mpeg_url(Some("")));
        assert!(looks_like_dash_url(Some("Application/Dash+XML")));
        assert!(!looks_like_dash_url(None));
        assert!(is_html_content(Some("text/html; charset=utf-8")));
        assert!(is_html_content(Some("application/xhtml+xml")));
        assert!(!is_html_content(Some("text/plain")));
        assert!(is_plain_text_content(Some("text/plain")));
        assert!(is_plain_text_content(Some("application/plain/text")));
        assert!(!is_plain_text_content(Some("text/html")));
        // application/(?!vnd)...(json|xml)
        assert!(is_other_text_content(Some("application/json")));
        assert!(is_other_text_content(Some(
            "application/problem+json; charset=utf-8"
        )));
        assert!(is_other_text_content(Some("application/atom+xml")));
        assert!(is_other_text_content(Some("text/xml")));
        assert!(is_other_text_content(Some("text/xml; charset=utf-8")));
        assert!(!is_other_text_content(Some("application/vnd.api+json")));
        assert!(!is_other_text_content(Some("application/octet-stream")));
        assert!(!is_other_text_content(Some("text/html")));
        // isTextContent 是三种文本判定并集。
        assert!(is_text_content(Some("text/plain")));
        assert!(is_text_content(Some("application/json")));
        assert!(is_text_content(Some("application/xhtml+xml")));
        assert!(!is_text_content(Some("video/mp4")));
        assert_eq!(last_path_segment("/a/b/file.mp4"), Some("file.mp4"));
        assert_eq!(last_path_segment("/a/b/"), None);
        assert_eq!(last_path_segment("file.mp4"), None);
    }

    #[test]
    fn looks_like_downloadable_content_branches_and_disposition_rules() {
        // 非 200/206 直接 false，且不调用 verifier。
        let called = std::cell::Cell::new(false);
        let mut verifier = |_plugins: &mut HashSet<String>| {
            called.set(true);
            Some(true)
        };
        assert!(!looks_like_downloadable_content(
            &info(404, 100, Some("video/mp4"), None),
            Some(&mut verifier)
        ));
        assert!(!called.get());

        // 200 且 Content-Length=0 早退 false（不调用 verifier）。
        assert!(!looks_like_downloadable_content(
            &info(200, 0, Some("video/mp4"), None),
            Some(&mut verifier)
        ));
        assert!(!called.get());
        // 200 文本 HTML 无 disposition 不视为可下载；m3u8 类型被排除。
        assert!(!looks_like_downloadable_content(
            &info(200, 1_000, Some("text/html"), None),
            None
        ));
        assert!(!looks_like_downloadable_content(
            &info(200, 1_000, Some("application/vnd.apple.mpegurl"), None),
            None
        ));
        // application/octet-stream / video/mp4 / binary/octet-stream 视为可下载。
        assert!(looks_like_downloadable_content(
            &info(200, 1_000, Some("application/octet-stream"), None),
            None
        ));
        assert!(looks_like_downloadable_content(
            &info(200, 1_000, Some("video/mp4"), None),
            None
        ));
        assert!(looks_like_downloadable_content(
            &info(200, 1_000, Some("binary/octet-stream"), None),
            None
        ));
        // disposition：inline + html（扩展名或 HTML Content-Type）-> false；其余 true。
        assert!(!looks_like_downloadable_content(
            &info(
                200,
                1_000,
                Some("text/plain"),
                Some("inline; filename=error.html")
            ),
            None
        ));
        assert!(!looks_like_downloadable_content(
            &info(
                200,
                1_000,
                Some("text/html"),
                Some("inline; filename=download")
            ),
            None
        ));
        assert!(looks_like_downloadable_content(
            &info(
                200,
                1_000,
                Some("text/plain"),
                Some("inline; filename=error.txt")
            ),
            None
        ));
        assert!(looks_like_downloadable_content(
            &info(
                200,
                1_000,
                Some("text/html"),
                Some("attachment; filename=error.html")
            ),
            None
        ));
        // looksLike=true 时 verifier 可覆盖结果；返回 None 则保留。
        let mut verifier = |_plugins: &mut HashSet<String>| Some(false);
        assert!(!looks_like_downloadable_content(
            &info(200, 1_000, Some("video/mp4"), None),
            Some(&mut verifier)
        ));
        let mut verifier = |_plugins: &mut HashSet<String>| None;
        assert!(looks_like_downloadable_content(
            &info(200, 1_000, Some("video/mp4"), None),
            Some(&mut verifier)
        ));
    }

    #[test]
    fn no_content_type_etag_ranges_and_epub_srt_size_branches() {
        let mut no_type = info(200, 1_000, None, None);
        // 无 Content-Type + 强 ETag。
        no_type.etag = Some("\"abc\"");
        assert!(looks_like_downloadable_content(&no_type, None));
        // 弱 ETag（W/）不算 strong；无字节范围 -> false。
        no_type.etag = Some("W/\"abc\"");
        assert!(!looks_like_downloadable_content(&no_type, None));
        // 弱 ETag + Accept-Ranges: bytes -> true。
        no_type.accept_ranges = Some("bytes");
        assert!(looks_like_downloadable_content(&no_type, None));

        // >2MB 文本 HTML 默认 false，但 Accept-Ranges bytes 命中第 7 分支 -> true。
        let mut large_text = info(200, 3 * 1024 * 1024, Some("text/html"), None);
        assert!(!looks_like_downloadable_content(&large_text, None));
        large_text.accept_ranges = Some("bytes");
        assert!(looks_like_downloadable_content(&large_text, None));
        // 206 + has_range 且 >2MB -> true；无 Range 对象则 false。
        let mut r206 = info(206, 3 * 1024 * 1024, Some("text/html"), None);
        r206.has_range = true;
        assert!(looks_like_downloadable_content(&r206, None));
        r206.has_range = false;
        r206.response_code = 200;
        assert!(!looks_like_downloadable_content(&r206, None));
        // 无 Content-Type + >2MB 命中第 6 分支（(!hasContentType || !isTextContent)）。
        let no_type_large = info(200, 3 * 1024 * 1024, None, None);
        assert!(looks_like_downloadable_content(&no_type_large, None));

        // .epub 文本：阈值降到 1MB；无 Content-Length 直接通过。
        let mut epub = info(200, 100, Some("text/plain"), None);
        epub.url_path = "/books/Book.EPUB";
        assert!(!looks_like_downloadable_content(&epub, None));
        epub.content_length_header = None;
        assert!(looks_like_downloadable_content(&epub, None));
        epub.content_length_header = Some("10");
        epub.complete_content_length = 1024 * 1024 + 1;
        assert!(looks_like_downloadable_content(&epub, None));

        // .srt 文本：无 Content-Length / >512 / 有 ETag 任一成立即通过。
        let mut srt = info(200, 100, Some("text/plain"), None);
        srt.url_path = "/subs/movie.srt";
        assert!(!looks_like_downloadable_content(&srt, None));
        srt.etag = Some("abc");
        assert!(looks_like_downloadable_content(&srt, None));
        srt.etag = None;
        srt.content_length_header = None;
        assert!(looks_like_downloadable_content(&srt, None));
        srt.content_length_header = Some("513");
        srt.complete_content_length = 513;
        assert!(looks_like_downloadable_content(&srt, None));
        // 非纯文本 .srt 不命中。
        srt.content_type = Some("application/octet-stream");
        srt.complete_content_length = 513;
        assert!(looks_like_downloadable_content(&srt, None));
        // 上面因 octet-stream 分支仍为 true；换成 text/html 则无分支命中。
        srt.content_type = Some("text/html");
        assert!(!looks_like_downloadable_content(&srt, None));
    }
}
