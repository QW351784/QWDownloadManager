//! 逐行移植自 Persepolis `persepolis/scripts/useful_tools.py` 的下载相关工具。
//!
//! 上游版权：Copyright © 2017-2025 Persepolis contributors / AliReza AmirSamimi
//! 许可证：GPL-3.0（保留原版权声明；修改后的版本按 AGPL-3.0-or-later 发布）。

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

/// 格式化文件大小，对应 `humanReadableSize(size, input_type='file_size')`。
/// Python `round(x, n)` 使用银行家舍入；Rust 用 `round_f64` 按半数取偶近似。
pub fn human_readable_size(size: f64, input_type: &str) -> (String, String) {
    let labels = ["KiB", "MiB", "GiB", "TiB"];
    if size < 1024.0 {
        return (format_python_int(size), "B".to_string());
    }
    let mut value = size;
    let mut i: isize = -1;
    while value >= 1024.0 {
        i += 1;
        value /= 1024.0;
    }
    let label = labels.get(i as usize).copied().unwrap_or("TiB").to_string();
    if i > 1 {
        (format_python_round(value, 2), label)
    } else if i == 1 && input_type == "speed" {
        (format_python_round(value, 1), label)
    } else {
        (format_python_round(value, 0), label)
    }
}

fn py_round(value: f64, digits: i32) -> f64 {
    // Python round 为 round-half-to-even。
    let factor = 10f64.powi(digits);
    let scaled = value * factor;
    let floor = scaled.floor();
    let diff = scaled - floor;
    let rounded = if (diff - 0.5).abs() < 1e-12 {
        if (floor as i64) % 2 == 0 {
            floor
        } else {
            floor + 1.0
        }
    } else {
        scaled.round()
    };
    rounded / factor
}

fn format_python_round(value: f64, digits: i32) -> String {
    let rounded = py_round(value, digits);
    if digits <= 0 {
        format!("{}", rounded.round() as i64)
    } else {
        let s = format!("{rounded:.digits$}", digits = digits as usize);
        s.trim_end_matches('0').trim_end_matches('.').to_string()
    }
}

fn format_python_int(value: f64) -> String {
    if value.fract() == 0.0 {
        format!("{}", value as i64)
    } else {
        format!("{value}")
    }
}

/// 对应 `convertTime(time)`：秒 → `Ns` / `Nm` / `Nh Mm`。
pub fn convert_time(seconds: f64) -> String {
    let minutes = (seconds / 60.0).floor() as i64;
    if minutes == 0 {
        format!("{}s", seconds.floor() as i64)
    } else if minutes < 60 {
        format!("{minutes}m")
    } else {
        let hours = minutes / 60;
        let remain = minutes - hours * 60;
        format!("{hours}h {remain}m")
    }
}

/// 对应 `headerToDict`：逐行按首个冒号切分，跳过 GET/POST 请求行。
pub fn header_to_dict(headers: &str) -> BTreeMap<String, String> {
    let mut map = BTreeMap::new();
    for line in headers.split('\n') {
        if line.starts_with("GET") || line.starts_with("POST") {
            continue;
        }
        if let Some(pos) = line.find(':') {
            if pos == 0 {
                continue;
            }
            map.insert(
                line[..pos].trim().to_string(),
                line[pos + 1..].trim().to_string(),
            );
        }
    }
    map
}

/// 对应 `readCookieJar` 的 Netscape cookies.txt 解析，并返回请求用 Cookie 头。
pub fn read_cookie_jar(path: &Path) -> Option<String> {
    if !path.is_file() {
        return None;
    }
    let content = std::fs::read_to_string(path).ok()?;
    let mut pairs = Vec::new();
    for line in content.lines() {
        let words: Vec<&str> = line.split_whitespace().collect();
        if words.len() == 7 && words[0] != "#" {
            pairs.push(format!("{}={}", words[5], words[6]));
        }
    }
    if pairs.is_empty() {
        None
    } else {
        Some(pairs.join("; "))
    }
}

