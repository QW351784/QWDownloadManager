use super::*;

const X_MASTER_SAMPLE: &str = include_str!("../../../tests/fixtures/x_master.m3u8");

fn parse(body: &str) -> Manifest {
    parse_manifest(body, "").unwrap()
}

fn parse_uri(body: &str, uri: &str) -> Manifest {
    parse_manifest(body, uri).unwrap()
}

#[test]
fn parse_invalid_body_raises() {
    let bodies = [
        "",
        "   \r\n  ",
        "<html><body>expired</body></html>",
        "{\"video\": []}",
        "<!-- <MPD --><html>not a manifest</html>",
        "<MPD><Period></MPD>",
        "<SmoothStreamingMedia><Broken></SmoothStreamingMedia>",
    ];
    for body in bodies {
        let error = parse_manifest(body, "").unwrap_err();
        assert!(
            error.to_string().contains("不是流媒体清单"),
            "body={body:?} error={error}"
        );
    }
}

#[test]
fn parse_hls_vod_with_endlist_sums_duration() {
    let body = "\u{feff}#EXTM3U\r\n#EXT-X-TARGETDURATION:10\r\n#EXTINF:9.4,\r\nseg0.ts\r\n#EXTINF:10.2,title\r\nseg1.ts\r\n#EXT-X-ENDLIST\r\n";
    let manifest = parse(body);
    assert!(!manifest.is_live);
    assert_eq!(manifest.duration, 20);
    assert_eq!(manifest.variant_uri, "");
    assert_eq!(manifest.drm, DrmInfo::default());
}

#[test]
fn parse_hls_playlist_type_vod_without_endlist_is_vod() {
    let body = "#EXTM3U\n#EXT-X-PLAYLIST-TYPE:VOD\n#EXT-X-TARGETDURATION:6\n#EXTINF:6.0,\nseg0.ts\n#EXTINF:6.0,\nseg1.ts\n";
    let manifest = parse(body);
    assert!(!manifest.is_live);
    assert_eq!(manifest.duration, 12);
}

#[test]
fn parse_hls_live_playlist_clears_duration() {
    let body = "#EXTM3U\n#EXT-X-PLAYLIST-TYPE:EVENT\n#EXT-X-TARGETDURATION:4\n#EXTINF:4.0,\nseg0.ts\n#EXTINF:4.0,\nseg1.ts\n";
    let manifest = parse(body);
    assert!(manifest.is_live);
    assert_eq!(manifest.duration, 0);
}

#[test]
fn parse_hls_x_master_sample_extracts_tracks_and_variant_uri() {
    let manifest = parse_uri(
        X_MASTER_SAMPLE,
        "https://video.twimg.com/ext_tw_video/master.m3u8",
    );
    assert!(!manifest.is_live);
    assert_eq!(manifest.duration, 0);
    assert_eq!(
        manifest.variant_uri,
        "https://video.twimg.com/amplify_video/2118627547957325824/pl/avc1/320x568/2yaeXHWM6ZK6w9fX.m3u8"
    );
    let selectors: Vec<&str> = manifest
        .videos
        .iter()
        .map(|v| v.selector.as_str())
        .collect();
    assert_eq!(
        selectors,
        vec![
            r#"res="^720x1280$""#,
            r#"res="^480x852$""#,
            r#"res="^320x568$""#,
        ]
    );
    let bandwidths: Vec<i64> = manifest.videos.iter().map(|v| v.bandwidth).collect();
    assert_eq!(bandwidths, vec![1987031, 929046, 474273]);
    assert_eq!(manifest.videos[0].label, "720×1280 · H.264 · 2.0 Mbps");
    assert_eq!(manifest.audios.len(), 3);
    let audio_selectors: HashSet<&str> = manifest
        .audios
        .iter()
        .map(|a| a.selector.as_str())
        .collect();
    let audio_labels: HashSet<&str> = manifest.audios.iter().map(|a| a.label.as_str()).collect();
    assert_eq!(audio_selectors.len(), 3);
    assert_eq!(audio_labels.len(), 3);
    assert_eq!(
        manifest.subtitles,
        vec![SubtitleTrack {
            language: "zh".to_string(),
            name: "zh (auto-generated)".to_string(),
            selector: r#"lang="^zh$""#.to_string(),
        }]
    );
}

#[test]
fn parse_hls_master_keeps_relative_variant_uri_when_uri_empty() {
    let body =
        "#EXTM3U\n#EXT-X-STREAM-INF:BANDWIDTH=1000000,RESOLUTION=1280x720\n720p/index.m3u8\n";
    let manifest = parse(body);
    assert_eq!(manifest.variant_uri, "720p/index.m3u8");
}

#[test]
fn parse_hls_tolerates_vendor_attributes_empty_quotes_and_missing_bandwidth() {
    let body = "#EXTM3U\n#EXT-X-CONTENT-STEERING:SERVER-URI=\"reserved\",BILI-CTR-MODE=1\n#EXT-X-STREAM-INF:RESOLUTION=1920x1080,NAME=\"\",BILI-QN=10000\n1080.m3u8\n#EXT-X-STREAM-INF:BANDWIDTH=500000\naudio_only.m3u8\n#EXT-X-STREAM-INF:BANDWIDTH=800000,RESOLUTION=0x720\nbroken_res.m3u8\n";
    let manifest = parse_uri(body, "https://cdn.example/live/master.m3u8");
    assert_eq!(manifest.variant_uri, "https://cdn.example/live/1080.m3u8");
    assert_eq!(
        manifest.videos,
        vec![MediaTrack {
            selector: r#"res="^1920x1080$""#.to_string(),
            label: "1920×1080".to_string(),
            bandwidth: 0,
        }]
    );
}

