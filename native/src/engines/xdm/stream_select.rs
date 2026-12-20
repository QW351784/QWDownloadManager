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
    let entries = parse_mpd_manifest(xml, manifest_url, None)?;
    let video = entries
        .iter()
        .filter_map(|entry| entry.video.as_ref())
        .filter(|rep| !rep.segments.is_empty())
        .max_by_key(|rep| (rep.height, rep.bandwidth))
        .cloned();
    let audio = entries
        .iter()
        .filter_map(|entry| entry.audio.as_ref())
        .filter(|rep| !rep.segments.is_empty())
        .max_by_key(|rep| rep.bandwidth)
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
    let text = fetch_manifest_text(client, url, headers, cookie, stop_flag)?;
    choose_dash_text(&text, url)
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
