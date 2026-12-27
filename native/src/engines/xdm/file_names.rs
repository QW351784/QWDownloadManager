//! 逐行移植自 XDM `util/FileUtils.kt`（文件名子集）、`util/HeaderUtils.kt`
//! （`getNameFromContentDisposition`/`getFileName`）与 `util/FileNameHelper.kt`。
//!
//! 上游：XDM https://github.com/subhra74/xdm
//! Copyright 2026 Subhra Das Gupta
//! SPDX-License-Identifier: GPL-3.0-or-later WITH AdditionRef-XDM-Android-Official-Store-Builds
//! 本项目按 AGPL-3.0-or-later 兼容方式并入，保留上游版权与许可声明。

use super::mime_types::fix_extension;

const INVALID_CHARS: &[char] = &['/', '\\', '"', '?', '*', '<', '>', ':', '|'];
const RESERVED_NAMES: &[&str] = &[
    "CON", "PRN", "AUX", "NUL", "COM1", "COM2", "COM3", "COM4", "COM5", "COM6", "COM7", "COM8",
    "COM9", "LPT1", "LPT2", "LPT3", "LPT4", "LPT5", "LPT6", "LPT7", "LPT8", "LPT9",
];
const MAX_FILE_NAME_LENGTH: usize = 200;

/// Java/Kotlin `String.length()` 以 UTF-16 码元计。
fn utf16_len(value: &str) -> usize {
    value.encode_utf16().count()
}

/// Kotlin `String.take(n)` 取前 n 个 UTF-16 码元。
fn take_utf16(value: &str, count: usize) -> String {
    let mut remaining = count;
    let mut output = String::new();
    for c in value.chars() {
        let units = c.len_utf16();
        if units > remaining {
            break;
        }
        output.push(c);
        remaining -= units;
    }
    output
}

fn java_trim(value: &str) -> &str {
    value.trim_matches(|c: char| c <= ' ')
}

fn trim_dots_spaces(value: &str) -> &str {
    value.trim_end_matches(['.', ' '])
}

/// 上游 `FileNameHelper.getExtension(file)`：返回带前导点的扩展名（`lastIndexOf(".") > 0`）。
pub fn get_extension(file: &str) -> Option<String> {
    let index = file.rfind('.')?;
    if index > 0 {
        Some(file[index..].to_string())
    } else {
        None
    }
}

/// 上游 `FileNameHelper.getFileNameWithoutExtension(name)`。
pub fn get_file_name_without_extension(name: &str) -> String {
    match name.rfind('.') {
        Some(index) if index > 0 => name[..index].to_string(),
        _ => name.to_string(),
    }
}

/// 上游 `FileUtils.sanitizeFileName(name)`。
pub fn sanitize_file_name(name: Option<&str>) -> Option<String> {
    let name = name?;
    let chars: Vec<char> = name
        .chars()
        .map(|c| {
            if INVALID_CHARS.contains(&c) || (c as u32) < 0x20 {
                '_'
            } else {
                c
            }
        })
        .collect();
    let trimmed: String =
        trim_dots_spaces(java_trim(&chars.iter().collect::<String>())).to_string();
    if trimmed.is_empty() {
        return Some("_".to_string());
    }
    let mut result = trimmed;
    let ext = get_extension(&result).unwrap_or_default();
    let base = get_file_name_without_extension(&result);
    if RESERVED_NAMES.contains(&base.to_uppercase().as_str()) {
        result = format!("_{}{}", base, ext);
    }
    if utf16_len(&result) > MAX_FILE_NAME_LENGTH {
        let capped_ext = if utf16_len(&ext) <= 20 {
            ext
        } else {
            String::new()
        };
        let keep = MAX_FILE_NAME_LENGTH
            .saturating_sub(utf16_len(&capped_ext))
            .max(1);
        let stem = take_utf16(&get_file_name_without_extension(&result), keep);
        result = format!("{}{}", trim_dots_spaces(&stem), capped_ext);
        if result.is_empty() {
            result = "_".to_string();
        }
    }
    Some(result)
}

fn hex_value(c: char) -> Option<u8> {
    c.to_digit(16).map(|value| value as u8)
}

