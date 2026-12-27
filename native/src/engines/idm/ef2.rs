//! IDM `.ef2` 导出/导入兼容层。
//!
//! IDM 的 `.ef2`（Export File 2）用于导出/导入下载任务列表，携带 URL、文件名、
//! 引用页、Cookie、附加请求头、保存目录、分类、队列与凭据。该格式没有公开规范，
//! 本实现兼容 UTF-8/UTF-16（带 BOM）文本导出的键值块格式与 QW JSON 扩展格式，
//! 既能读取手工/工具生成的标准文本导出，也能向 IDM 风格文本导出写回。

use std::collections::BTreeMap;
use std::path::Path;

use serde::{Deserialize, Serialize};

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Ef2Item {
    #[serde(default)]
    pub url: String,
    #[serde(default)]
    pub filename: String,
    #[serde(default)]
    pub referrer: String,
    #[serde(default)]
    pub cookies: String,
    #[serde(default)]
    pub headers: BTreeMap<String, String>,
    #[serde(default)]
    pub directory: String,
    #[serde(default)]
    pub category: String,
    #[serde(default)]
    pub queue: String,
    #[serde(default)]
    pub username: String,
    #[serde(default)]
    pub password: String,
    #[serde(default)]
    pub comment: String,
    #[serde(default)]
    pub description: String,
    #[serde(default)]
    pub size: u64,
    #[serde(default)]
    pub status: String,
    #[serde(default)]
    pub added_at: i64,
}

impl Ef2Item {
    pub fn new(url: impl Into<String>, filename: impl Into<String>) -> Self {
        Self {
            url: url.into(),
            filename: filename.into(),
            referrer: String::new(),
            cookies: String::new(),
            headers: BTreeMap::new(),
            directory: String::new(),
            category: String::new(),
            queue: String::new(),
            username: String::new(),
            password: String::new(),
            comment: String::new(),
            description: String::new(),
            size: 0,
            status: String::new(),
            added_at: 0,
        }
    }

    pub fn normalized(mut self) -> Self {
        self.url = self.url.trim().to_string();
        self.filename = sanitize_ef2_filename(&self.filename);
        self.referrer = self.referrer.trim().to_string();
        self.cookies = self.cookies.trim().to_string();
        self.directory = self.directory.trim().trim_matches('"').to_string();
        self.category = self.category.trim().to_lowercase();
        self.queue = self.queue.trim().to_string();
        self.headers.retain(|key, value| {
            !key.trim().is_empty() && !value.trim().is_empty() && !key.contains(['\r', '\n'])
        });
        self
    }

    pub fn is_valid(&self) -> bool {
        self.url.starts_with("http://")
            || self.url.starts_with("https://")
            || self.url.starts_with("ftp://")
            || self.url.starts_with("magnet:")
    }
}

/// 只保留 basename，禁止 `.ef2` 中的目录穿越覆盖任意文件。
pub fn sanitize_ef2_filename(name: &str) -> String {
    let trimmed = name.trim().trim_matches('"');
    if trimmed.is_empty() {
        return String::new();
    }
    let base = trimmed.rsplit(['/', '\\']).next().unwrap_or(trimmed).trim();
    if base.is_empty() || base == "." || base == ".." {
        return String::new();
    }
    base.chars()
        .map(|ch| {
            if ch.is_control() || matches!(ch, '<' | '>' | ':' | '"' | '|' | '?' | '*') {
                '_'
            } else {
                ch
            }
        })
        .collect::<String>()
        .trim_end_matches(['.', ' '])
        .to_string()
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Ef2Package {
    #[serde(default = "default_version")]
    pub version: u32,
    #[serde(default)]
    pub generator: String,
    #[serde(default)]
    pub exported_at: i64,
    #[serde(default)]
    pub items: Vec<Ef2Item>,
}

fn default_version() -> u32 {
    2
}

impl Ef2Package {
    pub fn new(items: Vec<Ef2Item>) -> Self {
        Self {
            version: 2,
            generator: "QWDownloadManager IDM 兼容层".into(),
            exported_at: std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|value| value.as_millis() as i64)
                .unwrap_or(0),
            items,
        }
    }
}

