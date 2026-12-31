//! Gopeed HTTP 响应解析：Content-Range、Content-Disposition 与文件名扩展。
//!
//! 逐行对应上游 `internal/protocol/http/helper.go` 的
//! `parseRangeResponse`/`validateRangeResponse`/`parseFilename` 一组函数。
//! 仅省略与当前 Windows HTTP 引擎无关的路径；行为与错误文案保持一致。

use std::path::Path;

pub const ERR_INVALID_RANGE_RESPONSE: &str = "invalid HTTP range response";

/// 上游 `parseRangeResponse`：只接受带已知总长度的单段 206。
pub fn parse_range_response(
    content_range: &str,
    content_length: Option<i64>,
) -> Result<(i64, i64, i64), String> {
    let fields: Vec<&str> = content_range.split_whitespace().collect();
    if fields.len() != 2 || !fields[0].eq_ignore_ascii_case("bytes") {
        return Err(format!(
            "{ERR_INVALID_RANGE_RESPONSE}: malformed Content-Range {content_range:?}"
        ));
    }

    let range_and_total: Vec<&str> = fields[1].split('/').collect();
    if range_and_total.len() != 2 {
        return Err(format!(
            "{ERR_INVALID_RANGE_RESPONSE}: malformed Content-Range {content_range:?}"
        ));
    }
    let bounds: Vec<&str> = range_and_total[0].split('-').collect();
    if bounds.len() != 2 {
        return Err(format!(
            "{ERR_INVALID_RANGE_RESPONSE}: malformed Content-Range {content_range:?}"
        ));
    }

    let start = bounds[0].parse::<i64>().map_err(|_| {
        format!("{ERR_INVALID_RANGE_RESPONSE}: malformed Content-Range {content_range:?}")
    })?;
    let end = bounds[1].parse::<i64>().map_err(|_| {
        format!("{ERR_INVALID_RANGE_RESPONSE}: malformed Content-Range {content_range:?}")
    })?;
    let total = range_and_total[1].parse::<i64>().map_err(|_| {
        format!("{ERR_INVALID_RANGE_RESPONSE}: malformed Content-Range {content_range:?}")
    })?;

    if start < 0 || end < start || total <= end {
        return Err(format!(
            "{ERR_INVALID_RANGE_RESPONSE}: malformed Content-Range {content_range:?}"
        ));
    }

    let expected_length = end - start + 1;
    if let Some(length) = content_length {
        if length >= 0 && length != expected_length {
            return Err(format!(
                "{ERR_INVALID_RANGE_RESPONSE}: Content-Length {length} does not match range length {expected_length}"
            ));
        }
    }

    Ok((start, end, total))
}

/// 上游 `validateRangeResponse`：请求区间、响应区间与资源总长度必须完全一致。
pub fn validate_range_response(
    content_range: &str,
    content_length: Option<i64>,
    requested_start: i64,
    requested_end: Option<i64>,
    total_size: i64,
) -> Result<(i64, i64), String> {
    let (start, end, total) = parse_range_response(content_range, content_length)?;
    if start != requested_start
        || requested_end
            .map(|value| value != end)
            .unwrap_or(end != total - 1)
    {
        return Err(format!(
            "{ERR_INVALID_RANGE_RESPONSE}: Content-Range {start}-{end} does not match requested range"
        ));
    }
    if total_size > 0 && total != total_size {
        return Err(format!(
            "{ERR_INVALID_RANGE_RESPONSE}: Content-Range total {total} does not match resource size {total_size}"
        ));
    }
    Ok((end - start + 1, total))
}

/// 上游 `parseFilename`：`filename*` 优先，其次 `filename`，最后回退解析。
pub fn parse_filename(content_disposition: &str) -> String {
    let extended = parse_filename_extended(content_disposition);
    if !extended.is_empty() {
        return extended;
    }

    let plain = disposition_param(content_disposition, "filename");
    if !plain.is_empty() {
        return decode_filename_param(strip_quotes(&plain));
    }

    parse_filename_fallback(content_disposition)
}

