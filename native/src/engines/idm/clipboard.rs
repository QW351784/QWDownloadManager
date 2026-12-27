//! IDM 剪贴板链接捕获与批量地址展开。
//!
//! 对应 IDM 的“从剪贴板添加批量下载”（Ctrl+B）与链环链接（thunder/flashget/qqdl）解包。

use regex::Regex;
use sha2::{Digest, Sha256};

/// HTML 实体最小集合（`&amp;` 最常见）。
fn decode_entities(text: &str) -> String {
    text.replace("&amp;", "&")
        .replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&quot;", "\"")
        .replace("&#39;", "'")
        .replace("&nbsp;", " ")
}

fn trim_url_tail(mut url: &str) -> &str {
    loop {
        let before = url;
        url = url.trim_end_matches([
            '.', ',', ';', ':', '!', '?', '。', '，', '；', '：', '！', '？',
        ]);
        for (open, close) in [('(', ')'), ('[', ']'), ('{', '}'), ('<', '>')] {
            if url.ends_with(close) && url.matches(open).count() < url.matches(close).count() {
                url = &url[..url.len() - close.len_utf8()];
            }
        }
        if url == before {
            return url;
        }
    }
}

/// 从任意文本（普通文本/Markdown/HTML）中提取可下载链接，保留原始顺序并去重。
/// `unwrap_links` 开启时把 thunder/flashget/qqdl 解包成内层链接，解包后与明文链接合并去重。
pub fn extract_links(text: &str, unwrap_links: bool) -> Vec<String> {
    let decoded = decode_entities(text);
    let pattern = Regex::new(
        r#"(?i)(?:https?|ftp)://[^\s<>"'`]+|magnet:\?[^\s<>"'`]+|(?:thunder|flashget|qqdl)://[^\s<>"'`]+"#,
    )
    .expect("link regex");
    let mut links = Vec::new();
    for matched in pattern.find_iter(&decoded) {
        let mut url = trim_url_tail(matched.as_str()).to_string();
        if url.is_empty() {
            continue;
        }
        if unwrap_links {
            let scheme = url
                .split_once("://")
                .map(|(scheme, _)| scheme.to_ascii_lowercase());
            if matches!(scheme.as_deref(), Some("thunder" | "flashget" | "qqdl")) {
                if let Ok(inner) = crate::engines::ghost::to_inner_url(&url) {
                    if !inner.is_empty() {
                        url = inner;
                    }
                }
            }
        }
        if !links.contains(&url) {
            links.push(url);
        }
    }
    links
}

/// 展开 IDM 批量地址模式：`[1-10]`、`[001-010]`、`[a-z]`、`[A-Z]`（可带步长 `[1-10:2]`）。
/// 支持多个区间组合，按笛卡尔积展开（左侧区间变化最慢）。
pub fn expand_idm_batch_pattern(pattern: &str) -> Result<Vec<String>, String> {
    let re = Regex::new(r"\[(\d+|\p{L})-(0*\d+|\p{L})(?::(\d+))?\]").expect("batch regex");
    if !re.is_match(pattern) {
        return Err("批量地址缺少 [起始-结束] 区间".into());
    }
    let mut result = Vec::new();
    let mut stack = vec![pattern.to_string()];
    let mut guard = 0usize;
    while let Some(current) = stack.pop() {
        guard += 1;
        if guard > 20_000 {
            return Err("批量地址数量超过上限 10000".into());
        }
        let Some(caps) = re.captures(&current) else {
            if result.len() >= 10_000 {
                return Err("批量地址数量超过上限 10000".into());
            }
            result.push(current);
            continue;
        };
        let start_raw = caps.get(1).map(|m| m.as_str()).unwrap_or("");
        let end_raw = caps.get(2).map(|m| m.as_str()).unwrap_or("");
        let step = caps
            .get(3)
            .and_then(|m| m.as_str().parse::<i64>().ok())
            .filter(|value| *value > 0)
            .unwrap_or(1);
        let mut values: Vec<String> = Vec::new();
        if let (Ok(start), Ok(end)) = (start_raw.parse::<i64>(), end_raw.parse::<i64>()) {
            let width = if start_raw.starts_with('0') && start_raw.len() > 1 {
                start_raw.len()
            } else if end_raw.starts_with('0') && end_raw.len() > 1 {
                end_raw.len()
            } else {
                0
            };
            if end < start {
                return Err("批量地址区间结束值小于起始值".into());
            }
            if (end - start) / step > 10_000 {
                return Err("批量地址数量超过上限 10000".into());
            }
            let mut value = start;
            while value <= end {
                values.push(if width > 0 {
                    format!("{value:0width$}")
                } else {
                    value.to_string()
                });
                value += step;
            }
        } else {
            let start_char = start_raw.chars().next().ok_or("无效起始字符")?;
            let end_char = end_raw.chars().next().ok_or("无效结束字符")?;
            if !start_char.is_alphabetic() || !end_char.is_alphabetic() {
                return Err("字符批量区间必须都是字母".into());
            }
            let (start_code, end_code) = (start_char as u32, end_char as u32);
            if end_code < start_code {
                return Err("字符区间结束值小于起始值".into());
            }
            if (end_code - start_code) / step as u32 > 10_000 {
                return Err("批量地址数量超过上限 10000".into());
            }
            let mut code = start_code;
            while code <= end_code {
                if let Some(ch) = char::from_u32(code) {
                    values.push(ch.to_string());
                }
                code += step as u32;
            }
        }
        let begin = caps.get(0).unwrap().start();
        let finish = caps.get(0).unwrap().end();
        // 栈是后进先出，倒序压入以保持原顺序。
        for value in values.into_iter().rev() {
            let mut next = String::with_capacity(current.len() + 16);
            next.push_str(&current[..begin]);
            next.push_str(&value);
            next.push_str(&current[finish..]);
            stack.push(next);
        }
    }
    Ok(result)
}