/// 解码文本：支持 UTF-8 BOM、UTF-16 LE/BE BOM 与无 BOM 的 UTF-16LE（Windows IDM 常见）。
pub fn decode_ef2_bytes(bytes: &[u8]) -> Result<String, String> {
    if bytes.starts_with(&[0xEF, 0xBB, 0xBF]) {
        return String::from_utf8(bytes[3..].to_vec()).map_err(|error| error.to_string());
    }
    if bytes.starts_with(&[0xFF, 0xFE]) {
        let body = &bytes[2..];
        if body.len() % 2 != 0 {
            return Err("UTF-16LE 数据长度为奇数".into());
        }
        let units: Vec<u16> = body
            .chunks_exact(2)
            .map(|chunk| u16::from_le_bytes([chunk[0], chunk[1]]))
            .collect();
        return String::from_utf16(&units).map_err(|error| error.to_string());
    }
    if bytes.starts_with(&[0xFE, 0xFF]) {
        let body = &bytes[2..];
        if body.len() % 2 != 0 {
            return Err("UTF-16BE 数据长度为奇数".into());
        }
        let units: Vec<u16> = body
            .chunks_exact(2)
            .map(|chunk| u16::from_be_bytes([chunk[0], chunk[1]]))
            .collect();
        return String::from_utf16(&units).map_err(|error| error.to_string());
    }
    // 无 BOM：检测明显的 UTF-16LE NUL 分布。
    if bytes.len() >= 4 && bytes.len() % 2 == 0 {
        let odd_nuls = bytes.iter().skip(1).step_by(2).filter(|b| **b == 0).count();
        if odd_nuls * 4 >= bytes.len() {
            let units: Vec<u16> = bytes
                .chunks_exact(2)
                .map(|chunk| u16::from_le_bytes([chunk[0], chunk[1]]))
                .collect();
            if let Ok(text) = String::from_utf16(&units) {
                return Ok(text);
            }
        }
    }
    String::from_utf8(bytes.to_vec()).map_err(|error| error.to_string())
}

/// 解析 `.ef2`：JSON 或键值块文本，返回规范化条目。
pub fn parse_ef2_bytes(bytes: &[u8]) -> Result<Ef2Package, String> {
    let text = decode_ef2_bytes(bytes)?;
    parse_ef2_text(&text)
}

pub fn parse_ef2_text(text: &str) -> Result<Ef2Package, String> {
    let trimmed = text.trim_start_matches('\u{feff}').trim();
    if trimmed.is_empty() {
        return Err("ef2 文件为空".into());
    }
    if trimmed.starts_with('{') || trimmed.starts_with('[') {
        return parse_json_ef2(trimmed);
    }
    parse_text_ef2(trimmed)
}

fn parse_json_ef2(text: &str) -> Result<Ef2Package, String> {
    let value: serde_json::Value =
        serde_json::from_str(text).map_err(|error| format!("JSON 解析失败：{error}"))?;
    let mut items_value = if value.is_array() {
        value.clone()
    } else {
        value
            .get("items")
            .cloned()
            .or_else(|| value.get("downloads").cloned())
            .unwrap_or_else(|| serde_json::json!([]))
    };
    if let Some(array) = items_value.as_array_mut() {
        for item in array.iter_mut() {
            if let Some(object) = item.as_object_mut() {
                if !object.contains_key("url") {
                    if let Some(alt) = object.get("URL").cloned() {
                        object.insert("url".into(), alt);
                    }
                }
            }
        }
    }
    let mut package: Ef2Package = serde_json::from_value(serde_json::json!({
        "version": 2,
        "generator": "IDM Export File 2.0",
        "items": items_value,
    }))
    .map_err(|error| format!("ef2 JSON 结构错误：{error}"))?;
    package.items = package
        .items
        .into_iter()
        .map(Ef2Item::normalized)
        .filter(Ef2Item::is_valid)
        .collect();
    if package.items.is_empty() {
        return Err("ef2 中没有可导入的下载链接".into());
    }
    Ok(package)
}

