//! 逐行移植自 XDM `util/MimeTypes.kt`：按 Content-Type 修正“原样保存”文件名的扩展名。
//!
//! 上游：XDM https://github.com/subhra74/xdm
//! Copyright 2026 Subhra Das Gupta
//! SPDX-License-Identifier: GPL-3.0-or-later WITH AdditionRef-XDM-Android-Official-Store-Builds
//! 本项目按 AGPL-3.0-or-later 兼容方式并入，保留上游版权与许可声明。

use super::file_names::{get_extension, get_file_name_without_extension};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Family {
    Image,
    Document,
    Audio,
    Video,
    Archive,
    Data,
}

struct MimeExt {
    family: Family,
    exts: &'static [&'static str],
}

/// 上游 `MIME_EXTS`：常见 MIME 类型对应扩展名（首个为追加项，其余视为已匹配）。
fn mime_exts() -> &'static [(&'static str, MimeExt)] {
    static TABLE: std::sync::OnceLock<Vec<(&'static str, MimeExt)>> = std::sync::OnceLock::new();
    TABLE.get_or_init(|| {
        let mut table: Vec<(&'static str, MimeExt)> = Vec::new();
        let mut add = |family: Family, exts: &'static [&'static str], mimes: &[&'static str]| {
            for mime in mimes {
                table.push((*mime, MimeExt { family, exts }));
            }
        };
        add(
            Family::Image,
            &["jpg", "jpeg", "jpe", "jfif"],
            &["image/jpeg", "image/jpg", "image/pjpeg"],
        );
        add(Family::Image, &["png"], &["image/png", "image/apng"]);
        add(Family::Image, &["gif"], &["image/gif"]);
        add(Family::Image, &["webp"], &["image/webp"]);
        add(Family::Image, &["avif"], &["image/avif"]);
        add(Family::Image, &["bmp"], &["image/bmp", "image/x-ms-bmp"]);
        add(Family::Image, &["svg"], &["image/svg+xml"]);
        add(Family::Image, &["tif", "tiff"], &["image/tiff"]);
        add(
            Family::Image,
            &["ico"],
            &["image/x-icon", "image/vnd.microsoft.icon"],
        );
        add(Family::Image, &["heic"], &["image/heic"]);
        add(Family::Image, &["heif"], &["image/heif"]);

        add(Family::Document, &["pdf"], &["application/pdf"]);
        add(Family::Document, &["doc", "dot"], &["application/msword"]);
        add(
            Family::Document,
            &["docx"],
            &["application/vnd.openxmlformats-officedocument.wordprocessingml.document"],
        );
        add(
            Family::Document,
            &["xls", "xlt"],
            &["application/vnd.ms-excel"],
        );
        add(
            Family::Document,
            &["xlsx"],
            &["application/vnd.openxmlformats-officedocument.spreadsheetml.sheet"],
        );
        add(
            Family::Document,
            &["ppt", "pps", "pot"],
            &["application/vnd.ms-powerpoint"],
        );
        add(
            Family::Document,
            &["pptx"],
            &["application/vnd.openxmlformats-officedocument.presentationml.presentation"],
        );
        add(
            Family::Document,
            &["odt"],
            &["application/vnd.oasis.opendocument.text"],
        );
        add(
            Family::Document,
            &["ods"],
            &["application/vnd.oasis.opendocument.spreadsheet"],
        );
        add(
            Family::Document,
            &["odp"],
            &["application/vnd.oasis.opendocument.presentation"],
        );
        add(Family::Document, &["rtf"], &["application/rtf", "text/rtf"]);
        add(Family::Document, &["epub"], &["application/epub+zip"]);

        add(Family::Audio, &["mp3"], &["audio/mpeg", "audio/mp3"]);
        add(Family::Audio, &["m4a"], &["audio/mp4", "audio/x-m4a"]);
        add(Family::Audio, &["aac"], &["audio/aac"]);
        add(Family::Audio, &["ogg", "oga", "opus"], &["audio/ogg"]);
        add(Family::Audio, &["opus"], &["audio/opus"]);
        add(Family::Audio, &["flac"], &["audio/flac", "audio/x-flac"]);
        add(
            Family::Audio,
            &["wav"],
            &["audio/wav", "audio/x-wav", "audio/wave"],
        );
        add(Family::Audio, &["webm", "weba"], &["audio/webm"]);

        add(Family::Video, &["mp4", "m4v"], &["video/mp4"]);
        add(Family::Video, &["webm"], &["video/webm"]);
        add(Family::Video, &["mkv"], &["video/x-matroska"]);
        add(Family::Video, &["mov"], &["video/quicktime"]);
        add(Family::Video, &["avi"], &["video/x-msvideo"]);
        add(Family::Video, &["3gp"], &["video/3gpp"]);
        add(Family::Video, &["mpg", "mpeg"], &["video/mpeg"]);
        add(Family::Video, &["flv"], &["video/x-flv"]);
        add(Family::Video, &["ts"], &["video/mp2t"]);

        add(
            Family::Archive,
            &["zip"],
            &["application/zip", "application/x-zip-compressed"],
        );
        add(
            Family::Archive,
            &["rar"],
            &["application/vnd.rar", "application/x-rar-compressed"],
        );
        add(Family::Archive, &["7z"], &["application/x-7z-compressed"]);
        add(
            Family::Archive,
            &["gz", "tgz"],
            &["application/gzip", "application/x-gzip"],
        );
        add(Family::Archive, &["tar"], &["application/x-tar"]);

        add(Family::Data, &["json"], &["application/json"]);
        add(Family::Data, &["xml"], &["application/xml", "text/xml"]);
        add(Family::Data, &["csv"], &["text/csv"]);
        table
    })
}

fn lookup(mime: &str) -> Option<&'static MimeExt> {
    mime_exts()
        .iter()
        .find(|(key, _)| *key == mime)
        .map(|(_, value)| value)
}