/// 上游 `appendFilenameExtension`：无可用扩展名时按 Content-Type 补一个。
pub fn append_filename_extension(filename: &str, content_type: &str) -> String {
    let media_type = mime_media_type(content_type);
    if media_type.is_empty() || media_type == "application/octet-stream" {
        return filename.to_string();
    }

    let extension = Path::new(filename)
        .extension()
        .map(|value| value.to_string_lossy().to_string())
        .unwrap_or_default();
    if extension.len() > 1 && extension.len() <= 20 {
        return filename.to_string();
    }

    if media_type == "text/plain" {
        return format!("{filename}.txt");
    }
    match mime_extension(&media_type) {
        Some(extension) => format!("{filename}.{extension}"),
        None => filename.to_string(),
    }
}

/// 上游 `mayConfirmRange` 的纯判定部分：200、正长度、没有显式 Accept-Ranges、
/// 且是普通 GET。调用方需保证该请求没有附加 Range 头。
pub fn may_confirm_range(
    status: u16,
    content_length: Option<i64>,
    accept_ranges: &str,
    method: &str,
    has_range_header: bool,
) -> bool {
    status == 200
        && content_length.map(|value| value > 0).unwrap_or(false)
        && accept_ranges.is_empty()
        && method.eq_ignore_ascii_case("GET")
        && !has_range_header
}

fn parse_filename_extended(content_disposition: &str) -> String {
    let mut value = disposition_param(content_disposition, "filename*");
    if value.is_empty() {
        return String::new();
    }
    // 上游 20ef9ed：规范要求 filename* 不带引号，但部分服务器会加，
    // 浏览器普遍接受，解析前去掉最外层双引号。
    if value.len() >= 2 && value.starts_with('"') && value.ends_with('"') {
        value = value[1..value.len() - 1].to_string();
    }

    // 上游 1.2.x：只接受 `charset'language'value` 三段式；先用 PathUnescape
    // 还原百分号字节，再按 charset 解码。ISO-8859-1 需要按字节映射，不能走
    // UTF-8 有损解码，否则扩展名里的西欧字符会变成替换符。
    let parts: Vec<&str> = value.splitn(3, '\'').collect();
    if parts.len() != 3 {
        return String::new();
    }
    let Some(bytes) = path_unescape_bytes(parts[2]) else {
        return String::new();
    };
    if parts[0].eq_ignore_ascii_case("iso-8859-1") {
        return bytes.iter().map(|byte| char::from(*byte)).collect();
    }
    if let Some(encoding) = charset_encoding(parts[0]) {
        let (decoded, _, _) = encoding.decode(&bytes);
        return decoded.into_owned();
    }
    String::from_utf8_lossy(&bytes).into_owned()
}

/// 上游 `htmlindex.Get` 的常用字符集映射：UTF-8 直接返回原文；其他标签交给
/// encoding_rs 按 HTML 标准解码。未知标签回落到 UTF-8。
fn charset_encoding(label: &str) -> Option<&'static encoding_rs::Encoding> {
    let label = label.trim();
    if label.is_empty() || label.eq_ignore_ascii_case("utf-8") || label.eq_ignore_ascii_case("utf8") {
        return None;
    }
    if label.eq_ignore_ascii_case("iso-8859-1") {
        // WHATWG htmlindex 把 ISO-8859-1 映射为 windows-1252；保留原有 Latin-1
        // 单字节语义可避免 0x80..0x9F 控制字符差异。
        return None;
    }
    encoding_rs::Encoding::for_label(label.as_bytes())
}

/// `url.PathUnescape` 的字节版：保留原始字节，供 Latin-1 等非 UTF-8 字符集解码。
fn path_unescape_bytes(value: &str) -> Option<Vec<u8>> {
    let mut bytes = Vec::with_capacity(value.len());
    let mut iter = value.bytes();
    while let Some(byte) = iter.next() {
        if byte != b'%' {
            bytes.push(byte);
            continue;
        }
        let high = iter.next()?;
        let low = iter.next()?;
        bytes.push((hex_digit(high)? << 4) | hex_digit(low)?);
    }
    Some(bytes)
}

