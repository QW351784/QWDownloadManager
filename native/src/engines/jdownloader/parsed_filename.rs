//! 逐行移植自 JDownloader 2 `src/jd/plugins/ParsedFilename.java`：
//! 主扩展名与双点分卷扩展名（`.partN.rar` / `.7z.NNN`）拆分。
//! 上游 Copyright (C) 2009 JD-Team support@jdownloader.org（GPL-3.0，按 AGPL-3.0-or-later 兼容移植）。

use regex::RegexBuilder;

use super::filetype::FiletypeExtension;

/// 对应 `jd.plugins.ParsedFilename`。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ParsedFilename {
    original_filename: String,
    filename_without_extension: String,
    filename_without_extension_advanced: String,
    extension: Option<String>,
    extension_advanced: Option<String>,
    ext_compiled: Option<FiletypeExtension>,
}

fn double_dot_part_pattern() -> &'static regex::Regex {
    static PATTERN: std::sync::OnceLock<regex::Regex> = std::sync::OnceLock::new();
    PATTERN.get_or_init(|| {
        RegexBuilder::new(r"(\.part[0-9]+\.rar)$")
            .case_insensitive(true)
            .build()
            .expect("part extension pattern")
    })
}

fn double_dot_7z_pattern() -> &'static regex::Regex {
    static PATTERN: std::sync::OnceLock<regex::Regex> = std::sync::OnceLock::new();
    PATTERN.get_or_init(|| {
        RegexBuilder::new(r"(\.7z\.[0-9]+)$")
            .case_insensitive(true)
            .build()
            .expect("7z extension pattern")
    })
}

impl ParsedFilename {
    /// 对应 `ParsedFilename.parse(String)`。
    pub fn parse(value: &str) -> Self {
        Self::new(value)
    }

    /// 对应 `ParsedFilename(String filename)`。
    pub fn new(filename: &str) -> Self {
        let original_filename = filename.to_string();
        let mut ext_advanced: Option<String> = None;
        let extension;
        let mut ext_compiled = None;
        let filename_without_extension;
        if let Some(extension_position) = filename.rfind('.') {
            // 上游这里使用 filename.contains(".") + lastIndexOf(".")，lastIndexOf 一定 >=0。
            let ext = filename[extension_position..].to_string();
            ext_compiled = FiletypeExtension::filter_interface(Some(&ext));
            extension = Some(ext);
            let without = filename[..extension_position].to_string();
            if without.contains('.') {
                for pattern in [double_dot_part_pattern(), double_dot_7z_pattern()] {
                    if let Some(found) = pattern.find(filename) {
                        ext_advanced = Some(found.as_str().to_string());
                        break;
                    }
                }
            }
            filename_without_extension = without;
        } else {
            extension = None;
            filename_without_extension = filename.to_string();
        }
        let (extension_advanced, filename_without_extension_advanced) =
            if let Some(advanced) = ext_advanced {
                let without = filename
                    .strip_suffix(&advanced)
                    .map(str::to_string)
                    .unwrap_or_else(|| filename_without_extension.clone());
                (Some(advanced), without)
            } else {
                (extension.clone(), filename_without_extension.clone())
            };
        Self {
            original_filename,
            filename_without_extension,
            filename_without_extension_advanced,
            extension,
            extension_advanced,
            ext_compiled,
        }
    }

    pub fn get_filename_without_extension(&self) -> &str {
        &self.filename_without_extension
    }

    pub fn get_filename_without_extension_advanced(&self) -> &str {
        &self.filename_without_extension_advanced
    }

    /// 返回包含前导点的主扩展名（如 `.mp4`）。
    pub fn get_extension(&self) -> Option<&str> {
        self.extension.as_deref()
    }

    /// 返回包含双点分卷前缀的扩展名（如 `.part01.rar`）。
    pub fn get_extension_advanced(&self) -> Option<&str> {
        self.extension_advanced.as_deref()
    }

    pub fn get_ext_compiled(&self) -> Option<FiletypeExtension> {
        self.ext_compiled
    }

    pub fn get_original_filename(&self) -> &str {
        &self.original_filename
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_simple_and_no_extension_names() {
        let parsed = ParsedFilename::parse("movie.mp4");
        assert_eq!(parsed.get_original_filename(), "movie.mp4");
        assert_eq!(parsed.get_filename_without_extension(), "movie");
        assert_eq!(parsed.get_extension(), Some(".mp4"));
        assert_eq!(parsed.get_extension_advanced(), Some(".mp4"));
        assert_eq!(parsed.get_filename_without_extension_advanced(), "movie");
        assert!(parsed.get_ext_compiled().is_some());

        let plain = ParsedFilename::new("README");
        assert_eq!(plain.get_filename_without_extension(), "README");
        assert_eq!(plain.get_extension(), None);
        assert_eq!(plain.get_extension_advanced(), None);
        assert_eq!(plain.get_filename_without_extension_advanced(), "README");
        assert_eq!(plain.get_ext_compiled(), None);
    }

    #[test]
    fn parses_double_dot_multipart_extensions() {
        let rar = ParsedFilename::new("archive.part01.RAR");
        assert_eq!(rar.get_extension(), Some(".RAR"));
        assert_eq!(rar.get_filename_without_extension(), "archive.part01");
        assert_eq!(rar.get_extension_advanced(), Some(".part01.RAR"));
        assert_eq!(rar.get_filename_without_extension_advanced(), "archive");

        let seven_zip = ParsedFilename::new("archive.7z.001");
        assert_eq!(seven_zip.get_extension(), Some(".001"));
        assert_eq!(seven_zip.get_filename_without_extension(), "archive.7z");
        assert_eq!(seven_zip.get_extension_advanced(), Some(".7z.001"));
        assert_eq!(
            seven_zip.get_filename_without_extension_advanced(),
            "archive"
        );

        // 仅命中具体匹配组：普通文件不产生 advanced 双点扩展名。
        let normal = ParsedFilename::new("movie.name.mp4");
        assert_eq!(normal.get_extension(), Some(".mp4"));
        assert_eq!(normal.get_extension_advanced(), Some(".mp4"));
        assert_eq!(
            normal.get_filename_without_extension_advanced(),
            "movie.name"
        );
    }
}
