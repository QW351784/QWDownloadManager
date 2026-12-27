//! IDM 兼容层（M 入口）。
//!
//! IDM 为闭源商业软件，本模块不包含其二进制或私有源码，而是实现公开可见的
//! IDM 兼容能力：`.ef2` 导出/导入、IDM 命令行（`/d /p /f /q /a ...`）、
//! 浏览器原生消息接管与页面抓取、剪贴板批量链接捕获、分类目录、队列映射与
//! Rust 多连接下载执行层。
//!
//! 许可证：AGPL-3.0-or-later。

pub mod browser;
pub mod clipboard;
pub mod config;
pub mod ef2;
pub mod executor;

pub use browser::{
    complete_page_request, decode_native_message, encode_native_message, extract_page_links,
    extract_page_media, handle_browser_request, parse_browser_request, BrowserLink, BrowserOutcome,
    BrowserRequest,
};
pub use clipboard::{
    clipboard_fingerprint, expand_idm_batch_pattern, expand_wildcard_pattern, extract_links,
    ClipboardMonitor,
};
pub use config::{
    current_idm_config, default_categories, idm_config_to_json, parse_idm_config_json,
    read_idm_config_file, set_idm_config_store_path, update_idm_config, write_idm_config_file,
    IdmCategory, IdmConfig,
};
pub use ef2::{
    decode_ef2_bytes, parse_ef2_bytes, parse_ef2_file, parse_ef2_text, sanitize_ef2_filename,
    write_ef2_bytes, write_ef2_file, write_ef2_json, write_ef2_text, Ef2Item, Ef2Package,
};

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

/// 兼容层对外声明的版本（供浏览器扩展握手显示）。
pub const IDM_COMPAT_VERSION: &str = "6.42.42";

/// 一个待创建的 IDM 兼容任务（来源可以是浏览器/剪贴板/ef2/CLI/手动）。
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct IdmTaskSpec {
    #[serde(default)]
    pub url: String,
    #[serde(default)]
    pub filename: String,
    #[serde(default)]
    pub directory: String,
    #[serde(default)]
    pub category: String,
    #[serde(default)]
    pub queue: String,
    #[serde(default)]
    pub referrer: String,
    #[serde(default)]
    pub cookies: String,
    #[serde(default)]
    pub headers: BTreeMap<String, String>,
    #[serde(default)]
    pub username: String,
    #[serde(default)]
    pub password: String,
    #[serde(default)]
    pub description: String,
    #[serde(default)]
    pub size: u64,
    #[serde(default)]
    pub source: String,
}

impl IdmTaskSpec {
    pub fn new(url: impl Into<String>, filename: impl Into<String>) -> Self {
        Self {
            url: url.into(),
            filename: filename.into(),
            ..Self::default()
        }
    }

    pub fn from_ef2_item(item: &Ef2Item, source: &str) -> Self {
        Self {
            url: item.url.trim().to_string(),
            filename: item.filename.clone(),
            directory: item.directory.clone(),
            category: item.category.clone(),
            queue: item.queue.clone(),
            referrer: item.referrer.clone(),
            cookies: item.cookies.clone(),
            headers: item.headers.clone(),
            username: item.username.clone(),
            password: item.password.clone(),
            description: if item.description.is_empty() {
                item.comment.clone()
            } else {
                item.description.clone()
            },
            size: item.size,
            source: source.to_string(),
        }
    }

    pub fn normalized(mut self) -> Self {
        self.url = self.url.trim().to_string();
        self.filename = sanitize_ef2_filename(&self.filename);
        self.directory = self.directory.trim().to_string();
        self.category = self.category.trim().to_lowercase();
        self.queue = self.queue.trim().to_string();
        self.referrer = self.referrer.trim().to_string();
        self.cookies = self.cookies.trim().to_string();
        self.headers
            .retain(|key, value| !key.trim().is_empty() && !value.trim().is_empty());
        self
    }

    pub fn is_valid(&self) -> bool {
        browser::is_supported_download_url(&self.url)
    }

    /// 写入任务 `options` 列的 JSON（带 `idm` 子对象，后续继续下载/重试读取）。
    pub fn options_json(&self) -> String {
        json!({"idm": self}).to_string()
    }
}

