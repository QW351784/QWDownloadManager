//! 逐行移植自 JDownloader 2 `org/jdownloader/controlling/filter/CompiledFiletypeFilter.java`：
//! 8 组扩展名/ MIME 正则表、枚举声明顺序、`getExtensionsFilterInterface`、
//! `getByMimeType`、`isValidExtension`（OGG/OGA 与 DOCM/DOTX 交叉别名）与 `compileAllPattern`。
//! 上游 Copyright (C) JD-Team support@jdownloader.org（GPL-3.0，按 AGPL-3.0-or-later 兼容移植）。

use regex::{Regex, RegexBuilder};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum FiletypeGroup {
    Video,
    Audio,
    Executable,
    Hash,
    Document,
    Image,
    Subtitle,
    Archive,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FiletypeExtension {
    pub name: &'static str,
    pub group: FiletypeGroup,
    pub pattern: &'static str,
    pub mime_pattern: Option<&'static str>,
}

const fn ext(
    name: &'static str,
    group: FiletypeGroup,
    pattern: &'static str,
    mime_pattern: Option<&'static str>,
) -> FiletypeExtension {
    FiletypeExtension {
        name,
        group,
        pattern,
        mime_pattern,
    }
}

const fn named(name: &'static str, group: FiletypeGroup) -> FiletypeExtension {
    ext(name, group, name, None)
}

pub const HASH_EXTENSIONS: &[FiletypeExtension] = &[
    named("SFV", FiletypeGroup::Hash),
    named("MD5", FiletypeGroup::Hash),
    named("SHA", FiletypeGroup::Hash),
    named("SHA256", FiletypeGroup::Hash),
    named("SHA512", FiletypeGroup::Hash),
    ext(
        "PAR2",
        FiletypeGroup::Hash,
        r"(vol\d+\.par2|vol\d+\+\d+\.par2|par2)",
        None,
    ),
    ext("PAR", FiletypeGroup::Hash, r"(p\d+|par)", None),
];

pub const EXECUTABLE_EXTENSIONS: &[FiletypeExtension] = &[
    named("BAT", FiletypeGroup::Executable),
    named("EXE", FiletypeGroup::Executable),
    named("MSI", FiletypeGroup::Executable),
    named("JAR", FiletypeGroup::Executable),
    named("VBS", FiletypeGroup::Executable),
    named("APK", FiletypeGroup::Executable),
    named("APP", FiletypeGroup::Executable),
    named("BIN", FiletypeGroup::Executable),
    named("RUN", FiletypeGroup::Executable),
    named("PS1", FiletypeGroup::Executable),
    named("CMD", FiletypeGroup::Executable),
];

pub const SUBTITLE_EXTENSIONS: &[FiletypeExtension] = &[
    named("SRT", FiletypeGroup::Subtitle),
    named("SSF", FiletypeGroup::Subtitle),
    named("SSA", FiletypeGroup::Subtitle),
    named("ASS", FiletypeGroup::Subtitle),
    named("IDX", FiletypeGroup::Subtitle),
    named("TTXT", FiletypeGroup::Subtitle),
    named("TTML", FiletypeGroup::Subtitle),
    named("SMI", FiletypeGroup::Subtitle),
    named("VTT", FiletypeGroup::Subtitle),
    named("SUB", FiletypeGroup::Subtitle),
];

pub const DOCUMENT_EXTENSIONS: &[FiletypeExtension] = &[
    ext("CSS", FiletypeGroup::Document, "CSS", Some("(?i)text/css")),
    ext(
        "TXT",
        FiletypeGroup::Document,
        "TXT",
        Some("(?i)text/plain"),
    ),
    named("LOG", FiletypeGroup::Document),
    ext(
        "HTML",
        FiletypeGroup::Document,
        "(html?)",
        Some("(?i)text/html"),
    ),
    named("PHP", FiletypeGroup::Document),
    named("JSP", FiletypeGroup::Document),
    named("JAVA", FiletypeGroup::Document),
    ext(
        "JS",
        FiletypeGroup::Document,
        "JS",
        Some("(?i)text/javascript"),
    ),
    ext(
        "JSON",
        FiletypeGroup::Document,
        "JSON",
        Some("(?i)application/json"),
    ),
    ext("DOC", FiletypeGroup::Document, r"(doc(m)?|dot(x|m)?)", None),
    ext(
        "DOCX",
        FiletypeGroup::Document,
        "DOCX",
        Some("(?i)application/vnd.openxmlformats-officedocument.wordprocessingml.document"),
    ),
    ext(
        "DOCM",
        FiletypeGroup::Document,
        "DOCM",
        Some("(?i)application/vnd.ms-word.document.macroEnabled.12"),
    ),
    ext(
        "DOTX",
        FiletypeGroup::Document,
        "DOTX",
        Some("(?i)application/vnd.openxmlformats-officedocument.wordprocessingml.template"),
    ),
    ext(
        "DOCT",
        FiletypeGroup::Document,
        "DOCT",
        Some("(?i)application/vnd.ms-word.template.macroEnabled.12"),
    ),
    named("EPUB", FiletypeGroup::Document),
    named("PDB", FiletypeGroup::Document),
    named("README", FiletypeGroup::Document),
    ext("MOBI", FiletypeGroup::Document, r"mobi|prc", None),
    ext(
        "XML",
        FiletypeGroup::Document,
        "XML",
        Some("(?i)(text/xml|application/xml)"),
    ),
    named("CHM", FiletypeGroup::Document),
    named("CSV", FiletypeGroup::Document),
    named("RTF", FiletypeGroup::Document),
    ext(
        "PDF",
        FiletypeGroup::Document,
        "PDF",
        Some("(?i)application/pdf"),
    ),
    named("NFO", FiletypeGroup::Document),
    named("USF", FiletypeGroup::Document),
];

pub const AUDIO_EXTENSIONS: &[FiletypeExtension] = &[
    named("AC3", FiletypeGroup::Audio),
    ext(
        "MP3",
        FiletypeGroup::Audio,
        "MP3",
        Some("(?i)audio/(mpeg|mp3)"),
    ),
    named("MO3", FiletypeGroup::Audio),
    named("WMA", FiletypeGroup::Audio),
    named("AAC", FiletypeGroup::Audio),
    ext("WAV", FiletypeGroup::Audio, "WAV", Some("(?i)audio/wav")),
    ext(
        "FLAC",
        FiletypeGroup::Audio,
        "FLAC",
        Some("(?i)audio/x-flac"),
    ),
    named("MID", FiletypeGroup::Audio),
    named("MOD", FiletypeGroup::Audio),
    ext("OGG", FiletypeGroup::Audio, "OGG", Some("(?i)audio/ogg")),
    ext("OGA", FiletypeGroup::Audio, "OGA", Some("(?i)audio/ogg")),
    ext("OPUS", FiletypeGroup::Audio, "OPUS", Some("(?i)audio/opus")),
    named("S3M", FiletypeGroup::Audio),
    ext("FourMP", FiletypeGroup::Audio, "4MP", None),
    named("AIF", FiletypeGroup::Audio),
    named("AIFF", FiletypeGroup::Audio),
    named("AU", FiletypeGroup::Audio),
    named("M3U", FiletypeGroup::Audio),
    ext(
        "M4a",
        FiletypeGroup::Audio,
        "M4a",
        Some("(?i)audio/(mp4|x-m4a)"),
    ),
    named("M4b", FiletypeGroup::Audio),
    named("M4P", FiletypeGroup::Audio),
    named("MKA", FiletypeGroup::Audio),
    named("MP1", FiletypeGroup::Audio),
    named("MP2", FiletypeGroup::Audio),
    named("MPA", FiletypeGroup::Audio),
    ext("MIDI", FiletypeGroup::Audio, "midi?", None),
    named("OMG", FiletypeGroup::Audio),
    named("OMF", FiletypeGroup::Audio),
    named("SND", FiletypeGroup::Audio),
    named("SPX", FiletypeGroup::Audio),
    named("NSF", FiletypeGroup::Audio),
];

pub const VIDEO_EXTENSIONS: &[FiletypeExtension] = &[
    ext("ThreeGP", FiletypeGroup::Video, "3GP", None),
    named("ASF", FiletypeGroup::Video),
    named("AVI", FiletypeGroup::Video),
    named("DIVX", FiletypeGroup::Video),
    named("XVID", FiletypeGroup::Video),
    named("FLV", FiletypeGroup::Video),
    ext("MP4", FiletypeGroup::Video, "MP4", Some("(?i)video/mp4")),
    named("H264", FiletypeGroup::Video),
    named("H265", FiletypeGroup::Video),
    ext("M2TS", FiletypeGroup::Video, r"m2ts|m2t|mts", None),
    ext("MP2T", FiletypeGroup::Video, r"tsv|tsa|ts", None),
    named("M4U", FiletypeGroup::Video),
    named("M4V", FiletypeGroup::Video),
    named("MOV", FiletypeGroup::Video),
    named("MKV", FiletypeGroup::Video),
    named("MPEG", FiletypeGroup::Video),
    named("MPEG4", FiletypeGroup::Video),
    named("MPG", FiletypeGroup::Video),
    named("OGM", FiletypeGroup::Video),
    named("OGV", FiletypeGroup::Video),
    named("VOB", FiletypeGroup::Video),
    named("WMV", FiletypeGroup::Video),
    named("GP3", FiletypeGroup::Video),
    ext("WEBM", FiletypeGroup::Video, "WEBM", Some("(?i)video/webm")),
    ext("APNG", FiletypeGroup::Video, "APNG", Some("(?i)image/apng")),
];

pub const ARCHIVE_EXTENSIONS: &[FiletypeExtension] = &[
    named("REV", FiletypeGroup::Archive),
    named("RAR", FiletypeGroup::Archive),
    ext(
        "ZIP",
        FiletypeGroup::Archive,
        "ZIP",
        Some("(?i)application/zip"),
    ),
    ext("R_NUM", FiletypeGroup::Archive, r"[r-z]\d{2}", None),
    ext("NUM", FiletypeGroup::Archive, r"\d{1,4}", None),
    ext("MultiZip", FiletypeGroup::Archive, r"z\d{1,4}", None),
    ext("ACE", FiletypeGroup::Archive, r"(ace|c\d{2,4})", None),
    named("TAR", FiletypeGroup::Archive),
    ext(
        "GZ",
        FiletypeGroup::Archive,
        "GZ",
        Some("(?i)application/gzip"),
    ),
    named("AR", FiletypeGroup::Archive),
    named("BZ2", FiletypeGroup::Archive),
    named("ARJ", FiletypeGroup::Archive),
    named("CPIO", FiletypeGroup::Archive),
    ext(
        "SevenZ",
        FiletypeGroup::Archive,
        r"(7z|7zip)",
        Some("(?i)application/x-7z-compressed"),
    ),
    named("S7Z", FiletypeGroup::Archive),
    named("DMG", FiletypeGroup::Archive),
    named("SFX", FiletypeGroup::Archive),
    ext(
        "XZ",
        FiletypeGroup::Archive,
        "XZ",
        Some("(?i)application/x-xz"),
    ),
    named("TXZ", FiletypeGroup::Archive),
    named("TGZ", FiletypeGroup::Archive),
    named("LZH", FiletypeGroup::Archive),
    named("LHA", FiletypeGroup::Archive),
    ext("AA", FiletypeGroup::Archive, "[a-z]{2}", None),
];

pub const IMAGE_EXTENSIONS: &[FiletypeExtension] = &[
    ext(
        "JPG",
        FiletypeGroup::Image,
        r"(jpe|jpe?g|jfif)",
        Some("(?i)image/jpe?g"),
    ),
    ext(
        "JP2",
        FiletypeGroup::Image,
        r"(jp2|j2k|jpf|jpg2|jpx|jpm|mj2|mjp2)",
        None,
    ),
    named("AVIF", FiletypeGroup::Image),
    ext("GIF", FiletypeGroup::Image, "GIF", Some("(?i)image/gif")),
    named("DNG", FiletypeGroup::Image),
    named("GPR", FiletypeGroup::Image),
    named("EPS", FiletypeGroup::Image),
    ext("PNG", FiletypeGroup::Image, "PNG", Some("(?i)image/png")),
    ext(
        "BMP",
        FiletypeGroup::Image,
        "BMP",
        Some("(?i)image/(bmp|x-bmp)"),
    ),
    ext(
        "TIFF",
        FiletypeGroup::Image,
        "tiff?",
        Some("(?i)image/tiff"),
    ),
    named("RAW", FiletypeGroup::Image),
    ext(
        "SVG",
        FiletypeGroup::Image,
        "SVG",
        Some("(?i)image/svg\\+xml"),
    ),
    named("ICO", FiletypeGroup::Image),
    named("CUR", FiletypeGroup::Image),
    ext("WEBP", FiletypeGroup::Image, "WEBP", Some("(?i)image/webp")),
    named("MVIEW", FiletypeGroup::Image),
];

/// `CompiledFiletypeFilter.init()` 的顺序：Video, Audio, Executable, Hash,
/// Document, Image, Subtitle, Archive。
pub fn all_extensions() -> impl Iterator<Item = FiletypeExtension> {
    VIDEO_EXTENSIONS
        .iter()
        .chain(AUDIO_EXTENSIONS.iter())
        .chain(EXECUTABLE_EXTENSIONS.iter())
        .chain(HASH_EXTENSIONS.iter())
        .chain(DOCUMENT_EXTENSIONS.iter())
        .chain(IMAGE_EXTENSIONS.iter())
        .chain(SUBTITLE_EXTENSIONS.iter())
        .chain(ARCHIVE_EXTENSIONS.iter())
        .copied()
}

pub fn group_extensions(group: FiletypeGroup) -> &'static [FiletypeExtension] {
    match group {
        FiletypeGroup::Video => VIDEO_EXTENSIONS,
        FiletypeGroup::Audio => AUDIO_EXTENSIONS,
        FiletypeGroup::Executable => EXECUTABLE_EXTENSIONS,
        FiletypeGroup::Hash => HASH_EXTENSIONS,
        FiletypeGroup::Document => DOCUMENT_EXTENSIONS,
        FiletypeGroup::Image => IMAGE_EXTENSIONS,
        FiletypeGroup::Subtitle => SUBTITLE_EXTENSIONS,
        FiletypeGroup::Archive => ARCHIVE_EXTENSIONS,
    }
}