/// 严格版 URLDecoder：`+` 与 `%XX` 按 UTF-8 解码；格式非法或非法 UTF-8 返回 None。
fn strict_url_decode(encoded: &str) -> Option<String> {
    let protected = encoded.replace('+', "%2B");
    let mut bytes: Vec<u8> = Vec::with_capacity(protected.len());
    let chars: Vec<char> = protected.chars().collect();
    let mut index = 0usize;
    while index < chars.len() {
        let c = chars[index];
        if c == '%' {
            if index + 2 >= chars.len() {
                return None;
            }
            let hi = hex_value(chars[index + 1])?;
            let lo = hex_value(chars[index + 2])?;
            bytes.push((hi << 4) | lo);
            index += 3;
        } else {
            let mut buffer = [0u8; 4];
            bytes.extend_from_slice(c.encode_utf8(&mut buffer).as_bytes());
            index += 1;
        }
    }
    String::from_utf8(bytes).ok()
}

/// 上游 `FileUtils.decodeFileName(encoded)`：UTF-8 URL 解码（`+` 保持字面量），失败时逐字符
/// 十六进制回退，并移除路径/保留字符 `/\ " ? * < > :`。
pub fn decode_file_name(encoded: &str) -> String {
    let decoded = strict_url_decode(encoded).unwrap_or_else(|| {
        let chars: Vec<char> = encoded.chars().collect();
        let mut builder = String::new();
        let mut index = 0usize;
        while index < chars.len() {
            if chars[index] == '%' && index + 2 < chars.len() {
                match (hex_value(chars[index + 1]), hex_value(chars[index + 2])) {
                    (Some(hi), Some(lo)) => {
                        builder.push(((hi << 4) | lo) as char);
                        index += 3;
                        continue;
                    }
                    _ => {}
                }
            }
            builder.push(chars[index]);
            index += 1;
        }
        builder
    });
    decoded
        .chars()
        .filter(|c| !matches!(c, '/' | '\\' | '"' | '?' | '*' | '<' | '>' | ':'))
        .collect()
}

/// 上游 `FileUtils.getFileName(uri)`。
pub fn get_file_name(uri: Option<&str>) -> String {
    let Some(uri) = uri else {
        return "FILE".to_string();
    };
    if uri == "/" || uri.is_empty() {
        return "FILE".to_string();
    }
    let mut path = match uri.rfind('/') {
        Some(index) => &uri[index..],
        None => uri,
    };
    if let Some(index) = path.find('?') {
        path = &path[..index];
    }
    if let Some(index) = path.find('#') {
        path = &path[..index];
    }
    let path = decode_file_name(path);
    if path.is_empty() || path == "/" {
        return "FILE".to_string();
    }
    sanitize_file_name(Some(&path)).unwrap_or_else(|| "FILE".to_string())
}

/// 上游 `HeaderUtils.getExtendedContentDisposition`：`filename*=charset'lang'percent-value`。
fn get_extended_content_disposition(header: &str) -> Option<String> {
    for segment in header.split(';') {
        let value = java_trim(segment);
        if !value.to_lowercase().starts_with("filename*") {
            continue;
        }
        let Some(eq) = value.find('=') else {
            continue;
        };
        let mut value = java_trim(&value[eq + 1..]);
        let first_quote = value.find('\'');
        let last_quote = value.rfind('\'');
        if let (Some(first), Some(last)) = (first_quote, last_quote) {
            if first < last {
                value = &value[last + 1..];
            }
        }
        let unquoted = value.replace('"', "");
        let value = java_trim(&unquoted);
        if value.is_empty() {
            continue;
        }
        let name = decode_file_name(value);
        if !name.is_empty() {
            return Some(name);
        }
    }
    None
}

/// 上游 `HeaderUtils.getNameFromContentDisposition`：RFC 6266/5987 解析，`filename*` 优先。
pub fn get_name_from_content_disposition(header: Option<&str>) -> Option<String> {
    let header = header?;
    let header_low = header.to_lowercase();
    if !(header_low.starts_with("attachment") || header_low.starts_with("inline")) {
        return None;
    }
    if let Some(name) = get_extended_content_disposition(header) {
        return Some(name);
    }
    for segment in header.split(';') {
        let value = java_trim(segment);
        let low = value.to_lowercase();
        if low.starts_with("filename") && !low.starts_with("filename*") {
            let Some(index) = value.find('=') else {
                continue;
            };
            let unquoted = value[index + 1..].replace('"', "");
            let file = java_trim(&unquoted);
            if file.is_empty() {
                continue;
            }
            let name = decode_file_name(file);
            if !name.is_empty() {
                return Some(name);
            }
        }
    }
    None
}

