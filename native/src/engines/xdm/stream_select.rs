//! XDM HLS/DASH 任务的入场选择：对应上游 `xdm.capture.HeadlessCli.detectType` 与
//! `StreamChoices` / `VideoHelper.loadHls/loadDash` 的自动选流部分（QW 暂无格式选择 UI 时，
//! 自动取最高画质视频 + 最高码率音频）。
//!
//! 上游：XDM https://github.com/subhra74/xdm
//! Copyright 2026 Subhra Das Gupta
//! SPDX-License-Identifier: GPL-3.0-or-later WITH AdditionRef-XDM-Android-Official-Store-Builds
//! 本项目按 AGPL-3.0-or-later 兼容方式并入，保留上游版权与许可声明。

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use super::dash::{parse_mpd_manifest, Representation, SubtitleTrack};
use super::hls::{is_master_playlist, parse_master_playlist, parse_media_segments};
use super::manifest::{fetch_with_retry, FetchFailureFlags, FetchRetryOutcome, MAX_MANIFEST_BYTES};
use super::models::HeaderMap;
use super::retriever::XdmHttpClient;
use super::retry::{DownloadClock, RetryTimings};

/// DASH 画质/音质偏好（对应 Flutter 任务创建页的格式选择；缺省自动选最高）。
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct DashPreference {
    pub video_height: Option<i32>,
    pub video_bandwidth: Option<i64>,
    pub audio_bandwidth: Option<i64>,
}

/// 任务创建页「解析画质」返回给 Flutter 的 HLS 变体。
#[derive(Clone, Debug, serde::Serialize, PartialEq, Eq)]
pub struct HlsVariantInfo {
    pub label: String,
    pub audio_label: Option<String>,
    pub url: String,
    pub audio_url: Option<String>,
    pub audio_only: bool,
    pub independent: bool,
    pub height: i64,
    pub bandwidth: i64,
}

/// 任务创建页「解析画质」返回给 Flutter 的 DASH 轨道。
#[derive(Clone, Debug, serde::Serialize, PartialEq, Eq)]
pub struct DashTrackInfo {
    pub label: String,
    pub height: i32,
    pub bandwidth: i64,
    pub codec: String,
    pub mime_type: String,
    pub language: String,
}

/// 上游 `StreamChoices` 的「探测后可选项」摘要（不含分段数据，避免把大清单塞进任务选项）。
#[derive(Clone, Debug, serde::Serialize, PartialEq, Eq)]
pub struct StreamInspection {
    pub kind: String,
    pub hls_variants: Vec<HlsVariantInfo>,
    pub dash_video: Vec<DashTrackInfo>,
    pub dash_audio: Vec<DashTrackInfo>,
    pub dash_subtitles: usize,
}

/// 上游 Headless `detectType(url)`：按 URL 路径 / 全串判定 HLS、DASH 或普通 HTTP。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StreamKind {
    Http,
    Hls,
    Dash,
}

