//! 逐行移植自 JDownloader 2 `src/jd/plugins/Plugin.java` 的文件名/扩展名纯逻辑：
//! `extractFileNameFromURL`、`getFileNameExtensionFromString`、`getFileNameExtensionFromURL`、
//! `correctOrApplyFileNameExtension`、`allowFileNameExtension`、`applyFilenameExtension`、
//! `getFileNameFromURL`。依赖 `filetype.rs` 中完整移植的 `CompiledFiletypeFilter`。
//! 上游 Copyright (C) JD-Team support@jdownloader.org（GPL-3.0，按 AGPL-3.0-or-later 兼容移植）。

use super::filetype::{FiletypeExtension, FiletypeGroup};

/// 对应 `Encoding.htmlOnlyDecode` 的常见实体单次解码（含数字实体）。
pub fn html_only_decode(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut rest = input;
    while let Some(amp) = rest.find('&') {
        out.push_str(&rest[..amp]);
        let tail = &rest[amp..];
        if let Some(semi) = tail.find(';') {
            let entity = &tail[1..semi];
            let decoded = match entity {
                "amp" => Some('&'),
                "lt" => Some('<'),
                "gt" => Some('>'),
                "quot" => Some('"'),
                "apos" => Some('\''),
                "nbsp" => Some('\u{a0}'),
                _ if entity.starts_with("#x") || entity.starts_with("#X") => {
                    u32::from_str_radix(&entity[2..], 16)
                        .ok()
                        .and_then(char::from_u32)
                }
                _ if entity.starts_with('#') => {
                    entity[1..].parse::<u32>().ok().and_then(char::from_u32)
                }
                _ => None,
            };
            if let Some(ch) = decoded {
                out.push(ch);
                rest = &tail[semi + 1..];
                continue;
            }
        }
        out.push('&');
        rest = &tail[1..];
    }
    out.push_str(rest);
    out
}