fn extension_regex(pattern: &str) -> Regex {
    RegexBuilder::new(&format!("^(?:{pattern})$"))
        .case_insensitive(true)
        .dot_matches_new_line(true)
        .build()
        .expect("valid compiled filetype pattern")
}

fn mime_regex(pattern: &str) -> Regex {
    RegexBuilder::new(pattern)
        .case_insensitive(true)
        .dot_matches_new_line(true)
        .build()
        .expect("valid mime pattern")
}

impl FiletypeExtension {
    pub fn pattern_regex(&self) -> Regex {
        extension_regex(self.pattern)
    }

    pub fn matches_mime_type(&self, mime_type: &str) -> bool {
        self.mime_pattern
            .is_some_and(|pattern| mime_regex(pattern).is_match(mime_type))
    }

    pub fn get_extension_from_mime_type(&self, mime_type: &str) -> Option<String> {
        if !self.matches_mime_type(mime_type) {
            return None;
        }
        // SevenZ 覆盖返回 "7z"；ThreeGP/FourMP/ACE 的上游覆盖仅在 matchesMimeType
        // 为真时返回，但它们没有 MIME 正则永远为 false，因此此处只需处理 SevenZ。
        if self.name == "SevenZ" {
            Some("7z".to_string())
        } else {
            Some(self.name.to_ascii_lowercase())
        }
    }

