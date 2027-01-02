//! 云析（YunX）文件命名 / 路径净化 / 媒体头嗅探 / 详细命名。
//!
//! 逐行移植自 YunX-Unified（AGPL-3.0-or-later，Copyright (C) 2026 CYQawa and YunX contributors）：
//! - `core/.../naming/FileNameService.kt`
//! - `core/.../legacy/data/download/DownloadPathPolicy.kt`
//! - `core/.../legacy/util/DownloadFileNames.kt`
//! - `core/.../legacy/data/download/MediaTypeSniffer.kt`
//! - `core/.../legacy/data/download/MediaNaming.kt`

use chrono::{Local, TimeZone};
use once_cell::sync::Lazy;
use regex::Regex;

use super::detect::VideoSite;

// ---------------------------------------------------------------------------
// DownloadPathPolicy
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SafePath {
    pub file_name: String,
    pub relative_directory: String,
}

/// 净化文件名：去掉路径非法字符、裁剪空白；超过 120 字符时保留扩展名并截断主名。
/// 保留正常中文 / emoji（按完整字符处理）。
pub fn sanitize_name(name: &str) -> String {
    let mut cleaned: String = name
        .chars()
        .map(|c| match c {
            '\\' | '/' | ':' | '*' | '?' | '"' | '<' | '>' | '|' => '_',
            c if (c as u32) <= 0x1f => '_',
            other => other,
        })
        .collect();
    cleaned = cleaned.trim().to_string();
    if cleaned.chars().count() > 120 {
        let (base, ext) = match cleaned.rsplit_once('.') {
            Some((b, e)) => (
                b.chars().take(100).collect::<String>(),
                e.chars().take(10).collect::<String>(),
            ),
            None => (cleaned.clone(), String::new()),
        };
        if !ext.is_empty() && ext != cleaned {
            cleaned = format!("{base}.{ext}");
        } else {
            cleaned = cleaned.chars().take(120).collect();
        }
    }
    cleaned
}

/// 相对路径校验 + 逐段净化（DownloadPathPolicy.sanitize）。
pub fn sanitize_path(relative_path: &str, fallback_name: &str) -> Option<SafePath> {
    let normalized = relative_path.replace('\\', "/");
    if normalized.starts_with('/') {
        return None;
    }
    let raw_parts: Vec<&str> = normalized.split('/').collect();
    if raw_parts.iter().any(|p| p.trim() == "." || p.trim() == "..") {
        return None;
    }
    let parts: Vec<&str> = raw_parts.iter().filter(|p| !p.trim().is_empty()).copied().collect();
    // 以 '/' 结尾 = 只给了目录、没给文件名：最后一段是目录名，文件名用 fallback。
    let name_missing = normalized.ends_with('/');
    let raw_name = if name_missing {
        ""
    } else {
        parts.last().copied().unwrap_or("")
    };
    let safe_name = sanitize_name(raw_name);
    let safe_name = if safe_name.is_empty() {
        fallback_name.to_string()
    } else {
        safe_name
    };
    let dir_parts: &[&str] = if name_missing {
        &parts
    } else if parts.is_empty() {
        &[]
    } else {
        &parts[..parts.len() - 1]
    };
    let safe_directory = dir_parts.iter().map(|p| sanitize_name(p)).collect::<Vec<_>>().join("/");
    Some(SafePath {
        file_name: safe_name,
        relative_directory: safe_directory,
    })
}

// ---------------------------------------------------------------------------
// DownloadFileNames
// ---------------------------------------------------------------------------

static CONFLICT_SUFFIX_RE: Lazy<Regex> = Lazy::new(|| Regex::new(r"^(.+?)[\s\u{3000}]*[（(](\d{1,3})[)）]$").unwrap());
static TXT_OVER_TEXT_RE: Lazy<Regex> =
    Lazy::new(|| Regex::new(r"(?i)^(.+)\.([A-Za-z][A-Za-z0-9]{0,7})\.txt$").unwrap());

