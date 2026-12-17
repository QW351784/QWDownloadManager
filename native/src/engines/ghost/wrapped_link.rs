//! 逐行移植自 Ghost Downloader 3 `features/wrapped_link_pack/{pack.py,config.py}`。
//!
//! 仅移植无界面核心：`toInnerUrl`、`WrappedLinkParser` 的匹配与解包。

use base64::Engine as _;
use encoding_rs::GBK;

use super::pack::{BuiltHttpTask, HttpParser};
use super::task::{to_scheme, TaskError, TaskOptions};

/// 对应 `pack.py::SCHEMES`。
pub const SCHEMES: &[&str] = &["thunder", "flashget", "qqdl"];

/// 对应 `pack.py::toInnerUrl`。
pub fn to_inner_url(url: &str) -> Result<String, TaskError> {
    let bad = || TaskError::new("无法解析该链接");
    let trimmed = url.trim();
    let (scheme, payload) = trimmed.split_once("://").ok_or_else(bad)?;
    let payload = payload
        .split('&')
        .next()
        .unwrap_or("")
        .trim_end_matches('/');
    let padded = format!("{payload}{}", "=".repeat((4 - payload.len() % 4) % 4));
    let mut cleaned = String::with_capacity(padded.len());
    for ch in padded.chars() {
        if ch.is_ascii_alphanumeric() || matches!(ch, '+' | '/' | '=') {
            cleaned.push(ch);
        }
    }
    let raw = base64::engine::general_purpose::STANDARD
        .decode(cleaned.as_bytes())
        .map_err(|_| bad())?;
    let text = match std::str::from_utf8(&raw) {
        Ok(text) => text.to_string(),
        Err(_) => {
            let (decoded, _, had_errors) = GBK.decode(&raw);
            if had_errors {
                return Err(bad());
            }
            decoded.into_owned()
        }
    };

    let text = match scheme.to_ascii_lowercase().as_str() {
        "thunder" => {
            if !(text.starts_with("AA") && text.ends_with("ZZ")) || text.len() < 4 {
                return Err(bad());
            }
            text[2..text.len() - 2].to_string()
        }
        "flashget" => {
            let mut inner = text.as_str();
            if let Some(rest) = inner.strip_prefix("[FLASHGET]") {
                inner = rest;
            }
            if let Some(rest) = inner.strip_suffix("[FLASHGET]") {
                inner = rest;
            }
            if let Some(rest) = inner.strip_suffix("[/FLASHGET]") {
                inner = rest;
            }
            inner.to_string()
        }
        _ => text,
    };

    let inner_scheme = to_scheme(&text);
    if SCHEMES.contains(&inner_scheme.as_str()) {
        return Err(TaskError::new("不支持多层包裹的链接"));
    }
    if inner_scheme.is_empty() {
        return Err(bad());
    }
    Ok(text.trim().to_string())
}

/// 对应 `pack.py::WrappedLinkParser`（priority = 10）。
#[derive(Clone, Copy, Debug, Default)]
pub struct WrappedLinkParser;

impl WrappedLinkParser {
    pub const PRIORITY: i32 = 10;

    pub fn new() -> Self {
        Self
    }

    /// 对应 `WrappedLinkParser.match`。
    pub fn match_options(&self, options: &TaskOptions) -> bool {
        SCHEMES.contains(&to_scheme(&options.url).as_str())
    }

    /// 对应上游调用 `self.pack.parse(replace(options, url=toInnerUrl(...)))` 时的参数替换。
    pub fn unwrap_options(&self, options: &TaskOptions) -> Result<TaskOptions, TaskError> {
        let mut inner = options.clone();
        inner.url = to_inner_url(&options.url)?;
        Ok(inner)
    }