/// 从任务 options JSON 读回 IDM 选项（兼容 `{"idm":{...}}` 与平铺对象）。
pub fn parse_idm_task_options(text: &str) -> Option<IdmTaskSpec> {
    let value: Value = serde_json::from_str(text.trim()).ok()?;
    if let Some(inner) = value.get("idm") {
        return serde_json::from_value(inner.clone()).ok();
    }
    if value.get("url").is_some() || value.get("referrer").is_some() {
        return serde_json::from_value(value).ok();
    }
    None
}

/// IDM 命令行解析结果。
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct IdmCliCommand {
    #[serde(default)]
    pub spec: IdmTaskSpec,
    #[serde(default)]
    pub silent: bool,
    #[serde(default)]
    pub add_only: bool,
    #[serde(default)]
    pub start_queue: bool,
    #[serde(default)]
    pub scheduler: bool,
    #[serde(default)]
    pub hide_progress: bool,
}

impl IdmCliCommand {
    pub fn to_value(&self) -> Value {
        serde_json::to_value(self).unwrap_or_else(|_| json!({}))
    }
}

/// 把命令行拆分为参数（支持双引号与反斜杠转义，Windows 路径保留反斜杠）。
pub fn split_command_line(command: &str) -> Vec<String> {
    let mut args = Vec::new();
    let mut current = String::new();
    let mut chars = command.chars().peekable();
    let mut in_quotes = false;
    while let Some(ch) = chars.next() {
        if ch == '"' {
            in_quotes = !in_quotes;
            continue;
        }
        if !in_quotes && ch.is_whitespace() {
            if !current.is_empty() {
                args.push(std::mem::take(&mut current));
            }
            continue;
        }
        if ch == '\\' && in_quotes {
            if let Some(next) = chars.peek().copied() {
                if next == '"' {
                    current.push(chars.next().unwrap());
                    continue;
                }
            }
        }
        current.push(ch);
    }
    if !current.is_empty() {
        args.push(current);
    }
    args
}

/// 解析 IDM 命令行（`IDMan.exe /d URL /p path /f name /q /a /s /n /h` 及 `/referrer`、
/// `/cookie`、`/user`、`/pass`、`/ua`、`/comment`、`/category`、`/queue` 扩展）。
pub fn parse_idm_command_line(args: &[String]) -> Result<IdmCliCommand, String> {
    let mut cmd = IdmCliCommand::default();
    let mut index = 0usize;
    let mut username = String::new();
    let mut password = String::new();
    // 首个不以 / 或 - 开头的参数视为可执行文件名（如 IDMan.exe）。
    if index < args.len() {
        let first = args[index].trim();
        if !first.is_empty() && !first.starts_with('/') && !first.starts_with('-') {
            index += 1;
        }
    }
    while index < args.len() {
        let raw = args[index].trim();
        if raw.is_empty() {
            index += 1;
            continue;
        }
        let flag = raw
            .trim_start_matches(['/', '-'])
            .trim_end_matches(':')
            .to_ascii_lowercase();
        let next_value = |index: &mut usize| -> Result<String, String> {
            *index += 1;
            args.get(*index)
                .cloned()
                .ok_or_else(|| format!("命令行参数 /{flag} 缺少取值"))
        };
        match flag.as_str() {
            "d" | "url" | "download" => {
                cmd.spec.url = next_value(&mut index)?;
            }
            "p" | "path" | "folder" | "saveto" => {
                cmd.spec.directory = next_value(&mut index)?;
            }
            "f" | "filename" | "name" | "local_file_name" => {
                cmd.spec.filename = next_value(&mut index)?;
            }
            "q" => cmd.silent = true,
            "h" => cmd.hide_progress = true,
            "a" => {
                cmd.add_only = true;
                cmd.silent = true;
            }
            "s" => cmd.scheduler = true,
            "n" => cmd.start_queue = true,
            "referrer" | "referer" => cmd.spec.referrer = next_value(&mut index)?,
            "cookie" | "c" => cmd.spec.cookies = next_value(&mut index)?,
            "user" | "u" | "username" => username = next_value(&mut index)?,
            "pass" | "password" | "pw" => password = next_value(&mut index)?,
            "ua" | "useragent" => {
                cmd.spec
                    .headers
                    .insert("User-Agent".into(), next_value(&mut index)?);
            }
            "header" => {
                let value = next_value(&mut index)?;
                if let Some((name, val)) = value.split_once(':') {
                    cmd.spec
                        .headers
                        .insert(name.trim().to_string(), val.trim().to_string());
                } else {
                    return Err("header 参数应为 Name: Value".into());
                }
            }
            "comment" | "description" => cmd.spec.description = next_value(&mut index)?,
            "category" => cmd.spec.category = next_value(&mut index)?,
            "queue" => cmd.spec.queue = next_value(&mut index)?,
            "" => {}
            other => return Err(format!("不支持的 IDM 命令行参数：/{other}")),
        }
        index += 1;
    }
    if !username.is_empty() || !password.is_empty() {
        if cmd.spec.url.is_empty() {
            return Err("缺少 /d URL".into());
        }
        // 将 Basic 凭据编码进 Authorization 头，下载执行层直接使用。
        use base64::Engine as _;
        let token = base64::engine::general_purpose::STANDARD
            .encode(format!("{username}:{password}").as_bytes());
        cmd.spec
            .headers
            .insert("Authorization".into(), format!("Basic {token}"));
        cmd.spec.username = username;
        cmd.spec.password = password;
    }
    cmd.spec = cmd.spec.normalized();
    if cmd.spec.url.is_empty() {
        return Err("缺少 /d URL".into());
    }
    if !cmd.spec.is_valid() {
        return Err("不支持的下载链接协议".into());
    }
    cmd.spec.source = "cli".into();
    Ok(cmd)
}