/// 上游 `HeaderUtils.getFileName(url, contentDisposition, contentType)`：Content-Disposition
/// 优先，其次 URL；无扩展名时按 Content-Type 补齐（不替换已有扩展名）。
pub fn get_file_name_auto(
    url: &str,
    content_disposition: Option<&str>,
    content_type: Option<&str>,
) -> String {
    if let Some(name) = get_name_from_content_disposition(content_disposition) {
        if let Some(name) = sanitize_file_name(Some(&name)) {
            return fix_extension(&name, content_type, false);
        }
    }
    let from_url = get_file_name(Some(url));
    if content_type
        .map(|value| value.to_lowercase().contains("text/html"))
        .unwrap_or(false)
    {
        if from_url.ends_with(".html") {
            return from_url;
        }
        return format!("{}.html", from_url);
    }
    fix_extension(&from_url, content_type, false)
}

/// 上游 `HeaderUtils.getFileName(oldName, keepFileName, url, contentDisposition, contentType)`：
/// “保留原文件名”模式优先沿用用户给的 `oldName`，仅在其缺少扩展名时按实际类型补充。
pub fn get_file_name_keep(
    old_name: &str,
    keep_file_name: bool,
    url: &str,
    content_disposition: Option<&str>,
    content_type: Option<&str>,
) -> String {
    let new_file_name = get_file_name_auto(url, content_disposition, content_type);
    if !keep_file_name {
        return new_file_name;
    }
    if new_file_name.ends_with(".html") && !old_name.ends_with(".html") {
        return format!("{}.html", old_name);
    }
    fix_extension(old_name, content_type, false)
}

/// 上游 `FileNameHelper.getFileExtFromUrl`。
pub fn get_file_ext_from_url(url: &str) -> Option<String> {
    let file_name = get_file_name(Some(url));
    get_extension(&file_name)
}

