//! 逐行移植自 Ghost Downloader 3 `app/platform/filesystem.py` 的文件名相关函数。

use std::fs;
use std::path::{Path, PathBuf};

const WINDOWS_RESERVED: &[&str] = &[
    "CON", "PRN", "AUX", "NUL", "COM1", "COM2", "COM3", "COM4", "COM5", "COM6", "COM7", "COM8",
    "COM9", "LPT1", "LPT2", "LPT3", "LPT4", "LPT5", "LPT6", "LPT7", "LPT8", "LPT9",
];

/// 替换 Windows 非法文件名字符，并处理保留名、结尾点和空格。
pub fn to_safe_filename(name: &str, fallback: &str, max_length: usize) -> String {
    let mut candidate: String = name
        .chars()
        .map(|c| {
            if c.is_control() || matches!(c, '<' | '>' | ':' | '"' | '/' | '\\' | '|' | '?' | '*') {
                '_'
            } else {
                c
            }
        })
        .collect();
    candidate = candidate.trim().trim_end_matches(['.', ' ']).to_string();

    if candidate.is_empty() || candidate == "." || candidate == ".." {
        return fallback.to_string();
    }

    let root = candidate.split('.').next().unwrap_or("").to_uppercase();
    if WINDOWS_RESERVED.contains(&root.as_str()) {
        candidate = format!("_{candidate}");
    }

    if max_length > 0 && candidate.len() * 4 > max_length {
        let encoded = candidate.as_bytes();
        if encoded.len() > max_length {
            let (_, ext) = split_stem_ext(&candidate);
            let mut kept = String::new();
            if !ext.is_empty() {
                let ext_bytes = ext.len();
                if ext_bytes < max_length {
                    kept = truncate_utf8_bytes(&candidate, max_length - ext_bytes)
                        .trim_end_matches(['.', ' '])
                        .to_string();
                }
            }
            candidate = if !kept.is_empty() {
                format!("{kept}{ext}")
            } else {
                truncate_utf8_bytes(&candidate, max_length)
                    .trim_end_matches(['.', ' '])
                    .to_string()
            };
        }
    }
    if candidate.is_empty() {
        fallback.to_string()
    } else {
        candidate
    }
}

/// 与 Python `encoded[:n].decode("utf-8", "ignore")` 一致：按字节上限截断，
/// 丢弃末尾不完整的 UTF-8 序列，保证不切坏多字节字符。
fn truncate_utf8_bytes(value: &str, max_bytes: usize) -> &str {
    if value.len() <= max_bytes {
        return value;
    }
    let mut cut = max_bytes;
    while cut > 0 && !value.is_char_boundary(cut) {
        cut -= 1;
    }
    &value[..cut]
}

/// 与 Ghost 一样识别 `.001.gz`、`.tar.gz` 这类复合后缀。
pub fn split_stem_ext(name: &str) -> (String, String) {
    let Some(dot) = name.rfind('.') else {
        return (name.to_string(), String::new());
    };
    if dot == 0 {
        return (name.to_string(), String::new());
    }
    const COMPOUND_EXT_TAILS: &[&str] = &["bz", "bz2", "gz", "lzma", "lzo", "xz", "z", "zst"];
    let tail = name[dot + 1..].to_ascii_lowercase();
    if COMPOUND_EXT_TAILS.contains(&tail.as_str()) {
        if let Some(prev) = name[..dot].rfind('.') {
            if prev > 0 && (1..=4).contains(&(dot - prev - 1)) {
                let mid = &name[prev + 1..dot];
                if mid.is_ascii() && mid.chars().all(|c| c.is_ascii_alphanumeric()) {
                    return (name[..prev].to_string(), name[prev..].to_string());
                }
            }
        }
    }
    (name[..dot].to_string(), name[dot..].to_string())
}

/// 删除文件或目录；目录递归删除，忽略不存在和权限错误。
pub fn delete_path(path: &Path) {
    if path.is_dir() && !path.is_symlink() {
        let _ = fs::remove_dir_all(path);
    } else {
        let _ = fs::remove_file(path);
    }
}

/// 删除空目录或 0 字节占位文件。
pub fn delete_placeholder(path: &Path) {
    if path.is_dir() {
        let empty = fs::read_dir(path)
            .map(|mut it| it.next().is_none())
            .unwrap_or(false);
        if empty {
            let _ = fs::remove_dir(path);
        }
    } else if path.is_file() {
        if fs::metadata(path).map(|m| m.len() == 0).unwrap_or(false) {
            let _ = fs::remove_file(path);
        }
    }
}

pub fn output_path(folder: &Path, name: &str) -> PathBuf {
    folder.join(name)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sanitizes_windows_invalid_chars_and_reserved_names() {
        assert_eq!(to_safe_filename("a:b/c?.txt", "file", 200), "a_b_c_.txt");
        assert_eq!(to_safe_filename("CON.txt", "file", 200), "_CON.txt");
        assert_eq!(to_safe_filename("  ..  ", "file", 200), "file");
    }

    #[test]
    fn splits_compound_and_normal_extensions() {
        assert_eq!(
            split_stem_ext("movie.tar.gz"),
            ("movie".into(), ".tar.gz".into())
        );
        assert_eq!(
            split_stem_ext("archive.001.gz"),
            ("archive".into(), ".001.gz".into())
        );
        assert_eq!(split_stem_ext("plain"), ("plain".into(), "".into()));
    }
}
