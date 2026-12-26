//! 逐行移植自 JDownloader 2 `src/jd/plugins/Plugin.java` 的文件名/扩展名纯逻辑：
//! `extractFileNameFromURL`、`getFileNameExtensionFromString`、`getFileNameExtensionFromURL`、
//! `correctOrApplyFileNameExtension`、`allowFileNameExtension`、`applyFilenameExtension`、
//! `getFileNameFromURL`、`parseDispositionHeader`（自动修编码）、`getExtensionFromConnection`。
//! 依赖 `filetype.rs` 中完整移植的 `CompiledFiletypeFilter`。
//! 上游 Copyright (C) JD-Team support@jdownloader.org（GPL-3.0，按 AGPL-3.0-or-later 兼容移植）。

use std::collections::HashMap;

use regex::Regex;

use super::contract::{DownloadLink, HostPlugin, HostPluginRegistry};
use super::filetype::{FiletypeExtension, FiletypeGroup};
use super::hash::{HashInfo, HashType};
use super::headers::{parse_disposition_header, DispositionHeader};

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

/// 对应 `Plugin.buildHostsPatternPart(String[] domains)`：
/// 返回 `(?:\Qdomain1\E|\Qdomain2\E)`；Rust 侧用 `regex::escape` 产生等价字面量匹配。
pub fn build_hosts_pattern_part(domains: &[String]) -> String {
    let mut pattern = String::from("(?:");
    for (index, domain) in domains.iter().enumerate() {
        if index > 0 {
            pattern.push('|');
        }
        pattern.push_str(&regex::escape(domain));
    }
    pattern.push(')');
    pattern
}

/// 对应 `Plugin.getMappedHost(List<String[]> pluginDomains, String host)`：
/// 忽略大小写命中任一域名后返回该组首个域名（插件主域名），否则 null。
pub fn get_mapped_host(plugin_domains: &[Vec<String>], host: &str) -> Option<String> {
    for domains in plugin_domains {
        if domains
            .iter()
            .any(|domain| equals_ignore_case(domain, host))
        {
            return domains.first().cloned();
        }
    }
    None
}

/// 对应 `Plugin.buildAnnotationNames(List<String[]> pluginDomains)`：取每组首个域名。
pub fn build_annotation_names(plugin_domains: &[Vec<String>]) -> Vec<String> {
    plugin_domains
        .iter()
        .filter_map(|domains| domains.first().cloned())
        .collect()
}

/// 对应 `Plugin.buildSupportedNames(List<String[]> pluginDomains)`：
/// 以 `host` 大小写不敏感匹配组首域名并返回该组全部域名；未命中对应上游 `WTFException`，返回 None。
pub fn build_supported_names(plugin_domains: &[Vec<String>], host: &str) -> Option<Vec<String>> {
    plugin_domains
        .iter()
        .find(|domains| {
            domains
                .first()
                .is_some_and(|first| equals_ignore_case(first, host))
        })
        .cloned()
}