pub fn parse_idm_command_line_string(command: &str) -> Result<IdmCliCommand, String> {
    parse_idm_command_line(&split_command_line(command))
}

/// 处理一条浏览器/原生消息（JSON 字符串），返回扩展可读的 JSON 回复。
/// `page_fetcher` 回调用于在 `grabPage`/`media` 时抓取页面 HTML（失败返回空串）。
pub fn handle_browser_message<F>(
    raw: &str,
    config: &IdmConfig,
    default_dir: &str,
    mut page_fetcher: F,
) -> Value
where
    F: FnMut(&str) -> Option<String>,
{
    let request = match parse_browser_request(raw) {
        Ok(request) => request,
        Err(error) => {
            return json!({"ok": false, "action": "error", "error": error});
        }
    };
    let action = request.normalized_action();
    match handle_browser_request(&request, config, default_dir) {
        BrowserOutcome::Pong(value) => value,
        BrowserOutcome::Config(value) => value,
        BrowserOutcome::Tasks(tasks) => json!({
            "ok": true,
            "action": action,
            "accepted": true,
            "count": tasks.len(),
            "tasks": tasks,
            "silentAdd": config.browser_silent_add,
        }),
        BrowserOutcome::PageLinks {
            title,
            links,
            media_only,
        } => json!({
            "ok": true,
            "action": action,
            "title": title,
            "mediaOnly": media_only,
            "count": links.len(),
            "links": links,
        }),
        BrowserOutcome::NeedPageFetch { url, media_only } => {
            let html = page_fetcher(&url);
            let Some(html) = html else {
                return json!({"ok": false, "action": action, "error": "页面抓取失败"});
            };
            match complete_page_request(&request, config, &html, media_only) {
                BrowserOutcome::PageLinks {
                    title,
                    links,
                    media_only,
                } => json!({
                    "ok": true,
                    "action": action,
                    "title": title,
                    "mediaOnly": media_only,
                    "count": links.len(),
                    "links": links,
                }),
                BrowserOutcome::Ignored { reason } => {
                    json!({"ok": false, "action": action, "error": reason})
                }
                _ => json!({"ok": false, "action": action, "error": "页面处理失败"}),
            }
        }
        BrowserOutcome::Ignored { reason } => json!({
            "ok": false,
            "action": action,
            "ignored": true,
            "error": reason,
        }),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const BTIH: &str = "0123456789abcdef0123456789abcdef01234567";

    #[test]
    fn parses_idm_command_line_all_switches() {
        let cmd = parse_idm_command_line_string(
            r#"IDMan.exe /d "https://example.com/a b.zip?x=1" /p "D:\Downloads" /f "renamed.zip" /q /a /s /n /referrer https://example.com/page /cookie "SID=1; lang=zh" /user alice /pass secret /ua "MyUA/1" /comment "hello world" /category video /queue Main /header "X-Test: 42""#,
        )
        .unwrap();
        assert_eq!(cmd.spec.url, "https://example.com/a b.zip?x=1");
        assert_eq!(cmd.spec.directory, r"D:\Downloads");
        assert_eq!(cmd.spec.filename, "renamed.zip");
        assert!(cmd.silent && cmd.add_only && cmd.scheduler && cmd.start_queue);
        assert_eq!(cmd.spec.referrer, "https://example.com/page");
        assert_eq!(cmd.spec.cookies, "SID=1; lang=zh");
        assert_eq!(cmd.spec.username, "alice");
        assert_eq!(
            cmd.spec.headers.get("X-Test").map(String::as_str),
            Some("42")
        );
        assert_eq!(
            cmd.spec.headers.get("User-Agent").map(String::as_str),
            Some("MyUA/1")
        );
        assert!(cmd
            .spec
            .headers
            .get("Authorization")
            .unwrap()
            .starts_with("Basic "));
        assert_eq!(cmd.spec.description, "hello world");
        assert_eq!(cmd.spec.category, "video");
        assert_eq!(cmd.spec.queue, "Main");
        assert_eq!(cmd.spec.source, "cli");
    }

    #[test]
    fn command_line_rejects_missing_and_unknown_switches() {
        assert!(parse_idm_command_line_string("/d https://x.test/a.zip /f").is_err());
        assert!(parse_idm_command_line_string("/d https://x.test/a.zip /wat 1").is_err());
        assert!(parse_idm_command_line_string("/p /tmp").is_err());
        assert!(parse_idm_command_line_string("/d javascript:alert(1)").is_err());
    }

    #[test]
    fn task_options_roundtrip() {
        let spec = IdmTaskSpec {
            url: "https://x.test/a.zip".into(),
            filename: "a.zip".into(),
            referrer: "https://x.test/".into(),
            cookies: "SID=1".into(),
            ..IdmTaskSpec::default()
        };
        let parsed = parse_idm_task_options(&spec.options_json()).unwrap();
        assert_eq!(parsed, spec);
        assert_eq!(
            parse_idm_task_options(r#"{"referrer":"https://x.test/"}"#)
                .unwrap()
                .referrer,
            "https://x.test/"
        );
        assert!(parse_idm_task_options("{}").is_none());
    }

    #[test]
    fn browser_message_dispatches_and_fetches_page() {
        let config = IdmConfig::default();
        let pong = handle_browser_message(r#"{"action":"ping"}"#, &config, "/tmp", |_| None);
        assert_eq!(pong["pong"], true);
        let download = handle_browser_message(
            r#"{"action":"download","url":"https://x.test/a.zip"}"#,
            &config,
            "/downloads",
            |_| None,
        );
        assert_eq!(download["accepted"], true);
        assert_eq!(download["tasks"][0]["filename"], "a.zip");
        let page = handle_browser_message(
            r#"{"action":"grabPage","pageUrl":"https://x.test/list"}"#,
            &config,
            "/downloads",
            |_| Some(r#"<title>List</title><a href="one.zip">1</a><a href="two.mp4">2</a>"#.into()),
        );
        assert_eq!(page["ok"], true);
        assert_eq!(page["count"], 2);
        assert_eq!(page["title"], "List");
        let failed = handle_browser_message(
            r#"{"action":"grabPage","pageUrl":"https://x.test/list"}"#,
            &config,
            "/downloads",
            |_| None,
        );
        assert_eq!(failed["ok"], false);
        let bad = handle_browser_message("{bad", &config, "/tmp", |_| None);
        assert_eq!(bad["ok"], false);
        assert!(
            parse_idm_task_options(&format!(r#"{{"idm":{{"url":"https://x.test/{BTIH}"}}}}"#))
                .is_some()
        );
    }
}