/// 对应 `getFileNameFromLink`：百分号解码后取 URL path 的最后一段。
pub fn get_file_name_from_link(link: &str) -> String {
    let decoded = percent_decode(link);
    let after_scheme = decoded
        .split_once("://")
        .map(|(_, rest)| rest)
        .unwrap_or(decoded.as_str());
    let path = after_scheme.split_once('/').map(|(_, p)| p).unwrap_or("");
    let path = path.split(['?', '#']).next().unwrap_or(path);
    path.rsplit('/').next().unwrap_or("").to_string()
}

fn percent_decode(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            if let (Some(hi), Some(lo)) = (hex_val(bytes[i + 1]), hex_val(bytes[i + 2])) {
                out.push(hi * 16 + lo);
                i += 3;
                continue;
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn hex_val(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

/// 对应 `returnNewFileName`：若目标文件已存在，按上游 `_i` / 末位数字递增规则返回新文件名。
pub fn return_new_file_name(folder_path: &Path, file_name: &str) -> String {
    let mut name = file_name.to_string();
    let mut i = 1;
    let mut path = folder_path.join(&name);
    while path.is_file() {
        let (stem, ext) = split_ext(&name);
        let stem_chars: Vec<char> = stem.chars().collect();
        if stem_chars.len() >= 2 && stem_chars[stem_chars.len() - 2] == '_' {
            let last = stem_chars[stem_chars.len() - 1];
            if let Some(digit) = last.to_digit(10) {
                let prefix: String = stem_chars[..stem_chars.len() - 1].iter().collect();
                name = format!("{}{}{}", prefix, digit + 1, ext);
            } else {
                name = format!("{}_{}{}", stem, i, ext);
                i += 1;
            }
        } else {
            name = format!("{}_{}{}", stem, i, ext);
            i += 1;
        }
        path = folder_path.join(&name);
    }
    name
}

fn split_ext(name: &str) -> (&str, &str) {
    // 对应 Python os.path.splitext：以最后一个 '.' 分隔，但不把前导点当扩展名分隔。
    let bytes = name.as_bytes();
    let mut last_dot = None;
    for (i, &b) in bytes.iter().enumerate() {
        if b == b'.' && i > 0 {
            last_dot = Some(i);
        }
    }
    match last_dot {
        Some(i) if i > 0 => (&name[..i], &name[i..]),
        _ => (name, ""),
    }
}

/// 对应 `findDownloadPath`：按扩展名分类到 Audios/Videos/Documents/Compressed/Others。
pub fn find_download_path(file_name: &str, download_path: &Path, subfolder: bool) -> PathBuf {
    if !subfolder {
        return download_path.to_path_buf();
    }
    let mut extension = file_name.split('.').last().unwrap_or("").to_lowercase();
    if let Some((before, _)) = extension.split_once('?') {
        extension = before.to_string();
    }
    const AUDIO: &[&str] = &[
        "act", "aiff", "aac", "amr", "ape", "au", "awb", "dct", "dss", "dvf", "flac", "gsm",
        "iklax", "ivs", "m4a", "m4p", "mmf", "mp3", "mpc", "msv", "ogg", "oga", "opus", "ra",
        "raw", "sln", "tta", "vox", "wav", "wma", "wv",
    ];
    const VIDEO: &[&str] = &[
        "3g2", "3gp", "asf", "avi", "drc", "flv", "m4v", "mkv", "mng", "mov", "qt", "mp4", "m4p",
        "mpg", "mp2", "mpeg", "mpe", "mpv", "m2v", "mxf", "nsv", "ogv", "rmvb", "roq", "svi",
        "vob", "webm", "wmv", "yuv", "rm",
    ];
    // 注意：上游 document 列表里 `'pub' 'mobi'` 因缺少逗号被 Python 拼接成 `pubmobi`，
    // 这里逐字保留该 quirk。
    const DOCUMENT: &[&str] = &[
        "doc", "docx", "html", "htm", "fb2", "odt", "sxw", "pdf", "ps", "rtf", "tex", "txt",
        "epub", "pubmobi", "azw", "azw3", "azw4", "kf8", "chm", "cbt", "cbr", "cbz", "cb7", "cba",
        "ibooks", "djvu", "md",
    ];
    const COMPRESSED: &[&str] = &[
        "a", "ar", "cpio", "shar", "LBR", "iso", "lbr", "mar", "tar", "bz2", "F", "gz", "lz",
        "lzma", "lzo", "rz", "sfark", "sz", "xz", "Z", "z", "infl", "7z", "s7z", "ace", "afa",
        "alz", "apk", "arc", "arj", "b1", "ba", "bh", "cab", "cfs", "cpt", "dar", "dd", "dgc",
        "dmg", "ear", "gca", "ha", "hki", "ice", "jar", "kgb", "lzh", "lha", "lzx", "pac",
        "partimg", "paq6", "paq7", "paq8", "pea", "pim", "pit", "qda", "rar", "rk", "sda", "sea",
        "sen", "sfx", "sit", "sitx", "sqx", "tar.gz", "tgz", "tar.Z", "tar.bz2", "tbz2",
        "tar.lzma", "tlz", "uc", "uc0", "uc2", "ucn", "ur2", "ue2", "uca", "uha", "war", "wim",
        "xar", "xp3", "yz1", "zip", "zipx", "zoo", "zpaq", "zz", "ecc", "par", "par2",
    ];
    let folder = if AUDIO.contains(&extension.as_str()) {
        "Audios"
    } else if VIDEO.contains(&extension.as_str()) || file_name == "videoplayback" {
        "Videos"
    } else if DOCUMENT.contains(&extension.as_str()) {
        "Documents"
    } else if COMPRESSED
        .iter()
        .any(|e| e.eq_ignore_ascii_case(&extension))
    {
        "Compressed"
    } else {
        "Others"
    };
    download_path.join(folder)
}

/// 对应 `sigmaTime("HH:MM")`。
pub fn sigma_time(value: &str) -> Option<i64> {
    let (h, m) = value.trim().split_once(':')?;
    Some(h.trim().parse::<i64>().ok()? * 60 + m.trim().parse::<i64>().ok()?)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn human_readable_size_matches_upstream_units() {
        assert_eq!(
            human_readable_size(512.0, "file_size"),
            ("512".into(), "B".into())
        );
        assert_eq!(
            human_readable_size(1024.0, "file_size"),
            ("1".into(), "KiB".into())
        );
        assert_eq!(
            human_readable_size(1024.0 * 1024.0, "file_size"),
            ("1".into(), "MiB".into())
        );
        assert_eq!(
            human_readable_size(1536.0 * 1024.0, "speed"),
            ("1.5".into(), "MiB".into())
        );
    }

    #[test]
    fn convert_time_matches_upstream() {
        assert_eq!(convert_time(5.7), "5s");
        assert_eq!(convert_time(125.0), "2m");
        assert_eq!(convert_time(3720.0), "1h 2m");
    }

    #[test]
    fn filename_from_link_and_new_name() {
        assert_eq!(
            get_file_name_from_link("https://example.com/a/my%20file.zip?x=1"),
            "my file.zip"
        );
        let dir = std::env::temp_dir().join(format!("persepolis-utils-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("file.zip"), b"x").unwrap();
        assert_eq!(return_new_file_name(&dir, "file.zip"), "file_1.zip");
        std::fs::write(dir.join("file_1.zip"), b"x").unwrap();
        assert_eq!(return_new_file_name(&dir, "file.zip"), "file_2.zip");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn download_path_categories_and_header_parser() {
        let base = Path::new("/tmp/dl");
        assert_eq!(
            find_download_path("song.MP3", base, true),
            base.join("Audios")
        );
        assert_eq!(
            find_download_path("movie.mkv", base, true),
            base.join("Videos")
        );
        assert_eq!(
            find_download_path("book.pdf", base, true),
            base.join("Documents")
        );
        assert_eq!(
            find_download_path("archive.7z", base, true),
            base.join("Compressed")
        );
        assert_eq!(find_download_path("x.bin", base, true), base.join("Others"));
        let parsed = header_to_dict("GET / HTTP/1.1\nX-Test: abc:def\n\nCookie: a=1");
        assert_eq!(parsed.get("X-Test").map(String::as_str), Some("abc:def"));
        assert_eq!(parsed.get("Cookie").map(String::as_str), Some("a=1"));
    }
}