/// 单通配符 `*` 模式 + 起止数值（IDM 的 `file*.zip` 批量下载对话框）。
pub fn expand_wildcard_pattern(
    pattern: &str,
    start: i64,
    end: i64,
    step: i64,
    width: usize,
    letters: bool,
) -> Result<Vec<String>, String> {
    if !pattern.contains('*') {
        return Err("模式必须包含 * 占位符".into());
    }
    if end < start {
        return Err("结束值不能小于起始值".into());
    }
    let step = step.max(1);
    if (end - start) / step > 10_000 {
        return Err("批量地址数量超过上限 10000".into());
    }
    let mut result = Vec::new();
    let mut value = start;
    while value <= end {
        let token = if letters {
            let code = if value >= 0 {
                b'A' as i64 + value
            } else {
                b'a' as i64 + value
            };
            char::from_u32(code as u32)
                .map(|ch| ch.to_string())
                .unwrap_or_else(|| value.to_string())
        } else if width > 0 {
            format!("{value:0width$}")
        } else {
            value.to_string()
        };
        result.push(pattern.replacen('*', &token, 1));
        value += step;
    }
    Ok(result)
}

/// 剪贴板文本指纹，用于轮询时跳过重复内容。
pub fn clipboard_fingerprint(text: &str) -> String {
    let mut hasher = Sha256::new();
    hasher.update(text.as_bytes());
    let digest = hasher.finalize();
    digest[..12]
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

/// 剪贴板监听状态机：记录上次成功处理的文本，只在文本变化后产出新链接。
#[derive(Default)]
pub struct ClipboardMonitor {
    last_fingerprint: String,
    last_links: Vec<String>,
}

impl ClipboardMonitor {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn reset(&mut self) {
        self.last_fingerprint.clear();
        self.last_links.clear();
    }

    pub fn last_links(&self) -> &[String] {
        &self.last_links
    }

    /// 返回本次新文本中尚未曝光过的链接；重复文本/无链接文本返回空。
    pub fn poll(&mut self, text: &str, unwrap_links: bool, batch_pattern: bool) -> Vec<String> {
        let fp = clipboard_fingerprint(text);
        if fp == self.last_fingerprint {
            return Vec::new();
        }
        self.last_fingerprint = fp;
        let mut links = extract_links(text, unwrap_links);
        if batch_pattern {
            let mut expanded_links = Vec::new();
            let mut expanded_any = false;
            for link in &links {
                if link.contains('[') {
                    if let Ok(expanded) = expand_idm_batch_pattern(link) {
                        expanded_any = true;
                        for item in expanded {
                            if !expanded_links.contains(&item) {
                                expanded_links.push(item);
                            }
                        }
                        continue;
                    }
                }
                if !expanded_links.contains(link) {
                    expanded_links.push(link.clone());
                }
            }
            if !expanded_any && links.is_empty() {
                if let Ok(expanded) = expand_idm_batch_pattern(text.trim()) {
                    expanded_links = expanded;
                }
            }
            links = expanded_links;
        }
        let fresh: Vec<String> = links
            .into_iter()
            .filter(|link| !self.last_links.contains(link))
            .collect();
        for link in &fresh {
            self.last_links.push(link.clone());
        }
        self.last_links.truncate(256);
        fresh
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn extracts_links_from_html_markdown_and_plain_text() {
        let text = "<a href=\"https://example.com/a.zip?x=1&amp;y=2\">a</a>\n\
                    see (https://example.com/b.mp4). and [c](ftp://example.com/c.iso), \
                    magnet:?xt=urn:btih:0123456789abcdef0123456789abcdef01234567\n\
                    duplicate https://example.com/a.zip?x=1&y=2";
        let links = extract_links(text, true);
        assert_eq!(links.len(), 4);
        assert_eq!(links[0], "https://example.com/a.zip?x=1&y=2");
        assert_eq!(links[1], "https://example.com/b.mp4");
        assert_eq!(links[2], "ftp://example.com/c.iso");
        assert!(links[3].starts_with("magnet:?"));
    }

    #[test]
    fn unwraps_thunder_and_flashget() {
        use base64::Engine as _;
        let inner = "AAhttps://example.com/wrapped.zipZZ";
        let encoded = base64::engine::general_purpose::STANDARD.encode(inner);
        let text = format!("下载地址：thunder://{encoded}");
        assert_eq!(
            extract_links(&text, true),
            vec!["https://example.com/wrapped.zip".to_string()]
        );
        let raw = extract_links(&text, false);
        assert!(raw[0].starts_with("thunder://"));
    }

    #[test]
    fn expands_bracket_and_wildcard_batches() {
        let urls = expand_idm_batch_pattern("https://x.test/img[001-003].jpg").unwrap();
        assert_eq!(
            urls,
            vec![
                "https://x.test/img001.jpg",
                "https://x.test/img002.jpg",
                "https://x.test/img003.jpg"
            ]
        );
        let urls = expand_idm_batch_pattern("https://x.test/[a-c]-[1-5:2].bin").unwrap();
        assert_eq!(urls.len(), 9);
        assert_eq!(urls[0], "https://x.test/a-1.bin");
        assert_eq!(urls[2], "https://x.test/a-5.bin");
        assert_eq!(urls[3], "https://x.test/b-1.bin");
        assert_eq!(urls[8], "https://x.test/c-5.bin");
        let urls = expand_wildcard_pattern("https://x.test/f*.zip", 8, 10, 1, 3, false).unwrap();
        assert_eq!(
            urls,
            vec![
                "https://x.test/f008.zip",
                "https://x.test/f009.zip",
                "https://x.test/f010.zip"
            ]
        );
        assert!(expand_idm_batch_pattern("https://x.test/no-range.zip").is_err());
        assert!(expand_idm_batch_pattern("https://x.test/[5-1].zip").is_err());
    }

    #[test]
    fn monitor_deduplicates_same_text_and_same_links() {
        let mut monitor = ClipboardMonitor::new();
        let first = monitor.poll("https://a.test/1.zip", true, false);
        assert_eq!(first.len(), 1);
        assert!(monitor.poll("https://a.test/1.zip", true, false).is_empty());
        let second = monitor.poll("https://a.test/1.zip\nhttps://b.test/2.zip", true, false);
        assert_eq!(second, vec!["https://b.test/2.zip".to_string()]);
        monitor.reset();
        assert_eq!(monitor.poll("https://a.test/1.zip", true, false).len(), 1);
    }

    #[test]
    fn clipboard_batch_text_becomes_links() {
        let mut monitor = ClipboardMonitor::new();
        let out = monitor.poll("https://x.test/p[1-2].png", true, true);
        assert_eq!(out.len(), 2);
        assert_eq!(out[1], "https://x.test/p2.png");
    }
}