/// 上游 `FileNameHelper.plainDownloadExt`：原样直下（不重封装）时由 MIME 与 URL 扩展名得到的
/// 正确输出扩展名（不带点）。
pub fn plain_download_ext(mime_type: Option<&str>, sample_url: Option<&str>) -> String {
    let mime = mime_type.unwrap_or("").to_lowercase();
    if mime.contains("mp2t") || mime.contains("mpegts") || mime.contains("video/ts") {
        return "ts".to_string();
    }
    if mime.contains("webm") {
        return "webm".to_string();
    }
    if mime.contains("matroska") {
        return "mkv".to_string();
    }
    if mime.contains("x-flv") || mime.contains("/flv") {
        return "flv".to_string();
    }
    if mime.starts_with("audio") && mime.contains("mp4") {
        return "m4a".to_string();
    }
    if mime.contains("mp4") {
        return "mp4".to_string();
    }
    if mime.contains("aac") {
        return "aac".to_string();
    }
    if mime.contains("mp3") || (mime.starts_with("audio") && mime.contains("mpeg")) {
        return "mp3".to_string();
    }
    if mime.contains("opus") {
        return "opus".to_string();
    }
    if mime.contains("ogg") {
        return "ogg".to_string();
    }
    if mime.contains("flac") {
        return "flac".to_string();
    }
    if mime.contains("wav") {
        return "wav".to_string();
    }
    let url_ext = sample_url
        .and_then(|url| url.split('?').next())
        .and_then(get_file_ext_from_url)
        .map(|ext| ext.trim_start_matches('.').to_lowercase());
    match url_ext.as_deref() {
        Some("ts" | "m2ts" | "mts") => "ts".to_string(),
        Some("mp4" | "m4s" | "m4v" | "fmp4") => "mp4".to_string(),
        Some("webm") => "webm".to_string(),
        Some("mkv") => "mkv".to_string(),
        Some("m4a") => "m4a".to_string(),
        Some("aac") => "aac".to_string(),
        Some("mp3") => "mp3".to_string(),
        Some("opus") => "opus".to_string(),
        Some("ogg" | "oga") => "ogg".to_string(),
        Some("flac") => "flac".to_string(),
        Some("wav") => "wav".to_string(),
        None | Some("") => "ts".to_string(),
        Some(other) => other.to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sanitizes_invalid_chars_trailing_dots_and_reserved_names() {
        assert_eq!(
            sanitize_file_name(Some("a/b\\c\"d?e*f<g>h:i|j\u{1}")).as_deref(),
            Some("a_b_c_d_e_f_g_h_i_j_")
        );
        assert_eq!(
            sanitize_file_name(Some("  setup.exe.  ")).as_deref(),
            Some("setup.exe")
        );
        assert_eq!(sanitize_file_name(Some("...")).as_deref(), Some("_"));
        assert_eq!(
            sanitize_file_name(Some("con.txt")).as_deref(),
            Some("_con.txt")
        );
        assert_eq!(sanitize_file_name(None), None);
        let long = format!("{}.mp4", "a".repeat(250));
        let truncated = sanitize_file_name(Some(&long)).unwrap();
        assert_eq!(truncated.chars().count(), 200);
        assert!(truncated.ends_with(".mp4"));
    }

    #[test]
    fn decodes_percent_names_and_extracts_url_names() {
        assert_eq!(decode_file_name("a%20b%2Bc+d"), "a b+c+d");
        assert_eq!(decode_file_name("a%2Fb%5Cc"), "abc");
        assert_eq!(get_extension("archive.tar.gz").as_deref(), Some(".gz"));
        assert_eq!(get_extension(".hidden"), None);
        assert_eq!(get_file_name_without_extension("video.mp4"), "video");
        assert_eq!(get_file_name_without_extension("video"), "video");
        assert_eq!(
            get_file_name(Some("https://example.com/a/b/video%20one.mp4?x=1#t=10")),
            "video one.mp4"
        );
        assert_eq!(get_file_name(Some("https://example.com/")), "FILE");
    }

    #[test]
    fn content_disposition_prefers_extended_form_and_url_falls_back() {
        assert_eq!(
            get_name_from_content_disposition(Some(
                "attachment; filename=\"fallback.txt\"; filename*=UTF-8''%E6%96%87%E4%BB%B6.mp4"
            ))
            .as_deref(),
            Some("文件.mp4")
        );
        assert_eq!(
            get_name_from_content_disposition(Some("inline; filename=\"a b.mp4\"")).as_deref(),
            Some("a b.mp4")
        );
        assert_eq!(
            get_name_from_content_disposition(Some("form-data; name=\"x\"")),
            None
        );
        assert_eq!(
            get_file_name_auto(
                "https://e.com/download?id=1",
                Some("attachment; filename=\"movie\""),
                Some("video/mp4")
            ),
            "movie.mp4"
        );
        assert_eq!(
            get_file_name_auto(
                "https://e.com/clip.mp4",
                None,
                Some("text/html; charset=utf-8")
            ),
            "clip.mp4.html"
        );
        assert_eq!(
            get_file_name_auto("https://e.com/page", None, Some("text/html")),
            "page.html"
        );
    }

    #[test]
    fn keeps_old_name_and_truncates_long_unicode_names_by_utf16_units() {
        assert_eq!(
            get_file_name_keep(
                "原文件",
                true,
                "https://e.com/a.mp4",
                None,
                Some("video/mp4")
            ),
            "原文件.mp4"
        );
        assert_eq!(
            get_file_name_keep(
                "原文件.exe",
                true,
                "https://e.com/page",
                None,
                Some("text/html")
            ),
            "原文件.exe.html"
        );
        assert_eq!(
            get_file_name_keep("old.mp4", false, "https://e.com/a.mp4", None, None),
            "a.mp4"
        );
        let long = format!("{}.txt", "😀".repeat(120));
        let truncated = sanitize_file_name(Some(&long)).unwrap();
        assert_eq!(utf16_len(&truncated), 200);
        assert!(truncated.ends_with(".txt"));
    }

    #[test]
    fn plain_download_extension_prefers_mime_then_url_then_ts() {
        assert_eq!(plain_download_ext(Some("video/mp2t"), None), "ts");
        assert_eq!(plain_download_ext(Some("video/webm"), None), "webm");
        assert_eq!(plain_download_ext(Some("video/x-matroska"), None), "mkv");
        assert_eq!(plain_download_ext(Some("audio/mp4"), None), "m4a");
        assert_eq!(plain_download_ext(Some("audio/aac"), None), "aac");
        assert_eq!(plain_download_ext(Some("audio/ogg"), None), "ogg");
        assert_eq!(
            plain_download_ext(None, Some("https://e.com/seg.m4s?x=1")),
            "mp4"
        );
        assert_eq!(
            plain_download_ext(None, Some("https://e.com/seg.m3u8")),
            "m3u8"
        );
        assert_eq!(plain_download_ext(None, None), "ts");
    }
}
