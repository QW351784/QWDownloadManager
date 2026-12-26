//! 逐行移植自 JDownloader 2 `jd/controlling/linkcollector/LinknameCleaner.java`：
//! 包名推导 `derivePackagenameFromFilename` 及其 rar/zip/isz/FFSJ 分段正则链。
//! 上游 Copyright (C) JD-Team support@jdownloader.org（GPL-3.0，按 AGPL-3.0-or-later 兼容移植）。

use std::sync::OnceLock;

use once_cell::sync::Lazy;

use regex::{Regex, RegexBuilder};

use super::direct_http::ENDINGS;
use super::filetype::{FiletypeExtension, FiletypeGroup};

fn ci(pattern: &str) -> Regex {
    RegexBuilder::new(pattern)
        .case_insensitive(true)
        .build()
        .expect("linkname cleaner regex")
}

/// 对应上游 `LinknameCleaner.pat0..pat19` 与分组数组。
pub struct LinknamePatterns {
    pub pat0: Regex,
    pub pat1: Regex,
    pub pat3: Regex,
    pub pat4: Regex,
    pub pat5: Regex,
    pub par2: Regex,
    pub par: Regex,
    pub rar_pats: Vec<Regex>,
    pub pat6: Regex,
    pub pat7: Regex,
    pub pat8: Regex,
    pub pat9: Regex,
    pub zip_pats: Vec<Regex>,
    pub pat10: Regex,
    pub pat11: Regex,
    pub ffsj_pats: Vec<Regex>,
    pub pat13: Regex,
    pub pat17: Regex,
    pub pat18: Regex,
    pub pat19: Regex,
    pub isz_pats: Vec<Regex>,
}

fn patterns() -> &'static LinknamePatterns {
    static PATTERNS: OnceLock<LinknamePatterns> = OnceLock::new();
    PATTERNS.get_or_init(|| {
        let pat0 = ci(r"(.*)(\.|_|-)pa?r?t?\.?[0-9]+.(rar|rev|exe)($|\.html?)");
        let pat1 = ci(r"(.*)(\.|_|-)part\.?[0]*[1].(rar|rev|exe)($|\.html?)");
        let pat3 = ci(r"(.*)\.(?:rar|rev)($|\.html?)");
        let pat4 = ci(r"(.*)\.r\d+($|\.html?)");
        let pat5 = ci(r"(.*)(\.|_|-)\d+($|\.html?)");
        let par2 = ci(r"(.*?)(\.vol\d+\.par2$|\.vol\d+(?:\+|-)\d+\.par2$|\.par2$)");
        let par = ci(r"(.*?)(\.p\d+$|\.par$)");
        let rar_pats = vec![
            pat0.clone(),
            pat1.clone(),
            pat3.clone(),
            pat4.clone(),
            pat5.clone(),
            par2.clone(),
            par.clone(),
        ];
        let pat6 = ci(r"(.*)\.zip($|\.html?)");
        let pat7 = ci(r"(.*)\.z\d+($|\.html?)");
        // `(?is)` 由 dot_matches_new_line=true + case_insensitive=true 表达。
        let pat8 = RegexBuilder::new(r".*\.7z\.[\d]+($|\.html?)")
            .case_insensitive(true)
            .dot_matches_new_line(true)
            .build()
            .expect("pat8");
        let pat9 = ci(r"(.*)\.a.($|\.html?)");
        let zip_pats = vec![pat6.clone(), pat7.clone(), pat8.clone(), pat9.clone()];
        let pat10 = RegexBuilder::new(r"(.*)\._((_[a-z]{1})|([a-z]{2}))(\.|$)")
            .case_insensitive(true)
            .build()
            .expect("pat10");
        // 上游 JAVA 的 ENDINGS 里 `sh(?!tml)` 与 `\d{1,4}(?=\?|$|#|...|\;)` 在本组合
        // 里紧跟 `$`，去掉零宽断言后语义等价（regex crate 不支持 look-around）。
        let lookaround = Regex::new(r"\(\?[=!][^)]*\)").expect("lookaround regex");
        let endings_anchored = lookaround.replace_all(ENDINGS, "").into_owned();
        let pat11 = ci(&format!(r"(.+)({endings_anchored}$)"));
        let ffsj_pats = vec![pat10.clone(), pat11.clone()];
        let pat13 = ci(r"(part\d+)");
        let pat17 = Regex::new(r"(.+)\.\d+\.xtm($|\.html?)").expect("pat17");
        let pat18 = ci(r"(.*)\.isz($|\.html?)");
        let pat19 = ci(r"(.*)\.i\d{2}$");
        let isz_pats = vec![pat18.clone(), pat19.clone()];
        LinknamePatterns {
            pat0,
            pat1,
            pat3,
            pat4,
            pat5,
            par2,
            par,
            rar_pats,
            pat6,
            pat7,
            pat8,
            pat9,
            zip_pats,
            pat10,
            pat11,
            ffsj_pats,
            pat13,
            pat17,
            pat18,
            pat19,
            isz_pats,
        }
    })
}

