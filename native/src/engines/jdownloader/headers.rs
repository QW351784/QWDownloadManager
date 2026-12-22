//! 逐行移植自 JDownloader 2 `src/jd/plugins/download/raf/HTTPDownloader.java`
//! 的响应头元数据纯逻辑：`ConnectionHashInfo`、`parseXGoogHash`、`parseAmazonHash`、
//! `getHashInfoFromHeaders`、`getCompleteContentLength`、`isNoneContentEncoding` 与
//! `parseRequestRange` 的本地等价实现。
//! 上游 Copyright (C) 2009 JD-Team support@jdownloader.org（GPL-3.0，按 AGPL-3.0-or-later 兼容移植）。

use super::hash::{HashInfo, HashType};

/// `HTTPConnectionUtils.parseRequestRange(String bytes)` 的本地等价实现：
/// 返回 `[from, to]`；缺失/非法/多段取首段无法解析时返回 `[-1, -1]`。
/// `bytes=0-` → `[0, -1]`；`bytes=5-10` → `[5, 10]`；`bytes=-500` → `[-1, 500]`。
pub fn parse_request_range(bytes: Option<&str>) -> [i64; 2] {
    let Some(bytes) = bytes else {
        return [-1, -1];
    };
    let trimmed = bytes.trim();
    if trimmed.is_empty() {
        return [-1, -1];
    }
    let body = if trimmed.len() >= 6 && trimmed[..6].eq_ignore_ascii_case("bytes=") {
        trimmed[6..].trim()
    } else {
        trimmed
    };
    // 多段 Range 只取第一段。
    let first = body.split(',').next().unwrap_or("").trim();
    let Some((start_text, end_text)) = first.split_once('-') else {
        return [-1, -1];
    };
    let start_text = start_text.trim();
    let end_text = end_text.trim();
    let start = if start_text.is_empty() {
        -1
    } else {
        match start_text.parse::<i64>() {
            Ok(value) if value >= 0 => value,
            _ => return [-1, -1],
        }
    };
    let end = if end_text.is_empty() {
        -1
    } else {
        match end_text.parse::<i64>() {
            Ok(value) if value >= 0 => value,
            _ => return [-1, -1],
        }
    };
    if start < 0 && end < 0 {
        return [-1, -1];
    }
    [start, end]
}

/// 解析响应 `Content-Range`：`bytes 0-99/1000` → `[0, 99, 1000]`；
/// `bytes */1000` → `[-1, -1, 1000]`；总长 `*` 记为 `-1`。
pub fn parse_content_range(header: Option<&str>) -> Option<[i64; 3]> {
    let header = header?.trim();
    let body = if header.len() >= 6 && header[..6].eq_ignore_ascii_case("bytes ") {
        header[6..].trim()
    } else if header.len() >= 6 && header[..6].eq_ignore_ascii_case("bytes=") {
        header[6..].trim()
    } else {
        return None;
    };
    let (range_part, total_part) = body.split_once('/')?;
    let total = {
        let total_part = total_part.trim();
        if total_part == "*" {
            -1
        } else {
            total_part.parse::<i64>().ok().filter(|v| *v >= 0)?
        }
    };
    let range_part = range_part.trim();
    if range_part == "*" {
        return Some([-1, -1, total]);
    }
    let (start_text, end_text) = range_part.split_once('-')?;
    let start = start_text.trim().parse::<i64>().ok().filter(|v| *v >= 0)?;
    let end = end_text.trim().parse::<i64>().ok().filter(|v| *v >= 0)?;
    Some([start, end, total])
}

/// 对应 `HTTPConnectionUtils.parseDispositionHeader` 的常用字段结果。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DispositionHeader {
    pub filename: Option<String>,
    pub encoding: Option<String>,
}

fn percent_decode_lossy(value: &str) -> String {
    percent_encoding::percent_decode_str(value)
        .decode_utf8_lossy()
        .into_owned()
}

