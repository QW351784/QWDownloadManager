//! 逐行移植自 Motrix 2.7.3：
//! - `src/shared/schemas/magnet-input.ts`（MIT，Copyright (c) 2018-present Dr_rOot）
//! - `src/renderer/lib/magnet.ts`（MIT，Copyright (c) 2018-present Dr_rOot）
//!
//! 裸 infoHash 自动展成 magnet URI（40 位 hex 或 32 位 Base32），多行输入保留
//! 行顺序、空行与无法识别的内容；渲染层生成 magnet 时对 dn/tr 做 URI 编码并去重。

pub fn bare_info_hash_normalized(input: &str) -> Option<String> {
    let trimmed = input.trim();
    if trimmed.len() == 40 && trimmed.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Some(trimmed.to_ascii_lowercase());
    }
    if trimmed.len() == 32
        && trimmed
            .bytes()
            .all(|b| b.is_ascii_alphabetic() || (b'2'..=b'7').contains(&b))
    {
        return Some(trimmed.to_ascii_uppercase());
    }
    None
}

/// `infoHashToMagnetUri(input)`：仅完整裸 hash 才展开，URL 和周围文本保持原样。
pub fn bare_info_hash_to_magnet_uri(input: &str) -> Option<String> {
    bare_info_hash_normalized(input).map(|hash| format!("magnet:?xt=urn:btih:{hash}"))
}

/// `normalizeMagnetInputLines(input)`：逐行展开裸 hash，保留换行与未识别输入。
pub fn normalize_magnet_input_lines(input: &str) -> String {
    input
        .split('\n')
        .map(|line| bare_info_hash_to_magnet_uri(line).unwrap_or_else(|| line.to_string()))
        .collect::<Vec<_>>()
        .join("\n")
}

/// URI 组件编码等价 `encodeURIComponent`：保留 `A-Z a-z 0-9 - _ . ! ~ * ' ( )`。
fn encode_uri_component(value: &str) -> String {
    let mut encoded = String::new();
    for byte in value.as_bytes() {
        let ch = *byte as char;
        if ch.is_ascii_alphanumeric() || matches!(ch, '-' | '_' | '.' | '!' | '~' | '*' | '\'' | '(' | ')') {
            encoded.push(ch);
        } else {
            encoded.push_str(&format!("%{byte:02X}"));
        }
    }
    encoded
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct MagnetUriOptions {
    pub name: Option<String>,
    pub trackers: Vec<String>,
}

/// `infoHashToMagnetUri(infoHash, options)`：渲染层构造 magnet URI。
pub fn build_magnet_uri(info_hash: &str, options: &MagnetUriOptions) -> String {
    let mut parts = vec![format!("xt=urn:btih:{}", info_hash.trim())];
    if let Some(name) = options.name.as_deref().filter(|name| !name.is_empty()) {
        parts.push(format!("dn={}", encode_uri_component(name)));
    }
    let mut seen = std::collections::BTreeSet::new();
    for tracker in &options.trackers {
        let trimmed = tracker.trim();
        if trimmed.is_empty() || !seen.insert(trimmed.to_string()) {
            continue;
        }
        parts.push(format!("tr={}", encode_uri_component(trimmed)));
    }
    format!("magnet:?{}", parts.join("&"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn expands_bare_hex_and_base32_hashes() {
        let hex = "A".repeat(40);
        assert_eq!(
            bare_info_hash_to_magnet_uri(&format!("  {hex}  ")),
            Some(format!("magnet:?xt=urn:btih:{}", "a".repeat(40)))
        );
        let base32 = "mfrggzdfmztwq2lknnwg23tpobyxe43u";
        assert_eq!(
            bare_info_hash_to_magnet_uri(base32),
            Some(format!("magnet:?xt=urn:btih:{}", base32.to_ascii_uppercase()))
        );
        assert_eq!(bare_info_hash_to_magnet_uri("not-a-hash"), None);
        assert_eq!(bare_info_hash_to_magnet_uri("magnet:?xt=urn:btih:x"), None);
    }

    #[test]
    fn preserves_line_order_blank_lines_and_unknown_input() {
        let input = format!(
            "magnet:?xt=urn:btih:{}\n\n  {}  \nhello",
            "b".repeat(40),
            "A".repeat(40)
        );
        let normalized = normalize_magnet_input_lines(&input);
        let lines: Vec<&str> = normalized.split('\n').collect();
        assert_eq!(lines.len(), 4);
        assert_eq!(lines[0], format!("magnet:?xt=urn:btih:{}", "b".repeat(40)));
        assert_eq!(lines[1], "");
        assert_eq!(lines[2], format!("magnet:?xt=urn:btih:{}", "a".repeat(40)));
        assert_eq!(lines[3], "hello");
    }

    #[test]
    fn builds_magnet_with_encoded_name_and_deduped_trackers() {
        let uri = build_magnet_uri(
            " abc ",
            &MagnetUriOptions {
                name: Some("demo file?.mkv".into()),
                trackers: vec![
                    " udp://tracker.example:80/announce ".into(),
                    "".into(),
                    "udp://tracker.example:80/announce".into(),
                    "https://tracker.example/announce?x=1".into(),
                ],
            },
        );
        assert_eq!(
            uri,
            "magnet:?xt=urn:btih:abc&dn=demo%20file%3F.mkv&tr=udp%3A%2F%2Ftracker.example%3A80%2Fannounce&tr=https%3A%2F%2Ftracker.example%2Fannounce%3Fx%3D1"
        );
        assert_eq!(
            build_magnet_uri("x", &MagnetUriOptions::default()),
            "magnet:?xt=urn:btih:x"
        );
    }
}