fn strip_quotes(value: &str) -> &str {
    if value.len() >= 2 {
        let bytes = value.as_bytes();
        let first = bytes[0];
        let last = bytes[value.len() - 1];
        if (first == b'"' && last == b'"') || (first == b'\'' && last == b'\'') {
            return &value[1..value.len() - 1];
        }
    }
    value
}

fn parse_filename_fallback(content_disposition: &str) -> String {
    let mut value = disposition_param(content_disposition, "filename");
    if value.len() >= 2 {
        let first = value.as_bytes()[0];
        let last = value.as_bytes()[value.len() - 1];
        if (first == b'"' && last == b'"') || (first == b'\'' && last == b'\'') {
            value = value[1..value.len() - 1].to_string();
        }
    }
    decode_filename_param(&value)
}

/// 上游 `decodeFilenameParam`：HTML 实体、百分号解码，非 UTF-8 再尝试 GBK。
fn decode_filename_param(filename: &str) -> String {
    let unescaped = unescape_html_entities(filename);
    // 上游 decodeFilenameParam：RFC 2047 encoded-word 优先于百分号解码。
    if unescaped.starts_with("=?") {
        let normalized = unescaped.replace("=?UTF8?", "=?UTF-8?");
        if let Some(decoded) = decode_rfc2047_words(&normalized) {
            if decoded != normalized {
                return decoded;
            }
        }
    }
    let decoded = decode_path_unescape(&unescaped).unwrap_or(unescaped);
    if decoded.is_empty() {
        return decoded;
    }
    if std::str::from_utf8(decoded.as_bytes()).is_ok() {
        return decoded;
    }
    let (gbk, _, _) = encoding_rs::GBK.decode(decoded.as_bytes());
    if gbk.is_empty() {
        decoded
    } else {
        gbk.into_owned()
    }
}

/// 解码 MIME RFC 2047 头（`=?charset?B?...?=` / `=?charset?Q?...?=`）。
/// 对应上游 `mime.WordDecoder.DecodeHeader` 的常用子集：支持相邻 encoded-word
/// 间空白折叠，B 与 Q 编码，字符集走 encoding_rs（UTF-8/ASCII 直接解码）。
fn decode_rfc2047_words(input: &str) -> Option<String> {
    // 上游 `encodedWordReader`：UTF-8 别名保留原始字节，不单独校验每个 encoded-word，
    // 这样被拆到两个相邻 encoded-word 里的多字节字符也能拼回；未知字符集返回 None
    // 让调用方保留原字符串；Replacement 编码拒绝，避免文件名变成一串 U+FFFD。
    let mut output: Vec<u8> = Vec::with_capacity(input.len());
    let mut rest = input;
    let mut saw_word = false;
    while !rest.is_empty() {
        if let Some(after_start) = rest.strip_prefix("=?") {
            // RFC 2047：`=?charset?encoding?encoded-text?=`。不能直接找 `?=`，
            // 否则 Q 编码文本以 `=` 开头时（如 `?Q?=B2`）会把分隔用的 `?=` 误当结束符。
            let mut fields = after_start.splitn(3, '?');
            let charset = fields.next()?;
            let encoding = fields.next()?;
            let remainder = fields.next()?;
            let Some(end_marker) = remainder.find("?=") else {
                return None;
            };
            let text = &remainder[..end_marker];
            let bytes = match encoding {
                "B" | "b" => base64::Engine::decode(
                    &base64::engine::general_purpose::STANDARD,
                    text.replace([' ', '\t'], ""),
                )
                .ok()?,
                "Q" | "q" => {
                    let mut out = Vec::with_capacity(text.len());
                    let raw = text.as_bytes();
                    let mut index = 0;
                    while index < raw.len() {
                        match raw[index] {
                            b'_' => {
                                out.push(b' ');
                                index += 1;
                            }
                            b'=' if index + 2 < raw.len() => {
                                let high = hex_digit(raw[index + 1])?;
                                let low = hex_digit(raw[index + 2])?;
                                out.push((high << 4) | low);
                                index += 3;
                            }
                            byte => {
                                out.push(byte);
                                index += 1;
                            }
                        }
                    }
                    out
                }
                _ => return None,
            };
            if charset.eq_ignore_ascii_case("utf-8")
                || charset.eq_ignore_ascii_case("utf8")
                || charset.eq_ignore_ascii_case("us-ascii")
                || charset.eq_ignore_ascii_case("ascii")
            {
                output.extend_from_slice(&bytes);
            } else if charset.eq_ignore_ascii_case("iso-8859-1") {
                let decoded: String = bytes.iter().map(|byte| char::from(*byte)).collect();
                output.extend_from_slice(decoded.as_bytes());
            } else {
                let encoding = encoding_rs::Encoding::for_label(charset.as_bytes())?;
                if encoding == encoding_rs::REPLACEMENT {
                    return None;
                }
                let (decoded, _, _) = encoding.decode(&bytes);
                output.extend_from_slice(decoded.as_bytes());
            }
            saw_word = true;
            rest = &remainder[end_marker + 2..];
            // 相邻 encoded-word 之间的空白按 RFC 2047 折叠掉。
            let trimmed = rest.trim_start_matches([' ', '\t', '\r', '\n']);
            if trimmed.starts_with("=?") {
                rest = trimmed;
            }
            continue;
        }
        let (_, first) = rest.char_indices().next()?;
        let next = rest[first.len_utf8()..]
            .find("=?")
            .map(|index| first.len_utf8() + index)
            .unwrap_or(rest.len());
        output.extend_from_slice(rest[..next].as_bytes());
        rest = &rest[next..];
    }
    if !saw_word {
        return None;
    }
    String::from_utf8(output).ok()
}