/// 解析 `Content-Disposition`：支持 `filename="..."`、`filename=token` 与
/// RFC 5987 `filename*=UTF-8''...`（`filename*` 优先），并解析 `charset` 参数。
/// 头缺失或为空返回 `None`（对应 `parseDispositionHeader` 返回 null）。
pub fn parse_disposition_header(header: Option<&str>) -> Option<DispositionHeader> {
    let raw = header?.trim();
    if raw.is_empty() {
        return None;
    }
    let mut parts = raw.split(';');
    let disposition_type = parts.next().unwrap_or("").trim().to_ascii_lowercase();
    if disposition_type.is_empty() {
        return None;
    }
    let mut filename: Option<String> = None;
    let mut filename_extended: Option<String> = None;
    let mut encoding: Option<String> = None;
    for part in parts {
        let part = part.trim();
        let Some((key, value)) = part.split_once('=') else {
            continue;
        };
        let key = key.trim().to_ascii_lowercase();
        let value = value.trim();
        let unquoted = if value.len() >= 2 && value.starts_with('"') && value.ends_with('"') {
            let inner = &value[1..value.len() - 1];
            let mut out = String::with_capacity(inner.len());
            let mut chars = inner.chars();
            while let Some(ch) = chars.next() {
                if ch == '\\' {
                    if let Some(next) = chars.next() {
                        out.push(next);
                    }
                } else {
                    out.push(ch);
                }
            }
            out
        } else {
            value.to_string()
        };
        match key.as_str() {
            "filename" => filename = Some(unquoted),
            "filename*" => {
                let mut segments = unquoted.splitn(3, '\'');
                let charset = segments.next().unwrap_or("");
                let _language = segments.next().unwrap_or("");
                let encoded = segments.next().unwrap_or("");
                if !encoded.is_empty() {
                    if charset.eq_ignore_ascii_case("utf-8") || charset.is_empty() {
                        filename_extended = Some(percent_decode_lossy(encoded));
                    } else if let Some(encoding) =
                        encoding_rs::Encoding::for_label(charset.as_bytes())
                    {
                        let bytes: Vec<u8> =
                            percent_encoding::percent_decode_str(encoded).collect();
                        let (decoded, _, _) = encoding.decode(&bytes);
                        filename_extended = Some(decoded.into_owned());
                    }
                }
            }
            "charset" => {
                if !unquoted.is_empty() {
                    encoding = Some(unquoted);
                }
            }
            _ => {}
        }
    }
    Some(DispositionHeader {
        filename: filename_extended.or(filename),
        encoding,
    })
}

/// 对应 `HTTPDownloader.isNoneContentEncoding(String)`。
pub fn is_none_content_encoding(content_encoding: Option<&str>) -> bool {
    content_encoding.is_none_or(|value| value.eq_ignore_ascii_case("none"))
}

fn new_connection_hash_info(hash: &str, hash_type: HashType) -> Option<HashInfo> {
    HashInfo::new_connection(hash, hash_type).ok()
}

/// 对应 `HTTPDownloader.parseXGoogHash(logger, con)`。
/// 每个头元素先匹配 `md5\s*=\s*([^,]+)`，否则匹配 `crc32c\s*=\s*([^,]+)`；
/// 多条头中取最强（MD5 > CRC32C）。
pub fn parse_x_goog_hash(values: &[String]) -> Option<HashInfo> {
    let md5_regex = regex::Regex::new(r"md5\s*=\s*([^,]+)").ok()?;
    let crc32c_regex = regex::Regex::new(r"crc32c\s*=\s*([^,]+)").ok()?;
    let mut result: Option<HashInfo> = None;
    for google_hash in values {
        if google_hash.trim().is_empty() {
            continue;
        }
        let hash_info = if let Some(captures) = md5_regex.captures(google_hash) {
            captures
                .get(1)
                .and_then(|value| new_connection_hash_info(value.as_str(), HashType::Md5))
        } else if let Some(captures) = crc32c_regex.captures(google_hash) {
            captures
                .get(1)
                .and_then(|value| new_connection_hash_info(value.as_str(), HashType::Crc32c))
        } else {
            None
        };
        let Some(hash_info) = hash_info else {
            continue;
        };
        match &result {
            None => result = Some(hash_info),
            Some(current) if hash_info.is_stronger_than(Some(current)) => {
                result = Some(hash_info);
            }
            _ => {}
        }
    }
    result
}

/// 对应 `HTTPDownloader.parseAmazonHash(logger, con)`：取首个合法 MD5。
pub fn parse_amazon_hash(values: &[String]) -> Option<HashInfo> {
    for amazon_hash in values {
        if amazon_hash.trim().is_empty() {
            continue;
        }
        let hash_info = new_connection_hash_info(amazon_hash, HashType::Md5);
        if hash_info.is_some() {
            return hash_info;
        }
    }
    None
}

