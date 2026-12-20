//! 逐行移植自 XDM `media/muxer/MuxContainer.kt`：根据 MIME 类型/编码决定流式下载合并后的
//! 容器（MP4 或 Matroska），以及发布文件名扩展的替换/追加规则。
//!
//! 上游：XDM https://github.com/subhra74/xdm
//! Copyright 2026 Subhra Das Gupta
//! SPDX-License-Identifier: GPL-3.0-or-later WITH AdditionRef-XDM-Android-Official-Store-Builds
//! 本项目按 AGPL-3.0-or-later 兼容方式并入，保留上游版权与许可声明。

pub const MP4: &str = "mp4";
pub const MKV: &str = "mkv";
/// Ogg Opus：单条 Opus 音轨。
pub const OPUS: &str = "opus";

const MP4_FAMILY: &[&str] = &["mp4", "m4a", "m4v"];
/// MP4 写入器没有对应 sample entry 的编码（清单 `CODECS`/`codecs`，RFC 6381 形式），只能落入 Matroska。
const MATROSKA_ONLY_CODECS: &[&str] = &["vorbis", "theora", "vp8", "vp08"];
const MEDIA_EXTENSIONS: &[&str] = &[
    "mp4", "m4a", "m4v", "mov", "mkv", "mka", "webm", "weba", "ts", "m2ts", "mts", "aac", "ac3",
    "ec3", "mp3", "flv", "3gp", "ogg", "opus",
];

/// 对应上游 `MuxContainer`。
pub struct MuxContainer;

impl MuxContainer {
    /// 对应上游 `forStreams(vararg mimeTypes, codecs)`：全部是 MP4 MIME 且编码 MP4 可承载时用 MP4，否则 Matroska。
    pub fn for_streams(mime_types: &[Option<&str>], codecs: &[Option<&str>]) -> &'static str {
        let all_mp4 = mime_types
            .iter()
            .all(|mime| mime.is_some_and(|value| value.to_ascii_lowercase().contains("mp4")));
        let codecs_fit = codecs
            .iter()
            .flatten()
            .all(|codec| MuxContainer::mp4_can_carry(codec));
        if all_mp4 && codecs_fit {
            MP4
        } else {
            MKV
        }
    }

    /// 对应上游 `mp4CanCarry`：MP4 写入器没有 sample entry 的编码返回 false。
    pub fn mp4_can_carry(codec: &str) -> bool {
        let normalized = codec.trim().to_ascii_lowercase();
        !normalized.split(',').any(|part| {
            let one = part.trim();
            MATROSKA_ONLY_CODECS
                .iter()
                .any(|bad| one == *bad || one.starts_with(&format!("{bad}.")))
        })
    }

    /// 对应上游 `plan(requested, matroskaInput, mp4Incapable)`：合并实际写出的容器扩展。
    pub fn plan(requested: Option<&str>, matroska_input: bool, mp4_incapable: bool) -> String {
        let r = requested
            .map(|value| value.trim().trim_start_matches('.').to_ascii_lowercase())
            .unwrap_or_default();
        if r == OPUS {
            return OPUS.to_string();
        }
        if r == MKV || r == "mka" {
            return r;
        }
        if r == "webm" {
            return MKV.to_string();
        }
        if r == "weba" {
            return "mka".to_string();
        }
        if matroska_input || mp4_incapable {
            return if r == "m4a" {
                "mka".to_string()
            } else {
                MKV.to_string()
            };
        }
        if MP4_FAMILY.contains(&r.as_str()) {
            return r;
        }
        MP4.to_string()
    }

    /// 对应上游 `isMatroska`。
    pub fn is_matroska(ext: &str) -> bool {
        matches!(
            ext.to_ascii_lowercase().trim_start_matches('.'),
            "mkv" | "mka" | "webm" | "weba"
        )
    }

    /// 对应上游 `withExtension`：媒体扩展名被替换，其余名称追加扩展名；已是该容器则原样返回。
    pub fn with_extension(name: &str, container: &str) -> String {
        let ext = container.trim_start_matches('.');
        let dot = name.rfind('.').map(|index| index as isize).unwrap_or(-1);
        let current = if dot > 0 {
            &name[dot as usize + 1..]
        } else {
            ""
        };
        if current.eq_ignore_ascii_case(ext) {
            name.to_string()
        } else if MEDIA_EXTENSIONS.contains(&current.to_ascii_lowercase().as_str()) {
            format!("{}{}", &name[..dot as usize + 1], ext)
        } else {
            format!("{name}.{ext}")
        }
    }
}

