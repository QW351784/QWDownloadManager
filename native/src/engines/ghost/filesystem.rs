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

    if max_length > 0 && candidate.chars().count() > max_length {
        let (stem, suffix) = split_stem_ext(&candidate);
        if !stem.is_empty() && !suffix.is_empty() {
            let keep = max_length.saturating_sub(suffix.chars().count());
            if keep > 0 {
                candidate = format!("{}{}", truncate_chars(&stem, keep), suffix);
            } else {
                candidate = truncate_chars(&candidate, max_length);
            }
        } else {
            candidate = truncate_chars(&candidate, max_length);
        }
    }
    candidate
}

/// 与 Ghost 一样识别 `.001.gz`、`.tar.gz` 这类复合后缀。
pub fn split_stem_ext(name: &str) -> (String, String) {
    let lower = name.to_lowercase();
    const COMPOUND: &[&str] = &[
        ".tar.bz2",
        ".tar.gz",
        ".tar.lzma",
        ".tar.lzo",
        ".tar.xz",
        ".tar.z",
        ".tar.zst",
        ".bz2",
        ".gz",
        ".lzma",
        ".lzo",
        ".xz",
        ".z",
        ".zst",
    ];
    for suffix in COMPOUND {
        if lower.ends_with(suffix) {
            let head = &name[..name.len() - suffix.len()];
            if let Some(dot) = head.rfind('.') {
                let mid = &head[dot + 1..];
                if !mid.is_empty()
                    && mid.len() <= 4
                    && mid.chars().all(|c| c.is_ascii_alphanumeric())
                {
                    return (name[..dot].to_string(), name[dot..].to_string());
                }
            }
            return (head.to_string(), name[head.len()..].to_string());
        }
    }
    match name.rfind('.') {
        Some(dot) if dot > 0 => (name[..dot].to_string(), name[dot..].to_string()),
        _ => (name.to_string(), String::new()),
    }
}

fn truncate_chars(value: &str, count: usize) -> String {
    value.chars().take(count).collect()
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
