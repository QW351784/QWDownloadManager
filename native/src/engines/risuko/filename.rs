//! 逐行移植自 Risuko `crates/risuko-util/src/filename.rs`（v1.6，commit 5e2c66c）。
//!
//! `safe_filename` / `truncate_filename` / `is_windows_device_name` /
//! `is_invisible_format_char` 与上游一致：非法字符置 `_`、按字节截断且不劈开
//! UTF-8 字符、保留扩展名、Windows 设备名回退。

const MAX_SAFE_FILENAME_BYTES: usize = 230;
const MAX_EXTENSION_BYTES: usize = 16;

pub fn safe_filename(name: &str, fallback: &str) -> String {
    let cleaned: String = name
        .chars()
        .map(|c| {
            if c.is_control()
                || is_invisible_format_char(c)
                || matches!(
                    c,
                    '/' | '\\' | ':' | '<' | '>' | '|' | '?' | '*' | '"' | '\0'
                )
            {
                '_'
            } else {
                c
            }
        })
        .collect();
    let capped = truncate_filename(
        cleaned
            .trim_start_matches(['.', ' '])
            .trim_end_matches(is_trailing_junk),
        MAX_SAFE_FILENAME_BYTES,
    );
    let name = capped.trim_end_matches(is_trailing_junk);
    if name.is_empty() || is_windows_device_name(name) {
        return fallback.to_string();
    }
    name.to_string()
}

fn is_trailing_junk(c: char) -> bool {
    c == '.' || c.is_whitespace()
}

pub fn is_invisible_format_char(c: char) -> bool {
    matches!(
        c,
        '\u{061C}'
            | '\u{200B}'
            | '\u{200E}'..='\u{200F}'
            | '\u{202A}'..='\u{202E}'
            | '\u{2060}'..='\u{206F}'
            | '\u{FEFF}'
    )
}

pub fn truncate_filename(name: &str, max_bytes: usize) -> String {
    if name.len() <= max_bytes {
        return name.to_string();
    }
    if let Some(dot) = name.rfind('.') {
        let (stem, ext) = name.split_at(dot);
        if dot > 0 && ext.len() <= MAX_EXTENSION_BYTES && ext.len() < max_bytes {
            let head = char_prefix(stem, max_bytes - ext.len());
            if !head.is_empty() {
                return format!("{head}{ext}");
            }
        }
    }
    char_prefix(name, max_bytes).to_string()
}

fn char_prefix(s: &str, max_bytes: usize) -> &str {
    let mut end = max_bytes.min(s.len());
    while !s.is_char_boundary(end) {
        end -= 1;
    }
    &s[..end]
}

pub fn is_windows_device_name(name: &str) -> bool {
    let stem = name.split('.').next().unwrap_or(name).trim();
    let upper = stem.to_ascii_uppercase();
    if matches!(
        upper.as_str(),
        "CON" | "PRN" | "AUX" | "NUL" | "CONIN$" | "CONOUT$"
    ) {
        return true;
    }
    let numbered = |prefix: &str| {
        upper
            .strip_prefix(prefix)
            .is_some_and(|rest| rest.len() == 1 && matches!(rest.as_bytes()[0], b'1'..=b'9'))
    };
    numbered("COM") || numbered("LPT")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn replaces_illegal_characters() {
        assert_eq!(safe_filename("a:b*c?.zip", "fallback"), "a_b_c_.zip");
    }

    #[test]
    fn truncates_without_splitting_utf8() {
        let name = "下载".repeat(200);
        let capped = truncate_filename(&name, 10);
        assert!(capped.len() <= 10);
        assert!(std::str::from_utf8(capped.as_bytes()).is_ok());
    }

    #[test]
    fn keeps_extension_when_truncating() {
        let name = format!("{}.iso", "a".repeat(300));
        let capped = truncate_filename(&name, 64);
        assert!(capped.ends_with(".iso"));
        assert!(capped.len() <= 64);
    }

    #[test]
    fn detects_device_names() {
        assert!(is_windows_device_name("CON"));
        assert!(is_windows_device_name("com1.txt"));
        assert!(is_windows_device_name("LPT9"));
        assert!(!is_windows_device_name("COM10"));
        assert!(!is_windows_device_name("console"));
    }
}