/// 上游 `SCRIPT_EXTS`：服务器脚本扩展名，永远不视为文件自身扩展名。
const SCRIPT_EXTS: &[&str] = &[
    "php", "asp", "aspx", "jsp", "cgi", "pl", "py", "do", "action", "ashx", "htm", "html",
];

fn is_replaceable(family: Family) -> bool {
    matches!(
        family,
        Family::Image | Family::Audio | Family::Video | Family::Document
    )
}

fn family_has_ext(family: Family, ext: &str) -> bool {
    mime_exts()
        .iter()
        .any(|(_, target)| target.family == family && target.exts.contains(&ext))
}

/// 上游 `REAL_EXT`：`[a-z][a-z0-9]{0,4}`。
fn is_real_ext(ext: &str) -> bool {
    let mut chars = ext.chars();
    match chars.next() {
        Some(first) if first.is_ascii_lowercase() => {}
        _ => return false,
    }
    let rest: Vec<char> = chars.collect();
    rest.len() <= 4
        && rest
            .iter()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit())
}

/// 上游 `fixExtension(name, contentType, replace)`：给按原样保存的文件名补/换与 Content-Type
/// 匹配的扩展名。泛化或未知类型、已匹配的扩展名保持不变。
pub fn fix_extension(name: &str, content_type: Option<&str>, replace: bool) -> String {
    let Some(content_type) = content_type else {
        return name.to_string();
    };
    let mime = content_type
        .split(';')
        .next()
        .unwrap_or("")
        .trim()
        .to_ascii_lowercase();
    if mime.is_empty() {
        return name.to_string();
    }
    let Some(target) = lookup(&mime) else {
        return name.to_string();
    };
    let ext = get_extension(name).map(|e| e.trim_start_matches('.').to_ascii_lowercase());
    if let Some(ext) = ext.as_deref() {
        if target.exts.contains(&ext) {
            return name.to_string();
        }
    }
    let add = target.exts[0];
    match ext.as_deref() {
        None => return format!("{name}.{add}"),
        Some(ext) if SCRIPT_EXTS.contains(&ext) || !is_real_ext(ext) => {
            return format!("{name}.{add}");
        }
        _ => {}
    }
    if replace && is_replaceable(target.family) {
        if let Some(ext) = ext.as_deref() {
            if family_has_ext(target.family, ext) {
                return format!("{}.{}", get_file_name_without_extension(name), add);
            }
        }
    }
    name.to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fixes_missing_script_and_wrong_same_family_extensions() {
        assert_eq!(fix_extension("movie", Some("video/mp4"), true), "movie.mp4");
        assert_eq!(
            fix_extension("movie.m4v", Some("video/mp4"), true),
            "movie.m4v"
        );
        assert_eq!(
            fix_extension("image.php", Some("video/mp4"), true),
            "image.php.mp4"
        );
        assert_eq!(
            fix_extension("IMG.08.01", Some("video/mp4"), true),
            "IMG.08.01.mp4"
        );
        assert_eq!(
            fix_extension("photo.jpg", Some("image/webp"), true),
            "photo.webp"
        );
        assert_eq!(
            fix_extension("photo.jpg", Some("image/webp"), false),
            "photo.jpg"
        );
        assert_eq!(
            fix_extension("archive.jar", Some("application/zip"), true),
            "archive.jar"
        );
        assert_eq!(
            fix_extension("blob", Some("application/octet-stream"), true),
            "blob"
        );
        assert_eq!(fix_extension("blob", None, true), "blob");
        assert_eq!(
            fix_extension("x.bin", Some(" Video/MP4 ; charset=utf-8 "), true),
            "x.bin"
        );
    }
}