fn java_len(value: &str) -> usize {
    value.encode_utf16().count()
}

/// 对应 `new Regex(name, pattern).getMatch(0)`：返回第一个捕获组。
fn get_name_match(name: &str, pattern: &Regex) -> String {
    pattern
        .captures(name)
        .and_then(|captures| captures.get(1))
        .map(|m| m.as_str().to_string())
        .unwrap_or_else(|| name.to_string())
}

/// 对应 `LinknameCleaner.cutNameMatch`。
fn cut_name_match(name: &str, pattern: &Regex) -> String {
    let Some(matched) = pattern
        .captures(name)
        .and_then(|captures| captures.get(1).or_else(|| captures.get(0)))
        .map(|m| m.as_str().to_string())
    else {
        return name.to_string();
    };
    let mut out = String::new();
    if let Some(first) = name.find(&matched) {
        out.push_str(&name[..first]);
        let last = first + matched.len();
        if last <= name.len() {
            out.push_str(&name[last..]);
        }
    } else {
        out.push_str(name);
    }
    // 上游连续执行两次 `replaceAll("\\.{2,}", ".")`。
    let dots = Regex::new(r"\.{2,}").expect("dots regex");
    let once = dots.replace_all(&out, ".").into_owned();
    dots.replace_all(&once, ".").into_owned()
}

fn ext_charset_allowed(ext: &str) -> bool {
    // 上游 `ext.matches("^[0-9a-zA-z]+$")`（Java 的 A-z 含 [\]^_`，regex crate 同样支持）。
    let charset = Regex::new(r"^[0-9a-zA-z]+$").expect("ext charset regex");
    charset.is_match(ext)
}

/// 对应 `LinknameCleaner.derivePackagenameFromFilename(String name)`。
pub fn derive_packagename_from_filename(name: &str) -> String {
    let pats = patterns();
    let mut extension_still_exists = true;
    let mut name = name.to_string();
    {
        // 去掉已知 rar 分段扩展名。
        let before = name.clone();
        for pat in &pats.rar_pats {
            name = get_name_match(&name, pat);
            if name != before {
                extension_still_exists = false;
                break;
            }
        }
        if extension_still_exists {
            // 去掉 7zip/zip 并合并扩展名。
            let mut before = name.clone();
            for pat in &pats.zip_pats {
                name = get_name_match(&name, pat);
                if name != before {
                    extension_still_exists = false;
                    break;
                }
                before = name.clone();
            }
        }
        if extension_still_exists {
            // 去掉 isz 扩展名。
            let mut before = name.clone();
            for pat in &pats.isz_pats {
                name = get_name_match(&name, pat);
                if name != before {
                    extension_still_exists = false;
                    break;
                }
                before = name.clone();
            }
        }
        if extension_still_exists {
            let before = name.clone();
            // xtremsplit
            name = get_name_match(&name, &pats.pat17);
            if name != before {
                extension_still_exists = false;
            }
        }
        if extension_still_exists {
            // FFSJ 分卷。
            let mut before = name.clone();
            for pat in &pats.ffsj_pats {
                name = get_name_match(&name, pat);
                if !name.eq_ignore_ascii_case(&before) {
                    extension_still_exists = false;
                    break;
                }
                before = name.clone();
            }
        }
    }
    let tmpname = cut_name_match(&name, &pats.pat13);
    if java_len(&tmpname) > 3 {
        name = tmpname;
    }
    // 去掉其它文件扩展名（上游此处固定 EXTENSION_SETTINGS.REMOVE_ALL）。
    loop {
        let Some(last_point) = name.rfind('.') else {
            break;
        };
        if last_point == 0 {
            break;
        }
        let ext = &name[last_point + 1..];
        let ext_length = ext.chars().count();
        let known_ext = FiletypeExtension::filter_interface(Some(ext));
        let is_archive_num = known_ext
            .is_some_and(|known| known.group == FiletypeGroup::Archive && known.name == "NUM");
        if known_ext.is_some() && !is_archive_num {
            name.truncate(last_point);
        } else if ext_length <= 4 && ext_charset_allowed(ext) {
            if extension_still_exists {
                name.truncate(last_point);
            } else {
                break;
            }
        } else {
            break;
        }
    }
    // 去掉结尾的 `,`、`_`、`-`。
    let mut remove_index: Option<usize> = None;
    for (idx, ch) in name.char_indices().rev() {
        if matches!(ch, ',' | '_' | '-') {
            remove_index = Some(idx);
        } else {
            break;
        }
    }
    if let Some(idx) = remove_index {
        if idx > 0 {
            name.truncate(idx);
        }
    }
    name
}

