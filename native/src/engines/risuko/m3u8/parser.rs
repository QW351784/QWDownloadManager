//! 1:1 移植自 Risuko `crates/risuko-engine/src/engine/m3u8/parser.rs`（MIT，Copyright 2018-present Dr_rOot / 2026-present YueMiyuki）。
//! 阻塞版适配：拉取播放列表改用 reqwest blocking + std 线程 sleep；`hex` 解码改为本地实现；测试服务器改为 std TcpListener 线程。

use url::Url;

use super::download::RequestHeaders;

#[derive(Clone)]
pub enum ParsedPlaylist {
    Master {
        variants: Vec<Variant>,
    },
    Media {
        segments: Vec<Segment>,
        media_sequence: u64,
        end_list: bool,
    },
}

#[derive(Clone)]
pub struct Variant {
    pub bandwidth: u64,
    pub url: String,
    pub separate_audio: bool,
}

#[derive(Clone)]
pub struct Segment {
    pub url: String,
    pub byte_range: Option<ByteRange>,
    pub encryption: Option<EncryptionInfo>,
    /// 上游 Gopeed `EXT-X-MAP` 初始化分段（fMP4/CMAF）；普通媒体分段为 false。
    pub is_init: bool,
}

#[derive(Clone)]
pub struct ByteRange {
    pub length: u64,
    pub offset: u64,
}

#[derive(Clone)]
pub struct EncryptionInfo {
    pub method: String,
    pub key_uri: String,
    pub iv: Option<Vec<u8>>,
}

pub fn is_m3u8_uri(uri: &str) -> bool {
    let trimmed = uri.trim();
    if trimmed.is_empty() {
        return false;
    }

    if let Ok(parsed) = Url::parse(trimmed) {
        let path = parsed.path().to_lowercase();
        return path.ends_with(".m3u8") || path.ends_with(".m3u");
    }

    let lower = trimmed.to_lowercase();
    let path = lower.split('?').next().unwrap_or(&lower);
    let path = path.split('#').next().unwrap_or(path);
    path.ends_with(".m3u8") || path.ends_with(".m3u")
}

pub fn resolve_segment_url(base_url: &str, segment_uri: &str) -> Result<String, String> {
    let base = Url::parse(base_url).map_err(|e| format!("Invalid base URL: {e}"))?;
    // 上游 Gopeed `resolveURL`（`internal/protocol/hls/playlist.go`）：先按原样解析引用；
    // 路径里不构成合法转义的裸 `%`（如 `100%.ts`）只转义这些 `%` 再解析；首段带冒号
    // （如 `10:00:00.ts`）加 `./` 前缀；仍失败则原样返回引用。
    if has_control_or_invalid_path_escape(segment_uri) {
        if segment_uri.bytes().any(|b| b < 0x20 || b == 0x7f) {
            return Ok(segment_uri.to_string());
        }
        let escaped = escape_invalid_percents(segment_uri);
        if let Some(resolved) = join_or_none(&base, &escaped) {
            return Ok(resolved);
        }
        if let Some(resolved) = join_or_none(&base, &format!("./{escaped}")) {
            return Ok(resolved);
        }
        return Ok(segment_uri.to_string());
    }
    if let Some(resolved) = join_or_none(&base, segment_uri) {
        return Ok(resolved);
    }
    let escaped = escape_invalid_percents(segment_uri);
    if let Some(resolved) = join_or_none(&base, &format!("./{escaped}")) {
        return Ok(resolved);
    }
    Ok(segment_uri.to_string())
}

fn join_or_none(base: &Url, reference: &str) -> Option<String> {
    base.join(reference).ok().map(|url| url.to_string())
}