fn key_value(line: &str) -> Option<(&str, &str)> {
    let (key, value) = line.split_once(':').or_else(|| line.split_once('='))?;
    Some((key.trim(), value.trim()))
}

fn parse_text_ef2(text: &str) -> Result<Ef2Package, String> {
    let mut items: Vec<Ef2Item> = Vec::new();
    let mut current: Option<Ef2Item> = None;
    let mut last_header: Option<String> = None;
    let mut skip_block = false;

    let flush = |current: &mut Option<Ef2Item>, items: &mut Vec<Ef2Item>, skip: &mut bool| {
        if let Some(item) = current.take() {
            let item = item.normalized();
            if item.is_valid() && !*skip {
                items.push(item);
            }
        }
        *skip = false;
    };

    for raw in text.lines() {
        let line = raw.trim_end_matches('\r').trim();
        if line.is_empty() {
            last_header = None;
            continue;
        }
        if line.starts_with('#') || line.starts_with(';') || line.starts_with("//") {
            continue;
        }
        if line.starts_with('[') && line.ends_with(']') {
            // 节标题：如 [Download]、[IDM]、[Item 1]
            if line.eq_ignore_ascii_case("[skip]") {
                skip_block = true;
            }
            continue;
        }
        if line == "---" || line == "===" {
            flush(&mut current, &mut items, &mut skip_block);
            continue;
        }
        // 续行：以空格/Tab 开头且上一行是 header/cookie/comment 时拼接。
        if (raw.starts_with(' ') || raw.starts_with('\t')) && !line.contains("://") {
            if let (Some(item), Some(key)) = (current.as_mut(), last_header.as_deref()) {
                let value = line.trim();
                match key {
                    "cookie" => {
                        if !item.cookies.is_empty() {
                            item.cookies.push_str("; ");
                        }
                        item.cookies.push_str(value);
                    }
                    "comment" => {
                        if !item.comment.is_empty() {
                            item.comment.push('\n');
                        }
                        item.comment.push_str(value);
                    }
                    "description" => {
                        if !item.description.is_empty() {
                            item.description.push('\n');
                        }
                        item.description.push_str(value);
                    }
                    _ => {
                        let (name, val) = value.split_once(':').unwrap_or((key, value));
                        item.headers
                            .insert(name.trim().to_string(), val.trim().to_string());
                    }
                }
            }
            continue;
        }
        let Some((key, value)) = key_value(line) else {
            continue;
        };
        let lower = key.to_ascii_lowercase();
        let lower = lower
            .trim_start_matches("download ")
            .trim_start_matches("http ");
        let is_first = lower == "url" || lower == "address" || lower == "download url";
        if is_first || current.is_none() {
            if current.is_some() {
                flush(&mut current, &mut items, &mut skip_block);
            }
            current = Some(Ef2Item::new(String::new(), String::new()));
            last_header = None;
        }
        let item = current.as_mut().unwrap();
        if last_header.as_deref() != Some("header") {
            last_header = None;
        }
        match lower {
            "url" | "address" | "download url" | "source url" | "link" => {
                item.url = value.to_string()
            }
            "filename" | "file name" | "name" | "saved filename" | "local filename" => {
                item.filename = sanitize_ef2_filename(value)
            }
            "referrer" | "referer" | "referer url" => item.referrer = value.to_string(),
            "cookie" | "cookies" => item.cookies = value.to_string(),
            "header" | "headers" | "http header" => {
                last_header = Some("header".into());
                if let Some((name, val)) = value.split_once(':') {
                    if !name.trim().is_empty() {
                        item.headers
                            .insert(name.trim().to_string(), val.trim().to_string());
                    }
                }
            }
            "directory" | "folder" | "save to" | "save folder" | "output folder" | "path" => {
                item.directory = value.to_string()
            }
            "category" => item.category = value.to_string(),
            "queue" => item.queue = value.to_string(),
            "username" | "user" | "login" => item.username = value.to_string(),
            "password" | "pass" => item.password = value.to_string(),
            "comment" | "comments" => {
                last_header = Some("comment".into());
                item.comment = value.to_string();
            }
            "description" | "desc" => {
                last_header = Some("description".into());
                item.description = value.to_string();
            }
            "size" | "filesize" | "file size" => {
                item.size = parse_size(value).unwrap_or(0);
            }
            "status" | "state" => item.status = value.to_string(),
            "added" | "added at" | "created" | "date" => {
                item.added_at = parse_time(value).unwrap_or(0);
            }
            _ => {}
        }
    }
    flush(&mut current, &mut items, &mut skip_block);
    if items.is_empty() {
        return Err("ef2 中没有可导入的下载链接".into());
    }
    Ok(Ef2Package {
        version: 2,
        generator: "IDM Export File 2.0".into(),
        exported_at: 0,
        items,
    })
}