pub fn detect_stream_type(url: &str) -> StreamKind {
    let path = url
        .split(['?', '#'])
        .next()
        .unwrap_or(url)
        .to_ascii_lowercase();
    let all = url.to_ascii_lowercase();
    if path.ends_with(".m3u8") || path.ends_with(".m3u") {
        StreamKind::Hls
    } else if path.ends_with(".mpd") {
        StreamKind::Dash
    } else if all.contains(".m3u8") {
        StreamKind::Hls
    } else if all.contains(".mpd") {
        StreamKind::Dash
    } else {
        StreamKind::Http
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HlsSelection {
    pub url: String,
    pub audio_url: Option<String>,
    pub audio_only: bool,
    pub independent: bool,
}

#[derive(Clone, Debug)]
pub struct DashSelection {
    pub video: Option<Representation>,
    pub audio: Option<Representation>,
    pub subtitles: Vec<SubtitleTrack>,
}

fn fetch_manifest_text(
    client: &dyn XdmHttpClient,
    url: &str,
    headers: Option<&HeaderMap>,
    cookie: Option<&str>,
    stop_flag: &AtomicBool,
) -> Result<String, String> {
    let flags = FetchFailureFlags::new();
    let clock = Arc::new(DownloadClock::new());
    clock.start_run();
    match fetch_with_retry(
        client,
        url,
        headers,
        cookie,
        stop_flag,
        MAX_MANIFEST_BYTES,
        5,
        RetryTimings::default(),
        clock,
        &flags,
    ) {
        FetchRetryOutcome::Success(bytes) => {
            String::from_utf8(bytes).map_err(|_| "Invalid manifest text".to_string())
        }
        FetchRetryOutcome::Stopped => Err("Stopped".to_string()),
        FetchRetryOutcome::Failed => {
            if flags.tls_failure.load(Ordering::SeqCst) {
                Err("TLS error".to_string())
            } else if flags.busy_failure.load(Ordering::SeqCst) {
                Err("Server busy".to_string())
            } else {
                Err("Invalid response".to_string())
            }
        }
    }
}

fn hls_height(entry: &super::hls::HlsMasterPlaylist) -> i64 {
    entry
        .attributes
        .get("RESOLUTION")
        .and_then(|value| value.split_once('x').or_else(|| value.split_once('X')))
        .and_then(|(_, h)| h.trim().parse::<i64>().ok())
        .unwrap_or(0)
}

fn hls_bandwidth(entry: &super::hls::HlsMasterPlaylist) -> i64 {
    entry
        .attributes
        .get("BANDWIDTH")
        .and_then(|value| value.trim().parse::<i64>().ok())
        .unwrap_or(0)
}

fn hls_default_audio(entry: &super::hls::HlsMasterPlaylist) -> bool {
    entry
        .attributes
        .get("DEFAULT")
        .map(|value| value.eq_ignore_ascii_case("YES"))
        .unwrap_or(false)
}

/// 从已抓到的 HLS 文本选流：主清单取最高分辨率/码率变体（优先默认音轨），媒体清单原样使用。
pub(crate) fn choose_hls_text(text: &str, playlist_url: &str) -> Result<HlsSelection, String> {
    if !is_master_playlist(text) {
        let playlist = parse_media_segments(text, playlist_url)?;
        return Ok(HlsSelection {
            url: playlist_url.to_string(),
            audio_url: None,
            audio_only: false,
            independent: playlist.independent,
        });
    }
    let entries = parse_master_playlist(text, playlist_url)?;
    if entries.is_empty() {
        return Err("No playable stream".to_string());
    }
    if let Some(best) = entries
        .iter()
        .filter(|entry| entry.video_playlist.is_some())
        .max_by_key(|entry| {
            (
                hls_height(entry),
                hls_bandwidth(entry),
                entry.audio_playlist.is_some(),
                hls_default_audio(entry),
            )
        })
    {
        if let Some(video) = &best.video_playlist {
            return Ok(HlsSelection {
                url: video.clone(),
                audio_url: best.audio_playlist.clone(),
                audio_only: false,
                independent: best.independent,
            });
        }
    }
    if let Some((entry, audio)) = entries
        .iter()
        .filter_map(|entry| entry.audio_playlist.as_ref().map(|audio| (entry, audio)))
        .max_by_key(|(entry, _)| {
            (
                hls_height(entry),
                hls_bandwidth(entry),
                hls_default_audio(entry),
            )
        })
    {
        return Ok(HlsSelection {
            url: audio.clone(),
            audio_url: None,
            audio_only: true,
            independent: entry.independent,
        });
    }
    Err("No playable stream".to_string())
}

pub fn select_hls(
    client: &dyn XdmHttpClient,
    url: &str,
    headers: Option<&HeaderMap>,
    cookie: Option<&str>,
    stop_flag: &AtomicBool,
) -> Result<HlsSelection, String> {
    let text = fetch_manifest_text(client, url, headers, cookie, stop_flag)?;
    choose_hls_text(&text, url)
}

/// 从已抓到的 MPD 文本选流：最高高度/码率视频 + 最高码率音频；保留首组非空字幕。
pub(crate) fn choose_dash_text(xml: &str, manifest_url: &str) -> Result<DashSelection, String> {
    choose_dash_text_with(xml, manifest_url, None)
}

pub(crate) fn choose_dash_text_with(
    xml: &str,
    manifest_url: &str,
    preference: Option<&DashPreference>,
) -> Result<DashSelection, String> {
    let entries = parse_mpd_manifest(xml, manifest_url, None)?;
    let videos: Vec<&Representation> = entries
        .iter()
        .filter_map(|entry| entry.video.as_ref())
        .filter(|rep| !rep.segments.is_empty())
        .collect();
    let audios: Vec<&Representation> = entries
        .iter()
        .filter_map(|entry| entry.audio.as_ref())
        .filter(|rep| !rep.segments.is_empty())
        .collect();
    let video = preference
        .and_then(|pref| {
            if pref.video_height.is_none() && pref.video_bandwidth.is_none() {
                return None;
            }
            videos.iter().copied().find(|rep| {
                pref.video_height
                    .map(|height| rep.height == height)
                    .unwrap_or(true)
                    && pref
                        .video_bandwidth
                        .map(|bandwidth| rep.bandwidth == bandwidth)
                        .unwrap_or(true)
            })
        })
        .or_else(|| {
            videos
                .iter()
                .copied()
                .max_by_key(|rep| (rep.height, rep.bandwidth))
        })
        .cloned();
    let audio = preference
        .and_then(|pref| {
            pref.audio_bandwidth.and_then(|bandwidth| {
                audios
                    .iter()
                    .copied()
                    .find(|rep| rep.bandwidth == bandwidth)
            })
        })
        .or_else(|| audios.iter().copied().max_by_key(|rep| rep.bandwidth))
        .cloned();
    if video.is_none() && audio.is_none() {
        return Err("No playable stream".to_string());
    }
    let subtitles = entries
        .iter()
        .find(|entry| !entry.subtitles.is_empty())
        .map(|entry| entry.subtitles.clone())
        .unwrap_or_default();
    Ok(DashSelection {
        video,
        audio,
        subtitles,
    })
}

pub fn select_dash(
    client: &dyn XdmHttpClient,
    url: &str,
    headers: Option<&HeaderMap>,
    cookie: Option<&str>,
    stop_flag: &AtomicBool,
) -> Result<DashSelection, String> {
    select_dash_with(client, url, headers, cookie, stop_flag, None)
}

pub fn select_dash_with(
    client: &dyn XdmHttpClient,
    url: &str,
    headers: Option<&HeaderMap>,
    cookie: Option<&str>,
    stop_flag: &AtomicBool,
    preference: Option<&DashPreference>,
) -> Result<DashSelection, String> {
    let text = fetch_manifest_text(client, url, headers, cookie, stop_flag)?;
    choose_dash_text_with(&text, url, preference)
}

fn human_bandwidth(bandwidth: i64) -> String {
    if bandwidth >= 1_000_000 {
        format!("{:.1} Mbps", bandwidth as f64 / 1_000_000.0)
    } else if bandwidth >= 1_000 {
        format!("{} kbps", bandwidth / 1_000)
    } else {
        format!("{bandwidth} bps")
    }
}

fn hls_audio_label(entry: &super::hls::HlsMasterPlaylist) -> Option<String> {
    if entry.audio_playlist.is_none() {
        return None;
    }
    let name = entry
        .attributes
        .get("NAME")
        .map(|value| value.trim())
        .filter(|value| !value.is_empty());
    let language = entry
        .attributes
        .get("LANGUAGE")
        .map(|value| value.trim())
        .filter(|value| !value.is_empty() && Some(*value) != name);
    let is_default = hls_default_audio(entry);
    let mut parts: Vec<String> = Vec::new();
    if let Some(value) = name {
        parts.push(value.to_string());
    }
    if let Some(value) = language {
        parts.push(value.to_string());
    }
    if is_default {
        parts.push("默认".to_string());
    }
    if parts.is_empty() {
        None
    } else {
        Some(parts.join(" · "))
    }
}

pub(crate) fn inspect_hls_text(
    text: &str,
    playlist_url: &str,
) -> Result<Vec<HlsVariantInfo>, String> {
    if !is_master_playlist(text) {
        let playlist = parse_media_segments(text, playlist_url)?;
        return Ok(vec![HlsVariantInfo {
            label: "媒体清单（自动）".to_string(),
            audio_label: None,
            url: playlist_url.to_string(),
            audio_url: None,
            audio_only: false,
            independent: playlist.independent,
            height: 0,
            bandwidth: 0,
        }]);
    }
    let entries = parse_master_playlist(text, playlist_url)?;
    let mut variants = Vec::new();
    for entry in &entries {
        let height = hls_height(entry);
        let bandwidth = hls_bandwidth(entry);
        let video_label = match (height, bandwidth) {
            (h, b) if h > 0 => format!("{h}p · {}", human_bandwidth(b)),
            (_, b) if b > 0 => format!("视频 · {}", human_bandwidth(b)),
            _ => "视频".to_string(),
        };
        if let Some(video) = &entry.video_playlist {
            variants.push(HlsVariantInfo {
                label: video_label,
                audio_label: hls_audio_label(entry),
                url: video.clone(),
                audio_url: entry.audio_playlist.clone(),
                audio_only: false,
                independent: entry.independent,
                height,
                bandwidth,
            });
        } else if let Some(audio) = &entry.audio_playlist {
            let label = match bandwidth {
                0 => "仅音频".to_string(),
                b => format!("仅音频 · {}", human_bandwidth(b)),
            };
            variants.push(HlsVariantInfo {
                label,
                audio_label: None,
                url: audio.clone(),
                audio_url: None,
                audio_only: true,
                independent: entry.independent,
                height: 0,
                bandwidth,
            });
        }
    }
    if variants.is_empty() {
        return Err("No playable stream".to_string());
    }
    variants.sort_by(|a, b| {
        (b.height, b.bandwidth, !b.audio_only).cmp(&(a.height, a.bandwidth, !a.audio_only))
    });
    Ok(variants)
}

pub(crate) fn inspect_dash_text(xml: &str, manifest_url: &str) -> Result<StreamInspection, String> {
    let entries = parse_mpd_manifest(xml, manifest_url, None)?;
    let mut videos = Vec::new();
    let mut audios = Vec::new();
    let mut subtitles = 0usize;
    for entry in &entries {
        if let Some(rep) = &entry.video {
            if rep.segments.is_empty() {
                continue;
            }
            let info = DashTrackInfo {
                label: format!(
                    "{}p · {} · {}",
                    rep.height,
                    human_bandwidth(rep.bandwidth),
                    if rep.codec.is_empty() {
                        "video"
                    } else {
                        &rep.codec
                    }
                ),
                height: rep.height,
                bandwidth: rep.bandwidth,
                codec: rep.codec.clone(),
                mime_type: rep.mime_type.clone(),
                language: rep.language.clone(),
            };
            if !videos.iter().any(|v: &DashTrackInfo| {
                v.height == info.height
                    && v.bandwidth == info.bandwidth
                    && v.codec == info.codec
                    && v.mime_type == info.mime_type
            }) {
                videos.push(info);
            }
        }
        if let Some(rep) = &entry.audio {
            if rep.segments.is_empty() {
                continue;
            }
            let info = DashTrackInfo {
                label: format!(
                    "{} · {}{}",
                    human_bandwidth(rep.bandwidth),
                    if rep.codec.is_empty() {
                        "audio"
                    } else {
                        &rep.codec
                    },
                    if rep.language.is_empty() {
                        String::new()
                    } else {
                        format!(" · {}", rep.language)
                    }
                ),
                height: 0,
                bandwidth: rep.bandwidth,
                codec: rep.codec.clone(),
                mime_type: rep.mime_type.clone(),
                language: rep.language.clone(),
            };
            if !audios.iter().any(|a: &DashTrackInfo| {
                a.bandwidth == info.bandwidth
                    && a.codec == info.codec
                    && a.mime_type == info.mime_type
                    && a.language == info.language
            }) {
                audios.push(info);
            }
        }
        if subtitles == 0 && !entry.subtitles.is_empty() {
            subtitles = entry.subtitles.len();
        }
    }
    if videos.is_empty() && audios.is_empty() {
        return Err("No playable stream".to_string());
    }
    videos.sort_by(|a, b| (b.height, b.bandwidth).cmp(&(a.height, a.bandwidth)));
    audios.sort_by(|a, b| b.bandwidth.cmp(&a.bandwidth));
    Ok(StreamInspection {
        kind: "dash".to_string(),
        hls_variants: Vec::new(),
        dash_video: videos,
        dash_audio: audios,
        dash_subtitles: subtitles,
    })
}

/// Flutter 任务创建页的「解析画质」：同步抓取清单并返回可选 HLS 变体 / DASH 音视频轨。
pub fn inspect_stream(
    client: &dyn XdmHttpClient,
    url: &str,
    headers: Option<&HeaderMap>,
    cookie: Option<&str>,
    stop_flag: &AtomicBool,
) -> Result<StreamInspection, String> {
    match detect_stream_type(url) {
        StreamKind::Hls => {
            let text = fetch_manifest_text(client, url, headers, cookie, stop_flag)?;
            let hls_variants = inspect_hls_text(&text, url)?;
            let dash_subtitles = 0;
            Ok(StreamInspection {
                kind: "hls".to_string(),
                hls_variants,
                dash_video: Vec::new(),
                dash_audio: Vec::new(),
                dash_subtitles,
            })
        }
        StreamKind::Dash => {
            let text = fetch_manifest_text(client, url, headers, cookie, stop_flag)?;
            inspect_dash_text(&text, url)
        }
        StreamKind::Http => Err("Not a streaming URL".to_string()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn detects_stream_kind_like_headless_cli() {
        assert_eq!(detect_stream_type("https://x/a.m3u8?t=1"), StreamKind::Hls);
        assert_eq!(detect_stream_type("https://x/a.M3U"), StreamKind::Hls);
        assert_eq!(detect_stream_type("https://x/p.mpd#frag"), StreamKind::Dash);
        assert_eq!(
            detect_stream_type("https://proxy.example/?url=https%3A%2F%2Fa.m3u8"),
            StreamKind::Hls
        );
        assert_eq!(detect_stream_type("https://x/movie.mp4"), StreamKind::Http);
    }

    #[test]
    fn chooses_best_hls_variant_with_audio_and_media_playlist() {
        let master = "#EXTM3U\n\
#EXT-X-MEDIA:TYPE=AUDIO,GROUP-ID=\"aud\",NAME=\"English\",LANGUAGE=\"en\",DEFAULT=YES,URI=\"https://cdn/en.m3u8\"\n\
#EXT-X-STREAM-INF:BANDWIDTH=1000000,RESOLUTION=640x360,CODECS=\"avc1.64001f\",AUDIO=\"aud\"\n\
https://cdn/360.m3u8\n\
#EXT-X-STREAM-INF:BANDWIDTH=3000000,RESOLUTION=1280x720,CODECS=\"avc1.64001f\",AUDIO=\"aud\"\n\
https://cdn/720.m3u8\n";
        let choice = choose_hls_text(master, "https://cdn/master.m3u8").unwrap();
        assert_eq!(choice.url, "https://cdn/720.m3u8");
        assert_eq!(choice.audio_url.as_deref(), Some("https://cdn/en.m3u8"));
        assert!(!choice.audio_only);

        let media = "#EXTM3U\n#EXT-X-TARGETDURATION:2\n#EXT-X-INDEPENDENT-SEGMENTS\n#EXTINF:2,\nseg.ts\n#EXT-X-ENDLIST\n";
        let choice = choose_hls_text(media, "https://cdn/media.m3u8").unwrap();
        assert_eq!(choice.url, "https://cdn/media.m3u8");
        assert!(choice.audio_url.is_none());
        assert!(choice.independent);
    }

    #[test]
    fn hls_variants_label_alternate_audio_tracks() {
        let master = "#EXTM3U\n\
#EXT-X-MEDIA:TYPE=AUDIO,GROUP-ID=\"aud\",NAME=\"English\",LANGUAGE=\"en\",DEFAULT=YES,URI=\"https://cdn/en.m3u8\"\n\
#EXT-X-MEDIA:TYPE=AUDIO,GROUP-ID=\"aud\",NAME=\"Spanish\",LANGUAGE=\"es\",URI=\"https://cdn/es.m3u8\"\n\
#EXT-X-STREAM-INF:BANDWIDTH=3000000,RESOLUTION=1280x720,AUDIO=\"aud\"\n\
https://cdn/720.m3u8\n";
        let variants = inspect_hls_text(master, "https://cdn/master.m3u8").unwrap();
        assert_eq!(variants.len(), 2);
        assert_eq!(
            variants[0].audio_label.as_deref(),
            Some("English · en · 默认")
        );
        assert_eq!(variants[1].audio_label.as_deref(), Some("Spanish · es"));
        assert_eq!(variants[0].url, variants[1].url);
    }

    #[test]
    fn inspects_hls_variants_and_dash_tracks_with_preference() {
        let master = "#EXTM3U\n\
#EXT-X-MEDIA:TYPE=AUDIO,GROUP-ID=\"aud\",NAME=\"English\",LANGUAGE=\"en\",DEFAULT=YES,URI=\"https://cdn/en.m3u8\"\n\
#EXT-X-STREAM-INF:BANDWIDTH=1000000,RESOLUTION=640x360,CODECS=\"avc1.64001f\",AUDIO=\"aud\"\n\
https://cdn/360.m3u8\n\
#EXT-X-STREAM-INF:BANDWIDTH=3000000,RESOLUTION=1280x720,CODECS=\"avc1.64001f\",AUDIO=\"aud\"\n\
https://cdn/720.m3u8\n";
        let variants = inspect_hls_text(master, "https://cdn/master.m3u8").unwrap();
        assert_eq!(variants.len(), 2);
        assert_eq!(variants[0].height, 720);
        assert_eq!(variants[0].url, "https://cdn/720.m3u8");
        assert_eq!(
            variants[0].audio_url.as_deref(),
            Some("https://cdn/en.m3u8")
        );
        assert_eq!(
            variants[0].audio_label.as_deref(),
            Some("English · en · 默认")
        );
        assert_eq!(variants[1].height, 360);

        let mpd = r#"<MPD type="static" mediaPresentationDuration="PT5S" xmlns="urn:mpeg:dash:schema:mpd:2011">
  <Period>
    <AdaptationSet mimeType="video/mp4">
      <Representation id="v0" bandwidth="1000000" width="640" height="360" codecs="avc1.42c00d">
        <SegmentTemplate media="v360-$Number$.m4s" initialization="v360-init.mp4" duration="1000" timescale="1000" startNumber="0"/>
      </Representation>
      <Representation id="v1" bandwidth="2000000" width="1280" height="720" codecs="avc1.64001f">
        <SegmentTemplate media="v720-$Number$.m4s" initialization="v720-init.mp4" duration="1000" timescale="1000" startNumber="0"/>
      </Representation>
    </AdaptationSet>
    <AdaptationSet mimeType="audio/mp4" lang="en">
      <Representation id="a0" bandwidth="64000" codecs="mp4a.40.2">
        <SegmentTemplate media="a-$Number$.m4s" initialization="a-init.mp4" duration="1000" timescale="1000" startNumber="0"/>
      </Representation>
      <Representation id="a1" bandwidth="128000" codecs="mp4a.40.2">
        <SegmentTemplate media="b-$Number$.m4s" initialization="b-init.mp4" duration="1000" timescale="1000" startNumber="0"/>
      </Representation>
    </AdaptationSet>
  </Period>
</MPD>"#;
        let inspection = inspect_dash_text(mpd, "https://cdn/manifest.mpd").unwrap();
        assert_eq!(inspection.dash_video.len(), 2);
        assert_eq!(inspection.dash_video[0].height, 720);
        assert_eq!(inspection.dash_audio.len(), 2);
        assert_eq!(inspection.dash_audio[0].bandwidth, 128000);
        assert!(inspection.dash_video[0].label.contains("720p"));

        let preference = DashPreference {
            video_height: Some(360),
            video_bandwidth: Some(1_000_000),
            audio_bandwidth: Some(64_000),
        };
        let chosen =
            choose_dash_text_with(mpd, "https://cdn/manifest.mpd", Some(&preference)).unwrap();
        assert_eq!(chosen.video.unwrap().height, 360);
        assert_eq!(chosen.audio.unwrap().bandwidth, 64_000);
    }

    #[test]
    fn chooses_best_dash_video_and_audio() {
        let mpd = r#"<MPD type="static" mediaPresentationDuration="PT5S" xmlns="urn:mpeg:dash:schema:mpd:2011">
  <Period>
    <AdaptationSet mimeType="video/mp4">
      <Representation id="v0" bandwidth="1000000" width="640" height="360" codecs="avc1.42c00d">
        <SegmentTemplate media="v360-$Number$.m4s" initialization="v360-init.mp4" duration="1000" timescale="1000" startNumber="0"/>
      </Representation>
      <Representation id="v1" bandwidth="2000000" width="1280" height="720" codecs="avc1.64001f">
        <SegmentTemplate media="v720-$Number$.m4s" initialization="v720-init.mp4" duration="1000" timescale="1000" startNumber="0"/>
      </Representation>
    </AdaptationSet>
    <AdaptationSet mimeType="audio/mp4" lang="en">
      <Representation id="a0" bandwidth="64000" codecs="mp4a.40.2">
        <SegmentTemplate media="a-$Number$.m4s" initialization="a-init.mp4" duration="1000" timescale="1000" startNumber="0"/>
      </Representation>
    </AdaptationSet>
  </Period>
</MPD>"#;
        let choice = choose_dash_text(mpd, "https://cdn/manifest.mpd").unwrap();
        let video = choice.video.expect("video");
        assert_eq!(video.height, 720);
        assert_eq!(video.bandwidth, 2_000_000);
        assert!(choice.audio.is_some());
        assert!(!video.segments.is_empty());
    }
}
