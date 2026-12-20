//! 逐行移植自 XDM `xdm-core/src/main/java/xdm/core/downloaders/web/streaming/manifest/hls/`
//! 与 `downloader/hls/{HlsPlaylistStore,HlsKeyStore}.kt`：HLS 主/媒体播放列表解析、
//! 字节范围与 AES-128 状态、WebVTT 字幕组，以及 `<id>.playlists` / `<id>.keys` 存储。
//!
//! 上游：XDM https://github.com/subhra74/xdm
//! Copyright 2026 Subhra Das Gupta
//! SPDX-License-Identifier: GPL-3.0-or-later WITH AdditionRef-XDM-Android-Official-Store-Builds
//! 本项目按 AGPL-3.0-or-later 兼容方式并入，保留上游版权与许可声明。

use std::collections::BTreeMap;
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use std::time::{SystemTime, UNIX_EPOCH};

use regex::Regex;
use url::Url;

pub const EXT_X_STREAM_INF: &str = "#EXT-X-STREAM-INF:";
pub const AUDIO: &str = "AUDIO";
pub const VIDEO: &str = "VIDEO";
pub const SUBTITLES: &str = "SUBTITLES";
pub const EXT_X_MEDIA: &str = "#EXT-X-MEDIA:";
pub const EXT_X_BYTERANGE: &str = "#EXT-X-BYTERANGE:";
pub const EXTINF: &str = "#EXTINF:";
pub const EXT_X_MEDIA_SEQUENCE: &str = "#EXT-X-MEDIA-SEQUENCE:";
pub const EXT_X_KEY: &str = "#EXT-X-KEY:";
pub const EXT_X_MAP: &str = "#EXT-X-MAP:";
pub const EXT_X_VERSION: &str = "#EXT-X-VERSION:";
pub const EXT_X_I_FRAMES_ONLY: &str = "#EXT-X-I-FRAMES-ONLY";
pub const EXT_X_INDEPENDENT_SEGMENTS: &str = "#EXT-X-INDEPENDENT-SEGMENTS";
pub const EXT_X_DISCONTINUITY: &str = "#EXT-X-DISCONTINUITY";
pub const EXT_X_ENDLIST: &str = "#EXT-X-ENDLIST";
pub const EXT_X_PLAYLIST_TYPE: &str = "#EXT-X-PLAYLIST-TYPE:";
pub const METHOD: &str = "METHOD";
pub const MAX_PLAYLIST_BYTES: usize = 4 * 1024 * 1024;
pub const MAX_KEY_BYTES: usize = 1024;

#[derive(Clone, Debug, PartialEq)]
pub struct HlsMediaSegment {
    pub url: String,
    pub byte_range: Option<(u64, u64)>,
    pub duration: f64,
    pub key_url: Option<String>,
    pub iv: Option<String>,
    pub encrypted: bool,
    pub discontinuity: bool,
    pub init: bool,
}

#[derive(Clone, Debug, PartialEq)]
pub struct HlsPlaylist {
    pub media_segments: Vec<HlsMediaSegment>,
    pub encrypted: bool,
    pub has_byte_range: bool,
    pub total_duration: f64,
    pub key_frame_only: bool,
    pub has_init_section: bool,
    pub version: i64,
    pub independent: bool,
    pub has_discontinuity: bool,
    pub end_list: bool,
    pub playlist_type: Option<String>,
}

impl HlsPlaylist {
    /// 对应上游 `isLive`：没有 ENDLIST 且不是 VOD 即视为仍可能增长。
    pub fn is_live(&self) -> bool {
        !self.end_list
            && !self
                .playlist_type
                .as_deref()
                .map(|value| value.eq_ignore_ascii_case("VOD"))
                .unwrap_or(false)
    }

    /// 对应上游 `byteRangeTotal`：所有片段（含初始化段）都有字节范围时返回总字节数。
    pub fn byte_range_total(&self) -> Option<u64> {
        if self.media_segments.is_empty() {
            return None;
        }
        let mut total = 0u64;
        for segment in &self.media_segments {
            total = total.checked_add(segment.byte_range?.1)?;
        }
        Some(total)
    }