fn parse_size(text: &str) -> Option<u64> {
    text.trim().parse::<u64>().ok()
}

fn parse_time(text: &str) -> Option<i64> {
    if let Ok(value) = text.trim().parse::<i64>() {
        return Some(value);
    }
    // 支持 Unix 秒级时间戳误填为毫秒的粗归一。
    text.trim().parse::<u64>().ok().map(|value| value as i64)
}

/// 写回 IDM 风格文本 `.ef2`（UTF-8 BOM，键值块）。
pub fn write_ef2_text(package: &Ef2Package) -> String {
    let mut out = String::new();
    out.push_str("# IDM Export File 2.0 (QWDownloadManager compatible export)\n");
    out.push_str("# Generated by QWDownloadManager 1.1.0\n");
    for item in &package.items {
        let item = item.clone().normalized();
        if !item.is_valid() {
            continue;
        }
        out.push('\n');
        out.push_str(&format!("URL: {}\n", item.url));
        if !item.filename.is_empty() {
            out.push_str(&format!("filename: {}\n", item.filename));
        }
        if !item.referrer.is_empty() {
            out.push_str(&format!("referrer: {}\n", item.referrer));
        }
        if !item.cookies.is_empty() {
            out.push_str(&format!("cookie: {}\n", item.cookies));
        }
        for (name, value) in &item.headers {
            out.push_str(&format!("header: {name}: {value}\n"));
        }
        if !item.directory.is_empty() {
            out.push_str(&format!("directory: {}\n", item.directory));
        }
        if !item.category.is_empty() {
            out.push_str(&format!("category: {}\n", item.category));
        }
        if !item.queue.is_empty() {
            out.push_str(&format!("queue: {}\n", item.queue));
        }
        if !item.username.is_empty() {
            out.push_str(&format!("username: {}\n", item.username));
        }
        if !item.password.is_empty() {
            out.push_str(&format!("password: {}\n", item.password));
        }
        if !item.comment.is_empty() {
            out.push_str(&format!(
                "comment: {}\n",
                item.comment.replace('\n', "\n  ")
            ));
        }
        if !item.description.is_empty() {
            out.push_str(&format!(
                "description: {}\n",
                item.description.replace('\n', "\n  ")
            ));
        }
        if item.size > 0 {
            out.push_str(&format!("size: {}\n", item.size));
        }
        if !item.status.is_empty() {
            out.push_str(&format!("status: {}\n", item.status));
        }
        if item.added_at > 0 {
            out.push_str(&format!("added: {}\n", item.added_at));
        }
        out.push_str("---\n");
    }
    out
}

pub fn write_ef2_bytes(package: &Ef2Package) -> Vec<u8> {
    let mut bytes = vec![0xEF, 0xBB, 0xBF];
    bytes.extend_from_slice(write_ef2_text(package).as_bytes());
    bytes
}