/// 对应 `URLEncode.decodeURIComponent`（保留 '+' 字面量，非法 UTF-8 以替换符容错）。
fn decode_uri_component(input: &str) -> String {
    percent_encoding::percent_decode_str(input)
        .decode_utf8_lossy()
        .into_owned()
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DecodedCandidate {
    pub encoding: String,
    pub value: String,
}

fn wrong_encoding_level(value: &str) -> usize {
    value
        .chars()
        .filter(|&ch| {
            if ch == '\u{FFFD}' || ch == '\u{2BD1}' {
                true
            } else if ('\u{0080}'..='\u{00FF}').contains(&ch) && !ch.is_alphabetic() {
                true
            } else {
                ('\u{2500}'..='\u{257F}').contains(&ch)
            }
        })
        .count()
}

/// 对应 `Plugin.decodeURIComponentFindBestEncoding(String urlCoded, String... tryEncodings)`：
/// 依次按 UTF-8、cp1251、ISO-8859-5、KOI8-R（以及前置的 tryEncodings）解码，
/// 追加 US_ASCII，按错编码特征字符数量稳定排序。
pub fn decode_uri_component_find_best_encoding(
    url_coded: Option<&str>,
    try_encodings: &[&str],
) -> Option<Vec<DecodedCandidate>> {
    let url_coded = url_coded?;
    if url_coded.is_empty() {
        return None;
    }
    let mut encodings = vec![
        "UTF-8".to_string(),
        "cp1251".to_string(),
        "ISO-8859-5".to_string(),
        "KOI8-R".to_string(),
    ];
    for try_encoding in try_encodings {
        if !encodings.iter().any(|item| item == try_encoding) {
            encodings.insert(0, (*try_encoding).to_string());
        }
    }
    let bytes: Vec<u8> = percent_encoding::percent_decode_str(url_coded).collect();
    let mut results = Vec::new();
    for encoding_name in encodings {
        let encoding = match encoding_name.as_str() {
            "UTF-8" => Some(encoding_rs::UTF_8),
            "cp1251" => Some(encoding_rs::WINDOWS_1251),
            "ISO-8859-5" => Some(encoding_rs::ISO_8859_5),
            "KOI8-R" => Some(encoding_rs::KOI8_R),
            _ => encoding_rs::Encoding::for_label(encoding_name.as_bytes()),
        };
        let Some(encoding) = encoding else {
            continue;
        };
        let (value, _, _) = encoding.decode(&bytes);
        results.push(DecodedCandidate {
            encoding: encoding_name,
            value: value.into_owned(),
        });
    }
    // 与上游 ENCODING.ASCII7BIT 近似：原始字节按 7bit 截断后 US-ASCII 容错解码。
    let ascii: Vec<u8> = bytes.iter().map(|byte| byte & 0x7F).collect();
    results.push(DecodedCandidate {
        encoding: "US_ASCII".to_string(),
        value: String::from_utf8_lossy(&ascii).into_owned(),
    });
    results.sort_by_key(|candidate| wrong_encoding_level(&candidate.value));
    if results.is_empty() {
        None
    } else {
        Some(results)
    }
}

/// 对应 `SimpleFTP.BestEncodingGuessingURLDecode(String urlCoded)`。
pub fn best_encoding_url_decode(url_coded: &str) -> String {
    decode_uri_component_find_best_encoding(Some(url_coded), &[])
        .and_then(|mut results| {
            if results.is_empty() {
                None
            } else {
                Some(results.remove(0).value)
            }
        })
        .unwrap_or_else(|| url_coded.to_string())
}

/// 对应 `Plugin.extractFileNameFromURL(String filename)`。
pub fn extract_file_name_from_url(filename: Option<&str>) -> Option<String> {
    let mut ret = filename?;
    if ret.is_empty() {
        return None;
    }
    if let Some(query_index) = ret.find('?') {
        ret = &ret[..query_index];
    }
    if let Some(anchor_index) = ret.find('#') {
        ret = &ret[..anchor_index];
    }
    let decoded = decode_uri_component(ret);
    let file_index = decoded
        .rfind('/')
        .into_iter()
        .chain(decoded.rfind('\\'))
        .max();
    let name = match file_index {
        Some(index) => &decoded[index + 1..],
        None => &decoded[..],
    };
    Some(html_only_decode(name))
}

/// 对应 `Plugin.getFileNameExtensionFromString(String filename, String failover)`。
pub fn get_file_name_extension_from_string(
    filename: Option<&str>,
    failover: Option<&str>,
) -> Option<String> {
    let ret = filename.and_then(|name| extract_file_name_from_url(Some(name)));
    match ret.as_deref().and_then(|name| name.rfind('.')) {
        Some(last_index) => ret.map(|name| name[last_index..].to_string()),
        None => failover.map(ToString::to_string),
    }
}

/// Java `new URL(url).getPath()` 的等价子集（含 scheme://authority，截断 query/ref）。
fn java_url_path(url: &str) -> Option<&str> {
    let scheme_end = url.find("://")?;
    let scheme = &url[..scheme_end];
    if scheme.is_empty()
        || !scheme.chars().enumerate().all(|(i, ch)| {
            ch.is_ascii_alphabetic()
                || (i > 0 && (ch.is_ascii_digit() || matches!(ch, '+' | '-' | '.')))
        })
    {
        return None;
    }
    let after_scheme = &url[scheme_end + 3..];
    let path_start = match after_scheme.find('/') {
        Some(index) => index,
        None => return Some(""),
    };
    let path_tail = &after_scheme[path_start..];
    let path_end = path_tail
        .find(|ch| ch == '?' || ch == '#')
        .unwrap_or(path_tail.len());
    Some(&path_tail[..path_end])
}

/// 对应 `Plugin.getFileNameFromURL(URL url)`。
pub fn file_name_from_url(url: &str) -> Option<String> {
    extract_file_name_from_url(java_url_path(url))
}

/// 对应 `Plugin.getFileNameExtensionFromURL(String url, String failover)`。
pub fn get_file_name_extension_from_url(url: &str, failover: Option<&str>) -> Option<String> {
    match java_url_path(url) {
        Some(path) => get_file_name_extension_from_string(Some(path), failover),
        None => failover.map(ToString::to_string),
    }
}

fn ends_with_case_insensitive(value: &str, suffix: &str) -> bool {
    value
        .to_ascii_lowercase()
        .ends_with(&suffix.to_ascii_lowercase())
}

/// 对应 `Plugin.allowFileNameExtension(String filenameOrg, CompiledFiletypeExtension filetypeOld, CompiledFiletypeExtension filetypeNew)`。
pub fn allow_file_name_extension(
    filename_org: &str,
    filetype_old: Option<FiletypeExtension>,
    filetype_new: Option<FiletypeExtension>,
) -> bool {
    match (filetype_old, filetype_new) {
        (None, Some(new)) => {
            if !filename_org.contains('.') {
                // no extension at all
                new.group != FiletypeGroup::Executable
            } else {
                // unknown extension, only allow Audio/Video/Images
                allow_file_name_extension(filename_org, Some(new), Some(new))
            }
        }
        (Some(old), Some(new)) => {
            matches!(
                old.group,
                FiletypeGroup::Video | FiletypeGroup::Image | FiletypeGroup::Audio
            ) && new.group == old.group
        }
        _ => false,
    }
}

/// 对应 `Plugin.correctOrApplyFileNameExtension(String filenameOrg, String newExtension, URLConnectionAdapter connection)`。
/// `connection_extension` 对应 `getExtensionFromConnection(connection)` 的结果（connection 为 null 或解析失败传 None）。
pub fn correct_or_apply_filename_extension(
    filename_org: Option<&str>,
    new_extension: Option<&str>,
    connection_extension: Option<&str>,
) -> Option<String> {
    let filename = filename_org?;
    let effective = match connection_extension {
        Some(extension) => extension,
        None => match new_extension {
            Some(extension) => extension,
            None => return Some(filename.to_string()),
        },
    };
    if effective.is_empty() {
        return Some(filename.to_string());
    }
    let new_extension = if effective.starts_with('.') {
        effective.to_string()
    } else {
        format!(".{effective}")
    };
    let filetype_new = FiletypeExtension::filter_interface(Some(&new_extension));
    if !filename.contains('.') {
        if allow_file_name_extension(filename, None, filetype_new) {
            return Some(format!("{filename}{new_extension}"));
        }
        return Some(filename.to_string());
    }
    if ends_with_case_insensitive(filename, &new_extension) {
        return Some(filename.to_string());
    }
    let Some(filetype_new) = filetype_new else {
        return Some(filename.to_string());
    };
    let last_index = filename.rfind('.')?;
    if last_index >= filename.len() {
        return Some(filename.to_string());
    }
    let current_file_extension = &filename[last_index..];
    if current_file_extension.is_empty() {
        return Some(filename.to_string());
    }
    let filetype_old = FiletypeExtension::filter_interface(Some(current_file_extension));
    match filetype_old {
        None => {
            if allow_file_name_extension(filename, None, Some(filetype_new)) {
                Some(format!("{filename}{new_extension}"))
            } else {
                Some(filename.to_string())
            }
        }
        Some(_old) if filetype_new.is_valid_extension(current_file_extension) => {
            Some(filename.to_string())
        }
        Some(old) => {
            if allow_file_name_extension(filename, Some(old), Some(filetype_new)) {
                Some(format!("{}{new_extension}", &filename[..last_index]))
            } else {
                Some(filename.to_string())
            }
        }
    }
}

/// 对应 `Plugin.applyFilenameExtension(String filenameOrg, String newExtension)`。
pub fn apply_filename_extension(
    filename_org: Option<&str>,
    new_extension: Option<&str>,
) -> Option<String> {
    let filename = filename_org?;
    let extension = new_extension?;
    if extension.is_empty() {
        return Some(filename.to_string());
    }
    let new_extension = if extension.starts_with('.') {
        extension.to_string()
    } else {
        format!(".{extension}")
    };
    if ends_with_case_insensitive(filename, &new_extension) {
        return Some(filename.to_string());
    }
    if !filename.contains('.') {
        return Some(format!("{filename}{new_extension}"));
    }
    let last_index = filename.rfind('.')?;
    let current_file_extension = &filename[last_index..];
    let filetype_old = FiletypeExtension::filter_interface(Some(current_file_extension));
    let Some(filetype_old) = filetype_old else {
        return Some(format!("{filename}{new_extension}"));
    };
    let filetype_new = FiletypeExtension::filter_interface(Some(&new_extension));
    if let Some(filetype_new) = filetype_new {
        if filetype_new.is_valid_extension(current_file_extension) {
            return Some(filename.to_string());
        } else if filetype_new.is_same_extension_group(&filetype_old) {
            return Some(format!("{}{new_extension}", &filename[..last_index]));
        }
    }
    Some(format!("{filename}{new_extension}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn extract_file_name_cuts_query_anchor_decodes_and_html_decodes() {
        assert_eq!(
            extract_file_name_from_url(Some(
                "https://example.com/a/%E4%B8%AD%E6%96%87%20file.mp4?token=1#frag"
            )),
            Some("中文 file.mp4".to_string())
        );
        assert_eq!(
            extract_file_name_from_url(Some(r"C:\dir\report&amp;final.pdf#x")),
            Some("report&final.pdf".to_string())
        );
        // 上游先截断 '#' 锚点再 HTML 解码：文件名里的数字实体被当作锚点截断。
        assert_eq!(
            extract_file_name_from_url(Some("a/b/&#x4E2D;&#25991;.txt")),
            Some("&".to_string())
        );
        assert_eq!(html_only_decode("&#x4E2D;&#25991;.txt"), "中文.txt");
        assert_eq!(
            extract_file_name_from_url(Some("a/plus+kept.bin")),
            Some("plus+kept.bin".to_string())
        );
        assert_eq!(
            extract_file_name_from_url(Some("a/%26amp%3B%24.txt")),
            Some("&$.txt".to_string())
        );
        assert_eq!(extract_file_name_from_url(Some("")), None);
        assert_eq!(best_encoding_url_decode("%E4%B8%AD.txt"), "中.txt");
        let fallback = best_encoding_url_decode("%C3%28.bin");
        assert_eq!(fallback, "Г(.bin");
        let candidates = decode_uri_component_find_best_encoding(Some("%E4%B8%AD"), &[]);
        assert_eq!(candidates.unwrap()[0].encoding, "UTF-8");
        assert_eq!(decode_uri_component_find_best_encoding(Some(""), &[]), None);
        assert_eq!(
            decode_uri_component_find_best_encoding(Some("abc"), &["UTF-8"])
                .unwrap()
                .len(),
            5
        );
        assert_eq!(extract_file_name_from_url(None), None);
        assert_eq!(
            extract_file_name_from_url(Some("https://example.com/")),
            Some(String::new())
        );
    }

    #[test]
    fn extension_from_string_and_url_matches_plugin() {
        assert_eq!(
            get_file_name_extension_from_string(Some("dir/a.tar.gz?x=1"), Some(".bin")),
            Some(".gz".to_string())
        );
        assert_eq!(
            get_file_name_extension_from_string(Some("noext"), Some(".bin")),
            Some(".bin".to_string())
        );
        assert_eq!(
            get_file_name_extension_from_string(None, Some(".bin")),
            Some(".bin".to_string())
        );
        assert_eq!(
            get_file_name_extension_from_string(Some("noext"), None),
            None
        );
        assert_eq!(
            file_name_from_url("https://example.com/dir/My%20Video.mp4?x=1#t"),
            Some("My Video.mp4".to_string())
        );
        assert_eq!(
            get_file_name_extension_from_url("https://example.com/a/b.MKV?raw=1", Some(".bin")),
            Some(".MKV".to_string())
        );
        assert_eq!(
            get_file_name_extension_from_url("not a url", Some(".bin")),
            Some(".bin".to_string())
        );
        assert_eq!(java_url_path("http://host"), Some(""));
        assert_eq!(java_url_path("mailto:a@b"), None);
    }

    #[test]
    fn correct_or_apply_blocks_executables_and_protects_known_groups() {
        // 无扩展名：视频/音频/图片/文档可加，可执行文件被拦截。
        assert_eq!(
            correct_or_apply_filename_extension(Some("movie"), Some(".mp4"), None).as_deref(),
            Some("movie.mp4")
        );
        assert_eq!(
            correct_or_apply_filename_extension(Some("movie"), Some(".exe"), None).as_deref(),
            Some("movie")
        );
        assert_eq!(
            correct_or_apply_filename_extension(Some("movie"), Some("exe"), None).as_deref(),
            Some("movie")
        );
        // 连接头给出的扩展名覆盖入参（如 Content-Disposition 给 .mkv，预期 .mp4）。
        assert_eq!(
            correct_or_apply_filename_extension(Some("movie.mp4"), Some(".mp4"), Some(".mkv"))
                .as_deref(),
            Some("movie.mkv")
        );
        // 同组替换：video 的 .mp4 → .mkv；already target 保持。
        assert_eq!(
            correct_or_apply_filename_extension(Some("movie.mp4"), Some(".mkv"), None).as_deref(),
            Some("movie.mkv")
        );
        assert_eq!(
            correct_or_apply_filename_extension(Some("movie.MKV"), Some(".mkv"), None).as_deref(),
            Some("movie.MKV")
        );
        // 旧类型已知且不同组：不篡改。
        assert_eq!(
            correct_or_apply_filename_extension(Some("book.pdf"), Some(".mp4"), None).as_deref(),
            Some("book.pdf")
        );
        assert_eq!(
            correct_or_apply_filename_extension(Some("setup.exe"), Some(".pdf"), None).as_deref(),
            Some("setup.exe")
        );
        // 未知扩展名：追加（仅 Audio/Video/Image 新类型放行）。
        assert_eq!(
            correct_or_apply_filename_extension(Some("blob.unknown"), Some(".mp4"), None)
                .as_deref(),
            Some("blob.unknown.mp4")
        );
        assert_eq!(
            correct_or_apply_filename_extension(Some("blob.unknown"), Some(".pdf"), None)
                .as_deref(),
            Some("blob.unknown")
        );
        // 未知新类型：不追加也不替换。
        assert_eq!(
            correct_or_apply_filename_extension(Some("blob.bin"), Some(".weird"), None).as_deref(),
            Some("blob.bin")
        );
        // 空扩展名/null 文件名、OGG/OGA 别名。
        assert_eq!(
            correct_or_apply_filename_extension(Some("a.txt"), Some(""), None).as_deref(),
            Some("a.txt")
        );
        assert_eq!(
            correct_or_apply_filename_extension(None, Some(".mp4"), None),
            None
        );
        // 上游 currentFileExtension 带前导点传给 isValidExtension，OGG/OGA 别名匹配不到，
        // 因此走同组替换：sound.ogg → sound.oga。
        assert_eq!(
            correct_or_apply_filename_extension(Some("sound.ogg"), Some(".oga"), None).as_deref(),
            Some("sound.oga")
        );
    }

    #[test]
    fn apply_filename_extension_matches_plugin() {
        assert_eq!(
            apply_filename_extension(Some("movie.mp4"), Some(".mkv")).as_deref(),
            Some("movie.mkv")
        );
        assert_eq!(
            apply_filename_extension(Some("movie.mp4"), Some("mp4")).as_deref(),
            Some("movie.mp4")
        );
        assert_eq!(
            apply_filename_extension(Some("noext"), Some(".mp4")).as_deref(),
            Some("noext.mp4")
        );
        assert_eq!(
            apply_filename_extension(Some("file.unknownext"), Some(".mp4")).as_deref(),
            Some("file.unknownext.mp4")
        );
        assert_eq!(
            apply_filename_extension(Some("file.pdf"), Some(".mp4")).as_deref(),
            Some("file.pdf.mp4")
        );
        assert_eq!(
            apply_filename_extension(Some("file.pdf"), Some(".bin")).as_deref(),
            Some("file.pdf.bin")
        );
        assert_eq!(apply_filename_extension(None, Some(".mp4")), None);
        assert_eq!(
            apply_filename_extension(Some("file.mp4"), Some("")).as_deref(),
            Some("file.mp4")
        );
    }
}