/// 上游 `url.Parse` 会在路径出现非法 `%` 转义时报错；查询串里的裸 `%` 保留原样。
fn has_control_or_invalid_path_escape(reference: &str) -> bool {
    let path_end = reference.find(['?', '#']).unwrap_or(reference.len());
    let bytes = reference.as_bytes();
    let mut i = 0;
    while i < path_end {
        if bytes[i] == b'%'
            && (i + 2 >= path_end || !is_hex_digit(bytes[i + 1]) || !is_hex_digit(bytes[i + 2]))
        {
            return true;
        }
        i += 1;
    }
    false
}

/// 上游 `escapeInvalidPercents`。
fn escape_invalid_percents(reference: &str) -> String {
    let bytes = reference.as_bytes();
    let mut out = String::with_capacity(reference.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%'
            && (i + 2 >= bytes.len() || !is_hex_digit(bytes[i + 1]) || !is_hex_digit(bytes[i + 2]))
        {
            out.push_str("%25");
        } else {
            out.push(bytes[i] as char);
        }
        i += 1;
    }
    out
}

fn is_hex_digit(byte: u8) -> bool {
    byte.is_ascii_hexdigit()
}

const PLAYLIST_FETCH_ATTEMPTS: u32 = 3;
const MAX_PLAYLIST_BYTES: usize = 4 * 1024 * 1024;
const PLAYLIST_FETCH_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(30);

pub(super) fn fetch_and_parse_playlist(
    url: &str,
    client: &reqwest::blocking::Client,
    headers: &RequestHeaders,
) -> Result<ParsedPlaylist, String> {
    let mut attempt = 0;
    loop {
        attempt += 1;
        match fetch_playlist_bytes(url, client, headers) {
            Ok(bytes) => return parse_playlist_bytes(&bytes, url),
            Err(e) if attempt >= PLAYLIST_FETCH_ATTEMPTS => return Err(e),
            Err(_) => {
                std::thread::sleep(std::time::Duration::from_millis(500 * u64::from(attempt)));
            }
        }
    }
}

fn fetch_playlist_bytes(
    url: &str,
    client: &reqwest::blocking::Client,
    headers: &RequestHeaders,
) -> Result<Vec<u8>, String> {
    let resp = client
        .get(url)
        .headers(headers.for_url(url))
        .timeout(PLAYLIST_FETCH_TIMEOUT)
        .send()
        .map_err(|e| {
            if e.is_timeout() {
                "Playlist fetch timed out".to_string()
            } else {
                format!("Failed to fetch playlist: {e}")
            }
        })?;

    if !resp.status().is_success() {
        return Err(format!(
            "Playlist fetch failed with status {}",
            resp.status()
        ));
    }

    use std::io::Read;
    let mut body = Vec::new();
    resp.take(MAX_PLAYLIST_BYTES as u64 + 1)
        .read_to_end(&mut body)
        .map_err(|e| format!("Failed to read playlist body: {e}"))?;
    if body.len() > MAX_PLAYLIST_BYTES {
        return Err(format!(
            "Failed to read playlist body: playlist exceeds {MAX_PLAYLIST_BYTES} bytes"
        ));
    }
    Ok(body)
}

fn decode_hex(s: &str) -> Option<Vec<u8>> {
    if s.len() % 2 != 0 {
        return None;
    }
    let mut out = Vec::with_capacity(s.len() / 2);
    for pair in s.as_bytes().chunks(2) {
        let hi = (pair[0] as char).to_digit(16)?;
        let lo = (pair[1] as char).to_digit(16)?;
        out.push(((hi << 4) | lo) as u8);
    }
    Some(out)
}