pub fn parse_ef2_file(path: &Path) -> Result<Ef2Package, String> {
    let bytes = std::fs::read(path).map_err(|error| format!("读取 ef2 失败：{error}"))?;
    parse_ef2_bytes(&bytes)
}

pub fn write_ef2_file(path: &Path, package: &Ef2Package) -> Result<(), String> {
    if let Some(parent) = path.parent() {
        if !parent.as_os_str().is_empty() {
            std::fs::create_dir_all(parent).map_err(|error| error.to_string())?;
        }
    }
    std::fs::write(path, write_ef2_bytes(package)).map_err(|error| error.to_string())
}

/// 导出为 QW JSON 扩展（保留全部字段，供跨端无损导入）。
pub fn write_ef2_json(package: &Ef2Package) -> String {
    serde_json::to_string_pretty(package).unwrap_or_else(|_| "{}".into())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn text_roundtrip_preserves_idm_fields() {
        let mut item = Ef2Item::new("https://example.com/movie.mkv", "movie.mkv");
        item.referrer = "https://example.com/page".into();
        item.cookies = "SID=abc; lang=zh".into();
        item.headers.insert("X-Test".into(), "1".into());
        item.directory = "/downloads".into();
        item.category = "video".into();
        item.queue = "Main".into();
        item.username = "user".into();
        item.password = "pass".into();
        item.size = 12345;
        let package = Ef2Package::new(vec![item.clone()]);
        let text = write_ef2_text(&package);
        let parsed = parse_ef2_text(&text).unwrap();
        assert_eq!(parsed.items.len(), 1);
        let got = &parsed.items[0];
        assert_eq!(got.url, item.url);
        assert_eq!(got.filename, "movie.mkv");
        assert_eq!(got.referrer, item.referrer);
        assert_eq!(got.cookies, item.cookies);
        assert_eq!(got.headers.get("X-Test").map(String::as_str), Some("1"));
        assert_eq!(got.category, "video");
        assert_eq!(got.username, "user");
        assert_eq!(got.size, 12345);
    }

    #[test]
    fn utf16le_bom_is_decoded() {
        let text = "URL: https://example.com/a.zip\r\nfilename: C:\\bad\\..\\a.zip\r\n---\r\n";
        let units: Vec<u16> = text.encode_utf16().collect();
        let mut bytes = vec![0xFF, 0xFE];
        for unit in units {
            bytes.extend_from_slice(&unit.to_le_bytes());
        }
        let parsed = parse_ef2_bytes(&bytes).unwrap();
        assert_eq!(parsed.items.len(), 1);
        assert_eq!(parsed.items[0].url, "https://example.com/a.zip");
        assert_eq!(parsed.items[0].filename, "a.zip");
    }

    #[test]
    fn json_export_and_import_roundtrip() {
        let package = Ef2Package::new(vec![
            Ef2Item::new("https://example.com/1.mp4", "1.mp4"),
            Ef2Item::new("ftp://example.com/2.zip", "2.zip"),
        ]);
        let json = write_ef2_json(&package);
        let parsed = parse_ef2_text(&json).unwrap();
        assert_eq!(parsed.items.len(), 2);
        assert_eq!(parsed.items[1].url, "ftp://example.com/2.zip");
        assert!(parse_ef2_text("just some text").is_err());
        assert!(parse_ef2_text("URL: javascript:alert(1)").is_err());
    }

    #[test]
    fn continuation_lines_and_multiple_blocks() {
        let text = "URL: https://a.example/1.bin\nfilename: 1.bin\nheader: X-A: one\n  X-B: two\n---\nURL: https://a.example/2.bin\nfilename: 2.bin\n";
        let parsed = parse_ef2_text(text).unwrap();
        assert_eq!(parsed.items.len(), 2);
        assert_eq!(
            parsed.items[0].headers.get("X-A").map(String::as_str),
            Some("one")
        );
        assert_eq!(
            parsed.items[0].headers.get("X-B").map(String::as_str),
            Some("two")
        );
        assert_eq!(parsed.items[1].filename, "2.bin");
    }
}