#[test]
fn parse_hls_disambiguates_same_resolution_by_codec_range_and_bitrate() {
    let body = "#EXTM3U\n#EXT-X-STREAM-INF:AVERAGE-BANDWIDTH=15000000,BANDWIDTH=18000000,RESOLUTION=3840x2160,FRAME-RATE=59.940,CODECS=\"dvh1.05.06,ec-3\",VIDEO-RANGE=PQ,AUDIO=\"aud\"\n4k_dv.m3u8\n#EXT-X-STREAM-INF:BANDWIDTH=12000000,RESOLUTION=3840x2160,FRAME-RATE=60.000,CODECS=\"hvc1.2.4.L150,mp4a.40.2\",VIDEO-RANGE=PQ,AUDIO=\"aud\"\n4k_hdr.m3u8\n#EXT-X-STREAM-INF:BANDWIDTH=10000000,RESOLUTION=3840x2160,FRAME-RATE=60.000,CODECS=\"hvc1.2.4.L150,mp4a.40.2\",VIDEO-RANGE=HLG,AUDIO=\"aud\"\n4k_hlg.m3u8\n#EXT-X-STREAM-INF:BANDWIDTH=8500000,RESOLUTION=1920x1080,CODECS=\"avc1.64002a\"\n1080_hi.m3u8\n#EXT-X-STREAM-INF:BANDWIDTH=4500000,RESOLUTION=1920x1080,CODECS=\"avc1.64002a\"\n1080_lo.m3u8\n";
    let manifest = parse(body);
    let selectors: Vec<&str> = manifest
        .videos
        .iter()
        .map(|v| v.selector.as_str())
        .collect();
    assert_eq!(
        selectors,
        vec![
            r#"res="^3840x2160$":codecs="^dvh1\.05\.06$""#,
            r#"res="^3840x2160$":codecs="^hvc1\.2\.4\.L150$":range="^PQ$""#,
            r#"res="^3840x2160$":codecs="^hvc1\.2\.4\.L150$":range="^HLG$""#,
            r#"res="^1920x1080$":bwMin=8500:bwMax=8500"#,
            r#"res="^1920x1080$":bwMin=4500:bwMax=4500"#,
        ]
    );
    let labels: Vec<&str> = manifest.videos.iter().map(|v| v.label.as_str()).collect();
    assert_eq!(
        labels,
        vec![
            "3840×2160 · 59.94fps · HDR · Dolby Vision · 15.0 Mbps",
            "3840×2160 · 60fps · HDR · HEVC · 12.0 Mbps",
            "3840×2160 · 60fps · HLG · HEVC · 10.0 Mbps",
            "1920×1080 · H.264 · 8.5 Mbps",
            "1920×1080 · H.264 · 4.5 Mbps",
        ]
    );
}

#[test]
fn parse_hls_infers_hdr_from_av1_vp9_and_dv_codecs() {
    let body = "#EXTM3U\n#EXT-X-STREAM-INF:BANDWIDTH=9000000,RESOLUTION=3840x2160,CODECS=\"av01.0.08M.10\"\nav1.m3u8\n#EXT-X-STREAM-INF:BANDWIDTH=7000000,RESOLUTION=2560x1440,CODECS=\"vp09.02.10.10\"\nvp9.m3u8\n#EXT-X-STREAM-INF:BANDWIDTH=6000000,RESOLUTION=1920x1080,CODECS=\"dvhe.05.06\"\ndv.m3u8\n";
    let manifest = parse(body);
    assert_eq!(manifest.videos[0].label, "3840×2160 · HDR · AV1 · 9.0 Mbps");
    assert_eq!(manifest.videos[1].label, "2560×1440 · HDR · VP9 · 7.0 Mbps");
    assert_eq!(
        manifest.videos[2].label,
        "1920×1080 · Dolby Vision · 6.0 Mbps"
    );
}