fn decode_path_unescape(value: &str) -> Option<String> {
    path_unescape_bytes(value).map(|bytes| String::from_utf8_lossy(&bytes).into_owned())
}

fn hex_digit(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        b'A'..=b'F' => Some(byte - b'A' + 10),
        _ => None,
    }
}

/// 上游 `unescapeHTMLEntities`：单次从左到右替换，`&amp;lt;` 不会二次解码。
fn unescape_html_entities(value: &str) -> String {
    let entities = [
        ("&amp;", "&"),
        ("&lt;", "<"),
        ("&gt;", ">"),
        ("&quot;", "\""),
        ("&#39;", "'"),
        ("&apos;", "'"),
    ];
    let mut output = String::with_capacity(value.len());
    let mut index = 0;
    while index < value.len() {
        let rest = &value[index..];
        let matched = entities.iter().find(|(from, _)| rest.starts_with(*from));
        if let Some((from, replacement)) = matched {
            output.push_str(replacement);
            index += from.len();
            continue;
        }
        let ch = rest.chars().next().expect("index is on a char boundary");
        output.push(ch);
        index += ch.len_utf8();
    }
    output
}

/// 上游 `dispositionParam`：按参数名精确匹配，跳过带引号值中的分号。
fn disposition_param(content_disposition: &str, key: &str) -> String {
    let (_, mut params) = content_disposition.split_once(';').unwrap_or(("", ""));
    while !params.is_empty() {
        let Some((name, value)) = params.split_once('=') else {
            break;
        };
        if let Some(index) = name.find(';') {
            params = &params[index + 1..];
            continue;
        }

        let end = find_param_value_end(value).unwrap_or(value.len());
        if name.trim().eq_ignore_ascii_case(key) {
            return value[..end].trim().to_string();
        }
        if end == value.len() {
            break;
        }
        params = &value[end + 1..];
    }
    String::new()
}

fn find_param_value_end(value: &str) -> Option<usize> {
    let offset = value.len() - value.trim_start().len();
    param_value_end(&value[offset..]).map(|end| offset + end)
}

