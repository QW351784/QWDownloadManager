//! 逐行移植自 Motrix `src/core/engine/aria2/aria2-legacy-path.ts`（MIT License，
//! Copyright (c) 2018-present Dr_rOot）。

use regex::Regex;
use std::sync::LazyLock;

static WINDOWS_DRIVE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^[A-Z]:\\").unwrap());
static WINDOWS_BAD_COMPONENT: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r#"(?i)^(?:con|prn|aux|nul|conin\$|conout\$|clock\$|com[0-9¹²³]|lpt[0-9¹²³]) *(?:\.|$)"#,
    )
    .unwrap()
});
static WINDOWS_BAD_CHAR: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r#"[. ]$|[:<>"|?*]"#).unwrap());

/// 匹配 aria2 持久化的原生路径键，但不改变应用层的路径身份。
/// 非法路径统一返回 `Err("Invalid legacy checkpoint ...")`（对应上游 AppError）。
pub fn legacy_wire_path(value: &str, platform: &str) -> Result<String, String> {
    if platform != "win32" {
        if value.is_empty()
            || !value.starts_with('/')
            || normalize_posix(value) != value
            || value.len() > 4096
            || has_control(value)
        {
            return Err("Invalid legacy checkpoint path".into());
        }
        return Ok(value.to_string());
    }

    if value.is_empty()
        || !is_absolute_windows(value)
        || normalize_windows(value) != value
        || value.len() > 4096
        || has_control(value)
    {
        return Err("Invalid legacy checkpoint path".into());
    }
    if !WINDOWS_DRIVE.is_match(value) {
        return Err("Invalid legacy checkpoint drive".into());
    }
    let parts = value.get(3..).unwrap_or("").split('\\');
    for part in parts {
        if part.is_empty()
            || WINDOWS_BAD_CHAR.is_match(part)
            || WINDOWS_BAD_COMPONENT.is_match(part)
        {
            return Err("Invalid legacy checkpoint component".into());
        }
    }
    // 引擎持久化的原生路径键最终统一为正斜杠。
    Ok(value.replace('\\', "/"))
}

fn has_control(value: &str) -> bool {
    value.chars().any(|c| (c as u32) < 32 || (c as u32) == 127)
}

fn is_absolute_windows(value: &str) -> bool {
    let bytes = value.as_bytes();
    (bytes.len() >= 3
        && bytes[0].is_ascii_alphabetic()
        && bytes[1] == b':'
        && (bytes[2] == b'\\' || bytes[2] == b'/'))
        || value.starts_with("\\\\")
        || value.starts_with("//")
}

fn normalize_posix(value: &str) -> String {
    let mut parts: Vec<&str> = Vec::new();
    for part in value.split('/') {
        match part {
            "" | "." => {}
            ".." => {
                if !parts.is_empty() {
                    parts.pop();
                }
            }
            other => parts.push(other),
        }
    }
    format!("/{}", parts.join("/"))
}

/// `path.win32.normalize` 的等价折叠（仅用于校验规范化后是否仍等于输入）。
fn normalize_windows(value: &str) -> String {
    let replaced = value.replace('/', "\\");
    if let Some(rest) = replaced.strip_prefix("\\\\") {
        let mut segments = rest.split('\\');
        let server = segments.next().unwrap_or("");
        let share = segments.next().unwrap_or("");
        let mut parts: Vec<&str> = Vec::new();
        for part in segments {
            match part {
                "" | "." => {}
                ".." => {
                    parts.pop();
                }
                other => parts.push(other),
            }
        }
        if share.is_empty() {
            return format!("\\\\{server}");
        }
        if parts.is_empty() {
            return format!("\\\\{server}\\{share}\\");
        }
        return format!("\\\\{server}\\{share}\\{}", parts.join("\\"));
    }
    let drive = &replaced[..2];
    let rest = &replaced[2..];
    let mut parts: Vec<&str> = Vec::new();
    for part in rest.split('\\') {
        match part {
            "" | "." => {}
            ".." => {
                parts.pop();
            }
            other => parts.push(other),
        }
    }
    format!("{drive}\\{}", parts.join("\\"))
}

/// 兼容别名：上游 `legacyWirePath` 在 win32 同样返回正斜杠路径。
pub fn legacy_wire_path_value(value: &str, platform: &str) -> Result<String, String> {
    legacy_wire_path(value, platform)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn accepts_normalized_posix_absolute_path() {
        assert_eq!(legacy_wire_path("/tmp/a/b", "linux").unwrap(), "/tmp/a/b");
        assert_eq!(legacy_wire_path("/", "linux").unwrap(), "/");
        assert!(legacy_wire_path("relative/path", "linux").is_err());
        assert!(legacy_wire_path("/tmp//a", "linux").is_err());
        assert!(legacy_wire_path("/tmp/a/../b", "linux").is_err());
        assert!(legacy_wire_path("/tmp/a\nb", "linux").is_err());
    }

    #[test]
    fn windows_paths_are_validated_and_returned_with_forward_slashes() {
        assert_eq!(
            legacy_wire_path("C:\\Users\\x\\a.bin", "win32").unwrap(),
            "C:/Users/x/a.bin"
        );
        assert_eq!(
            legacy_wire_path_value("C:\\Users\\x\\a.bin", "win32").unwrap(),
            "C:/Users/x/a.bin"
        );
        assert!(legacy_wire_path("C:/Users/x/a.bin", "win32").is_err());
        assert!(legacy_wire_path("C:\\Users\\x\\a.bin\\", "win32").is_err());
        assert!(legacy_wire_path("c:\\Users\\x\\a.bin", "win32").is_err());
        assert!(legacy_wire_path("C:\\Users\\CON.txt", "win32").is_err());
        assert!(legacy_wire_path("C:\\Users\\bad?.txt", "win32").is_err());
        assert!(legacy_wire_path("C:\\Users\\trail.\\a.txt", "win32").is_err());
        assert!(legacy_wire_path("C:\\Users\\a\\..\\b", "win32").is_err());
        assert!(legacy_wire_path("\\\\server\\share\\a.bin", "win32").is_err());
    }
}