/// 探测响应所需的响应头/请求头视图。
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ResponseHeaders {
    /// 所有 `X-Goog-Hash` 头值。
    pub x_goog_hash: Vec<String>,
    /// 所有 `x-amz-meta-md5-hash` 头值。
    pub x_amz_meta_md5_hash: Vec<String>,
    pub content_encoding: Option<String>,
    /// 请求头 `Range`（上游 `getRequestProperty(HEADER_REQUEST_RANGE)`）。
    pub request_range_header: Option<String>,
    pub has_x_mod_h264_streaming: bool,
    /// 响应 `Content-Range` 解析出的 `[from, to, complete_length]`。
    pub response_range: Option<[i64; 3]>,
    pub content_length: i64,
    pub is_ok: bool,
    pub content_sha1: Option<String>,
    pub content_md5: Option<String>,
}

impl ResponseHeaders {
    /// 对应 `HTTPDownloader.getCompleteContentLength(logger, con, forceTrustContentLength)`。
    pub fn complete_content_length(&self, force_trust_content_length: bool) -> i64 {
        if !is_none_content_encoding(self.content_encoding.as_deref()) {
            return -1;
        }
        let encoding_is_none = is_none_content_encoding(self.content_encoding.as_deref());
        if force_trust_content_length || (encoding_is_none && !self.has_x_mod_h264_streaming) {
            if let Some(range) = self.response_range {
                if range[2] >= 0 {
                    return range[2];
                }
            }
            let parsed_range = parse_request_range(self.request_range_header.as_deref());
            let complete_request = self.request_range_header.is_none()
                || (parsed_range[0] == 0 && parsed_range[1] < 0);
            if complete_request && self.content_length >= 0 && self.is_ok {
                return self.content_length;
            }
        }
        -1
    }