fn parse_playlist_bytes(bytes: &[u8], base_url: &str) -> Result<ParsedPlaylist, String> {
    let text = std::str::from_utf8(bytes)
        .map_err(|e| format!("Failed to parse M3U8 playlist: invalid UTF-8: {e}"))?;
    let text = text.strip_prefix('\u{feff}').unwrap_or(text);
    let lines: Vec<&str> = text.lines().map(str::trim).collect();
    if !lines.iter().any(|l| !l.is_empty() && *l == "#EXTM3U") {
        return Err("Failed to parse M3U8 playlist: missing #EXTM3U header".to_string());
    }

    let is_master = lines.iter().any(|l| {
        l.starts_with("#EXT-X-STREAM-INF:") || l.starts_with("#EXT-X-I-FRAME-STREAM-INF:")
    });

    if is_master {
        let mut audio_groups: Vec<String> = Vec::new();
        for line in &lines {
            if let Some(rest) = line.strip_prefix("#EXT-X-MEDIA:") {
                let attrs = parse_attr_list(rest);
                let is_audio =
                    attr_value(&attrs, "TYPE").is_some_and(|v| v.eq_ignore_ascii_case("AUDIO"));
                if is_audio && attr_value(&attrs, "URI").is_some_and(|u| !u.is_empty()) {
                    if let Some(group) = attr_value(&attrs, "GROUP-ID") {
                        audio_groups.push(group.to_string());
                    }
                }
            }
        }

        let mut variants = Vec::new();
        let mut pending: Option<(u64, Option<String>)> = None;
        for line in &lines {
            if line.is_empty() {
                continue;
            }
            if let Some(rest) = line.strip_prefix("#EXT-X-STREAM-INF:") {
                let attrs = parse_attr_list(rest);
                let bandwidth = attr_value(&attrs, "BANDWIDTH")
                    .and_then(|v| v.parse::<u64>().ok())
                    .unwrap_or(0);
                let audio = attr_value(&attrs, "AUDIO").map(str::to_string);
                pending = Some((bandwidth, audio));
            } else if line.starts_with('#') {
                continue;
            } else if let Some((bandwidth, audio)) = pending.take() {
                let separate_audio = audio
                    .as_deref()
                    .is_some_and(|group| audio_groups.iter().any(|g| g == group));
                let url = resolve_segment_url(base_url, line).unwrap_or_else(|_| line.to_string());
                variants.push(Variant {
                    bandwidth,
                    url,
                    separate_audio,
                });
            }
        }

        return Ok(ParsedPlaylist::Master { variants });
    }

    let mut media_sequence: u64 = 0;
    let mut end_list = false;
    let mut current_encryption: Option<EncryptionInfo> = None;
    let mut pending_byte_range: Option<(u64, Option<u64>)> = None;
    let mut byte_range_offset: u64 = 0;
    let mut byte_range_url = String::new();
    let mut segments = Vec::new();
    let mut map_seen = false;

    for line in &lines {
        if line.is_empty() {
            continue;
        }
        if let Some(rest) = line.strip_prefix("#EXT-X-MAP:") {
            if map_seen {
                return Err("multiple EXT-X-MAP tags are not supported".to_string());
            }
            if !segments.is_empty() {
                return Err("EXT-X-MAP must appear before media segments".to_string());
            }
            let attrs = parse_attr_list(rest);
            let Some(uri) = attr_value(&attrs, "URI").filter(|u| !u.is_empty()) else {
                return Err("EXT-X-MAP has no URI".to_string());
            };
            let byte_range = match attr_value(&attrs, "BYTERANGE") {
                Some(raw) => {
                    let Some((length, offset)) = parse_byte_range(raw) else {
                        return Err(format!("invalid EXT-X-MAP BYTERANGE: {raw}"));
                    };
                    Some(ByteRange {
                        length,
                        offset: offset.unwrap_or(0),
                    })
                }
                None => None,
            };
            let url = resolve_segment_url(base_url, uri).unwrap_or_else(|_| uri.to_string());
            segments.push(Segment {
                url,
                byte_range,
                encryption: current_encryption.clone(),
                is_init: true,
            });
            map_seen = true;
            continue;
        }
        if let Some(rest) = line.strip_prefix("#EXT-X-MEDIA-SEQUENCE:") {
            if let Ok(seq) = rest.trim().parse::<u64>() {
                media_sequence = seq;
            }
            continue;
        }
        if *line == "#EXT-X-ENDLIST" {
            end_list = true;
            continue;
        }
        if let Some(rest) = line.strip_prefix("#EXT-X-KEY:") {
            current_encryption = parse_key_attrs(rest, base_url)?;
            continue;
        }
        if let Some(rest) = line.strip_prefix("#EXT-X-BYTERANGE:") {
            pending_byte_range = parse_byte_range(rest.trim());
            continue;
        }
        if line.starts_with('#') {
            continue;
        }

        let url = resolve_segment_url(base_url, line).unwrap_or_else(|_| line.to_string());
        if byte_range_url != url {
            byte_range_offset = 0;
            byte_range_url = url.clone();
        }
        let byte_range = pending_byte_range.take().map(|(length, explicit_offset)| {
            let offset = explicit_offset.unwrap_or(byte_range_offset);
            byte_range_offset = offset.saturating_add(length);
            ByteRange { length, offset }
        });
        segments.push(Segment {
            url,
            byte_range,
            encryption: current_encryption.clone(),
            is_init: false,
        });
    }

    Ok(ParsedPlaylist::Media {
        segments,
        media_sequence,
        end_list,
    })
}