    pub fn is_valid_extension(&self, extension: &str) -> bool {
        if extension_regex(self.pattern).is_match(extension) {
            return true;
        }
        match self.name {
            "OGG" => extension_regex("OGA").is_match(extension),
            "OGA" => extension_regex("OGG").is_match(extension),
            "DOCM" | "DOTX" => extension_regex(r"(doc(m)?|dot(x|m)?)").is_match(extension),
            _ => false,
        }
    }

    pub fn is_same_extension_group(&self, other: &FiletypeExtension) -> bool {
        self.group == other.group
    }

    pub fn list_same_group(&self) -> &'static [FiletypeExtension] {
        group_extensions(self.group)
    }

    /// 对应 `CompiledFiletypeFilter.getExtensionsFilterInterface(fileExtension)`。
    pub fn filter_interface(file_extension: Option<&str>) -> Option<FiletypeExtension> {
        let mut file_extension = file_extension?;
        if let Some(stripped) = file_extension.strip_prefix('.') {
            file_extension = stripped;
        }
        all_extensions().find(|extension| {
            !file_extension.is_empty() && extension.pattern_regex().is_match(file_extension)
        })
    }

    pub fn by_mime_type(mime_type: &str) -> Vec<FiletypeExtension> {
        all_extensions()
            .filter(|extension| extension.matches_mime_type(mime_type))
            .collect()
    }

    /// 对应枚举上的 `getExtensionFromMimeType`；`Plugin.getExtensionFromMimeType` 取首个匹配。
    pub fn extension_from_mime_type(mime_type: &str) -> Option<String> {
        Self::by_mime_type(mime_type)
            .first()
            .and_then(|extension| extension.get_extension_from_mime_type(mime_type))
    }
}