    /// 内层链接走 HTTP 解析器（对应 `app/models/pack.py` 的 Pack 解析链）。
    pub fn parse_http(&self, options: &TaskOptions) -> Result<BuiltHttpTask, TaskError> {
        let inner = self.unwrap_options(options)?;
        HttpParser::new().parse(&inner)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engines::ghost::task::RemoteFile;
    use std::collections::HashMap;
    use std::path::PathBuf;

    const INNER: &str = "https://example.com/files/a.zip?sign=1&expires=2";
    const ED2K: &str =
        "ed2k://|file|[SubGroup] Show 01.mkv|1024|0123456789ABCDEF0123456789ABCDEF|/";

    fn wrap(scheme: &str, text: &[u8]) -> String {
        format!(
            "{scheme}://{}",
            base64::engine::general_purpose::STANDARD.encode(text)
        )
    }

    #[test]
    fn unwraps_thunder_flashget_and_qqdl_links() {
        assert_eq!(
            to_inner_url(&wrap("thunder", format!("AA{INNER}ZZ").as_bytes())).unwrap(),
            INNER
        );
        let unpadded = format!(
            "{}://{}",
            "Thunder",
            base64::engine::general_purpose::STANDARD_NO_PAD
                .encode(format!("AA{INNER}ZZ").as_bytes())
        );
        // 上游样例通常带尾部斜杠，Python 在 split("&") 后 rstrip("/")。
        assert_eq!(to_inner_url(&format!("{unpadded}/")).unwrap(), INNER);
        let flash = wrap(
            "flashget",
            format!("[FLASHGET]{INNER}[FLASHGET]").as_bytes(),
        );
        assert_eq!(to_inner_url(&format!("{flash}&abc")).unwrap(), INNER);
        assert_eq!(
            to_inner_url(&wrap("qqdl", INNER.as_bytes())).unwrap(),
            INNER
        );
    }

    #[test]
    fn unwraps_ed2k_link_with_bracketed_name() {
        assert_eq!(
            to_inner_url(&wrap("thunder", format!("AA{ED2K}ZZ").as_bytes())).unwrap(),
            ED2K
        );
    }

    #[test]
    fn reads_gbk_link() {
        let mut raw = b"AA".to_vec();
        raw.extend_from_slice(&GBK.encode("https://example.com/中文.zip").0);
        raw.extend_from_slice(b"ZZ");
        assert_eq!(
            to_inner_url(&wrap("thunder", &raw)).unwrap(),
            "https://example.com/中文.zip"
        );
    }

    #[test]
    fn rejects_nested_invalid_and_missing_marker_links() {
        let nested = wrap(
            "thunder",
            format!("AA{}ZZ", wrap("qqdl", INNER.as_bytes())).as_bytes(),
        );
        assert_eq!(
            to_inner_url(&nested).unwrap_err().message,
            "不支持多层包裹的链接"
        );
        assert!(to_inner_url("thunder://!!!").is_err());
        assert_eq!(
            to_inner_url(&wrap("thunder", INNER.as_bytes()))
                .unwrap_err()
                .message,
            "无法解析该链接"
        );
    }

    #[test]
    fn parser_matches_and_parses_inner_http_options() {
        let parser = WrappedLinkParser::new();
        assert_eq!(WrappedLinkParser::PRIORITY, 10);
        let wrapped = wrap("thunder", format!("AA{INNER}ZZ").as_bytes());
        let options = TaskOptions {
            url: wrapped.clone(),
            output_folder: PathBuf::from("/tmp/out"),
            headers: HashMap::new(),
            client_profile: "auto".into(),
            user_agent: "UA".into(),
            source_user_agent: String::new(),
            subworker_count: 8,
            file: None,
        };
        assert!(parser.match_options(&options));
        let inner = parser.unwrap_options(&options).unwrap();
        assert_eq!(inner.url, INNER);
        assert_eq!(inner.output_folder, PathBuf::from("/tmp/out"));
        assert_eq!(inner.user_agent, "UA");

        let mut wrapped_probed = options.clone();
        wrapped_probed.file = Some(RemoteFile::new("a.zip", 100, true, "", "application/zip"));
        let built = parser.parse_http(&wrapped_probed).unwrap();
        assert_eq!(built.task.url, INNER);
        assert_eq!(built.task.pack_id, "http");
        assert!(!parser.match_options(&TaskOptions {
            url: "https://example.com/a.zip".into(),
            ..options
        }));
    }
}