fn parse_attr_list(input: &str) -> Vec<(&str, &str)> {
    let mut out = Vec::new();
    let bytes = input.as_bytes();
    let mut start = 0;
    let mut in_quotes = false;
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'"' => in_quotes = !in_quotes,
            b',' if !in_quotes => {
                if let Some((k, v)) = split_attr(&input[start..i]) {
                    out.push((k, v));
                }
                start = i + 1;
            }
            _ => {}
        }
        i += 1;
    }
    if start < input.len() {
        if let Some((k, v)) = split_attr(&input[start..]) {
            out.push((k, v));
        }
    }
    out
}

fn split_attr(pair: &str) -> Option<(&str, &str)> {
    let (k, v) = pair.split_once('=')?;
    let key = k.trim();
    let mut val = v.trim();
    if val.len() >= 2 && val.starts_with('"') && val.ends_with('"') {
        val = &val[1..val.len() - 1];
    }
    Some((key, val))
}

fn attr_value<'a>(attrs: &[(&'a str, &'a str)], name: &str) -> Option<&'a str> {
    attrs
        .iter()
        .find(|(k, _)| k.eq_ignore_ascii_case(name))
        .map(|(_, v)| *v)
}

fn parse_byte_range(raw: &str) -> Option<(u64, Option<u64>)> {
    match raw.split_once('@') {
        Some((len, off)) => Some((len.trim().parse().ok()?, Some(off.trim().parse().ok()?))),
        None => Some((raw.trim().parse().ok()?, None)),
    }
}

fn parse_key_attrs(input: &str, base_url: &str) -> Result<Option<EncryptionInfo>, String> {
    let attrs = parse_attr_list(input);
    let method = attr_value(&attrs, "METHOD").unwrap_or("NONE");
    let format = attr_value(&attrs, "KEYFORMAT").unwrap_or("identity");
    if method.eq_ignore_ascii_case("NONE") {
        return Ok(None);
    }
    if method.eq_ignore_ascii_case("AES-128") {
        if !format.eq_ignore_ascii_case("identity") {
            return Err(format!(
                "Unsupported HLS encryption AES-128 with KEYFORMAT {format}"
            ));
        }
        let Some(key_uri) = attr_value(&attrs, "URI").filter(|u| !u.is_empty()) else {
            return Err("Unsupported HLS encryption: AES-128 key has no URI".to_string());
        };
        let iv = match attr_value(&attrs, "IV") {
            Some(iv_str) => match parse_hex_iv(iv_str) {
                Some(bytes) => Some(bytes),
                None => {
                    return Err(
                        "Unsupported HLS encryption: AES-128 key has an invalid IV".to_string()
                    );
                }
            },
            None => None,
        };
        let resolved_uri =
            resolve_segment_url(base_url, key_uri).unwrap_or_else(|_| key_uri.to_string());
        return Ok(Some(EncryptionInfo {
            method: "AES-128".to_string(),
            key_uri: resolved_uri,
            iv,
        }));
    }
    if method.eq_ignore_ascii_case("SAMPLE-AES") {
        return Err(format!(
            "Unsupported HLS encryption SAMPLE-AES with KEYFORMAT {format}"
        ));
    }
    Err(format!("Unsupported HLS encryption {method}"))
}