/// 对应 `CompiledFiletypeFilter.compileAllPattern(values())`。
pub fn compile_all_pattern(group: FiletypeGroup) -> Regex {
    let joined = group_extensions(group)
        .iter()
        .map(|extension| extension.pattern)
        .collect::<Vec<_>>()
        .join("|");
    RegexBuilder::new(&format!("({joined})"))
        .case_insensitive(true)
        .dot_matches_new_line(true)
        .build()
        .expect("valid combined filetype pattern")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lookup_order_and_aliases_match_upstream() {
        let jpg = FiletypeExtension::filter_interface(Some(".JPG")).unwrap();
        assert_eq!(jpg.name, "JPG");
        assert_eq!(jpg.group, FiletypeGroup::Image);
        assert!(jpg.is_valid_extension("jpeg"));
        assert!(jpg.is_valid_extension("jfif"));
        assert!(!jpg.is_valid_extension("png"));

        let png = FiletypeExtension::filter_interface(Some("png")).unwrap();
        assert!(jpg.is_same_extension_group(&png));
        assert!(!png
            .is_same_extension_group(&FiletypeExtension::filter_interface(Some("mp4")).unwrap()));

        let ogg = FiletypeExtension::filter_interface(Some("ogg")).unwrap();
        assert!(ogg.is_valid_extension("oga"));
        let oga = FiletypeExtension::filter_interface(Some(".oga")).unwrap();
        assert_eq!(oga.name, "OGA");
        assert!(oga.is_valid_extension("ogg"));

        let docm = FiletypeExtension::filter_interface(Some("docm")).unwrap();
        // DOC 的 `(doc(m)?|...)` 在枚举顺序上先于 DOCM，因此查找会命中 DOC。
        assert_eq!(docm.name, "DOC");
        assert!(docm.is_valid_extension("docm"));
        let docm_row = DOCUMENT_EXTENSIONS
            .iter()
            .find(|row| row.name == "DOCM")
            .unwrap();
        assert!(docm_row.is_valid_extension("doc"));
        let seven = FiletypeExtension::filter_interface(Some("7zip")).unwrap();
        assert_eq!(seven.name, "SevenZ");
        assert_eq!(
            seven.get_extension_from_mime_type("application/x-7z-compressed"),
            Some("7z".to_string())
        );
        assert!(FiletypeExtension::filter_interface(Some("unknown")).is_none());
        assert!(FiletypeExtension::filter_interface(None).is_none());
    }

    #[test]
    fn mime_lookup_and_order_preserved() {
        let jpg_rows = FiletypeExtension::by_mime_type("IMAGE/JPEG; charset=x");
        assert_eq!(jpg_rows.len(), 1);
        assert_eq!(jpg_rows[0].name, "JPG");
        assert_eq!(
            FiletypeExtension::extension_from_mime_type("audio/mpeg"),
            Some("mp3".to_string())
        );
        assert_eq!(
            FiletypeExtension::extension_from_mime_type("application/zip"),
            Some("zip".to_string())
        );
        assert_eq!(
            FiletypeExtension::extension_from_mime_type("image/apng"),
            Some("apng".to_string())
        );
        assert_eq!(
            FiletypeExtension::extension_from_mime_type("application/x-7z-compressed"),
            Some("7z".to_string())
        );
        assert_eq!(FiletypeExtension::extension_from_mime_type("x/y"), None);

        // Video 组排在 Image 前，Audio OGG 先于 OGA，符合枚举声明顺序。
        let all: Vec<_> = all_extensions().map(|e| e.name).collect();
        let mp4 = all.iter().position(|n| *n == "MP4").unwrap();
        let png = all.iter().position(|n| *n == "PNG").unwrap();
        let ogg = all.iter().position(|n| *n == "OGG").unwrap();
        let oga = all.iter().position(|n| *n == "OGA").unwrap();
        assert!(mp4 < png);
        assert!(ogg < oga);
        let compiled = compile_all_pattern(FiletypeGroup::Audio);
        assert!(compiled.is_match("opus"));
        assert!(compiled.is_match("mp3"));
        assert!(!compiled.is_match("mp4"));
    }

    #[test]
    fn numeric_and_multi_zip_patterns() {
        let r = FiletypeExtension::filter_interface(Some("r00")).unwrap();
        assert_eq!(r.name, "R_NUM");
        assert_eq!(r.group, FiletypeGroup::Archive);
        let z = FiletypeExtension::filter_interface(Some("z001")).unwrap();
        assert_eq!(z.name, "MultiZip");
        let c = FiletypeExtension::filter_interface(Some("c001")).unwrap();
        assert_eq!(c.name, "ACE");
        let seven = FiletypeExtension::filter_interface(Some("7z")).unwrap();
        assert_eq!(seven.name, "SevenZ");
        let par2 = FiletypeExtension::filter_interface(Some("vol03+04.par2")).unwrap();
        assert_eq!(par2.name, "PAR2");
    }
}