fn param_value_end(value: &str) -> Option<usize> {
    let value = value.trim();
    if value.is_empty() {
        return Some(0);
    }

    let first = value.as_bytes()[0];
    if first == b'"' || first == b'\'' {
        let quote = first;
        let bytes = value.as_bytes();
        let mut index = 1;
        while index < bytes.len() {
            if bytes[index] == b'\\' {
                index += 2;
                continue;
            }
            if bytes[index] == quote {
                let remaining = &value[index + 1..];
                return remaining.find(';').map(|semi| index + 1 + semi);
            }
            index += 1;
        }
        return None;
    }

    let bytes = value.as_bytes();
    for index in 0..bytes.len() {
        if bytes[index] == b';' {
            let mut is_entity = false;
            let mut cursor = index;
            while cursor > 0 && cursor + 10 > index {
                cursor -= 1;
                match bytes[cursor] {
                    b'&' => {
                        let chars = &value[cursor + 1..index];
                        if !chars.is_empty()
                            && chars
                                .chars()
                                .all(|ch| ch.is_ascii_alphanumeric() || ch == '#')
                        {
                            is_entity = true;
                        }
                        break;
                    }
                    b' ' | b'"' | b'\'' => break,
                    _ => {}
                }
            }
            if !is_entity {
                return Some(index);
            }
        }
    }
    None
}

fn mime_media_type(content_type: &str) -> String {
    content_type
        .split(';')
        .next()
        .unwrap_or("")
        .trim()
        .to_ascii_lowercase()
}