/// 对应 `Plugin.getExtensionFromMimeTypeStatic(String contentType)`：
/// 使用 `CompiledFiletypeFilter.getByMimeType(contentType)` 的首个条目的扩展名。
pub fn get_extension_from_mime_type_static(content_type: Option<&str>) -> Option<String> {
    let content_type = content_type?;
    super::filetype::FiletypeExtension::extension_from_mime_type(content_type)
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

/// 对应 `Plugin.parseDispositionHeader(URLConnectionAdapter)`：先走 `HTTPConnectionUtils`
/// 解析；仅当 encoding 为空、filename 非空且含 `%` 时调用 `decodeURIComponentFindBestEncoding`，
/// 命中候选则用最佳候选的文本与编码（上游 `AutoDispositionHeader`）替换，否则保留原对象。
pub fn parse_disposition_header_auto(header: Option<&str>) -> Option<DispositionHeader> {
    let mut ret = parse_disposition_header(header)?;
    let Some(filename) = ret.filename.as_deref() else {
        return Some(ret);
    };
    if ret.encoding.is_some() || filename.is_empty() || !filename.contains('%') {
        return Some(ret);
    }
    if let Some(mut results) = decode_uri_component_find_best_encoding(Some(filename), &[]) {
        if !results.is_empty() {
            let best = results.remove(0);
            ret.filename = Some(best.value);
            ret.encoding = Some(best.encoding);
        }
    }
    Some(ret)
}

/// 对应 `Plugin.getFileNameFromDispositionHeader(URLConnectionAdapter)`（deprecated static）：
/// 自动修编码解析后返回 filename，无 disposition 返回 None。
pub fn get_file_name_from_disposition_header(header: Option<&str>) -> Option<String> {
    parse_disposition_header_auto(header).and_then(|disposition| disposition.filename)
}

/// 对应 `Plugin.getExtensionFromConnection(URLConnectionAdapter)`：依次尝试
/// disposition filename 的扩展名 → MIME 类型映射 → URL path 的扩展名；
/// `disposition_filename` 传 `None` 表示连接无该头，`url_path` 传 `None` 表示无连接。
pub fn get_extension_from_connection(
    disposition_filename: Option<&str>,
    content_type: Option<&str>,
    url_path: Option<&str>,
) -> Option<String> {
    let mut ret = None;
    if let Some(file_name) = disposition_filename {
        ret = get_file_name_extension_from_string(Some(file_name), None);
    }
    if ret.is_none() {
        ret = content_type.and_then(FiletypeExtension::extension_from_mime_type);
    }
    if ret.is_none() {
        ret = url_path.and_then(|path| get_file_name_extension_from_string(Some(path), None));
    }
    ret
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

/// 对应 `PluginForHost.autoFilenameCorrection(...)`：网盘镜像文件名自动纠错。
/// 上游 `cache` 仅用于复用正则/字符替换结果，省略后输出完全一致。
pub fn auto_filename_correction(
    plugin: &dyn HostPlugin,
    original_filename: &str,
    download_link: &DownloadLink,
    links: &[DownloadLink],
    registry: &HostPluginRegistry,
) -> Option<String> {
    let patterns = [
        Regex::new(r"(?i)^(.*)(\.pa?r?t?\.?[0-9]+.*?\.rar)$").ok()?,
        Regex::new(r"(?i)^(.*)(\..*?)$").ok()?,
    ];
    let mut split_name: Option<(String, String)> = None;
    let mut pattern_index: Option<usize> = None;
    for (index, pattern) in patterns.iter().enumerate() {
        if let Some(captures) = pattern.captures(original_filename) {
            if let (Some(name), Some(extension)) = (captures.get(1), captures.get(2)) {
                split_name = Some((name.as_str().to_string(), extension.as_str().to_string()));
                pattern_index = Some(index);
                break;
            }
        }
    }
    let (file_stem, file_ext) =
        split_name.unwrap_or_else(|| split_file_name_fallback(original_filename));
    let filtered_name = plugin.filter_package_id(&file_stem);
    let original_replaces = plugin.filename_replace_map().to_vec();
    let original_md5 = link_hash(download_link, HashType::Md5);
    let original_sha1 = link_hash(download_link, HashType::Sha1);
    let original_sha256 = link_hash(download_link, HashType::Sha256);

    for next in links {
        if std::ptr::eq(download_link, next) {
            continue;
        }
        if next.get_host() == plugin.host() {
            continue;
        }
        let prototype_name = next.get_name_set_by_plugin().to_string();
        if prototype_name == original_filename {
            continue;
        }
        if equals_ignore_case(&prototype_name, original_filename) {
            if let Some(fixed) = fix_case(original_filename, &prototype_name) {
                return Some(fixed);
            }
        }
        let prototype_split = if let Some(index) = pattern_index {
            patterns[index]
                .captures(&prototype_name)
                .and_then(|captures| captures.get(1).map(|m| m.as_str().to_string()))
        } else {
            Some(split_file_name_fallback(&prototype_name).0)
        };
        let Some(prototype_split) = prototype_split else {
            continue;
        };
        if file_stem == prototype_split {
            continue;
        }
        if plugin.is_hoster_manipulates_filenames()
            && file_stem.chars().count() == prototype_split.chars().count()
            && equals_ignore_case(&filtered_name, &plugin.filter_package_id(&prototype_split))
        {
            let prototype_replaces: Vec<char> = next
                .get_default_plugin_host()
                .and_then(|host| registry.find_exact_host(host))
                .map(|next_plugin| next_plugin.filename_replace_map().to_vec())
                .unwrap_or_default();
            if let Some(new_name) = get_fixed_file_name(
                original_filename,
                &original_replaces,
                &prototype_split,
                &prototype_replaces,
            ) {
                let combined = format!("{new_name}{file_ext}");
                if let Some(case_fixed) = fix_case(&combined, &prototype_name) {
                    return Some(case_fixed);
                }
                return Some(combined);
            }
        }
        let mirror = |left: &Option<String>, right: Option<String>| matches!((left.as_deref(), right.as_deref()), (Some(a), Some(b)) if !a.is_empty() && equals_ignore_case(a, b));
        if mirror(&original_md5, link_hash(next, HashType::Md5))
            || mirror(&original_sha1, link_hash(next, HashType::Sha1))
            || mirror(&original_sha256, link_hash(next, HashType::Sha256))
        {
            return Some(next.name.clone());
        }
    }
    None
}

fn link_hash(link: &DownloadLink, hash_type: HashType) -> Option<String> {
    let info = link.get_hash_info()?;
    (info.hash_type() == hash_type).then(|| info.hash().to_string())
}

fn split_file_name_fallback(name: &str) -> (String, String) {
    match name.rfind('.') {
        Some(index) => (name[..index].to_string(), name[index..].to_string()),
        None => (name.to_string(), String::new()),
    }
}

fn equals_ignore_case(left: &str, right: &str) -> bool {
    left.to_lowercase() == right.to_lowercase()
}

/// 对应 `PluginForHost.fixCase(...)`：按原型文件名修正大小写，数字位置允许保留原字符。
fn fix_case(original_filename: &str, prototype_name: &str) -> Option<String> {
    let equal = original_filename == prototype_name;
    let original_chars: Vec<char> = original_filename.chars().collect();
    let prototype_chars: Vec<char> = prototype_name.chars().collect();
    if original_chars.len() != prototype_chars.len() {
        return None;
    }
    let mut out = String::with_capacity(prototype_name.len());
    for (original, prototype) in original_chars.iter().zip(prototype_chars.iter()) {
        if original.to_lowercase().eq(prototype.to_lowercase()) {
            if equal {
                if original.is_uppercase() {
                    out.push(*original);
                } else {
                    out.push(*prototype);
                }
            } else {
                out.push(*prototype);
            }
        } else if original.is_ascii_digit() {
            out.push(*original);
        } else {
            return None;
        }
    }
    Some(out)
}

/// 对应 `PluginForHost.getFixedFileName(...)`：仅替换在替换表中的字符位置。
/// 保留上游原判断 `foundOriginal.isEmpty && foundOriginal.isEmpty` 的行为（原文件未命中替换表直接失败）。
fn get_fixed_file_name(
    original_filename: &str,
    original_replaces: &[char],
    prototype_name: &str,
    prototype_replaces: &[char],
) -> Option<String> {
    if original_replaces.is_empty() && prototype_replaces.is_empty() {
        return None;
    }
    let found_original: Vec<char> = original_replaces
        .iter()
        .copied()
        .filter(|ch| original_filename.contains(*ch))
        .collect();
    let found_prototype: Vec<char> = prototype_replaces
        .iter()
        .copied()
        .filter(|ch| prototype_name.contains(*ch))
        .collect();
    if found_original.is_empty() {
        return None;
    }
    let mut out = String::with_capacity(prototype_name.len());
    for (index, prototype_char) in prototype_name.chars().enumerate() {
        let original_char = original_filename.chars().nth(index)?;
        if !original_char
            .to_lowercase()
            .eq(prototype_char.to_lowercase())
        {
            if found_original.contains(&original_char) {
                out.push(prototype_char);
                continue;
            }
            if found_prototype.contains(&prototype_char) {
                out.push(original_char);
                continue;
            }
            return None;
        }
        out.push(original_char);
    }
    Some(out)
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

    struct CorrectionHost {
        descriptor: crate::engines::jdownloader::contract::HostPluginDescriptor,
        manipulates: bool,
        replaces: Vec<char>,
    }

    impl HostPlugin for CorrectionHost {
        fn descriptor(&self) -> &crate::engines::jdownloader::contract::HostPluginDescriptor {
            &self.descriptor
        }

        fn request_file_information(
            &self,
            _link: &mut DownloadLink,
        ) -> Result<
            crate::engines::jdownloader::contract::AvailableStatus,
            crate::engines::jdownloader::contract::PluginException,
        > {
            Ok(crate::engines::jdownloader::contract::AvailableStatus::True)
        }

        fn handle_free(
            &self,
            _link: &mut DownloadLink,
        ) -> Result<(), crate::engines::jdownloader::contract::PluginException> {
            Ok(())
        }

        fn reset_download_link(&mut self, _link: &mut DownloadLink) {}

        fn is_hoster_manipulates_filenames(&self) -> bool {
            self.manipulates
        }

        fn filename_replace_map(&self) -> &[char] {
            &self.replaces
        }

        fn filter_package_id(&self, package_identifier: &str) -> String {
            package_identifier.replace('_', " ")
        }
    }

    #[test]
    fn auto_filename_correction_fixes_case_and_uses_mirror_metadata() {
        use crate::engines::jdownloader::contract::HostPluginDescriptor;
        let host = CorrectionHost {
            descriptor: HostPluginDescriptor {
                names: vec!["hoster".to_string()],
                urls: vec!["https://hoster/.*".to_string()],
                interface_version: 2,
                revision: "1".to_string(),
            },
            manipulates: true,
            replaces: vec!['_'],
        };
        let mut registry = HostPluginRegistry::new();
        registry.register(Box::new(CorrectionHost {
            descriptor: HostPluginDescriptor {
                names: vec!["mirror".to_string()],
                urls: vec!["https://mirror/.*".to_string()],
                interface_version: 2,
                revision: "1".to_string(),
            },
            manipulates: false,
            replaces: vec![' '],
        }));

        // 大小写差异：按原型文件名修正大小写。
        let mut link = DownloadLink::new("movie.mkv", "https://hoster/a", "hoster");
        link.set_final_file_name("MOVIE.mkv");
        let other = DownloadLink::new("Movie.mkv", "https://mirror/a", "otherhost");
        assert_eq!(
            auto_filename_correction(
                &host,
                "movie.mkv",
                &link,
                &[other.clone(), link.clone()],
                &registry
            ),
            Some("Movie.mkv".to_string())
        );

        // 替换表纠错：原文件用 '_'，原型用空格，修正为原型形式。
        let mut link = DownloadLink::new("a_b.mkv", "https://hoster/b", "hoster");
        link.set_final_file_name("a_b.mkv");
        let mut prototype = DownloadLink::new("a b.mkv", "https://mirror/b", "mirrorhost");
        prototype.set_final_file_name("a b.mkv");
        prototype.set_default_plugin_host(Some("mirror".to_string()));
        assert_eq!(
            auto_filename_correction(
                &host,
                "a_b.mkv",
                &link,
                &[prototype, link.clone()],
                &registry
            ),
            Some("a b.mkv".to_string())
        );

        // 相同摘要命中 100% 镜像：直接采用下一链接的展示文件名。
        let mut link = DownloadLink::new("same.bin", "https://hoster/c", "hoster");
        link.set_hash_info(Some(
            HashInfo::new_instance_safe(
                "ABCDEF0123456789ABCDEF0123456789",
                HashType::Md5,
                true,
                false,
            )
            .unwrap(),
        ));
        let mut mirror = DownloadLink::new("mirror-name.bin", "https://mirror/c", "mirrorhost");
        mirror.set_final_file_name("mirror-name.bin");
        mirror.set_hash_info(Some(
            HashInfo::new_instance_safe(
                "abcdef0123456789abcdef0123456789",
                HashType::Md5,
                true,
                false,
            )
            .unwrap(),
        ));
        assert_eq!(
            auto_filename_correction(&host, "same.bin", &link, &[mirror, link.clone()], &registry),
            Some("mirror-name.bin".to_string())
        );
    }
    #[test]
    fn disposition_header_auto_decode_and_connection_extension_helpers_match_upstream() {
        let decoded =
            parse_disposition_header_auto(Some("attachment; filename=\"caf%E9.txt\"")).unwrap();
        assert_eq!(decoded.filename.as_deref(), Some("cafй.txt"));
        assert_eq!(decoded.encoding.as_deref(), Some("cp1251"));
        let utf8 =
            parse_disposition_header_auto(Some("attachment; filename=\"%E4%B8%AD.txt\"")).unwrap();
        assert_eq!(utf8.filename.as_deref(), Some("中.txt"));
        assert_eq!(utf8.encoding.as_deref(), Some("UTF-8"));
        // encoding 已声明（charset）时不自动修编码。
        let with_encoding = parse_disposition_header_auto(Some(
            "attachment; filename=\"a%20b.txt\"; charset=UTF-8",
        ))
        .unwrap();
        assert_eq!(with_encoding.filename.as_deref(), Some("a%20b.txt"));
        assert_eq!(with_encoding.encoding.as_deref(), Some("UTF-8"));
        // 无百分号或无 filename 时保持原对象。
        let plain =
            parse_disposition_header_auto(Some("attachment; filename=\"plain.txt\"")).unwrap();
        assert_eq!(plain.filename.as_deref(), Some("plain.txt"));
        assert_eq!(plain.encoding, None);
        let missing_name = parse_disposition_header_auto(Some("attachment")).unwrap();
        assert_eq!(missing_name.filename, None);
        assert_eq!(parse_disposition_header_auto(None), None);
        assert_eq!(
            get_file_name_from_disposition_header(Some("attachment; filename=\"%E4%B8%AD.txt\"")),
            Some("中.txt".to_string())
        );
        assert_eq!(get_file_name_from_disposition_header(None), None);

        // disposition 扩展名优先于 MIME/URL；disposition 无扩展名时回退 MIME，再回退 URL。
        assert_eq!(
            get_extension_from_connection(
                Some("movie.mp4"),
                Some("video/webm"),
                Some("/path/file.bin")
            ),
            Some(".mp4".to_string())
        );
        assert_eq!(
            get_extension_from_connection(Some("readme"), Some("video/mp4"), Some("/p/x")),
            Some("mp4".to_string())
        );
        assert_eq!(
            get_extension_from_connection(None, Some("audio/mpeg"), Some("/p/file.bin")),
            Some("mp3".to_string())
        );
        assert_eq!(
            get_extension_from_connection(None, None, Some("/p/file.zip")),
            Some(".zip".to_string())
        );
        assert_eq!(get_extension_from_connection(None, None, None), None);
        assert_eq!(
            get_extension_from_connection(Some(""), Some(""), Some("/p/noext")),
            None
        );
    }
    #[test]
    fn plugin_static_domain_helpers_and_mime_extension_match_upstream() {
        let domains = vec![vec![
            "example.com".to_string(),
            "www.example.com".to_string(),
        ]];
        assert_eq!(
            build_hosts_pattern_part(&domains[0]),
            r"(?:example\.com|www\.example\.com)"
        );
        assert_eq!(build_hosts_pattern_part(&[]), "(?:)");
        assert_eq!(
            get_mapped_host(&domains, "WWW.Example.com"),
            Some("example.com".to_string())
        );
        assert_eq!(get_mapped_host(&domains, "other.com"), None);
        assert_eq!(build_annotation_names(&domains), vec!["example.com"]);
        assert_eq!(
            build_supported_names(&domains, "EXAMPLE.COM"),
            Some(domains[0].clone())
        );
        assert_eq!(build_supported_names(&domains, "other.com"), None);
        assert_eq!(
            get_extension_from_mime_type_static(Some("video/mp4")),
            Some("mp4".to_string())
        );
        assert_eq!(
            get_extension_from_mime_type_static(Some("application/x-7z-compressed")),
            Some("7z".to_string())
        );
        assert_eq!(get_extension_from_mime_type_static(Some("x/unknown")), None);
        assert_eq!(get_extension_from_mime_type_static(None), None);
    }
}