#[test]
fn parse_hls_audio_sorting_selectors_and_subtitle_filtering() {
    let body = "#EXTM3U\n#EXT-X-MEDIA:TYPE=AUDIO,GROUP-ID=\"aud\",LANGUAGE=\"en\",NAME=\"English: Stereo\",CHANNELS=\"2\",DEFAULT=NO,AUTOSELECT=YES,URI=\"en_2.m3u8\"\n#EXT-X-MEDIA:TYPE=AUDIO,GROUP-ID=\"aud\",LANGUAGE=\"en\",NAME=\"English: Atmos\",CHANNELS=\"6/JOC\",DEFAULT=YES,AUTOSELECT=YES,URI=\"en_atmos.m3u8\"\n#EXT-X-MEDIA:TYPE=AUDIO,GROUP-ID=\"aud\",LANGUAGE=\"ja\",NAME=\"Japanese\",CHANNELS=\"6\",DEFAULT=NO,AUTOSELECT=NO,URI=\"ja_51.m3u8\"\n#EXT-X-MEDIA:TYPE=SUBTITLES,GROUP-ID=\"sub\",LANGUAGE=\"fr\",NAME=\"French (missing URI)\"\n#EXT-X-MEDIA:TYPE=SUBTITLES,GROUP-ID=\"sub\",LANGUAGE=\"de\",NAME=\"German\",URI=\"\"\n#EXT-X-MEDIA:TYPE=SUBTITLES,GROUP-ID=\"sub\",LANGUAGE=\"en\",NAME=\"English\",URI=\"en1.m3u8\"\n#EXT-X-MEDIA:TYPE=SUBTITLES,GROUP-ID=\"sub\",LANGUAGE=\"en\",NAME=\"English Dup\",URI=\"en2.m3u8\"\n#EXT-X-MEDIA:TYPE=SUBTITLES,GROUP-ID=\"sub\",NAME=\"Director: CC\",URI=\"cc.m3u8\"\n#EXT-X-STREAM-INF:BANDWIDTH=2000000,RESOLUTION=1280x720\n720.m3u8\n";
    let manifest = parse(body);
    let labels: Vec<&str> = manifest.audios.iter().map(|a| a.label.as_str()).collect();
    assert_eq!(
        labels,
        vec![
            "English: Atmos · Atmos",
            "English: Stereo · 2.0",
            "Japanese · 5.1",
        ]
    );
    assert_eq!(
        manifest.audios[0].selector,
        r#"lang="^en$":name="^English\:\ Atmos$""#
    );
    assert_eq!(
        manifest.audios[1].selector,
        r#"lang="^en$":name="^English\:\ Stereo$""#
    );
    assert_eq!(manifest.audios[2].selector, r#"lang="^ja$""#);
    assert_eq!(
        manifest.subtitles,
        vec![
            SubtitleTrack {
                language: "en".to_string(),
                name: "English".to_string(),
                selector: r#"lang="^en$""#.to_string(),
            },
            SubtitleTrack {
                language: "".to_string(),
                name: "Director: CC".to_string(),
                selector: r#"name="^Director\:\ CC$""#.to_string(),
            },
        ]
    );
}

#[test]
fn parse_hls_excludes_aes128_and_update_merges_drm_and_duration() {
    let master_body = "#EXTM3U\n#EXT-X-SESSION-KEY:METHOD=AES-128,URI=\"https://cdn.example/key.bin\"\n#EXT-X-SESSION-KEY:METHOD=SAMPLE-AES,KEYFORMAT=\"com.apple.streamingkeydelivery\",URI=\"skd://asset-1\"\n#EXT-X-STREAM-INF:BANDWIDTH=3000000,RESOLUTION=1920x1080\n1080.m3u8\n";
    let media_body = "#EXTM3U\n#EXT-X-TARGETDURATION:10\n#EXT-X-KEY:METHOD=AES-128,URI=\"https://cdn.example/aes.key\"\n#EXT-X-KEY:METHOD=NONE\n#EXT-X-KEY:METHOD=SAMPLE-AES-CTR,KEYFORMAT=\"urn:uuid:edef8ba9-79d6-4ace-a3c8-27dcd51d21ed\",KEYID=0x01234567-89AB-CDEF-0123-456789ABCDEF,URI=\"data:text/plain;base64,AAA=\"\n#EXT-X-KEY:METHOD=SAMPLE-AES-CTR,KEYFORMAT=\"com.apple.streamingkeydelivery\",KEYID=0x00000000000000000000000000000000,URI=\"skd://asset-1\"\n#EXTINF:10.0,\nseg0.m4s\n#EXTINF:15.4,\nseg1.m4s\n#EXT-X-ENDLIST\n";
    let master = parse_uri(master_body, "https://cdn.example/master.m3u8");
    assert_eq!(
        master.drm,
        DrmInfo {
            systems: vec!["FairPlay".to_string()],
            kids: vec![],
        }
    );
    let updated = update_manifest(&master, media_body).unwrap();
    assert!(!updated.is_live);
    assert_eq!(updated.duration, 25);
    assert_eq!(updated.videos, master.videos);
    assert_eq!(
        updated.drm,
        DrmInfo {
            systems: vec!["FairPlay".to_string(), "Widevine".to_string()],
            kids: vec!["0123456789abcdef0123456789abcdef".to_string()],
        }
    );
}

#[test]
fn parse_hls_aes128_only_media_reports_no_drm() {
    let body = "#EXTM3U\n#EXT-X-KEY:METHOD=AES-128,URI=\"key.bin\"\n#EXTINF:10.0,\nseg0.ts\n#EXT-X-ENDLIST\n";
    let manifest = parse(body);
    assert_eq!(manifest.drm, DrmInfo::default());
}

#[test]
fn update_manifest_marks_live_and_zeroes_duration() {
    let master =
        parse("#EXTM3U\n#EXT-X-STREAM-INF:BANDWIDTH=2000000,RESOLUTION=1280x720\n720.m3u8\n");
    let live_media = "#EXTM3U\n#EXT-X-TARGETDURATION:6\n#EXTINF:6.0,\nseg0.ts\n";
    let updated = update_manifest(&master, live_media).unwrap();
    assert!(updated.is_live);
    assert_eq!(updated.duration, 0);
}

#[test]
fn parse_dash_inheritance_lowercase_namespaced_and_no_frame_or_range_in_selector() {
    let body = r#"<?xml version="1.0" encoding="UTF-8"?>
    <!-- prefixed and non-integer AdaptationSet id -->
    <mpd:MPD xmlns:mpd="urn:mpeg:dash:schema:mpd:2011"
             xmlns:cenc="urn:mpeg:cenc:2013"
             type="static"
             mediaPresentationDuration="PT1H2M3.5S">
      <mpd:Period id="main">
        <mpd:AdaptationSet id="video-main" contentType="video" mimeType="video/mp4" codecs="hvc1.2.4.L150" frameRate="30">
          <mpd:SupplementalProperty schemeIdUri="urn:mpeg:mpegB:cicp:TransferCharacteristics" value="16"/>
          <mpd:ContentProtection schemeIdUri="urn:mpeg:dash:mp4protection:2011" value="cenc"
                                 cenc:default_KID="00000000-0000-0000-0000-000000000000"/>
          <mpd:ContentProtection schemeIdUri="urn:uuid:EDEF8BA9-79D6-4ACE-A3C8-27DCD51D21ED"
                                 cenc:default_KID="AABBCCDD-EEFF-0011-2233-445566778899"/>
          <mpd:ContentProtection schemeIdUri="urn:uuid:9a04f079-9840-4286-ab92-e65be0885f95"/>
          <mpd:Representation id="vid:1080" width="1920" height="1080" bandwidth="8500000"/>
          <mpd:Representation id="vid_4k" width="3840" height="2160" bandwidth="16000000" frameRate="60000/1001"/>
        </mpd:AdaptationSet>
        <mpd:AdaptationSet id="aud-en" contentType="audio" mimeType="audio/mp4" lang="en" codecs="ec-3">
          <mpd:Label>English</mpd:Label>
          <mpd:Role schemeIdUri="urn:mpeg:dash:role:2011" value="main"/>
          <mpd:AudioChannelConfiguration value="6"/>
          <mpd:Representation id="a_en" bandwidth="384000"/>
        </mpd:AdaptationSet>
        <mpd:AdaptationSet id="aud-comm" contentType="audio" mimeType="audio/mp4" lang="en" codecs="opus">
          <mpd:Label>Commentary</mpd:Label>
          <mpd:Role schemeIdUri="urn:mpeg:dash:role:2011" value="commentary"/>
          <mpd:AudioChannelConfiguration value="2"/>
          <mpd:Representation id="a_comm" bandwidth="128000"/>
        </mpd:AdaptationSet>
        <mpd:AdaptationSet id="sub-fmp4" mimeType="application/mp4" codecs="stpp.ttml.im1t" lang="zh-CN">
          <mpd:Label>简体中文</mpd:Label>
          <mpd:Representation id="s_zh" bandwidth="2000"/>
        </mpd:AdaptationSet>
        <mpd:AdaptationSet id="sub-role" mimeType="application/octet-stream" lang="ja">
          <mpd:Role schemeIdUri="urn:mpeg:dash:role:2011" value="forced-subtitle"/>
          <mpd:Representation id="s_ja" bandwidth="1000"/>
        </mpd:AdaptationSet>
        <mpd:AdaptationSet id="sub-wvtt" mimeType="application/mp4" codecs="wvtt">
          <mpd:Label>English: CC</mpd:Label>
          <mpd:Representation id="" bandwidth="1000"/>
        </mpd:AdaptationSet>
      </mpd:Period>
    </mpd:MPD>
    "#;
    let manifest = parse(body);
    assert!(!manifest.is_live);
    assert_eq!(manifest.duration, 3724);
    let selectors: Vec<&str> = manifest
        .videos
        .iter()
        .map(|v| v.selector.as_str())
        .collect();
    assert_eq!(selectors, vec![r#"id="^vid_4k$""#, r#"id="^vid\:1080$""#]);
    assert!(manifest
        .videos
        .iter()
        .all(|v| !v.selector.contains("frame=") && !v.selector.contains("range=")));
    assert_eq!(
        manifest.videos[0].label,
        "3840×2160 · 59.94fps · HDR · HEVC · 16.0 Mbps"
    );
    assert_eq!(
        manifest.videos[1].label,
        "1920×1080 · 30fps · HDR · HEVC · 8.5 Mbps"
    );
    let audio_selectors: Vec<&str> = manifest
        .audios
        .iter()
        .map(|a| a.selector.as_str())
        .collect();
    assert_eq!(audio_selectors, vec![r#"id="^a_en$""#, r#"id="^a_comm$""#]);
    assert_eq!(
        manifest.audios[0].label,
        "English · E-AC-3 · 5.1 · 384 kbps"
    );
    assert_eq!(
        manifest.audios[1].label,
        "Commentary (en) · Opus · 2.0 · 128 kbps"
    );
    assert_eq!(
        manifest.subtitles,
        vec![
            SubtitleTrack {
                language: "zh-CN".to_string(),
                name: "简体中文".to_string(),
                selector: r#"id="^s_zh$""#.to_string(),
            },
            SubtitleTrack {
                language: "ja".to_string(),
                name: "ja".to_string(),
                selector: r#"id="^s_ja$""#.to_string(),
            },
            SubtitleTrack {
                language: "".to_string(),
                name: "English: CC".to_string(),
                selector: "".to_string(),
            },
        ]
    );
    assert_eq!(
        manifest.drm,
        DrmInfo {
            systems: vec!["Widevine".to_string(), "PlayReady".to_string()],
            kids: vec!["aabbccddeeff00112233445566778899".to_string()],
        }
    );
}

#[test]
fn parse_dash_lowercase_live_and_generic_cenc() {
    let body = r#"<mpd type="dynamic">
      <Period>
        <AdaptationSet mimeType="video/mp4">
          <ContentProtection schemeIdUri="urn:mpeg:dash:mp4protection:2011" value="cenc"/>
          <Representation width="1280" height="720" bandwidth="2500000" codecs="avc1.64001f"/>
        </AdaptationSet>
      </Period>
    </mpd>"#;
    let manifest = parse(body);
    assert!(manifest.is_live);
    assert_eq!(manifest.duration, 0);
    assert_eq!(
        manifest.videos,
        vec![MediaTrack {
            selector: r#"res="^1280x720$""#.to_string(),
            label: "1280×720 · H.264 · 2.5 Mbps".to_string(),
            bandwidth: 2500000,
        }]
    );
    assert_eq!(
        manifest.drm,
        DrmInfo {
            systems: vec!["DRM".to_string()],
            kids: vec![],
        }
    );
}

#[test]
fn parse_dash_multi_period_merges_same_ids_without_period_suffix() {
    let body = r#"<MPD type="static">
      <Period id="p1" duration="PT30S">
        <AdaptationSet contentType="video" mimeType="video/mp4">
          <Representation id="v1080" width="1920" height="1080" bandwidth="5000000" codecs="avc1.640028"/>
        </AdaptationSet>
      </Period>
      <Period id="p2" duration="PT45S">
        <AdaptationSet contentType="video" mimeType="video/mp4">
          <Representation id="v1080" width="1920" height="1080" bandwidth="5000000" codecs="avc1.640028"/>
        </AdaptationSet>
      </Period>
    </MPD>"#;
    let manifest = parse(body);
    assert_eq!(manifest.duration, 75);
    assert_eq!(manifest.videos.len(), 1);
    assert_eq!(manifest.videos[0].selector, r#"id="^v1080$""#);
    assert!(!manifest.videos[0].label.contains("Period"));
}

#[test]
fn parse_dash_multi_period_separates_distinct_ids_with_period_selector() {
    let body = r#"<MPD type="static" mediaPresentationDuration="PT120S">
      <Period id="ad:1">
        <AdaptationSet contentType="video" mimeType="video/mp4">
          <Representation id="v_ad" width="1280" height="720" bandwidth="1500000" codecs="avc1.4d401f"/>
        </AdaptationSet>
      </Period>
      <Period id="main">
        <AdaptationSet contentType="video" mimeType="video/mp4">
          <Representation id="v_main" width="1920" height="1080" bandwidth="6000000" codecs="avc1.640028"/>
        </AdaptationSet>
      </Period>
    </MPD>"#;
    let manifest = parse(body);
    let selectors: Vec<&str> = manifest
        .videos
        .iter()
        .map(|v| v.selector.as_str())
        .collect();
    assert_eq!(
        selectors,
        vec![
            r#"id="^v_main$":period="^main$""#,
            r#"id="^v_ad$":period="^ad\:1$""#,
        ]
    );
    assert_eq!(
        manifest.videos[0].label,
        "1920×1080 · H.264 · 6.0 Mbps · Period main"
    );
    assert_eq!(
        manifest.videos[1].label,
        "1280×720 · H.264 · 1.5 Mbps · Period ad:1"
    );
}

#[test]
fn parse_smooth_streaming_vod_tracks_and_protection() {
    let body = r#"<?xml version="1.0" encoding="utf-8"?>
    <SmoothStreamingMedia MajorVersion="2" MinorVersion="2" Duration="3600000000" TimeScale="10000000">
      <Protection>
        <ProtectionHeader SystemID="{9A04F079-9840-4286-AB92-E65BE0885F95}">AAA=</ProtectionHeader>
      </Protection>
      <StreamIndex Type="video" Name="video">
        <QualityLevel Bitrate="5000000" FourCC="H264" MaxWidth="1920" MaxHeight="1080"/>
        <QualityLevel Bitrate="3000000" FourCC="H264" MaxWidth="1920" MaxHeight="1080"/>
        <QualityLevel Bitrate="1500000" FourCC="HEVC" Width="1280" Height="720"/>
      </StreamIndex>
      <StreamIndex Type="audio" Language="en" Name="English">
        <QualityLevel Bitrate="192000" FourCC="AACL" Channels="2"/>
        <QualityLevel Bitrate="384000" FourCC="EC-3" Channels="6"/>
      </StreamIndex>
      <StreamIndex Type="text" Language="zh" Name="Chinese" Subtype="CAPT"/>
    </SmoothStreamingMedia>
    "#;
    let manifest = parse(body);
    assert!(!manifest.is_live);
    assert_eq!(manifest.duration, 360);
    assert_eq!(
        manifest.drm,
        DrmInfo {
            systems: vec!["PlayReady".to_string()],
            kids: vec![],
        }
    );
    let selectors: Vec<&str> = manifest
        .videos
        .iter()
        .map(|v| v.selector.as_str())
        .collect();
    assert_eq!(
        selectors,
        vec![
            r#"res="^1920x1080$":bwMin=5000:bwMax=5000"#,
            r#"res="^1920x1080$":bwMin=3000:bwMax=3000"#,
            "bwMin=1500:bwMax=1500",
        ]
    );
    assert_eq!(manifest.videos[0].label, "1920×1080 · H.264 · 5.0 Mbps");
    assert_eq!(manifest.videos[2].label, "1280×720 · HEVC · 1.5 Mbps");
    let audio_labels: Vec<&str> = manifest.audios.iter().map(|a| a.label.as_str()).collect();
    assert_eq!(
        audio_labels,
        vec!["en · E-AC-3 · 5.1 · 384 kbps", "en · AAC · 2.0 · 192 kbps",]
    );
    let audio_selectors: Vec<&str> = manifest
        .audios
        .iter()
        .map(|a| a.selector.as_str())
        .collect();
    assert_eq!(
        audio_selectors,
        vec![r#"channel="^6$""#, r#"channel="^2$""#]
    );
    assert_eq!(
        manifest.subtitles,
        vec![SubtitleTrack {
            language: "zh".to_string(),
            name: "Chinese".to_string(),
            selector: r#"id="^Chinese$""#.to_string(),
        }]
    );
}

#[test]
fn parse_smooth_streaming_live_zeroes_duration() {
    let body = r#"<SmoothStreamingMedia MajorVersion="2" MinorVersion="2" Duration="999999999" IsLive="TRUE">
      <StreamIndex Type="video">
        <QualityLevel Bitrate="2500000" FourCC="H264" MaxWidth="1280" MaxHeight="720"/>
      </StreamIndex>
    </SmoothStreamingMedia>"#;
    let manifest = parse(body);
    assert!(manifest.is_live);
    assert_eq!(manifest.duration, 0);
    assert_eq!(manifest.videos.len(), 1);
}

#[test]
fn parse_hls_non_thousand_bandwidth_uses_inclusive_bw_range() {
    let body = "#EXTM3U\n#EXT-X-STREAM-INF:BANDWIDTH=1987031,RESOLUTION=1280x720,CODECS=\"avc1.64001f\"\nhi.m3u8\n#EXT-X-STREAM-INF:BANDWIDTH=929046,RESOLUTION=1280x720,CODECS=\"avc1.64001f\"\nlo.m3u8\n";
    let manifest = parse(body);
    let selectors: Vec<&str> = manifest
        .videos
        .iter()
        .map(|v| v.selector.as_str())
        .collect();
    assert_eq!(
        selectors,
        vec![
            r#"res="^1280x720$":bwMin=1987:bwMax=1988"#,
            r#"res="^1280x720$":bwMin=929:bwMax=930"#,
        ]
    );
}

#[test]
fn parse_hls_audio_first_codecs_uses_first_token_for_selector_and_video_for_label() {
    let body = "#EXTM3U\n#EXT-X-STREAM-INF:BANDWIDTH=12000000,RESOLUTION=3840x2160,CODECS=\"ec-3,dvh1.05.06\",AUDIO=\"aud\"\n4k_dv.m3u8\n#EXT-X-STREAM-INF:BANDWIDTH=9000000,RESOLUTION=3840x2160,CODECS=\"mp4a.40.2,hvc1.2.4.L150\",AUDIO=\"aud\"\n4k_hevc.m3u8\n#EXT-X-STREAM-INF:BANDWIDTH=6000000,RESOLUTION=1920x1080,CODECS=\"mp4a.40.2,avc1.640028\",AUDIO=\"aud\"\n1080_h264.m3u8\n#EXT-X-STREAM-INF:BANDWIDTH=4000000,RESOLUTION=1920x1080,CODECS=\"mp4a.40.2,hvc1.1.6.L120\",AUDIO=\"aud\"\n1080_hevc.m3u8\n";
    let manifest = parse(body);
    let selectors: Vec<&str> = manifest
        .videos
        .iter()
        .map(|v| v.selector.as_str())
        .collect();
    assert_eq!(
        selectors,
        vec![
            r#"res="^3840x2160$":codecs="^ec\-3$""#,
            r#"res="^3840x2160$":codecs="^mp4a\.40\.2$""#,
            r#"res="^1920x1080$":bwMin=6000:bwMax=6000"#,
            r#"res="^1920x1080$":bwMin=4000:bwMax=4000"#,
        ]
    );
    let labels: Vec<&str> = manifest.videos.iter().map(|v| v.label.as_str()).collect();
    assert_eq!(
        labels,
        vec![
            "3840×2160 · Dolby Vision · 12.0 Mbps",
            "3840×2160 · HEVC · 9.0 Mbps",
            "1920×1080 · H.264 · 6.0 Mbps",
            "1920×1080 · HEVC · 4.0 Mbps",
        ]
    );
}

#[test]
fn parse_smooth_audio_selectors_align_with_mss_extractor() {
    let named_body = r#"<SmoothStreamingMedia Duration="100000000" TimeScale="10000000">
      <StreamIndex Type="audio" Language="en" Name="audio_en">
        <QualityLevel Bitrate="192000" FourCC="AACL" Channels="2"/>
      </StreamIndex>
      <StreamIndex Type="audio" Language="fr" Name="audio_fr">
        <QualityLevel Bitrate="192000" FourCC="AACL" Channels="2"/>
      </StreamIndex>
    </SmoothStreamingMedia>"#;
    let named = parse(named_body);
    let selectors: Vec<&str> = named.audios.iter().map(|a| a.selector.as_str()).collect();
    assert_eq!(selectors, vec![r#"id="^audio_en$""#, r#"id="^audio_fr$""#]);

    let iso3_body = r#"<SmoothStreamingMedia Duration="100000000" TimeScale="10000000">
      <StreamIndex Type="audio" Language="eng">
        <QualityLevel Bitrate="192000" FourCC="AACL" Channels="2"/>
      </StreamIndex>
      <StreamIndex Type="audio" Language="jpn">
        <QualityLevel Bitrate="192000" FourCC="AACL" Channels="2"/>
      </StreamIndex>
    </SmoothStreamingMedia>"#;
    let iso3 = parse(iso3_body);
    let selectors: Vec<&str> = iso3.audios.iter().map(|a| a.selector.as_str()).collect();
    assert_eq!(selectors, vec![r#"lang="^eng$""#, r#"lang="^jpn$""#]);

    let bcp47_body = r#"<SmoothStreamingMedia Duration="100000000" TimeScale="10000000">
      <StreamIndex Type="audio" Language="en-US">
        <QualityLevel Bitrate="256500" FourCC="AACL" Channels="2"/>
      </StreamIndex>
      <StreamIndex Type="audio" Language="zh">
        <QualityLevel Bitrate="128500" FourCC="AACL" Channels="2"/>
      </StreamIndex>
    </SmoothStreamingMedia>"#;
    let bcp47 = parse(bcp47_body);
    assert!(bcp47
        .audios
        .iter()
        .all(|a| !a.selector.contains("lang=") && !a.selector.contains("name=")));
    let selectors: Vec<&str> = bcp47.audios.iter().map(|a| a.selector.as_str()).collect();
    assert_eq!(
        selectors,
        vec!["bwMin=256:bwMax=257", "bwMin=128:bwMax=129"]
    );
}

#[test]
fn parse_smooth_text_selectors_prefer_id_and_three_letter_lang() {
    let body = r#"<SmoothStreamingMedia Duration="100000000" TimeScale="10000000">
      <StreamIndex Type="text" Language="en" Name="sub_en" Subtype="CAPT"/>
      <StreamIndex Type="text" Language="jpn" Subtype="CAPT"/>
      <StreamIndex Type="text" Language="fr" Subtype="CAPT"/>
    </SmoothStreamingMedia>"#;
    let manifest = parse(body);
    assert_eq!(
        manifest.subtitles,
        vec![
            SubtitleTrack {
                language: "en".to_string(),
                name: "sub_en".to_string(),
                selector: r#"id="^sub_en$""#.to_string(),
            },
            SubtitleTrack {
                language: "jpn".to_string(),
                name: "jpn".to_string(),
                selector: r#"lang="^jpn$""#.to_string(),
            },
            SubtitleTrack {
                language: "fr".to_string(),
                name: "fr".to_string(),
                selector: "".to_string(),
            },
        ]
    );
}

#[test]
fn parse_smooth_video_without_max_dimensions_omits_res_selector() {
    let body = r#"<SmoothStreamingMedia Duration="100000000" TimeScale="10000000">
      <StreamIndex Type="video" Name="vid_main">
        <QualityLevel Bitrate="4000500" FourCC="H264" Width="1920" Height="1080"/>
        <QualityLevel Bitrate="2000000" FourCC="H264" Width="1280" Height="720"/>
      </StreamIndex>
      <StreamIndex Type="video" Name="vid_alt">
        <QualityLevel Bitrate="2000000" FourCC="HEVC" Width="1280" Height="720"/>
      </StreamIndex>
    </SmoothStreamingMedia>"#;
    let manifest = parse(body);
    assert!(manifest.videos.iter().all(|v| !v.selector.contains("res=")));
    let selectors: Vec<&str> = manifest
        .videos
        .iter()
        .map(|v| v.selector.as_str())
        .collect();
    assert_eq!(
        selectors,
        vec![
            r#"id="^vid_main$":bwMin=4000:bwMax=4001"#,
            r#"id="^vid_main$":bwMin=2000:bwMax=2000"#,
            r#"id="^vid_alt$""#,
        ]
    );
}

#[test]
fn parse_dash_multi_period_keeps_reused_rep_ids_with_different_streams() {
    let body = r#"<MPD type="static" mediaPresentationDuration="PT120S">
      <Period id="ad">
        <AdaptationSet contentType="video" mimeType="video/mp4">
          <Representation id="1" width="1280" height="720" bandwidth="1500000" codecs="avc1.4d401f"/>
        </AdaptationSet>
        <AdaptationSet contentType="audio" mimeType="audio/mp4" lang="en">
          <AudioChannelConfiguration value="2"/>
          <Representation id="a1" bandwidth="128000" codecs="mp4a.40.2"/>
        </AdaptationSet>
      </Period>
      <Period id="main">
        <AdaptationSet contentType="video" mimeType="video/mp4">
          <Representation id="1" width="1920" height="1080" bandwidth="6000000" codecs="avc1.640028"/>
        </AdaptationSet>
        <AdaptationSet contentType="audio" mimeType="audio/mp4" lang="ja">
          <AudioChannelConfiguration value="6"/>
          <Representation id="a1" bandwidth="384000" codecs="ec-3"/>
        </AdaptationSet>
      </Period>
    </MPD>"#;
    let manifest = parse(body);
    let video_selectors: Vec<&str> = manifest
        .videos
        .iter()
        .map(|v| v.selector.as_str())
        .collect();
    assert_eq!(
        video_selectors,
        vec![r#"id="^1$":period="^main$""#, r#"id="^1$":period="^ad$""#,]
    );
    let audio_selectors: Vec<&str> = manifest
        .audios
        .iter()
        .map(|a| a.selector.as_str())
        .collect();
    assert_eq!(
        audio_selectors,
        vec![r#"id="^a1$":period="^main$""#, r#"id="^a1$":period="^ad$""#,]
    );
}

#[test]
fn parse_dash_multi_period_without_period_id_keeps_selectors_unique() {
    let body = r#"<MPD type="static" mediaPresentationDuration="PT120S">
      <Period>
        <AdaptationSet contentType="video" mimeType="video/mp4">
          <Representation id="1" width="1280" height="720" bandwidth="1500500" codecs="avc1.4d401f"/>
          <Representation id="2" width="1920" height="1080" bandwidth="4000000" codecs="avc1.640028"/>
        </AdaptationSet>
        <AdaptationSet contentType="audio" mimeType="audio/mp4" lang="en">
          <AudioChannelConfiguration value="2"/>
          <Representation id="a1" bandwidth="128000" codecs="mp4a.40.2"/>
        </AdaptationSet>
      </Period>
      <Period>
        <AdaptationSet contentType="video" mimeType="video/mp4">
          <Representation id="1" width="1920" height="1080" bandwidth="6000000" codecs="avc1.640028"/>
          <Representation id="2" width="1920" height="1080" bandwidth="5000000" codecs="hvc1.1.6.L120"/>
        </AdaptationSet>
        <AdaptationSet contentType="audio" mimeType="audio/mp4" lang="en">
          <AudioChannelConfiguration value="6"/>
          <Representation id="a1" bandwidth="384000" codecs="ec-3"/>
        </AdaptationSet>
      </Period>
    </MPD>"#;
    let manifest = parse(body);
    let video_selectors: Vec<&str> = manifest
        .videos
        .iter()
        .map(|v| v.selector.as_str())
        .collect();
    assert_eq!(
        video_selectors,
        vec![
            r#"id="^1$":res="^1920x1080$""#,
            r#"id="^2$":bwMin=5000:bwMax=5000"#,
            r#"id="^2$":bwMin=4000:bwMax=4000"#,
            r#"id="^1$":res="^1280x720$""#,
        ]
    );
    let audio_selectors: Vec<&str> = manifest
        .audios
        .iter()
        .map(|a| a.selector.as_str())
        .collect();
    assert_eq!(
        audio_selectors,
        vec![r#"id="^a1$":channel="^6$""#, r#"id="^a1$":channel="^2$""#]
    );
}

#[test]
fn parse_dash_ignores_non_av_tracks_and_respects_explicit_mime_over_rep_id() {
    let body = r#"<MPD type="static" mediaPresentationDuration="PT60S">
      <Period>
        <AdaptationSet contentType="image" mimeType="image/jpeg">
          <Representation id="video_thumbs" width="320" height="180" bandwidth="50000"/>
        </AdaptationSet>
        <AdaptationSet mimeType="image/png">
          <Representation id="video_poster" width="640" height="360" bandwidth="80000"/>
        </AdaptationSet>
        <AdaptationSet mimeType="audio/mp4">
          <Representation id="video_audio_track" bandwidth="128000" codecs="mp4a.40.2"/>
        </AdaptationSet>
        <AdaptationSet mimeType="application/mp4">
          <Representation id="video_720" width="1280" height="720" bandwidth="2000000" codecs="avc1.64001f"/>
        </AdaptationSet>
        <AdaptationSet mimeType="application/octet-stream">
          <Representation id="audio_fallback" bandwidth="96000" codecs="mp4a.40.2"/>
        </AdaptationSet>
      </Period>
    </MPD>"#;
    let manifest = parse(body);
    let videos: Vec<&str> = manifest
        .videos
        .iter()
        .map(|v| v.selector.as_str())
        .collect();
    assert_eq!(videos, vec![r#"id="^video_720$""#]);
    let audios: Vec<&str> = manifest
        .audios
        .iter()
        .map(|a| a.selector.as_str())
        .collect();
    assert_eq!(
        audios,
        vec![r#"id="^video_audio_track$""#, r#"id="^audio_fallback$""#]
    );
}

#[test]
fn parse_dash_reads_namespaced_supplemental_codecs_for_dv_label() {
    let body = r#"<MPD xmlns="urn:mpeg:dash:schema:mpd:2011"
                   xmlns:scte214="urn:scte:dash:scte214-extensions"
                   type="static" mediaPresentationDuration="PT60S">
      <Period>
        <AdaptationSet contentType="video" mimeType="video/mp4" codecs="hvc1.2.4.L150"
                       scte214:supplementalCodecs="dvh1.08.06">
          <Representation id="v_dv" width="3840" height="2160" bandwidth="15000000"/>
        </AdaptationSet>
      </Period>
    </MPD>"#;
    let manifest = parse(body);
    assert_eq!(
        manifest.videos,
        vec![MediaTrack {
            selector: r#"id="^v_dv$""#.to_string(),
            label: "3840×2160 · DV · HEVC · 15.0 Mbps".to_string(),
            bandwidth: 15000000,
        }]
    );
}

#[test]
fn parse_dash_label_only_audio_and_subtitle_avoid_name_selector() {
    let body = r#"<MPD type="static" mediaPresentationDuration="PT60S">
      <Period>
        <AdaptationSet contentType="audio" mimeType="audio/mp4" codecs="mp4a.40.2">
          <Label>Studio Master</Label>
          <Representation bandwidth="192500"/>
        </AdaptationSet>
        <AdaptationSet contentType="audio" mimeType="audio/mp4" codecs="opus">
          <Label>Commentary</Label>
          <Role value="commentary"/>
          <Representation bandwidth="0"/>
        </AdaptationSet>
        <AdaptationSet contentType="text" mimeType="text/vtt">
          <Label>Closed Captions</Label>
          <Role value="caption"/>
          <Representation bandwidth="1000"/>
        </AdaptationSet>
        <AdaptationSet contentType="text" mimeType="text/vtt">
          <Label>Plain Label</Label>
          <Representation bandwidth="1000"/>
        </AdaptationSet>
      </Period>
    </MPD>"#;
    let manifest = parse(body);
    assert!(manifest
        .audios
        .iter()
        .all(|a| !a.selector.contains("name=")));
    let audio_selectors: Vec<&str> = manifest
        .audios
        .iter()
        .map(|a| a.selector.as_str())
        .collect();
    assert_eq!(
        audio_selectors,
        vec!["bwMin=192:bwMax=193", r#"role="^commentary$""#]
    );
    assert_eq!(
        manifest.subtitles,
        vec![
            SubtitleTrack {
                language: "".to_string(),
                name: "Closed Captions".to_string(),
                selector: r#"role="^caption$""#.to_string(),
            },
            SubtitleTrack {
                language: "".to_string(),
                name: "Plain Label".to_string(),
                selector: "".to_string(),
            },
        ]
    );
}