fn parse_hex_iv(iv_str: &str) -> Option<Vec<u8>> {
    let hex = iv_str
        .strip_prefix("0x")
        .or_else(|| iv_str.strip_prefix("0X"))
        .unwrap_or(iv_str);
    if hex.is_empty() || hex.len() > 32 || !hex.bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }
    decode_hex(&format!("{hex:0>32}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn serve_body(len: usize) -> String {
        use std::io::{Read, Write};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        std::thread::spawn(move || {
            if let Ok((mut stream, _)) = listener.accept() {
                let _ = stream.read(&mut [0u8; 4096]);
                let head = format!(
                    "HTTP/1.1 200 OK\r\nContent-Length: {len}\r\nConnection: close\r\n\r\n"
                );
                let _ = stream.write_all(head.as_bytes());
                let _ = stream.write_all(&vec![b'x'; len]);
            }
        });
        format!("http://127.0.0.1:{port}/")
    }

    fn serve_and_record(body: &'static str) -> (u16, std::sync::Arc<std::sync::Mutex<String>>) {
        use std::io::{Read, Write};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let head = std::sync::Arc::new(std::sync::Mutex::new(String::new()));
        let seen = head.clone();
        std::thread::spawn(move || {
            let Ok((mut stream, _)) = listener.accept() else {
                return;
            };
            let mut request = Vec::new();
            let mut buf = [0u8; 4096];
            while !request.windows(4).any(|w| w == b"\r\n\r\n") {
                match stream.read(&mut buf) {
                    Ok(0) | Err(_) => break,
                    Ok(n) => request.extend_from_slice(&buf[..n]),
                }
            }
            *seen.lock().unwrap() = String::from_utf8_lossy(&request).to_ascii_lowercase();
            let response = format!(
                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            let _ = stream.write_all(response.as_bytes());
        });
        (port, head)
    }

    #[test]
    fn playlist_requests_carry_the_credentials_of_their_own_origin() {
        let (master_port, master_head) =
            serve_and_record("#EXTM3U\n#EXT-X-STREAM-INF:BANDWIDTH=1000\nlow.m3u8\n");
        let (media_port, media_head) =
            serve_and_record("#EXTM3U\n#EXTINF:1,\nseg.ts\n#EXT-X-ENDLIST\n");
        let mut options = serde_json::Map::new();
        options.insert(
            "header".into(),
            serde_json::json!(["Authorization: Bearer t"]),
        );
        options.insert("cookie".into(), "sid=abc".into());
        options.insert(
            crate::engines::risuko::http::COOKIE_HOST_OPTION.into(),
            "127.0.0.1".into(),
        );
        options.insert("no-netrc".into(), true.into());
        let master_url = format!("http://127.0.0.1:{master_port}/a.m3u8");
        let headers = RequestHeaders::new(&options, &master_url);
        let client = reqwest::blocking::Client::builder().build().unwrap();

        let master = fetch_and_parse_playlist(&master_url, &client, &headers).unwrap();
        assert!(matches!(master, ParsedPlaylist::Master { .. }));
        let media_url = format!("http://127.0.0.1:{media_port}/low.m3u8");
        let media = fetch_and_parse_playlist(&media_url, &client, &headers).unwrap();
        assert!(matches!(media, ParsedPlaylist::Media { .. }));

        let master_head = master_head.lock().unwrap().clone();
        let media_head = media_head.lock().unwrap().clone();
        assert!(
            master_head.contains("authorization: bearer t"),
            "{master_head}"
        );
        assert!(master_head.contains("cookie: sid=abc"), "{master_head}");
        assert!(!media_head.contains("authorization:"), "{media_head}");
        assert!(media_head.contains("cookie: sid=abc"), "{media_head}");
    }

    #[test]
    fn oversized_playlists_are_rejected() {
        let url = serve_body(MAX_PLAYLIST_BYTES + 1);
        let client = reqwest::blocking::Client::builder().build().unwrap();
        let headers = RequestHeaders::new(&serde_json::Map::new(), &url);
        let error = fetch_playlist_bytes(&url, &client, &headers).unwrap_err();
        assert!(error.contains("Failed to read playlist body"), "{error}");
    }

    #[test]
    fn test_is_m3u8_uri() {
        assert!(is_m3u8_uri("https://example.com/video.m3u8"));
        assert!(is_m3u8_uri("https://example.com/video.m3u8?token=abc"));
        assert!(is_m3u8_uri("https://example.com/path/index.M3U8"));
        assert!(is_m3u8_uri("https://example.com/video.m3u"));
        assert!(is_m3u8_uri("  https://example.com/video.m3u8  "));
        assert!(!is_m3u8_uri("https://example.com/video.mp4"));
        assert!(!is_m3u8_uri("https://example.com/m3u8/notaplaylist"));
        assert!(!is_m3u8_uri(""));
    }

    #[test]
    fn test_resolve_segment_url_bare_percent_like_gopeed() {
        let base = "https://cdn.example.com/vod/index.m3u8";
        for (reference, expected) in [
            ("seg01.ts", "https://cdn.example.com/vod/seg01.ts"),
            ("100%.ts", "https://cdn.example.com/vod/100%25.ts"),
            ("video%2.ts", "https://cdn.example.com/vod/video%252.ts"),
            ("../media/50%.ts", "https://cdn.example.com/media/50%25.ts"),
            ("seg.ts?token=abc%", "https://cdn.example.com/vod/seg.ts?token=abc%"),
            ("a%20b.ts", "https://cdn.example.com/vod/a%20b.ts"),
            ("10:00:00.ts", "https://cdn.example.com/vod/10:00:00.ts"),
            ("https://other.example.com/a%.ts", "https://other.example.com/a%25.ts"),
        ] {
            let got = resolve_segment_url(base, reference).unwrap();
            assert_eq!(got, expected, "reference {reference:?}");
        }
        assert_eq!(
            resolve_segment_url(base, "100%\u{7f}seg.ts").unwrap(),
            "100%\u{7f}seg.ts"
        );
    }

    fn test_resolve_segment_url_absolute() {
        let result = resolve_segment_url(
            "https://cdn.example.com/hls/master.m3u8",
            "https://other.com/seg0.ts",
        );
        assert_eq!(result.unwrap(), "https://other.com/seg0.ts");
    }

    #[test]
    fn test_resolve_segment_url_relative() {
        let result = resolve_segment_url("https://cdn.example.com/hls/master.m3u8", "seg0.ts");
        assert_eq!(result.unwrap(), "https://cdn.example.com/hls/seg0.ts");
    }

    #[test]
    fn test_resolve_segment_url_absolute_path() {
        let result =
            resolve_segment_url("https://cdn.example.com/hls/master.m3u8", "/videos/seg0.ts");
        assert_eq!(result.unwrap(), "https://cdn.example.com/videos/seg0.ts");
    }

    #[test]
    fn test_parse_hex_iv() {
        let iv = parse_hex_iv("0x00000000000000000000000000000001");
        assert!(iv.is_some());
        let bytes = iv.unwrap();
        assert_eq!(bytes.len(), 16);
        assert_eq!(bytes[15], 1);
        assert_eq!(bytes[0], 0);
    }

    #[test]
    fn short_hex_ivs_are_left_padded() {
        let one = parse_hex_iv("0x1").unwrap();
        assert_eq!(one.len(), 16);
        assert_eq!(one[15], 1);
        assert!(one[..15].iter().all(|b| *b == 0));
        let abc = parse_hex_iv("ABCDEF").unwrap();
        assert_eq!(abc.len(), 16);
        assert_eq!(abc[13..], [0xAB, 0xCD, 0xEF]);
        assert!(abc[..13].iter().all(|b| *b == 0));
        assert!(parse_hex_iv("0x").is_none());
        assert!(parse_hex_iv("0xZZ").is_none());
        assert!(parse_hex_iv(&"1".repeat(33)).is_none());
    }

    #[test]
    fn playlists_with_an_unparsable_iv_are_rejected() {
        let pl = "#EXTM3U\n#EXT-X-TARGETDURATION:4\n\
            #EXT-X-KEY:METHOD=AES-128,URI=\"https://e.com/k\",IV=0xZZ\n\
            #EXTINF:4.0,\ns.ts\n#EXT-X-ENDLIST\n";
        let err = parse_playlist_bytes(pl.as_bytes(), "https://e.com/a.m3u8").err();
        assert!(err.is_some_and(|e| e.contains("invalid IV")));
    }

    #[test]
    fn test_parse_playlist_master() {
        let data = b"#EXTM3U\n\
            #EXT-X-STREAM-INF:BANDWIDTH=1280000,RESOLUTION=720x480\n\
            low.m3u8\n\
            #EXT-X-STREAM-INF:BANDWIDTH=2560000,RESOLUTION=1280x720\n\
            mid.m3u8\n\
            #EXT-X-STREAM-INF:BANDWIDTH=7680000,RESOLUTION=1920x1080\n\
            high.m3u8\n";

        let result = parse_playlist_bytes(data, "https://example.com/hls/master.m3u8");
        assert!(result.is_ok());
        if let ParsedPlaylist::Master { variants } = result.unwrap() {
            assert_eq!(variants.len(), 3);
            assert_eq!(variants[0].bandwidth, 1280000);
            assert_eq!(variants[0].url, "https://example.com/hls/low.m3u8");
            assert_eq!(variants[2].bandwidth, 7680000);
        } else {
            panic!("Expected master playlist");
        }
    }

    #[test]
    fn master_skips_iframe_variants_and_flags_separate_audio() {
        let data = b"#EXTM3U\n\
            #EXT-X-MEDIA:TYPE=AUDIO,GROUP-ID=\"aud\",NAME=\"en\",DEFAULT=YES,URI=\"audio.m3u8\"\n\
            #EXT-X-STREAM-INF:BANDWIDTH=1000,AUDIO=\"aud\"\n\
            v.m3u8\n\
            #EXT-X-I-FRAME-STREAM-INF:BANDWIDTH=9999999,URI=\"iframe.m3u8\"\n";
        let Ok(ParsedPlaylist::Master { variants }) =
            parse_playlist_bytes(data, "https://e.com/m.m3u8")
        else {
            panic!("expected master playlist");
        };
        assert_eq!(variants.len(), 1);
        assert_eq!(variants[0].url, "https://e.com/v.m3u8");
        assert!(variants[0].separate_audio);
    }

    #[test]
    fn rejects_unsupported_encryption() {
        for key in [
            "#EXT-X-KEY:METHOD=SAMPLE-AES,URI=\"k\"",
            "#EXT-X-KEY:METHOD=AES-128,URI=\"skd://x\",KEYFORMAT=\"com.apple.streamingkeydelivery\"",
            "#EXT-X-KEY:METHOD=AES-128",
        ] {
            let pl = format!(
                "#EXTM3U\n#EXT-X-TARGETDURATION:4\n{key}\n#EXTINF:4.0,\ns.ts\n#EXT-X-ENDLIST\n"
            );
            let err = parse_playlist_bytes(pl.as_bytes(), "https://e.com/a.m3u8").err();
            assert!(
                err.is_some_and(|e| e.contains("Unsupported HLS encryption")),
                "{key}"
            );
        }
    }

    #[test]
    fn byte_range_offset_resets_for_a_new_resource() {
        let pl = b"#EXTM3U\n#EXT-X-TARGETDURATION:4\n\
            #EXTINF:4.0,\n#EXT-X-BYTERANGE:100@0\na.ts\n\
            #EXTINF:4.0,\n#EXT-X-BYTERANGE:50\na.ts\n\
            #EXTINF:4.0,\n#EXT-X-BYTERANGE:70\nb.ts\n#EXT-X-ENDLIST\n";
        let Ok(ParsedPlaylist::Media { segments, .. }) =
            parse_playlist_bytes(pl, "https://e.com/a.m3u8")
        else {
            panic!("expected media playlist");
        };
        let offsets: Vec<u64> = segments
            .iter()
            .map(|s| s.byte_range.as_ref().map(|r| r.offset).unwrap_or(u64::MAX))
            .collect();
        assert_eq!(offsets, [0, 100, 0]);
    }

    #[test]
    fn accepts_fmp4_playlist_with_ext_x_map() {
        let pl = b"#EXTM3U\n#EXT-X-VERSION:7\n#EXT-X-TARGETDURATION:4\n#EXT-X-MAP:URI=\"init.mp4\",BYTERANGE=\"10@0\"\n#EXTINF:4.0,\n#EXT-X-BYTERANGE:10@10\nmedia.mp4\n#EXT-X-ENDLIST\n";
        let Ok(ParsedPlaylist::Media { segments, .. }) =
            parse_playlist_bytes(pl, "https://example.com/a.m3u8")
        else {
            panic!("expected media playlist");
        };
        assert_eq!(segments.len(), 2);
        assert!(segments[0].is_init);
        assert_eq!(segments[0].url, "https://example.com/init.mp4");
        let range = segments[0].byte_range.as_ref().unwrap();
        assert_eq!((range.length, range.offset), (10, 0));
        assert!(!segments[1].is_init);
        assert_eq!(segments[1].url, "https://example.com/media.mp4");
    }

    #[test]
    fn rejects_multiple_ext_x_map() {
        let pl = b"#EXTM3U\n#EXT-X-VERSION:7\n#EXT-X-TARGETDURATION:4\n#EXT-X-MAP:URI=\"init1.mp4\"\n#EXTINF:4.0,\nseg1.m4s\n#EXT-X-MAP:URI=\"init2.mp4\"\n#EXTINF:4.0,\nseg2.m4s\n#EXT-X-ENDLIST\n";
        let err = parse_playlist_bytes(pl, "https://example.com/a.m3u8").err();
        assert!(err.is_some_and(|e| e.contains("multiple EXT-X-MAP")));
    }

    #[test]
    fn test_parse_playlist_media() {
        let data = b"#EXTM3U\n\
            #EXT-X-TARGETDURATION:10\n\
            #EXT-X-MEDIA-SEQUENCE:0\n\
            #EXTINF:9.009,\n\
            seg0.ts\n\
            #EXTINF:9.009,\n\
            seg1.ts\n\
            #EXTINF:3.003,\n\
            seg2.ts\n\
            #EXT-X-ENDLIST\n";

        let result = parse_playlist_bytes(data, "https://example.com/hls/playlist.m3u8");
        assert!(result.is_ok());
        if let ParsedPlaylist::Media {
            segments, end_list, ..
        } = result.unwrap()
        {
            assert!(end_list);
            assert_eq!(segments.len(), 3);
            assert_eq!(segments[0].url, "https://example.com/hls/seg0.ts");
        } else {
            panic!("Expected media playlist");
        }
    }
}