fn mime_extension(media_type: &str) -> Option<&'static str> {
    Some(match media_type {
        "image/png" => "png",
        "image/jpeg" => "jpg",
        "image/gif" => "gif",
        "image/webp" => "webp",
        "image/bmp" => "bmp",
        "image/svg+xml" => "svg",
        "application/pdf" => "pdf",
        "application/zip" => "zip",
        "application/x-7z-compressed" => "7z",
        "application/x-rar-compressed" => "rar",
        "application/json" => "json",
        "application/xml" => "xml",
        "text/html" => "html",
        "text/css" => "css",
        "text/csv" => "csv",
        "audio/mpeg" => "mp3",
        "audio/ogg" => "oga",
        "audio/wav" => "wav",
        "video/mp4" => "mp4",
        "video/webm" => "webm",
        _ => return None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn range_response_matches_upstream_rules() {
        assert_eq!(
            parse_range_response("bytes 0-99/1000", Some(100)).unwrap(),
            (0, 99, 1000)
        );
        assert_eq!(
            parse_range_response("bytes 500-999/1000", None).unwrap(),
            (500, 999, 1000)
        );
        assert!(parse_range_response("bytes 0-99/*", Some(100)).is_err());
        assert!(parse_range_response("bytes 100-99/1000", None).is_err());
        assert_eq!(
            parse_range_response("bytes 0-999/1000", Some(1000)).unwrap(),
            (0, 999, 1000)
        );
        assert!(parse_range_response("bytes 0-99/1000", Some(99)).is_err());
    }

    #[test]
    fn validate_range_requires_exact_bounds() {
        let (length, total) =
            validate_range_response("bytes 100-199/500", Some(100), 100, Some(199), 500).unwrap();
        assert_eq!((length, total), (100, 500));
        assert!(
            validate_range_response("bytes 100-199/500", Some(100), 101, Some(199), 500).is_err()
        );
        assert!(
            validate_range_response("bytes 100-199/500", Some(100), 100, Some(199), 501).is_err()
        );
    }

    #[test]
    fn filename_extended_takes_precedence() {
        assert_eq!(
            parse_filename("attachment; filename=release.zip; filename*=UTF-8''preview.zip"),
            "preview.zip"
        );
        assert_eq!(
            parse_filename("attachment; filename=release.zip"),
            "release.zip"
        );
    }

    #[test]
    fn filename_exact_parameter_match_and_quotes() {
        assert_eq!(
            parse_filename("attachment; x-filename*=UTF-8''preview.zip; filename=release.zip"),
            "release.zip"
        );
        assert_eq!(
            parse_filename(
                r#"attachment; note="text; filename*=UTF-8''preview.zip"; filename=release.zip"#
            ),
            "release.zip"
        );
        assert_eq!(
            parse_filename(r#"attachment; note="text\\"; filename*=UTF-8''release%2520.zip"#),
            "release%20.zip"
        );
        assert_eq!(
            parse_filename("attachment; filename= release notes.zip"),
            "release notes.zip"
        );
    }

    #[test]
    fn filename_html_entities_decode_once() {
        assert_eq!(
            parse_filename("attachment; filename=\"查询处理&amp;优化.pptx\""),
            "查询处理&优化.pptx"
        );
        assert_eq!(
            parse_filename("attachment; filename=test&amp;file.txt"),
            "test&file.txt"
        );
        assert_eq!(unescape_html_entities("a&amp;lt;b.txt"), "a&lt;b.txt");
    }

    #[test]
    fn filename_extended_decodes_latin1_charset() {
        assert_eq!(
            parse_filename("attachment; filename*=ISO-8859-1''caf%E9.txt"),
            "café.txt"
        );
        assert_eq!(
            parse_filename("attachment; filename*=iso-8859-1'en'%A3%20rates.txt"),
            "£ rates.txt"
        );
    }

    #[test]
    fn filename_extended_rejects_malformed_segments() {
        assert_eq!(parse_filename("attachment; filename*=UTF-8''"), "");
        assert_eq!(
            parse_filename("attachment; filename*=UTF-8%20broken.txt"),
            ""
        );
        assert_eq!(
            parse_filename("attachment; filename*=UTF-8''bad%zz.txt"),
            ""
        );
    }

    #[test]
    fn filename_percent_decoding_is_path_style() {
        assert_eq!(
            parse_filename("attachment; filename*=UTF-8''%E4%B8%AD%E6%96%87.txt"),
            "中文.txt"
        );
        assert_eq!(parse_filename("attachment; filename=a%2Bb.txt"), "a+b.txt");
    }

    #[test]
    fn extension_follows_content_type() {
        assert_eq!(
            append_filename_extension("download", "image/png"),
            "download.png"
        );
        assert_eq!(
            append_filename_extension("download", "image/png; charset=binary"),
            "download.png"
        );
        assert_eq!(
            append_filename_extension("download.zip", "application/zip"),
            "download.zip"
        );
        assert_eq!(
            append_filename_extension("download", "not a content type"),
            "download"
        );
        assert_eq!(
            append_filename_extension("kubectl", "application/octet-stream"),
            "kubectl"
        );
        assert_eq!(
            append_filename_extension("README", "text/plain; charset=utf-8"),
            "README.txt"
        );
        assert_eq!(
            append_filename_extension("download", "application/x-gopeed-unknown"),
            "download"
        );
    }

    #[test]
    fn range_confirmation_gate_matches_upstream() {
        assert!(may_confirm_range(200, Some(100), "", "GET", false));
        assert!(!may_confirm_range(200, Some(100), "none", "GET", false));
        assert!(!may_confirm_range(206, Some(100), "", "GET", false));
        assert!(!may_confirm_range(200, None, "", "GET", false));
    }
    #[test]
    fn filename_rfc2047_charsets_and_split_utf8_match_upstream() {
        for (disposition, expected) in [
            ("attachment; filename=\"=?GBK?B?suLK1C56aXA=?=\"", "测试.zip"),
            ("attachment; filename=\"=?gb2312?Q?=B2=E2=CA=D4.zip?=\"", "测试.zip"),
            (
                "attachment; filename=\"=?Shift_JIS?B?g2WDWINn?= =?Shift_JIS?B?LnppcA==?=\"",
                "テスト.zip",
            ),
            ("attachment; filename==?Big5?B?tPq41S56aXA=?=; size=3", "測試.zip"),
            ("attachment; filename=\"=?utf8?B?5rWL6K+VLnppcA==?=\"", "测试.zip"),
            ("attachment; filename=\"=?UTF8?B?5rU=?= =?UTF8?B?iw==?=.zip\"", "测.zip"),
            (
                "attachment; filename=\"=?x-unknown?B?YQ==?=\"",
                "=?x-unknown?B?YQ==?=",
            ),
            (
                "attachment; filename=\"=?iso-2022-kr?B?YQ==?=\"",
                "=?iso-2022-kr?B?YQ==?=",
            ),
        ] {
            assert_eq!(parse_filename(disposition), expected, "{disposition}");
        }
    }

}