const TEXT_EXTENSIONS: &[&str] = &[
    "md",
    "markdown",
    "txt",
    "text",
    "json",
    "jsonl",
    "log",
    "ini",
    "cfg",
    "conf",
    "properties",
    "csv",
    "tsv",
    "yml",
    "yaml",
    "xml",
    "html",
    "htm",
    "css",
    "scss",
    "less",
    "js",
    "mjs",
    "cjs",
    "ts",
    "jsx",
    "tsx",
    "vue",
    "kt",
    "kts",
    "java",
    "py",
    "rb",
    "php",
    "go",
    "rs",
    "c",
    "h",
    "cc",
    "cpp",
    "hpp",
    "cs",
    "sh",
    "bash",
    "zsh",
    "bat",
    "ps1",
    "sql",
    "toml",
    "gradle",
    "pro",
    "gitignore",
    "lock",
];

fn strip_redundant_txt(name: &str) -> String {
    match TXT_OVER_TEXT_RE.captures(name) {
        None => name.to_string(),
        Some(caps) => {
            let stem = caps.get(1).map(|m| m.as_str()).unwrap_or("");
            let inner = caps.get(2).map(|m| m.as_str()).unwrap_or("");
            if !TEXT_EXTENSIONS.contains(&inner.to_ascii_lowercase().as_str()) {
                return name.to_string();
            }
            // 保留内层扩展名的原始大小写：x.MD.txt → x.MD
            format!("{stem}.{inner}")
        }
    }
}

fn restore_conflict_suffix(name: &str) -> String {
    let caps = match CONFLICT_SUFFIX_RE.captures(name) {
        Some(c) => c,
        None => return name.to_string(),
    };
    let base = caps.get(1).map(|m| m.as_str()).unwrap_or("").trim_end();
    let index = caps.get(2).map(|m| m.as_str()).unwrap_or("");
    let dot = match base.rfind('.') {
        Some(i) if i > 0 && i < base.len() - 1 => i,
        _ => return name.to_string(),
    };
    let stem = &base[..dot];
    let ext = &base[dot + 1..];
    if stem.trim().is_empty() || ext.chars().any(|c| c.is_whitespace() || c == '(' || c == '（') {
        return name.to_string();
    }
    format!("{stem} ({index}).{ext}")
}

/// 下载文件名归一化（DownloadFileNames.normalize 1:1）：
/// `x.apk (1)` → `x (1).apk`，`x.md.txt` → `x.md`，其它形态原样返回。
pub fn normalize_download_name(raw: &str) -> String {
    let name = raw.trim();
    if name.is_empty() {
        return raw.to_string();
    }
    let stripped = strip_redundant_txt(name);
    let restored = restore_conflict_suffix(&stripped);
    if restored.is_empty() {
        name.to_string()
    } else {
        restored
    }
}

// ---------------------------------------------------------------------------
// MediaTypeSniffer
// ---------------------------------------------------------------------------

const IMAGE_EXTS: &[&str] = &["jpg", "jpeg", "png", "webp", "gif", "bmp"];

/// 按文件头判断图片真实扩展名；判不出返回 None。
pub fn sniff_image_extension(head: &[u8]) -> Option<&'static str> {
    if head.len() >= 3 && head[0] == 0xFF && head[1] == 0xD8 && head[2] == 0xFF {
        return Some("jpg");
    }
    if head.len() >= 8
        && head[0] == 0x89
        && head[1] == b'P'
        && head[2] == b'N'
        && head[3] == b'G'
        && head[4] == 0x0D
        && head[5] == 0x0A
        && head[6] == 0x1A
        && head[7] == 0x0A
    {
        return Some("png");
    }
    if head.len() >= 12 && &head[0..4] == b"RIFF" && &head[8..12] == b"WEBP" {
        return Some("webp");
    }
    if head.len() >= 4 && &head[0..3] == b"GIF" {
        return Some("gif");
    }
    if head.len() >= 2 && &head[0..2] == b"BM" {
        return Some("bmp");
    }
    None
}