    /// 对应 `HTTPDownloader.getHashInfoFromHeaders(logger, con)`：
    /// 先 X-Goog-Hash，再 Amazon 元数据 MD5，最后仅在无 Range、无编码、非 H264 流式、
    /// 且 completeContentLength >= 0 时信任 `Content-SHA1` / `Content-MD5`（SHA1 优先）。
    pub fn hash_info_from_headers(&self) -> Option<HashInfo> {
        if let Some(hash_info) = parse_x_goog_hash(&self.x_goog_hash) {
            return Some(hash_info);
        }
        if let Some(hash_info) = parse_amazon_hash(&self.x_amz_meta_md5_hash) {
            return Some(hash_info);
        }
        let content_encoding_none = is_none_content_encoding(self.content_encoding.as_deref());
        if !self.has_x_mod_h264_streaming
            && content_encoding_none
            && self.request_range_header.is_none()
            && self.complete_content_length(false) >= 0
        {
            if let Some(content_sha1) = self.content_sha1.as_deref() {
                if let Some(hash_info) = new_connection_hash_info(content_sha1, HashType::Sha1) {
                    return Some(hash_info);
                }
            }
            if let Some(content_md5) = self.content_md5.as_deref() {
                return new_connection_hash_info(content_md5, HashType::Md5);
            }
        }
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn connection_hash_strength_semantics_match_upstream() {
        let normal_sha512 = HashInfo::new(&"a".repeat(128), HashType::Sha512, true, false).unwrap();
        let connection_md5 =
            HashInfo::new_connection("XUFAKrxLKna5cZ2REBfFkg==", HashType::Md5).unwrap();
        let connection_sha512 =
            HashInfo::new_connection(&"b".repeat(128), HashType::Sha512).unwrap();
        assert!(connection_md5.is_connection_hash());
        assert!(!normal_sha512.is_connection_hash());
        // ConnectionHashInfo 对普通 HashInfo 恒强。
        assert!(connection_md5.is_stronger_than(Some(&normal_sha512)));
        // 普通 HashInfo 调 isStrongerThan 仍按 ordinal：SHA512 强于 MD5，即使 MD5 来自连接头。
        assert!(normal_sha512.is_stronger_than(Some(&connection_md5)));
        // 两个 ConnectionHashInfo 之间仍按 TYPE ordinal。
        assert!(!connection_md5.is_stronger_than(Some(&connection_sha512)));
        assert!(connection_sha512.is_stronger_than(Some(&connection_md5)));
        assert_eq!(connection_md5.hash(), "5d41402abc4b2a76b9719d911017c592");
        assert!(connection_md5.is_trustworthy());
        assert!(!connection_md5.is_forced());
        // equals/hash 只看 type+hash，与是否为 ConnectionHashInfo 无关。
        let normal_md5 =
            HashInfo::new("XUFAKrxLKna5cZ2REBfFkg==", HashType::Md5, true, false).unwrap();
        assert_eq!(normal_md5, connection_md5);
    }

    #[test]
    fn x_goog_hash_prefers_md5_over_crc32c_and_ignores_invalid() {
        let values = vec![
            "garbage".to_string(),
            "crc32c=q6urqw==,md5=!!!".to_string(),
            "crc32c=q6urqw==".to_string(),
        ];
        let parsed = parse_x_goog_hash(&values).unwrap();
        assert_eq!(parsed.hash_type(), HashType::Crc32c);
        assert_eq!(parsed.hash(), "abababab");
        assert!(parsed.is_connection_hash());

        let both = vec!["crc32c=q6urqw==, md5=XUFAKrxLKna5cZ2REBfFkg==".to_string()];
        let parsed = parse_x_goog_hash(&both).unwrap();
        assert_eq!(parsed.hash_type(), HashType::Md5);
        assert_eq!(parsed.hash(), "5d41402abc4b2a76b9719d911017c592");

        // 同一行 md5 存在但非法时不回退到 crc32c。
        let invalid_md5 = vec!["md5=!!!,crc32c=q6urqw==".to_string()];
        assert_eq!(parse_x_goog_hash(&invalid_md5), None);
        assert_eq!(parse_x_goog_hash(&[]), None);
    }

    #[test]
    fn amazon_hash_uses_first_valid_md5() {
        let values = vec![
            "!!!".to_string(),
            "XUFAKrxLKna5cZ2REBfFkg==".to_string(),
            "q6urqw==".to_string(),
        ];
        let parsed = parse_amazon_hash(&values).unwrap();
        assert_eq!(parsed.hash_type(), HashType::Md5);
        assert_eq!(parsed.hash(), "5d41402abc4b2a76b9719d911017c592");
        assert_eq!(parse_amazon_hash(&["!!!".to_string()]), None);
    }

    #[test]
    fn headers_hash_priority_and_trust_conditions() {
        let mut headers = ResponseHeaders {
            content_length: 1024,
            is_ok: true,
            content_md5: Some("XUFAKrxLKna5cZ2REBfFkg==".to_string()),
            content_sha1: Some(base64::Engine::encode(
                &base64::engine::general_purpose::STANDARD,
                [0x11u8; 20],
            )),
            ..Default::default()
        };
        let parsed = headers.hash_info_from_headers().unwrap();
        assert_eq!(parsed.hash_type(), HashType::Sha1);
        assert_eq!(parsed.hash(), "11".repeat(20));
        assert!(parsed.is_connection_hash());

        headers.content_sha1 = None;
        let parsed = headers.hash_info_from_headers().unwrap();
        assert_eq!(parsed.hash_type(), HashType::Md5);

        // Range 请求存在时不信任 Content-MD5/SHA1。
        headers.request_range_header = Some("bytes=0-".to_string());
        assert_eq!(headers.hash_info_from_headers(), None);
        headers.request_range_header = None;

        // H264 流式头阻止信任。
        headers.has_x_mod_h264_streaming = true;
        assert_eq!(headers.hash_info_from_headers(), None);
        headers.has_x_mod_h264_streaming = false;

        // 非 identity Content-Encoding 阻止。
        headers.content_encoding = Some("gzip".to_string());
        assert_eq!(headers.hash_info_from_headers(), None);
        headers.content_encoding = Some("NONE".to_string());
        assert!(headers.hash_info_from_headers().is_some());

        // complete length 未知阻止。
        headers.content_length = -1;
        assert_eq!(headers.hash_info_from_headers(), None);

        // X-Goog/Amazon 优先于 Content-*，且不受 Range/编码限制。
        headers.x_goog_hash = vec!["md5=XUFAKrxLKna5cZ2REBfFkg==".to_string()];
        headers.request_range_header = Some("bytes=0-".to_string());
        headers.content_encoding = Some("gzip".to_string());
        assert_eq!(
            headers.hash_info_from_headers().unwrap().hash_type(),
            HashType::Md5
        );
    }

    #[test]
    fn complete_content_length_and_request_range_parse() {
        assert_eq!(parse_request_range(None), [-1, -1]);
        assert_eq!(parse_request_range(Some("")), [-1, -1]);
        assert_eq!(parse_request_range(Some("bytes=0-")), [0, -1]);
        assert_eq!(parse_request_range(Some("BYTES=5-10")), [5, 10]);
        assert_eq!(parse_request_range(Some("bytes=5-10, 20-30")), [5, 10]);
        assert_eq!(parse_request_range(Some("bytes=-500")), [-1, 500]);
        assert_eq!(parse_request_range(Some("bytes=-")), [-1, -1]);
        assert_eq!(parse_request_range(Some("bytes=x-y")), [-1, -1]);

        let base = ResponseHeaders {
            content_length: 2048,
            is_ok: true,
            ..Default::default()
        };
        assert_eq!(base.complete_content_length(false), 2048);
        assert_eq!(
            ResponseHeaders {
                content_encoding: Some("gzip".to_string()),
                ..base.clone()
            }
            .complete_content_length(true),
            -1
        );
        assert_eq!(
            ResponseHeaders {
                has_x_mod_h264_streaming: true,
                ..base.clone()
            }
            .complete_content_length(false),
            -1
        );
        assert_eq!(
            ResponseHeaders {
                has_x_mod_h264_streaming: true,
                ..base.clone()
            }
            .complete_content_length(true),
            2048
        );
        assert_eq!(
            ResponseHeaders {
                request_range_header: Some("bytes=0-".to_string()),
                ..base.clone()
            }
            .complete_content_length(false),
            2048
        );
        assert_eq!(
            ResponseHeaders {
                request_range_header: Some("bytes=5-".to_string()),
                ..base.clone()
            }
            .complete_content_length(false),
            -1
        );
        assert_eq!(
            ResponseHeaders {
                response_range: Some([5, 99, 1000]),
                request_range_header: Some("bytes=5-99".to_string()),
                ..base.clone()
            }
            .complete_content_length(false),
            1000
        );
        assert_eq!(
            ResponseHeaders {
                response_range: Some([5, 99, -1]),
                request_range_header: Some("bytes=0-".to_string()),
                ..base.clone()
            }
            .complete_content_length(false),
            2048
        );
        assert_eq!(
            ResponseHeaders {
                is_ok: false,
                ..base.clone()
            }
            .complete_content_length(false),
            -1
        );
        assert_eq!(
            ResponseHeaders {
                content_length: -1,
                ..base
            }
            .complete_content_length(false),
            -1
        );
    }

    #[test]
    fn content_range_and_disposition_header_parsing() {
        assert_eq!(
            parse_content_range(Some("bytes 0-99/1000")),
            Some([0, 99, 1000])
        );
        assert_eq!(parse_content_range(Some("BYTES 5-9/*")), Some([5, 9, -1]));
        assert_eq!(
            parse_content_range(Some("bytes */500")),
            Some([-1, -1, 500])
        );
        assert_eq!(parse_content_range(Some("items 0-1/2")), None);
        assert_eq!(parse_content_range(None), None);

        assert_eq!(parse_disposition_header(None), None);
        assert_eq!(parse_disposition_header(Some("   ")), None);
        let parsed = parse_disposition_header(Some(
            "attachment; filename=\"fallback.txt\"; filename*=UTF-8''%E4%B8%AD%E6%96%87%20file.pdf; charset=UTF-8",
        ))
        .unwrap();
        assert_eq!(parsed.filename.as_deref(), Some("中文 file.pdf"));
        assert_eq!(parsed.encoding.as_deref(), Some("UTF-8"));
        let parsed = parse_disposition_header(Some("inline; filename=\"a\\\"b.zip\"")).unwrap();
        assert_eq!(parsed.filename.as_deref(), Some("a\"b.zip"));
        let parsed = parse_disposition_header(Some("attachment; filename=plain.bin")).unwrap();
        assert_eq!(parsed.filename.as_deref(), Some("plain.bin"));
        let parsed = parse_disposition_header(Some("attachment")).unwrap();
        assert_eq!(parsed.filename, None);
        // ISO-8859-1 编码的 filename* 也能解析。
        let parsed =
            parse_disposition_header(Some("attachment; filename*=ISO-8859-1''caf%E9.txt")).unwrap();
        assert_eq!(parsed.filename.as_deref(), Some("café.txt"));
    }
}