static INVALID_PATH_CHARS: Lazy<Regex> =
    Lazy::new(|| Regex::new(r#"([\\<>|\r\n\t":*?/\x00-\x1f])+"#).expect("invalid path chars"));
static LEADING_DOTS: Lazy<Regex> = Lazy::new(|| Regex::new(r"^\.+").expect("leading dots"));
static TRAILING_DOTS: Lazy<Regex> = Lazy::new(|| Regex::new(r"\.+$").expect("trailing dots"));
static FORBIDDEN_WINDOWS_FILENAME: Lazy<Regex> = Lazy::new(|| {
    Regex::new(r"^(CON|PRN|AUX|NUL|COM\d+|LPT\d+|CLOCK)\s*?(\.|$)")
        .expect("forbidden windows filename")
});

/// 对应 Java `String.trim()`：仅去掉两端 <= U+0020 的字符。
fn java_trim(value: &str) -> &str {
    value.trim_matches(|ch: char| ch <= ' ')
}

/// 对应 `GeneralSettings.getFilenameReplaceMap()` 的默认值（`@DefaultJsonObject`）。
/// 上游用正则替换表，默认条目全部为单字符，逐一替换结果与 HashMap 遍历顺序无关。
fn replace_filename_characters(input: &str) -> String {
    input
        .replace(':', ";")
        .replace('|', "\u{00A6}")
        .replace('<', "[")
        .replace('>', "]")
        .replace('/', "\u{2044}")
        .replace('\\', "\u{2216}")
        .replace('*', "#")
        .replace('?', "\u{00BF}")
        .replace('"', "'")
}

/// 对应 `CrossSystem.alleviatePathParts(String pathPart, boolean removeLeadingHidingDot)`。
pub fn alleviate_path_parts(path_part: &str, remove_leading_hiding_dot: bool) -> String {
    if path_part.is_empty() {
        return path_part.to_string();
    }
    let mut value = java_trim(path_part).to_string();
    value = INVALID_PATH_CHARS.replace_all(&value, "_").into_owned();
    if cfg!(windows) && FORBIDDEN_WINDOWS_FILENAME.is_match(&value) {
        value.insert(0, '_');
    }
    if remove_leading_hiding_dot {
        value = LEADING_DOTS.replace(&value, "").into_owned();
    } else {
        value = LEADING_DOTS.replace(&value, ".").into_owned();
    }
    value = TRAILING_DOTS.replace(&value, "").into_owned();
    value = java_trim(&value).to_string();
    if value.is_empty() {
        "_".to_string()
    } else {
        value
    }
}

/// 对应 `LinknameCleaner.cleanFilename(String)`。
pub fn clean_filename(file_name: &str) -> String {
    let ret = replace_filename_characters(file_name);
    alleviate_path_parts(&ret, false)
}

/// 对应 `LinknameCleaner.cleanPackagename(String, boolean)`：`clean_up_packagenames`
/// 对应 `CFG_GENERAL.CLEAN_UP_PACKAGENAMES`（默认 false）。
pub fn clean_packagename(package_name: &str, clean_up_packagenames: bool) -> String {
    let mut ret = replace_filename_characters(package_name);
    if clean_up_packagenames {
        let mut sb = String::with_capacity(ret.len());
        let mut last_char = 'a';
        for ch in ret.chars() {
            if ch == '_' || ch == '.' {
                if last_char != ' ' {
                    sb.push(' ');
                }
                last_char = ' ';
            } else {
                last_char = ch;
                sb.push(ch);
            }
        }
        ret = sb;
    }
    alleviate_path_parts(&ret, false)
}

/// 对应 `LinknameCleaner.shortenFilename(ParsedFilename, int)`：
/// 保留高级扩展名，按 Java `String.length()`（UTF-16 code unit）截断并 trim；
/// 默认 `FilenameTooLongRegexReplaceMap` 为空映射，故替换步骤保持原串不变。
pub fn shorten_filename(
    pfilename: &super::parsed_filename::ParsedFilename,
    max_length: i32,
) -> Result<Option<String>, &'static str> {
    if max_length <= 0 {
        return Err("maxLength must be > 0");
    }
    let max_length = max_length as usize;
    let ext = pfilename.get_extension_advanced();
    let ext_java_len = ext.map(java_len).unwrap_or(0);
    if ext.is_some() && ext_java_len > max_length {
        return Ok(None);
    }
    let max_length_without_ext = max_length - ext_java_len;
    let mut filename_without_extension = pfilename
        .get_filename_without_extension_advanced()
        .to_string();
    filename_without_extension = java_trim(&filename_without_extension).to_string();
    if java_len(&filename_without_extension) > max_length_without_ext {
        filename_without_extension =
            take_java_prefix(&filename_without_extension, max_length_without_ext);
        filename_without_extension = java_trim(&filename_without_extension).to_string();
    }
    if let Some(ext) = ext {
        filename_without_extension.push_str(ext);
    }
    Ok(Some(filename_without_extension))
}

/// 取前 `max_units` 个 UTF-16 code unit（对应 Java `substring(0, maxLength)`）。
fn take_java_prefix(value: &str, max_units: usize) -> String {
    let mut units = 0usize;
    let mut end = 0usize;
    for (idx, ch) in value.char_indices() {
        let width = ch.len_utf16();
        if units + width > max_units {
            break;
        }
        units += width;
        end = idx + ch.len_utf8();
    }
    value[..end].to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn derive_packagename_strips_single_and_multipart_rars() {
        assert_eq!(derive_packagename_from_filename("movie.rar"), "movie");
        assert_eq!(derive_packagename_from_filename("movie.part1.rar"), "movie");
        assert_eq!(
            derive_packagename_from_filename("movie.part01.rar"),
            "movie"
        );
        assert_eq!(derive_packagename_from_filename("movie.r00"), "movie");
        assert_eq!(derive_packagename_from_filename("movie.rev"), "movie");
        assert_eq!(derive_packagename_from_filename("movie.rar.html"), "movie");
    }

    #[test]
    fn derive_packagename_strips_zip_7z_split_and_par_volumes() {
        assert_eq!(derive_packagename_from_filename("archive.zip"), "archive");
        assert_eq!(derive_packagename_from_filename("archive.z01"), "archive");
        assert_eq!(
            derive_packagename_from_filename("archive.7z.001"),
            "archive"
        );
        assert_eq!(derive_packagename_from_filename("set.vol12.par2"), "set");
        assert_eq!(derive_packagename_from_filename("set.par2"), "set");
        assert_eq!(derive_packagename_from_filename("set.p01"), "set");
        assert_eq!(derive_packagename_from_filename("pack.001"), "pack");
    }

    #[test]
    fn derive_packagename_removes_part_marker_and_trailing_separators() {
        assert_eq!(
            derive_packagename_from_filename("series.part12.rar"),
            "series"
        );
        assert_eq!(derive_packagename_from_filename("name_part7_-.txt"), "name");
        // part1 去标记后仅剩 1 个字符，<=3 不替换（上游 tmpname.length()>3 判定）。
        assert_eq!(derive_packagename_from_filename("xpart1"), "xpart1");
    }

    #[test]
    fn derive_packagename_removes_known_extensions_after_split_detection() {
        assert_eq!(derive_packagename_from_filename("report.pdf"), "report");
        assert_eq!(
            derive_packagename_from_filename("archive.zip.txt"),
            "archive"
        );
        // 非已知且超过 4 字符的尾扩展名不切，包名保持原样。
        assert_eq!(
            derive_packagename_from_filename("archive.zip.unknown"),
            "archive.zip.unknown"
        );
        assert_eq!(
            derive_packagename_from_filename("archive.zip.abcd"),
            "archive"
        );
        // 未识别到分卷时，<=4 字符的纯字母数字尾扩展名会连续剥离。
        assert_eq!(derive_packagename_from_filename("plain.name.abc"), "plain");
        assert_eq!(
            derive_packagename_from_filename("plain.longext"),
            "plain.longext"
        );
    }

    #[test]
    fn cut_name_match_removes_first_part_and_collapses_double_dots() {
        let pats = patterns();
        assert_eq!(cut_name_match("a..part3..b", &pats.pat13), "a.b");
        let no_dots = Regex::new(r"\.{2,}").unwrap();
        let out = no_dots.replace_all("a....b", ".").into_owned();
        assert_eq!(no_dots.replace_all(&out, ".").into_owned(), "a.b");
    }

    #[test]
    fn clean_filename_replaces_invalid_characters_and_trims_path_parts() {
        assert_eq!(
            clean_filename("a:b|c<d>e/f\\g*h?i\"j"),
            "a;b\u{00A6}c[d]e\u{2044}f\u{2216}g#h\u{00BF}i'j"
        );
        assert_eq!(clean_filename("  .hidden.mp4.  "), ".hidden.mp4");
        assert_eq!(clean_filename("   "), "_");
        assert_eq!(clean_filename("..."), "_");
        assert_eq!(clean_filename("name\twith\ncontrol\r"), "name_with_control");
    }

    #[test]
    fn clean_packagename_optional_space_cleanup_matches_general_setting() {
        assert_eq!(clean_packagename("a.b_c", false), "a.b_c");
        assert_eq!(clean_packagename("a.b_c", true), "a b c");
        assert_eq!(clean_packagename("a..__b", true), "a b");
        assert_eq!(clean_packagename("x:y", true), "x;y");
    }

    #[test]
    fn shorten_filename_keeps_extension_and_trims_cut_result() {
        use super::super::parsed_filename::ParsedFilename;
        assert!(shorten_filename(&ParsedFilename::new("a.mp4"), 0).is_err());
        assert_eq!(
            shorten_filename(&ParsedFilename::new("abcdefghij.mp4"), 10),
            Ok(Some("abcdef.mp4".to_string()))
        );
        assert_eq!(
            shorten_filename(&ParsedFilename::new("abc def gh.mp4"), 8),
            Ok(Some("abc.mp4".to_string()))
        );
        // 扩展名本身超过上限返回 None。
        assert_eq!(
            shorten_filename(&ParsedFilename::new("a.longextension"), 5),
            Ok(None)
        );
        // 双点分卷扩展名整体保留。
        assert_eq!(
            shorten_filename(&ParsedFilename::new("movie.part01.rar"), 12),
            Ok(Some("m.part01.rar".to_string()))
        );
        assert_eq!(
            shorten_filename(&ParsedFilename::new("movie.part01.rar"), 8),
            Ok(None)
        );
        // 截断后恰好落在一个完整单词上。
        assert_eq!(
            shorten_filename(&ParsedFilename::new("hello world.txt"), 9),
            Ok(Some("hello.txt".to_string()))
        );
        // 无扩展名直接截断。
        assert_eq!(
            shorten_filename(&ParsedFilename::new("abcdef"), 3),
            Ok(Some("abc".to_string()))
        );
    }
}