    /// 对应上游 `singleFileHttpUrl`：同一 URL 上从 0 连续铺满且未加密的字节范围可退化为整文件直链。
    pub fn single_file_http_url(&self) -> Option<&str> {
        if self.encrypted || self.media_segments.is_empty() {
            return None;
        }
        let url = self.media_segments.first()?.url.as_str();
        let mut expected_offset = 0u64;
        for segment in &self.media_segments {
            if segment.encrypted || segment.url != url {
                return None;
            }
            let (offset, length) = segment.byte_range?;
            if offset != expected_offset {
                return None;
            }
            expected_offset = expected_offset.checked_add(length)?;
        }
        Some(url)
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct HlsSubtitleTrack {
    pub name: String,
    pub language: String,
    pub playlist_url: String,
    pub is_default: bool,
    pub forced: bool,
}

#[derive(Clone, Debug, PartialEq)]
pub struct HlsMasterPlaylist {
    pub video_playlist: Option<String>,
    pub audio_playlist: Option<String>,
    pub attributes: BTreeMap<String, String>,
    pub independent: bool,
    pub subtitles: Vec<HlsSubtitleTrack>,
}

impl HlsMasterPlaylist {
    /// 对应上游 `getInfoString`：分辨率 / 码率（kbps）/ 名称 / 语言。
    pub fn info_string(&self) -> Option<String> {
        let mut parts = Vec::new();
        if let Some(value) = self.attributes.get("RESOLUTION") {
            parts.push(value.clone());
        }
        if let Some(value) = self.attributes.get("BANDWIDTH") {
            let kbps = value.parse::<i64>().unwrap_or(0) / 1024;
            parts.push(format!("{kbps} kbps"));
        }
        for key in ["NAME", "LANGUAGE"] {
            if let Some(value) = self.attributes.get(key) {
                parts.push(value.clone());
            }
        }
        if parts.is_empty() {
            None
        } else {
            Some(parts.join(" "))
        }
    }
}

fn attribute_regex() -> &'static Regex {
    static PATTERN: OnceLock<Regex> = OnceLock::new();
    PATTERN.get_or_init(|| {
        Regex::new(r#"([A-Z0-9-]+)=(?:"([^"]*)"|([^,]*))"#).expect("valid HLS attribute regex")
    })
}

/// 对应上游 `parseAttributes`。
pub fn parse_attributes(attribute_string: &str) -> BTreeMap<String, String> {
    let mut attributes = BTreeMap::new();
    for capture in attribute_regex().captures_iter(attribute_string) {
        let key = capture.get(1).map(|m| m.as_str()).unwrap_or("");
        let value = capture
            .get(2)
            .or_else(|| capture.get(3))
            .map(|m| m.as_str())
            .unwrap_or("");
        if !key.is_empty() {
            attributes.insert(key.to_string(), value.to_string());
        }
    }
    attributes
}

/// 对应上游 `toBigEndian128BitHex`。
pub fn to_big_endian_128_bit_hex(number: i64) -> String {
    format!("{:032X}", number as i128 as u128)
}

fn find_sig(manifest: &str) -> bool {
    manifest.lines().any(|line| {
        let trimmed = line.trim().trim_start_matches('\u{feff}');
        trimmed.starts_with("#EXTM3U")
    })
}

fn split_url_parts(
    raw: &str,
) -> Result<(String, String, String, Option<String>, Option<String>), String> {
    let parsed = Url::parse(raw).map_err(|_| format!("Not an http(s) URL: {raw}"))?;
    let scheme = parsed.scheme().to_string();
    if scheme != "http" && scheme != "https" {
        return Err(format!("Not an http(s) URL: {raw}"));
    }
    let without_fragment = raw.split('#').next().unwrap_or(raw);
    let (without_query, query) = match without_fragment.split_once('?') {
        Some((head, q)) => (head, Some(q.to_string())),
        None => (without_fragment, None),
    };
    let scheme_end = without_query
        .find("://")
        .ok_or_else(|| format!("Not an http(s) URL: {raw}"))?
        + 3;
    let authority_and_path = &without_query[scheme_end..];
    let authority_end = authority_and_path
        .find('/')
        .unwrap_or(authority_and_path.len());
    let authority = authority_and_path[..authority_end].to_string();
    let mut path = authority_and_path[authority_end..].to_string();
    if path.is_empty() {
        path = "/".to_string();
    }
    let fragment = raw.split_once('#').map(|(_, f)| f.to_string());
    Ok((scheme, authority, path, query, fragment))
}

fn normalize_path(path: &str) -> String {
    let mut segments: Vec<&str> = Vec::new();
    let trailing_slash = path.ends_with('/');
    for part in path.split('/') {
        match part {
            "" | "." => {}
            ".." => {
                segments.pop();
            }
            other => segments.push(other),
        }
    }
    let mut out = format!("/{}", segments.join("/"));
    if trailing_slash && !out.ends_with('/') {
        out.push('/');
    }
    out
}

fn origin_and_base(raw: &str) -> Result<(String, String, String), String> {
    let (scheme, authority, path, _, _) = split_url_parts(raw)?;
    Ok((scheme.clone(), format!("{scheme}://{authority}"), path))
}

fn same_origin(a: &str, b: &str) -> bool {
    let (Ok(a), Ok(b)) = (Url::parse(a), Url::parse(b)) else {
        return false;
    };
    a.scheme() == b.scheme()
        && a.host_str().map(str::to_ascii_lowercase) == b.host_str().map(str::to_ascii_lowercase)
        && a.port_or_known_default() == b.port_or_known_default()
}

/// 对应上游 `common/Helpers.kt::resolveUri`（保留方括号等浏览器可接受字符）。
pub fn resolve_uri(base_url: &str, raw_url: &str) -> Result<String, String> {
    let link = raw_url.replace(['"', '\''], "");
    let base = Url::parse(base_url).map_err(|_| format!("Not an http(s) URL: {base_url}"))?;
    if base.scheme() != "http" && base.scheme() != "https" {
        return Err(format!("Not an http(s) URL: {base_url}"));
    }
    if link.is_empty() {
        return Ok(base_url.to_string());
    }
    let link_no_fragment = link.split('#').next().unwrap_or(&link);
    let fragment = link.split_once('#').map(|(_, f)| f);
    let (path_part, query) = match link_no_fragment.split_once('?') {
        Some((head, q)) => (head, Some(q)),
        None => (link_no_fragment, None),
    };

    let resolved = if link.starts_with("http://") || link.starts_with("https://") {
        let parsed = Url::parse(&link).map_err(|_| format!("Not an http(s) URL: {link}"))?;
        if parsed.scheme() != "http" && parsed.scheme() != "https" {
            return Err(format!("Not an http(s) URL: {link}"));
        }
        link.clone()
    } else if let Some(rest) = link.strip_prefix("//") {
        let candidate = format!("{}://{}", base.scheme(), rest);
        Url::parse(&candidate).map_err(|_| format!("Not an http(s) URL: {link}"))?;
        candidate
    } else if link.contains("://") {
        return Err(format!("Not an http(s) URL: {link}"));
    } else {
        let (scheme, origin, base_path) = origin_and_base(base_url)?;
        let resolved_path = if path_part.is_empty() {
            base_path.clone()
        } else if path_part.starts_with('/') {
            normalize_path(path_part)
        } else {
            let dir = base_path
                .rfind('/')
                .map(|idx| base_path[..=idx].to_string())
                .unwrap_or_else(|| "/".to_string());
            normalize_path(&format!("{dir}{path_part}"))
        };
        let mut candidate = format!("{origin}{resolved_path}");
        if let Some(q) = query {
            candidate.push('?');
            candidate.push_str(q);
        }
        let _ = scheme;
        let _ = base;
        candidate
    };
    let mut out = resolved;
    if let Some(fragment) = fragment {
        if !out.contains('#') {
            out.push('#');
            out.push_str(fragment);
        }
    }
    Ok(out)
}

fn playlist_query(raw: &str) -> String {
    raw.split('#')
        .next()
        .unwrap_or(raw)
        .split_once('?')
        .map(|(_, q)| q.to_string())
        .unwrap_or_default()
}

fn apply_query(base_url: &str, resolved: &str, query: &str) -> String {
    if query.is_empty() || !same_origin(base_url, resolved) {
        return resolved.to_string();
    }
    let before_fragment = resolved.split('#').next().unwrap_or(resolved);
    if before_fragment.contains('?') {
        return resolved.to_string();
    }
    if let Some((head, fragment)) = resolved.split_once('#') {
        format!("{head}?{query}#{fragment}")
    } else {
        format!("{resolved}?{query}")
    }
}

fn parse_byte_range(text: &str) -> Result<(u64, u64), String> {
    let mut attrs = text.split('@');
    let length = attrs
        .next()
        .unwrap_or("")
        .trim()
        .parse::<u64>()
        .map_err(|_| format!("Invalid byte range: {text}"))?;
    let offset = match attrs.next() {
        Some(value) => value
            .trim()
            .parse::<u64>()
            .map_err(|_| format!("Invalid byte range: {text}"))?,
        None => 0,
    };
    Ok((offset, length))
}

/// 对应上游 `HlsParser.parseMediaSegments`。
pub fn parse_media_segments(input: &str, playlist_url: &str) -> Result<HlsPlaylist, String> {
    let input = input.strip_prefix('\u{feff}').unwrap_or(input);
    if !find_sig(input) {
        return Err("Invalid HLS manifest, header signature not found !".to_string());
    }
    let base_url =
        Url::parse(playlist_url).map_err(|_| format!("Not an http(s) URL: {playlist_url}"))?;
    if base_url.scheme() != "http" && base_url.scheme() != "https" {
        return Err(format!("Not an http(s) URL: {playlist_url}"));
    }
    let query = playlist_query(playlist_url);
    let resolved_url = |raw: &str| -> Result<String, String> {
        let resolved = resolve_uri(playlist_url, raw)?;
        Ok(apply_query(playlist_url, &resolved, &query))
    };

    let mut segments: Vec<HlsMediaSegment> = Vec::new();
    let mut pending_byte_range: Option<(u64, u64)> = None;
    let mut segment_end_offset = 0u64;
    let mut duration = 0.0f64;
    let mut total_duration = 0.0f64;
    let mut key_url: Option<String> = None;
    let mut iv: Option<String> = None;
    let mut missing_iv = true;
    let mut is_encrypted = false;
    let mut any_encrypted = false;
    let mut media_sequence = 0i64;
    let mut has_byte_range = false;
    let mut key_frame_only = false;
    let mut has_init_section = false;
    let mut version = -1i64;
    let mut independent = false;
    let mut has_discontinuity = false;
    let mut pending_discontinuity = false;
    let mut end_list = false;
    let mut playlist_type: Option<String> = None;

    for raw_line in input.lines() {
        let line = raw_line.trim();
        if line.is_empty() {
            continue;
        }
        if !line.starts_with('#') {
            let url = resolved_url(line)?;
            let effective_iv = if is_encrypted && missing_iv {
                Some(to_big_endian_128_bit_hex(media_sequence))
            } else {
                iv.clone()
            };
            let encrypted = is_encrypted || any_encrypted;
            if is_encrypted {
                any_encrypted = true;
            }
            let discontinuity = pending_discontinuity;
            if pending_discontinuity {
                has_discontinuity = true;
                pending_discontinuity = false;
            }
            let byte_range = pending_byte_range.take();
            segments.push(HlsMediaSegment {
                url,
                byte_range,
                duration,
                key_url: key_url.clone(),
                iv: effective_iv,
                encrypted,
                discontinuity,
                init: false,
            });
            total_duration += duration;
            media_sequence += 1;
            continue;
        }
        if line == EXT_X_ENDLIST {
            end_list = true;
        } else if let Some(rest) = line.strip_prefix(EXT_X_PLAYLIST_TYPE) {
            playlist_type = Some(rest.trim().to_string());
        } else if line == EXT_X_DISCONTINUITY {
            pending_discontinuity = true;
        } else if line.starts_with(EXT_X_I_FRAMES_ONLY) {
            key_frame_only = true;
        } else if let Some(rest) = line.strip_prefix(EXT_X_VERSION) {
            version = rest
                .trim()
                .parse::<i64>()
                .map_err(|_| format!("Invalid playlist version: {rest}"))?;
        } else if let Some(rest) = line.strip_prefix(EXT_X_BYTERANGE) {
            has_byte_range = true;
            let (offset, length) = parse_byte_range(rest.trim())?;
            let start = if offset > 0 {
                offset
            } else {
                segment_end_offset
            };
            segment_end_offset = start.saturating_add(length);
            pending_byte_range = Some((start, length));
        } else if let Some(rest) = line.strip_prefix(EXTINF) {
            let first = rest.split(',').next().unwrap_or("").trim();
            duration = first
                .parse::<f64>()
                .map_err(|_| format!("Invalid segment duration: {rest}"))?;
        } else if let Some(rest) = line.strip_prefix(EXT_X_MEDIA_SEQUENCE) {
            media_sequence = rest
                .trim()
                .parse::<i64>()
                .map_err(|_| format!("Invalid media sequence: {rest}"))?;
        } else if let Some(rest) = line.strip_prefix(EXT_X_KEY) {
            let attributes = parse_attributes(rest);
            if let Some(method) = attributes.get(METHOD) {
                let key_format = attributes
                    .get("KEYFORMAT")
                    .map(String::as_str)
                    .unwrap_or("identity");
                if method.eq_ignore_ascii_case("NONE") {
                    is_encrypted = false;
                    key_url = None;
                    iv = None;
                    missing_iv = true;
                    continue;
                }
                if method.eq_ignore_ascii_case("AES-128")
                    && key_format.eq_ignore_ascii_case("identity")
                {
                    let raw_key = attributes
                        .get("URI")
                        .ok_or_else(|| "Unsupported encryption".to_string())?;
                    key_url = Some(resolved_url(raw_key)?);
                    if let Some(value) = attributes.get("IV") {
                        missing_iv = false;
                        iv = Some(value.clone());
                    } else {
                        missing_iv = true;
                        iv = None;
                    }
                    is_encrypted = true;
                    continue;
                }
                if method.to_ascii_uppercase().starts_with("SAMPLE-AES") {
                    return Err(
                        "SAMPLE-AES encryption is not supported (only full-segment AES-128)"
                            .to_string(),
                    );
                }
                return Err("Unsupported encryption".to_string());
            } else {
                is_encrypted = true;
            }
        } else if let Some(rest) = line.strip_prefix(EXT_X_MAP) {
            let attributes = parse_attributes(rest);
            if let Some(raw_uri) = attributes.get("URI") {
                has_init_section = true;
                let url = resolved_url(raw_uri)?;
                let byte_range = match attributes.get("BYTERANGE") {
                    Some(raw_range) => Some(parse_byte_range(raw_range)?),
                    None => None,
                };
                let segment_key = match key_url.as_deref() {
                    Some(raw_key) => Some(resolved_url(raw_key)?),
                    None => None,
                };
                segments.push(HlsMediaSegment {
                    url,
                    byte_range,
                    duration: 0.0,
                    key_url: segment_key,
                    iv: iv.clone(),
                    encrypted: is_encrypted,
                    discontinuity: false,
                    init: true,
                });
            }
        } else if line.starts_with(EXT_X_INDEPENDENT_SEGMENTS) {
            independent = true;
        }
    }

    if segments.is_empty() {
        return Err("No media segment in playlist".to_string());
    }
    Ok(HlsPlaylist {
        media_segments: segments,
        encrypted: any_encrypted,
        has_byte_range,
        total_duration,
        key_frame_only,
        has_init_section,
        version,
        independent,
        has_discontinuity,
        end_list,
        playlist_type,
    })
}

/// 对应上游 `HlsParser.isMasterPlaylist`。
pub fn is_master_playlist(input: &str) -> bool {
    let needle = EXT_X_STREAM_INF.trim_end_matches(':').to_ascii_lowercase();
    input.to_ascii_lowercase().contains(&needle)
}

fn subtitle_group(
    stream_inf: &BTreeMap<String, String>,
    media: &[BTreeMap<String, String>],
    playlist_url: &str,
) -> Result<Vec<HlsSubtitleTrack>, String> {
    if let Some(codecs) = stream_inf.get("CODECS") {
        if codecs.to_ascii_lowercase().contains("stpp") {
            return Ok(Vec::new());
        }
    }
    let group = stream_inf.get(SUBTITLES).map(String::as_str).unwrap_or("");
    let mut tracks = Vec::new();
    for item in media {
        if item.get("TYPE").map(String::as_str) != Some(SUBTITLES) {
            continue;
        }
        if item.get("GROUP-ID").map(String::as_str) != Some(group) {
            continue;
        }
        let Some(raw_uri) = item.get("URI") else {
            continue;
        };
        tracks.push(HlsSubtitleTrack {
            name: item.get("NAME").cloned().unwrap_or_default(),
            language: item.get("LANGUAGE").cloned().unwrap_or_default(),
            playlist_url: resolve_uri(playlist_url, raw_uri)?,
            is_default: item.get("DEFAULT").map(String::as_str) == Some("YES"),
            forced: item.get("FORCED").map(String::as_str) == Some("YES"),
        });
    }
    Ok(tracks)
}

/// 对应上游 `HlsParser.parseMasterPlaylist`。
pub fn parse_master_playlist(
    input: &str,
    playlist_url: &str,
) -> Result<Vec<HlsMasterPlaylist>, String> {
    let input = input.strip_prefix('\u{feff}').unwrap_or(input);
    if !find_sig(input) {
        return Err("Invalid HLS manifest, header signature not found !".to_string());
    }
    let base_url =
        Url::parse(playlist_url).map_err(|_| format!("Not an http(s) URL: {playlist_url}"))?;
    if base_url.scheme() != "http" && base_url.scheme() != "https" {
        return Err(format!("Not an http(s) URL: {playlist_url}"));
    }
    let mut variants: Vec<(BTreeMap<String, String>, String)> = Vec::new();
    let mut media: Vec<BTreeMap<String, String>> = Vec::new();
    let mut pending_stream_inf: Option<BTreeMap<String, String>> = None;
    let mut independent = false;

    for raw_line in input.lines() {
        let line = raw_line.trim();
        if line.is_empty() {
            continue;
        }
        if !line.starts_with('#') {
            if let Some(stream_inf) = pending_stream_inf.take() {
                variants.push((stream_inf, resolve_uri(playlist_url, line)?));
            }
            continue;
        }
        if let Some(rest) = line.strip_prefix(EXT_X_STREAM_INF) {
            pending_stream_inf = Some(parse_attributes(rest));
        } else if let Some(rest) = line.strip_prefix(EXT_X_MEDIA) {
            media.push(parse_attributes(rest));
        } else if line.starts_with(EXT_X_INDEPENDENT_SEGMENTS) {
            independent = true;
        }
    }
    if variants.is_empty() {
        return Err("No attribute in stream info, can't parse HLS manifest".to_string());
    }

    let mut out = Vec::new();
    for (stream_inf, video_url) in variants {
        let subtitles = subtitle_group(&stream_inf, &media, playlist_url)?;
        let mut alternate_found = false;

        if let Some(group) = stream_inf.get(AUDIO) {
            alternate_found = true;
            for item in &media {
                if item.get("TYPE").map(String::as_str) != Some("AUDIO") {
                    continue;
                }
                if item.get("GROUP-ID") != Some(group) {
                    continue;
                }
                let audio_url = match item.get("URI") {
                    Some(raw) => Some(resolve_uri(playlist_url, raw)?),
                    None => None,
                };
                let mut attributes = stream_inf.clone();
                attributes.extend(item.clone());
                out.push(HlsMasterPlaylist {
                    video_playlist: Some(video_url.clone()),
                    audio_playlist: audio_url,
                    attributes,
                    independent,
                    subtitles: subtitles.clone(),
                });
            }
        }
        if alternate_found {
            continue;
        }

        if let Some(group) = stream_inf.get(VIDEO) {
            alternate_found = true;
            for item in &media {
                if item.get("TYPE").map(String::as_str) != Some(VIDEO) {
                    continue;
                }
                if item.get("GROUP-ID") != Some(group) {
                    continue;
                }
                let video = match item.get("URI") {
                    Some(raw) => Some(resolve_uri(playlist_url, raw)?),
                    None => None,
                };
                let mut attributes = stream_inf.clone();
                attributes.extend(item.clone());
                out.push(HlsMasterPlaylist {
                    video_playlist: video,
                    audio_playlist: Some(video_url.clone()),
                    attributes,
                    independent,
                    subtitles: subtitles.clone(),
                });
            }
        }
        if alternate_found {
            continue;
        }

        out.push(HlsMasterPlaylist {
            video_playlist: Some(video_url),
            audio_playlist: None,
            attributes: stream_inf,
            independent,
            subtitles,
        });
    }
    Ok(out)
}

fn store_file_name(id: i64, suffix: &str) -> String {
    format!("{id}.{suffix}")
}

fn write_atomic(
    config_dir: &str,
    file_name: &str,
    payload: &[u8],
    owner_only: bool,
) -> std::io::Result<()> {
    let dir = Path::new(config_dir);
    fs::create_dir_all(dir)?;
    let nonce = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let temp_path: PathBuf = dir.join(format!(".{file_name}.{}.{}.tmp", std::process::id(), nonce));
    {
        let mut file = fs::File::create(&temp_path)?;
        file.write_all(payload)?;
        file.flush()?;
    }
    #[cfg(unix)]
    if owner_only {
        use std::os::unix::fs::PermissionsExt;
        let _ = fs::set_permissions(&temp_path, fs::Permissions::from_mode(0o600));
    }
    let destination = dir.join(file_name);
    if destination.exists() {
        let _ = fs::remove_file(&destination);
    }
    match fs::rename(&temp_path, &destination) {
        Ok(()) => Ok(()),
        Err(err) => {
            let _ = fs::remove_file(&temp_path);
            Err(err)
        }
    }
}

fn encode_entries(entries: &BTreeMap<String, Vec<u8>>) -> Vec<u8> {
    let mut out = Vec::new();
    out.extend_from_slice(&(entries.len() as i32).to_be_bytes());
    for (url, data) in entries {
        let url_bytes = url.as_bytes();
        out.extend_from_slice(&(url_bytes.len() as i32).to_be_bytes());
        out.extend_from_slice(url_bytes);
        out.extend_from_slice(&(data.len() as i32).to_be_bytes());
        out.extend_from_slice(data);
    }
    out
}

fn read_i32(data: &[u8], cursor: &mut usize) -> Option<i32> {
    let end = cursor.checked_add(4)?;
    let bytes: [u8; 4] = data.get(*cursor..end)?.try_into().ok()?;
    *cursor = end;
    Some(i32::from_be_bytes(bytes))
}

fn read_bytes(data: &[u8], cursor: &mut usize, len: usize) -> Option<Vec<u8>> {
    let end = cursor.checked_add(len)?;
    let out = data.get(*cursor..end)?.to_vec();
    *cursor = end;
    Some(out)
}

fn decode_entries(data: &[u8], max_entry_size: usize) -> Option<BTreeMap<String, Vec<u8>>> {
    let mut cursor = 0usize;
    let count = read_i32(data, &mut cursor)?;
    if count < 0 {
        return None;
    }
    let mut out = BTreeMap::new();
    for _ in 0..count {
        let url_len = read_i32(data, &mut cursor)?;
        if url_len < 0 || url_len as usize > MAX_PLAYLIST_BYTES {
            return None;
        }
        let url_bytes = read_bytes(data, &mut cursor, url_len as usize)?;
        let url = String::from_utf8(url_bytes).ok()?;
        let size = read_i32(data, &mut cursor)?;
        if size < 0 || size as usize > max_entry_size {
            return None;
        }
        let bytes = read_bytes(data, &mut cursor, size as usize)?;
        out.insert(url, bytes);
    }
    Some(out)
}

fn delete_store_files(config_dir: &str, file_name: &str) {
    let dir = Path::new(config_dir);
    for candidate in [
        file_name.to_string(),
        format!("{file_name}.bak1"),
        format!("{file_name}.bak2"),
    ] {
        let _ = fs::remove_file(dir.join(candidate));
    }
}

/// 对应上游 `HlsPlaylistStore`：浏览器收到的播放列表文本，保存在 `<id>.playlists`。
pub struct HlsPlaylistStore;

impl HlsPlaylistStore {
    pub fn save(
        id: i64,
        config_dir: &str,
        playlists: &BTreeMap<String, Vec<u8>>,
    ) -> std::io::Result<()> {
        let file_name = store_file_name(id, "playlists");
        write_atomic(config_dir, &file_name, &encode_entries(playlists), false)
    }

    pub fn load(id: i64, config_dir: &str) -> BTreeMap<String, Vec<u8>> {
        let path = Path::new(config_dir).join(store_file_name(id, "playlists"));
        let Ok(data) = fs::read(path) else {
            return BTreeMap::new();
        };
        decode_entries(&data, MAX_PLAYLIST_BYTES).unwrap_or_default()
    }

    pub fn delete(id: i64, config_dir: &str) {
        delete_store_files(config_dir, &store_file_name(id, "playlists"));
    }
}

/// 对应上游 `HlsKeyStore`：AES-128 密钥保存在 `<id>.keys`（仅属主可读）。
pub struct HlsKeyStore;

impl HlsKeyStore {
    pub fn save(
        id: i64,
        config_dir: &str,
        keys: &BTreeMap<String, Vec<u8>>,
    ) -> std::io::Result<()> {
        let file_name = store_file_name(id, "keys");
        write_atomic(config_dir, &file_name, &encode_entries(keys), true)
    }

    pub fn load(id: i64, config_dir: &str) -> BTreeMap<String, Vec<u8>> {
        let path = Path::new(config_dir).join(store_file_name(id, "keys"));
        let Ok(data) = fs::read(path) else {
            return BTreeMap::new();
        };
        decode_entries(&data, MAX_KEY_BYTES).unwrap_or_default()
    }

    pub fn delete(id: i64, config_dir: &str) {
        delete_store_files(config_dir, &store_file_name(id, "keys"));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const BASE: &str = "https://host.example/path/index.m3u8";

    fn media(text: &str) -> HlsPlaylist {
        parse_media_segments(text, BASE).expect("media playlist should parse")
    }

    fn master(text: &str) -> Vec<HlsMasterPlaylist> {
        parse_master_playlist(text, BASE).expect("master playlist should parse")
    }

    fn attribute_parser() {
        let attrs = parse_attributes(
            r#"BANDWIDTH=800000,RESOLUTION=640x360,CODECS="avc1.4d401e,mp4a.40.2",NAME="English""#,
        );
        assert_eq!(attrs.get("BANDWIDTH").unwrap(), "800000");
        assert_eq!(attrs.get("RESOLUTION").unwrap(), "640x360");
        assert_eq!(attrs.get("CODECS").unwrap(), "avc1.4d401e,mp4a.40.2");
        assert_eq!(attrs.get("NAME").unwrap(), "English");
    }

    #[test]
    fn parse_attributes_and_hex() {
        attribute_parser();
        assert_eq!(
            to_big_endian_128_bit_hex(1),
            "00000000000000000000000000000001"
        );
        assert_eq!(
            to_big_endian_128_bit_hex(255),
            "000000000000000000000000000000FF"
        );
    }

    #[test]
    fn basic_vod_relative_urls_and_duration() {
        let p = media(
            "\u{feff}#EXTM3U\n#EXT-X-VERSION:3\n#EXTINF:4.5,\nseg0.ts\n#EXTINF:5,\nseg1.ts\n#EXT-X-ENDLIST\n",
        );
        assert_eq!(p.version, 3);
        assert!(p.end_list);
        assert!(!p.is_live());
        assert_eq!(p.media_segments.len(), 2);
        assert_eq!(p.media_segments[0].url, "https://host.example/path/seg0.ts");
        assert_eq!(p.media_segments[0].duration, 4.5);
        assert!((p.total_duration - 9.5).abs() < 1e-9);
    }

    #[test]
    fn brackets_and_protocol_relative_urls() {
        let p = media(
            "#EXTM3U\n#EXTINF:2,\nShow.[Group].seg0.ts\n#EXTINF:2,\n//cdn.example/a/seg1.ts\n#EXT-X-ENDLIST\n",
        );
        assert_eq!(
            p.media_segments[0].url,
            "https://host.example/path/Show.[Group].seg0.ts"
        );
        assert_eq!(p.media_segments[1].url, "https://cdn.example/a/seg1.ts");
    }

    #[test]
    fn query_passthrough_same_origin_only() {
        let url = "https://host.example/path/index.m3u8?token=abc";
        let p = parse_media_segments(
            "#EXTM3U\n#EXTINF:1,\nseg0.ts\n#EXTINF:1,\nhttps://cdn.example/seg1.ts\n#EXT-X-ENDLIST\n",
            url,
        )
        .unwrap();
        assert_eq!(
            p.media_segments[0].url,
            "https://host.example/path/seg0.ts?token=abc"
        );
        assert_eq!(p.media_segments[1].url, "https://cdn.example/seg1.ts");
    }

    #[test]
    fn i_frames_and_independent_segments() {
        let p = media(
            "#EXTM3U\n#EXT-X-I-FRAMES-ONLY\n#EXT-X-INDEPENDENT-SEGMENTS\n#EXTINF:1,\na.ts\n#EXT-X-ENDLIST\n",
        );
        assert!(p.key_frame_only);
        assert!(p.independent);
    }

    #[test]
    fn byte_range_explicit_and_continuation() {
        let p = media(
            "#EXTM3U\n#EXT-X-VERSION:4\n#EXTINF:1,\n#EXT-X-BYTERANGE:100@50\na.ts\n#EXTINF:1,\n#EXT-X-BYTERANGE:120\na.ts\n#EXT-X-ENDLIST\n",
        );
        assert!(p.has_byte_range);
        assert_eq!(p.media_segments[0].byte_range, Some((50, 100)));
        assert_eq!(p.media_segments[1].byte_range, Some((150, 120)));
    }

    #[test]
    fn byte_range_not_inherited() {
        let p = media(
            "#EXTM3U\n#EXTINF:1,\n#EXT-X-BYTERANGE:100@0\na.ts\n#EXTINF:1,\nb.ts\n#EXT-X-ENDLIST\n",
        );
        assert_eq!(p.media_segments[0].byte_range, Some((0, 100)));
        assert_eq!(p.media_segments[1].byte_range, None);
    }

    #[test]
    fn aes_key_explicit_and_default_iv() {
        let p = media(
            "#EXTM3U\n#EXT-X-MEDIA-SEQUENCE:7\n#EXT-X-KEY:METHOD=AES-128,URI=\"keys/k.bin\"\n#EXTINF:1,\na.ts\n#EXTINF:1,\nb.ts\n#EXT-X-ENDLIST\n",
        );
        assert!(p.encrypted);
        let first = &p.media_segments[0];
        assert!(first.encrypted);
        assert_eq!(
            first.key_url.as_deref(),
            Some("https://host.example/path/keys/k.bin")
        );
        assert_eq!(
            first.iv.as_deref(),
            Some("00000000000000000000000000000007")
        );
        assert_eq!(
            p.media_segments[1].iv.as_deref(),
            Some("00000000000000000000000000000008")
        );
        let explicit = media(
            "#EXTM3U\n#EXT-X-KEY:METHOD=AES-128,URI=\"k\",IV=0x00000000000000000000000000000042\n#EXTINF:1,\na.ts\n#EXT-X-ENDLIST\n",
        );
        assert_eq!(
            explicit.media_segments[0].iv.as_deref(),
            Some("0x00000000000000000000000000000042")
        );
    }

    #[test]
    fn aes_key_rotation_and_none() {
        let p = media(
            "#EXTM3U\n#EXT-X-KEY:METHOD=AES-128,URI=\"k1\"\n#EXTINF:1,\na.ts\n#EXT-X-KEY:METHOD=AES-128,URI=\"k2\"\n#EXTINF:1,\nb.ts\n#EXT-X-KEY:METHOD=NONE\n#EXTINF:1,\nc.ts\n#EXT-X-ENDLIST\n",
        );
        assert_eq!(
            p.media_segments[0].key_url.as_deref(),
            Some("https://host.example/path/k1")
        );
        assert_eq!(
            p.media_segments[1].key_url.as_deref(),
            Some("https://host.example/path/k2")
        );
        assert!(p.media_segments[0].encrypted);
        assert!(p.media_segments[1].encrypted);
        assert_eq!(
            p.media_segments[2].key_url, None,
            "METHOD=NONE clears key state"
        );
        assert_eq!(p.media_segments[2].iv, None);
        assert!(
            p.media_segments[2].encrypted,
            "upstream encrypted flag reflects any encrypted segment"
        );
        assert!(p.encrypted, "any encrypted segment keeps playlist flag set");
    }

    #[test]
    fn unsupported_encryption_rejected() {
        for tag in [
            "#EXT-X-KEY:METHOD=AES-128,URI=\"k\",KEYFORMAT=\"com.apple.streamingkeydelivery\"",
            "#EXT-X-KEY:METHOD=SAMPLE-AES,URI=\"k\"",
            "#EXT-X-KEY:METHOD=SAMPLE-AES-CTR,URI=\"k\"",
        ] {
            let text = format!("#EXTM3U\n{tag}\n#EXTINF:1,\na.ts\n#EXT-X-ENDLIST\n");
            assert!(parse_media_segments(&text, BASE).is_err(), "{tag}");
        }
    }

    #[test]
    fn discontinuity_and_sequence() {
        let p = media(
            "#EXTM3U\n#EXT-X-DISCONTINUITY-SEQUENCE:3\n#EXTINF:1,\na.ts\n#EXT-X-DISCONTINUITY\n#EXTINF:1,\nb.ts\n#EXTINF:1,\nc.ts\n#EXT-X-ENDLIST\n",
        );
        assert!(p.has_discontinuity);
        assert!(!p.media_segments[0].discontinuity);
        assert!(p.media_segments[1].discontinuity);
        assert!(!p.media_segments[2].discontinuity);
    }

    #[test]
    fn invalid_manifest_errors() {
        assert!(parse_media_segments("#EXTINF:1,\na.ts\n", BASE).is_err());
        assert!(parse_media_segments("#EXTM3U\n#EXT-X-VERSION:3\n", BASE).is_err());
        assert!(parse_master_playlist(
            "#EXTM3U\n#EXT-X-MEDIA:TYPE=AUDIO,GROUP-ID=\"aud\",URI=\"a.m3u8\"\n",
            BASE
        )
        .is_err());
        assert!(
            parse_media_segments("#EXTM3U\n#EXT-X-VERSION:x\n#EXTINF:1,\na.ts\n", BASE).is_err()
        );
        assert!(
            parse_media_segments("#EXTM3U\n#EXTINF:1,\n#EXT-X-BYTERANGE:x\na.ts\n", BASE).is_err()
        );
    }

    #[test]
    fn master_variants_and_audio_pairing() {
        let list = master(
            "#EXTM3U\n#EXT-X-STREAM-INF:BANDWIDTH=2000000,RESOLUTION=1280x720\nvideo/hi.m3u8\n#EXT-X-STREAM-INF:BANDWIDTH=400000,AUDIO=\"aud\"\nvideo/lo.m3u8\n#EXT-X-MEDIA:TYPE=AUDIO,GROUP-ID=\"aud\",NAME=\"English\",LANGUAGE=\"en\",URI=\"audio/en.m3u8\"\n",
        );
        assert_eq!(list.len(), 2);
        assert_eq!(
            list[0].video_playlist.as_deref(),
            Some("https://host.example/path/video/hi.m3u8")
        );
        assert_eq!(list[0].audio_playlist, None);
        assert_eq!(
            list[1].video_playlist.as_deref(),
            Some("https://host.example/path/video/lo.m3u8")
        );
        assert_eq!(
            list[1].audio_playlist.as_deref(),
            Some("https://host.example/path/audio/en.m3u8")
        );
        assert_eq!(list[1].attributes.get("NAME").unwrap(), "English");
        assert_eq!(list[1].attributes.get("BANDWIDTH").unwrap(), "400000");
        assert!(
            list[1].info_string().unwrap().contains("1280x720")
                || list[1].info_string().unwrap().contains("390 kbps")
        );
    }

    #[test]
    fn master_independent_and_stray_uri() {
        let list = master(
            "#EXTM3U\n#EXT-X-INDEPENDENT-SEGMENTS\n#EXT-X-STREAM-INF:BANDWIDTH=800000\nv.m3u8\n#EXT-X-STREAM-INF:BANDWIDTH=800000\nonly/index.m3u8\nstray/extra.m3u8\n",
        );
        assert_eq!(list.len(), 2);
        assert!(list[0].independent);
        assert_eq!(
            list[1].video_playlist.as_deref(),
            Some("https://host.example/path/only/index.m3u8")
        );
    }

    #[test]
    fn master_subtitles_group_and_imsc_skip() {
        let list = master(
            "#EXTM3U\n#EXT-X-MEDIA:TYPE=AUDIO,GROUP-ID=\"aud\",NAME=\"English\",LANGUAGE=\"en\",URI=\"audio/en.m3u8\"\n#EXT-X-MEDIA:TYPE=SUBTITLES,GROUP-ID=\"subs\",NAME=\"English\",LANGUAGE=\"en\",DEFAULT=YES,URI=\"subs/en.m3u8\"\n#EXT-X-MEDIA:TYPE=SUBTITLES,GROUP-ID=\"subs\",NAME=\"Español\",LANGUAGE=\"es\",FORCED=YES,URI=\"https://cdn.example/es.m3u8\"\n#EXT-X-MEDIA:TYPE=SUBTITLES,GROUP-ID=\"other\",NAME=\"French\",LANGUAGE=\"fr\",URI=\"subs/fr.m3u8\"\n#EXT-X-STREAM-INF:BANDWIDTH=2000000,AUDIO=\"aud\",SUBTITLES=\"subs\"\nvideo/hi.m3u8\n#EXT-X-STREAM-INF:BANDWIDTH=500000,SUBTITLES=\"subs\"\nvideo/lo.m3u8\n#EXT-X-STREAM-INF:BANDWIDTH=300000\nvideo/none.m3u8\n",
        );
        assert_eq!(list.len(), 3);
        let subs = &list[0].subtitles;
        assert_eq!(
            subs.iter().map(|s| s.language.as_str()).collect::<Vec<_>>(),
            vec!["en", "es"]
        );
        assert_eq!(
            subs[0].playlist_url,
            "https://host.example/path/subs/en.m3u8"
        );
        assert_eq!(subs[1].playlist_url, "https://cdn.example/es.m3u8");
        assert!(subs[0].is_default && !subs[0].forced);
        assert!(subs[1].forced && !subs[1].is_default);
        assert_eq!(subs[1].name, "Español");
        assert_eq!(list[1].subtitles, list[0].subtitles);
        assert!(list[2].subtitles.is_empty());
        let imsc = master(
            "#EXTM3U\n#EXT-X-MEDIA:TYPE=SUBTITLES,GROUP-ID=\"subs\",NAME=\"English\",LANGUAGE=\"en\",URI=\"subs/en.m3u8\"\n#EXT-X-STREAM-INF:BANDWIDTH=2000000,CODECS=\"avc1.64001f,mp4a.40.2,stpp.ttml.im1t\",SUBTITLES=\"subs\"\nvideo/hi.m3u8\n",
        );
        assert!(imsc[0].subtitles.is_empty());
    }

    #[test]
    fn live_detection() {
        let live = media("#EXTM3U\n#EXTINF:4,\na.ts\n");
        assert!(live.is_live());
        let vod = media("#EXTM3U\n#EXT-X-PLAYLIST-TYPE:VOD\n#EXTINF:4,\na.ts\n");
        assert_eq!(vod.playlist_type.as_deref(), Some("VOD"));
        assert!(!vod.is_live());
        let event = media("#EXTM3U\n#EXT-X-PLAYLIST-TYPE:EVENT\n#EXTINF:4,\na.ts\n");
        assert!(event.is_live());
        let ended = media("#EXTM3U\n#EXTINF:4,\na.ts\n#EXT-X-ENDLIST\n");
        assert!(!ended.is_live());
        assert!(!is_master_playlist("#EXTM3U\n#EXTINF:4,\na.ts\n"));
        assert!(is_master_playlist(
            "#EXTM3U\n#EXT-X-STREAM-INF:BANDWIDTH=1\nv.m3u8\n"
        ));
    }

    #[test]
    fn byte_range_total_and_single_file_http_url() {
        let p = media(
            "#EXTM3U\n#EXT-X-MAP:URI=\"v.mp4\",BYTERANGE=\"800@0\"\n#EXTINF:4,\n#EXT-X-BYTERANGE:1000@800\nv.mp4\n#EXTINF:4,\n#EXT-X-BYTERANGE:1200\nv.mp4\n#EXT-X-ENDLIST\n",
        );
        assert_eq!(p.byte_range_total(), Some(3000));
        let single = media(
            "#EXTM3U\n#EXT-X-VERSION:4\n#EXTINF:1,\n#EXT-X-BYTERANGE:100@0\nmedia.ts\n#EXTINF:1,\n#EXT-X-BYTERANGE:120@100\nmedia.ts\n#EXTINF:1,\n#EXT-X-BYTERANGE:80@220\nmedia.ts\n#EXT-X-ENDLIST\n",
        );
        assert_eq!(
            single.single_file_http_url(),
            Some("https://host.example/path/media.ts")
        );
        let multi = media(
            "#EXTM3U\n#EXTINF:1,\n#EXT-X-BYTERANGE:100@0\na.ts\n#EXTINF:1,\n#EXT-X-BYTERANGE:100@100\nb.ts\n",
        );
        assert_eq!(multi.single_file_http_url(), None);
        let gap = media(
            "#EXTM3U\n#EXTINF:1,\n#EXT-X-BYTERANGE:100@0\nmedia.ts\n#EXTINF:1,\n#EXT-X-BYTERANGE:100@200\nmedia.ts\n",
        );
        assert_eq!(gap.single_file_http_url(), None);
        let encrypted = media(
            "#EXTM3U\n#EXT-X-KEY:METHOD=AES-128,URI=\"enc.key\",IV=0x00000000000000000000000000000000\n#EXTINF:1,\n#EXT-X-BYTERANGE:100@0\nmedia.ts\n#EXTINF:1,\n#EXT-X-BYTERANGE:100@100\nmedia.ts\n",
        );
        assert_eq!(encrypted.single_file_http_url(), None);
        let no_init_range = media(
            "#EXTM3U\n#EXT-X-MAP:URI=\"init.mp4\"\n#EXTINF:4,\n#EXT-X-BYTERANGE:1000@0\nv.mp4\n#EXT-X-ENDLIST\n",
        );
        assert_eq!(no_init_range.byte_range_total(), None);
        let unknown = media(
            "#EXTM3U\n#EXTINF:4,\n#EXT-X-BYTERANGE:1000@0\nv.mp4\n#EXTINF:4,\nb.ts\n#EXT-X-ENDLIST\n",
        );
        assert_eq!(unknown.byte_range_total(), None);
    }

    #[test]
    fn resolve_uri_shapes() {
        assert_eq!(
            resolve_uri(BASE, "/root/a.ts").unwrap(),
            "https://host.example/root/a.ts"
        );
        assert_eq!(
            resolve_uri(BASE, "./a.ts").unwrap(),
            "https://host.example/path/a.ts"
        );
        assert_eq!(
            resolve_uri(BASE, "../up/a.ts").unwrap(),
            "https://host.example/up/a.ts"
        );
        assert_eq!(
            resolve_uri(BASE, "https://other.example/x.ts?k=1").unwrap(),
            "https://other.example/x.ts?k=1"
        );
        assert!(resolve_uri(BASE, "ftp://other.example/x.ts").is_err());
    }

    #[test]
    fn playlist_and_key_store_roundtrip() {
        let dir = std::env::temp_dir().join(format!("xdm-hls-store-{}", std::process::id()));
        let dir_text = dir.to_string_lossy().to_string();
        let _ = fs::remove_dir_all(&dir);
        assert!(HlsPlaylistStore::load(1, &dir_text).is_empty());
        let mut texts = BTreeMap::new();
        texts.insert(
            "https://a.example/v.m3u8".to_string(),
            b"#EXTM3U\nv".to_vec(),
        );
        texts.insert("https://a.example/a.m3u8".to_string(), Vec::new());
        HlsPlaylistStore::save(1, &dir_text, &texts).unwrap();
        assert_eq!(HlsPlaylistStore::load(1, &dir_text), texts);
        HlsPlaylistStore::delete(1, &dir_text);
        assert!(HlsPlaylistStore::load(1, &dir_text).is_empty());

        let mut keys = BTreeMap::new();
        keys.insert("https://a.example/k".to_string(), vec![1u8, 2, 3, 4]);
        HlsKeyStore::save(2, &dir_text, &keys).unwrap();
        assert_eq!(HlsKeyStore::load(2, &dir_text), keys);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = fs::metadata(dir.join("2.keys"))
                .unwrap()
                .permissions()
                .mode()
                & 0o777;
            assert_eq!(mode, 0o600);
        }
        HlsKeyStore::delete(2, &dir_text);
        assert!(HlsKeyStore::load(2, &dir_text).is_empty());
        let _ = fs::remove_dir_all(&dir);
    }
}