/// 仅在当前扩展名是图片类时，用文件头真实格式纠正扩展名；其它类型原样返回。
pub fn correct_image_name(head: Option<&[u8]>, file_name: &str) -> String {
    let Some(head) = head else {
        return file_name.to_string();
    };
    if head.is_empty() {
        return file_name.to_string();
    }
    let current = file_name
        .rsplit_once('.')
        .map(|(_, e)| e.to_ascii_lowercase())
        .unwrap_or_default();
    if !IMAGE_EXTS.contains(&current.as_str()) {
        return file_name.to_string();
    }
    let Some(real) = sniff_image_extension(head) else {
        return file_name.to_string();
    };
    if current == real || (current == "jpeg" && real == "jpg") {
        return file_name.to_string();
    }
    let base = match file_name.rsplit_once('.') {
        Some((b, _)) => b,
        None => file_name,
    };
    format!("{base}.{real}")
}

// ---------------------------------------------------------------------------
// MediaNaming（详细命名：平台_作者(@ID)_标题_时间_类型_序号.扩展名）
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VideoMediaKind {
    Video,
    Image,
    Audio,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VideoMedia {
    pub url: String,
    pub kind: VideoMediaKind,
    pub file_name: String,
    pub motion_url: String,
}

impl VideoMedia {
    pub fn new(url: &str, kind: VideoMediaKind, file_name: &str) -> Self {
        Self {
            url: url.to_string(),
            kind,
            file_name: file_name.to_string(),
            motion_url: String::new(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VideoParseResult {
    pub platform: VideoSite,
    pub title: String,
    pub author: String,
    pub author_id: String,
    pub timestamp_seconds: i64,
    pub url: String,
    pub medias: Vec<VideoMedia>,
}

impl VideoParseResult {
    pub fn new(platform: VideoSite, title: &str) -> Self {
        Self {
            platform,
            title: title.to_string(),
            author: String::new(),
            author_id: String::new(),
            timestamp_seconds: 0,
            url: String::new(),
            medias: Vec::new(),
        }
    }
}

pub fn platform_tag(platform: VideoSite) -> &'static str {
    match platform {
        VideoSite::Xhs => "xhs",
        VideoSite::Douyin => "dy",
        VideoSite::Kuaishou => "ks",
        VideoSite::Weibo => "wb",
        VideoSite::Acfun => "acfun",
        VideoSite::Bilibili => "bili",
        VideoSite::Pixiv => "pixiv",
        VideoSite::WechatMp => "wx",
    }
}

pub fn kind_tag(media: &VideoMedia) -> &'static str {
    if !media.motion_url.is_empty() {
        "motion"
    } else {
        match media.kind {
            VideoMediaKind::Image => "photo",
            VideoMediaKind::Audio => "audio",
            VideoMediaKind::Video => "video",
        }
    }
}

fn truncate_codepoints(text: &str, max: usize) -> String {
    if text.chars().count() <= max {
        text.to_string()
    } else {
        text.chars().take(max).collect()
    }
}

fn format_publish_time(seconds: i64) -> String {
    if seconds <= 0 {
        return String::new();
    }
    match Local.timestamp_opt(seconds, 0).single() {
        Some(dt) => dt.format("%Y%m%d-%H%M").to_string(),
        None => String::new(),
    }
}

fn extension_of(media: &VideoMedia) -> String {
    let raw = media.file_name.rsplit_once('.').map(|(_, e)| e).unwrap_or("");
    let ok = !raw.is_empty() && raw.chars().count() <= 5 && raw.chars().all(|c| c.is_alphanumeric());
    if ok {
        raw.to_ascii_lowercase()
    } else {
        match media.kind {
            VideoMediaKind::Image => "jpg".to_string(),
            VideoMediaKind::Audio => "m4a".to_string(),
            VideoMediaKind::Video => "mp4".to_string(),
        }
    }
}

fn author_part(author: &str, author_id: &str) -> String {
    let mut out = String::new();
    let name = truncate_codepoints(&sanitize_name(author.trim()), 20);
    if !name.trim().is_empty() {
        out.push_str(&name);
    }
    let id = author_id.trim();
    if !id.is_empty() {
        out.push_str("(@");
        out.push_str(&sanitize_name(id));
        out.push(')');
    }
    out
}

/// 详细命名开启时「全部下载」多文件用的文件夹名：`平台_作者(@ID)_时间`。
pub fn folder_name(result: &VideoParseResult) -> String {
    let author = author_part(&result.author, &result.author_id);
    let time_part = format_publish_time(result.timestamp_seconds);
    let mut parts: Vec<String> = vec![platform_tag(result.platform).to_string()];
    if !author.is_empty() {
        parts.push(author);
    }
    if !time_part.is_empty() {
        parts.push(time_part);
    }
    // 兜底：作者与时间都缺时用作品 ID（URL 最后一段）区分
    if parts.len() == 1 {
        let tail = result.url.rsplit('/').next().unwrap_or("");
        let tail = tail.split('?').next().unwrap_or("");
        if !tail.is_empty() {
            parts.push(sanitize_name(tail));
        }
    }
    truncate_codepoints(&parts.join("_"), 80)
}

/// 生成详细命名后的结果（不修改入参，返回副本）。
pub fn detailed(result: &VideoParseResult) -> VideoParseResult {
    let total = result.medias.len();
    if total == 0 {
        return result.clone();
    }
    let width = total.to_string().len();
    let author = author_part(&result.author, &result.author_id);
    let title = truncate_codepoints(&sanitize_name(result.title.trim()), 15);
    let platform = platform_tag(result.platform);
    let time_part = format_publish_time(result.timestamp_seconds);

    let medias = result
        .medias
        .iter()
        .enumerate()
        .map(|(index, media)| {
            let seq = format!("{:0width$}", index + 1, width = width);
            let ext = extension_of(media);
            let mut name = String::new();
            name.push_str(platform);
            name.push('_');
            if !author.is_empty() {
                name.push_str(&author);
                name.push('_');
            }
            if !title.is_empty() {
                name.push_str(&title);
                name.push('_');
            }
            if !time_part.is_empty() {
                name.push_str(&time_part);
                name.push('_');
            }
            name.push_str(kind_tag(media));
            name.push('_');
            name.push_str(&seq);
            name.push('.');
            name.push_str(&ext);
            let mut copy = media.clone();
            copy.file_name = name;
            copy
        })
        .collect();

    VideoParseResult {
        medias,
        ..result.clone()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalizes_redundant_txt_and_conflict_suffix() {
        assert_eq!(normalize_download_name("report.md.txt"), "report.md");
        assert_eq!(normalize_download_name("report.MD.txt"), "report.MD");
        assert_eq!(normalize_download_name("backup.apk (1)"), "backup (1).apk");
        assert_eq!(normalize_download_name("notes.zip (2)"), "notes (2).zip");
        assert_eq!(normalize_download_name("普通文件.txt"), "普通文件.txt");
        assert_eq!(normalize_download_name("x.apk (1)"), "x (1).apk");
        assert_eq!(normalize_download_name("raw"), "raw");
        assert_eq!(normalize_download_name("x.zip.txt"), "x.zip.txt");
        // 上游按「先剥 .txt 再挪 (n)」顺序处理；`.txt` 挂在冲突序号之后不属于可修形态，原样返回
        assert_eq!(normalize_download_name("x.md (1).txt"), "x.md (1).txt");
    }

    #[test]
    fn sniffs_image_headers_and_corrects_extensions() {
        let jpg: &[u8] = &[0xFF, 0xD8, 0xFF, 0xE0];
        let png: &[u8] = &[0x89, 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A, 0x0A, 0, 0, 0, 0];
        let gif: &[u8] = b"GIF89a";
        let webp: &[u8] = b"RIFF0000WEBP";
        let bmp: &[u8] = b"BM";
        assert_eq!(sniff_image_extension(jpg), Some("jpg"));
        assert_eq!(sniff_image_extension(png), Some("png"));
        assert_eq!(sniff_image_extension(gif), Some("gif"));
        assert_eq!(sniff_image_extension(webp), Some("webp"));
        assert_eq!(sniff_image_extension(bmp), Some("bmp"));
        assert_eq!(sniff_image_extension(b"plain text"), None);

        assert_eq!(correct_image_name(Some(png), "cover.jpg"), "cover.png");
        assert_eq!(correct_image_name(Some(png), "cover.jpeg"), "cover.png");
        assert_eq!(correct_image_name(Some(jpg), "cover.png"), "cover.jpg");
        assert_eq!(correct_image_name(Some(png), "a.webp"), "a.png");
        assert_eq!(correct_image_name(Some(png), "a.zip"), "a.zip");
        assert_eq!(correct_image_name(Some(png), "a.jpg"), "a.png");
        assert_eq!(correct_image_name(None, "a.jpg"), "a.jpg");
        assert_eq!(correct_image_name(Some(&[]), "a.jpg"), "a.jpg");
    }

    #[test]
    fn sanitizes_illegal_path_characters_and_long_names() {
        assert_eq!(sanitize_name(r#"a/b\c:d*e?f"g<h>"#), "a_b_c_d_e_f_g_h_");
        assert_eq!(sanitize_name("标题:测试.mp4"), "标题_测试.mp4");
        let long_name = format!("{}.mp4", "长".repeat(130));
        let s = sanitize_name(&long_name);
        assert_eq!(s.chars().count(), 104);
        assert_eq!(s.rsplit_once('.').map(|(_, e)| e), Some("mp4"));
    }

    #[test]
    fn sanitize_path_matches_policy() {
        let safe = sanitize_path("dir/..", "fallback.bin");
        assert!(safe.is_none());
        assert!(sanitize_path("/abs/a.txt", "fallback.bin").is_none());
        let safe = sanitize_path("文件夹A/", "fallback.bin").unwrap();
        assert_eq!(safe.file_name, "fallback.bin");
        assert_eq!(safe.relative_directory, "文件夹A");
        let safe = sanitize_path(r"a\b/c:d.mp4", "fallback.bin").unwrap();
        assert_eq!(safe.file_name, "c_d.mp4");
        assert_eq!(safe.relative_directory, "a/b");
    }

    #[test]
    fn detailed_media_naming_keeps_upstream_rules() {
        let mut r = VideoParseResult::new(VideoSite::Bilibili, "测试:视频/标题?*\"\\ <x>|");
        r.author = "作者A".to_string();
        r.author_id = "123".to_string();
        r.timestamp_seconds = 1_700_000_000;
        let mut m1 = VideoMedia::new("https://cdn/x.jpg", VideoMediaKind::Image, "1.jpg");
        m1.motion_url = "https://cdn/x.mp4".to_string();
        let m2 = VideoMedia::new("https://cdn/y.png", VideoMediaKind::Image, "2.png");
        r.medias = vec![m1, m2];

        let folder = folder_name(&r);
        assert!(folder.starts_with("bili_作者A(@123)_"), "folder={folder}");
        let det = detailed(&r);
        let n = &det.medias[0].file_name;
        assert!(n.starts_with("bili_作者A(@123)_"), "n={n}");
        assert!(n.contains("_motion_1.jpg"), "n={n}");
        assert!(!n
            .chars()
            .any(|c| matches!(c, ':' | '/' | '?' | '*' | '"' | '\\' | '<' | '>' | '|')));
        let n2 = &det.medias[1].file_name;
        assert!(n2.ends_with("_photo_2.png"), "n2={n2}");
        assert_ne!(n, n2);
        assert!(detailed(&VideoParseResult::new(VideoSite::Weibo, "t"))
            .medias
            .is_empty());

        // 序号按总张数补零
        r.medias = (0..12)
            .map(|i| VideoMedia::new("https://cdn/x.jpg", VideoMediaKind::Image, &format!("{i}.jpg")))
            .collect();
        let d = detailed(&r);
        assert!(d.medias[0].file_name.ends_with("_photo_01.jpg"));
        assert!(d.medias[11].file_name.ends_with("_photo_12.jpg"));
    }
}