#[cfg(test)]
mod tests {
    use super::MuxContainer;

    #[test]
    fn up_front_from_mime_types_and_codecs() {
        assert_eq!(
            MuxContainer::for_streams(&[Some("video/mp4"), Some("audio/mp4")], &[]),
            "mp4"
        );
        assert_eq!(
            MuxContainer::for_streams(&[Some("video/webm"), Some("audio/webm")], &[]),
            "mkv"
        );
        assert_eq!(
            MuxContainer::for_streams(&[Some("video/mp4"), Some("audio/webm")], &[]),
            "mkv"
        );
        assert_eq!(
            MuxContainer::for_streams(&[Some("video/mp4"), None], &[]),
            "mkv"
        );
        assert_eq!(
            MuxContainer::for_streams(
                &[Some("video/mp4"), Some("audio/mp4")],
                &[Some("avc1.64001f"), Some("vorbis")]
            ),
            "mkv"
        );
        assert_eq!(
            MuxContainer::for_streams(
                &[Some("video/mp4"), Some("audio/mp4")],
                &[Some("vp09.00.10.08"), Some("opus")]
            ),
            "mp4"
        );
    }

    #[test]
    fn codecs_mp4_can_carry() {
        for codec in [
            "avc1.42E01E",
            "hvc1.1.6.L93.B0",
            "av01.0.05M.08",
            "vp09.00.10.08",
            "mp4a.40.2",
            "ec-3",
            "opus",
            "flac",
        ] {
            assert!(MuxContainer::mp4_can_carry(codec), "{codec}");
        }
        for codec in [
            "vorbis",
            "theora",
            "vp8",
            "vp08.00.41.08",
            "avc1.42E01E,vorbis",
        ] {
            assert!(!MuxContainer::mp4_can_carry(codec), "{codec}");
        }
    }

    #[test]
    fn at_mux_time() {
        assert_eq!(MuxContainer::plan(Some("mp4"), false, false), "mp4");
        assert_eq!(MuxContainer::plan(Some("m4a"), false, false), "m4a");
        assert_eq!(MuxContainer::plan(Some("xdm-part"), false, false), "mp4");
        assert_eq!(MuxContainer::plan(None, false, false), "mp4");
        assert_eq!(MuxContainer::plan(Some("mp4"), true, false), "mkv");
        assert_eq!(MuxContainer::plan(Some("m4a"), true, false), "mka");
        assert_eq!(MuxContainer::plan(Some("mp4"), false, true), "mkv");
        assert_eq!(MuxContainer::plan(Some("webm"), true, false), "mkv");
        assert_eq!(MuxContainer::plan(Some(".weba"), true, false), "mka");
        assert_eq!(MuxContainer::plan(Some("mkv"), false, false), "mkv");
        assert_eq!(MuxContainer::plan(Some("MKA"), false, false), "mka");
    }

    #[test]
    fn published_name_takes_the_extension() {
        assert_eq!(MuxContainer::with_extension("talk.mp4", "mkv"), "talk.mkv");
        assert_eq!(MuxContainer::with_extension("talk.webm", "mkv"), "talk.mkv");
        assert_eq!(MuxContainer::with_extension("talk.MP4", "mp4"), "talk.MP4");
        assert_eq!(MuxContainer::with_extension("talk", "mp4"), "talk.mp4");
        assert_eq!(
            MuxContainer::with_extension("Part 1. Intro", "mkv"),
            "Part 1. Intro.mkv"
        );
        assert_eq!(
            MuxContainer::with_extension(".hidden", "mkv"),
            ".hidden.mkv"
        );
        assert!(MuxContainer::is_matroska("MKV"));
        assert!(!MuxContainer::is_matroska("mp4"));
    }
}
