//! 云析（YunX）下载策略纯逻辑：
//! - `ShareResolutionService` 的 defaultDirFid / downloadHeaders / 账号凭证取值
//! - `HttpRangePolicy`（Content-Range / Content-Disposition / 文件名 / 重试退避）
//! - `DigestUtil`（hex / sha256）
//!
//! 逐行移植自 YunX-Unified（AGPL-3.0-or-later，Copyright (C) 2026 CYQawa and YunX contributors）。

use std::collections::BTreeMap;

use once_cell::sync::Lazy;
use regex::Regex;
use sha2::{Digest, Sha256};

use super::detect::CloudPlatform;

// ---------------------------------------------------------------------------
// 上游常量（QuarkConstants / UCConstants / XunleiConstants / BaiduConstants /
// C139Constants / Pan123Constants / Pan115Constants / GuangYaConstants /
// ILanzouConstants / LanzouConstants / BaiduP2pSpec）
// ---------------------------------------------------------------------------

const QUARK_API_USER_AGENT: &str = "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) quark-cloud-drive/2.5.20 Chrome/100.0.4896.160 Electron/18.3.5.12-a038f7b798 Safari/537.36 Channel/pckk_other_ch";
const QUARK_DOWNLOAD_REFERER: &str = "https://pan.quark.cn/";

const UC_USER_AGENT: &str =
    "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/120.0.0.0 Safari/537.36";
const UC_GUEST_UA: &str = "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) uc-cloud-drive/2.5.20 Chrome/100.0.4896.160 Electron/18.3.5.4-b478491100 Safari/537.36 Channel/pckk_other_ch";
const UC_GUEST_SEC_CH_UA: &str = "\"Not=A?Brand\";v=\"99\", \"Chromium\";v=\"100\", \"Google Chrome\";v=\"100\"";
const UC_WEB_ORIGIN: &str = "https://drive.uc.cn";
const UC_DOWNLOAD_REFERER: &str = "https://drive.uc.cn/";

const XUNLEI_APP_UA: &str = "ANDROID-com.xunlei.downloadprovider/8.31.0.9726 netWorkType/5G appid/40 deviceName/Xiaomi_M2004j7ac deviceModel/M2004J7AC OSVersion/12 protocolVersion/301 platformVersion/10 sdkVersion/512000 Oauth2Client/0.9 (Linux 4_14_186-perf-gddfs8vbb238b) (JAVA 0)";

const BAIDU_UA_NETDISK: &str = "netdisk;12.24.6;piano;android-android;16;JSbridge4.4.0;jointBridge;1.1.0";
const BAIDU_UA_P2SP: &str = "netdisk;P2SP;3.0.20.242;netdisk;8.9.7.101;PC;PC-Windows;10.0.19045;WindowsBaiduYunGuanJia";
const BAIDU_P2P_PREFIX: &str = "baidu-p2p://";

const C139_PC_UA: &str =
    "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/120.0.0.0 Safari/537.36";

const PAN123_WEB_UA: &str =
    "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/127.0.0.0 Safari/537.36";
const PAN123_DOWNLOAD_REFERER: &str = "https://yun.123pan.cn/";

const PAN115_DOWNLOAD_REFERER: &str = "https://115.com/";
const PAN115_CLIENT_UA_VERSION_FALLBACK: &str = "36.0.1";

const GUANGYA_WEB_UA: &str =
    "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/131.0.0.0 Safari/537.36";
const GUANGYA_DOWNLOAD_REFERER: &str = "https://www.guangyapan.com/";

const ILANZOU_WEB_SITE: &str = "https://www.ilanzou.com";
const ILANZOU_WEB_UA: &str =
    "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/131.0.0.0 Safari/537.36";
const ILANZOU_DOWNLOAD_REFERER: &str = "https://www.ilanzou.com/";

const LANZOU_WEB_UA: &str =
    "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/131.0.0.0 Safari/537.36";
const LANZOU_DOWN_IP_COOKIE: &str = "down_ip=1";

fn pan115_client_ua() -> String {
    format!("Mozilla/5.0 115Browser/{PAN115_CLIENT_UA_VERSION_FALLBACK}")
}

pub fn baidu_is_p2p(url: &str) -> bool {
    url.starts_with(BAIDU_P2P_PREFIX)
}

pub fn merge_cookies(parts: &[&str]) -> String {
    parts
        .iter()
        .filter(|p| !p.trim().is_empty())
        .copied()
        .collect::<Vec<_>>()
        .join("; ")
}

/// 与 Android 原版 currentDefaultDirFid 保持一致（ShareResolutionService.defaultDirFid 1:1）。
pub fn default_dir_fid(platform: CloudPlatform) -> &'static str {
    match platform {
        CloudPlatform::Quark => "0",
        CloudPlatform::Uc => "0",
        CloudPlatform::Xunlei | CloudPlatform::C139 | CloudPlatform::Pan123 => "0",
        CloudPlatform::Baidu
        | CloudPlatform::Guangya
        | CloudPlatform::ILanzou
        | CloudPlatform::Lanzou
        | CloudPlatform::Github => "",
        CloudPlatform::Pan115 => "0",
    }
}

/// 平台下载请求头（从 ResolveViewModel.buildDownloadHeaders 1:1 移植）。
/// 含 Cookie 等敏感头，只允许交给下载层，不得写日志 / 历史。
pub fn download_headers(
    platform: CloudPlatform,
    credential: &str,
    download_url: &str,
    guest_cookie: &str,
) -> BTreeMap<String, String> {
    let mut out = BTreeMap::new();
    let mut put = |k: &str, v: &str| {
        if !v.is_empty() {
            out.insert(k.to_string(), v.to_string());
        }
    };
    let is_guest_link = !guest_cookie.trim().is_empty();
    match platform {
        CloudPlatform::Xunlei => put("User-Agent", XUNLEI_APP_UA),
        CloudPlatform::Baidu => {
            put("Cookie", credential);
            put(
                "User-Agent",
                if baidu_is_p2p(download_url) {
                    BAIDU_UA_P2SP
                } else {
                    BAIDU_UA_NETDISK
                },
            );
        }
        CloudPlatform::C139 => put("User-Agent", C139_PC_UA),
        CloudPlatform::Pan115 => {
            put("Cookie", &merge_cookies(&[credential, guest_cookie]));
            put("User-Agent", &pan115_client_ua());
            put("Referer", PAN115_DOWNLOAD_REFERER);
        }
        CloudPlatform::Pan123 => {
            put("User-Agent", PAN123_WEB_UA);
            put("Referer", PAN123_DOWNLOAD_REFERER);
        }
        CloudPlatform::Guangya => {
            put("User-Agent", GUANGYA_WEB_UA);
            put("Referer", GUANGYA_DOWNLOAD_REFERER);
        }
        CloudPlatform::ILanzou => {
            put("User-Agent", ILANZOU_WEB_UA);
            put("Referer", ILANZOU_DOWNLOAD_REFERER);
            put("Origin", ILANZOU_WEB_SITE);
        }
        CloudPlatform::Lanzou => {
            let origin = url_origin(download_url).unwrap_or_else(|| "https://pan.lanzoui.com".to_string());
            put("User-Agent", LANZOU_WEB_UA);
            put("Referer", &format!("{origin}/"));
            put("Cookie", LANZOU_DOWN_IP_COOKIE);
        }
        CloudPlatform::Uc => {
            if is_guest_link {
                put("Cookie", guest_cookie);
                put("User-Agent", UC_GUEST_UA);
                put("Sec-Ch-Ua", UC_GUEST_SEC_CH_UA);
                put("Referer", UC_DOWNLOAD_REFERER);
                put("Origin", UC_WEB_ORIGIN);
            } else {
                put("Cookie", credential);
                put("User-Agent", UC_USER_AGENT);
                put("Referer", UC_DOWNLOAD_REFERER);
                put("Origin", UC_WEB_ORIGIN);
            }
        }
        CloudPlatform::Quark => {
            if is_guest_link {
                put("Cookie", guest_cookie);
                put("User-Agent", QUARK_API_USER_AGENT);
                put("Referer", QUARK_DOWNLOAD_REFERER);
            } else {
                put("Cookie", credential);
                put("User-Agent", QUARK_API_USER_AGENT);
                put("Referer", QUARK_DOWNLOAD_REFERER);
            }
        }
        CloudPlatform::Github => {}
    }
    out
}

/// scheme://host（对应 Kotlin `URI(url)` 的 scheme + host）。
fn url_origin(url: &str) -> Option<String> {
    let parsed = url::Url::parse(url).ok()?;
    let host = parsed.host_str()?;
    Some(format!("{}://{}", parsed.scheme(), host))
}

// ---------------------------------------------------------------------------
// HttpRangePolicy
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ContentRange {
    pub start: u64,
    pub end: u64,
    pub total: Option<u64>,
}

static RANGE_RE: Lazy<Regex> = Lazy::new(|| Regex::new(r"(?i)^bytes\s+(\d+)-(\d+)/(\d+|\*)$").unwrap());
static UNSATISFIED_RE: Lazy<Regex> = Lazy::new(|| Regex::new(r"(?i)^bytes\s+\*/(\d+)$").unwrap());

/// 解析 `Content-Range: bytes start-end/total`（HttpRangePolicy.parse 1:1）。
pub fn parse_content_range(value: &str) -> Option<ContentRange> {
    let trimmed = value.trim();
    let caps = RANGE_RE.captures(trimmed)?;
    let start: u64 = caps.get(1)?.as_str().parse().ok()?;
    let end: u64 = caps.get(2)?.as_str().parse().ok()?;
    let total = match caps.get(3)?.as_str() {
        "*" => None,
        other => Some(other.parse::<u64>().ok()?),
    };
    if end < start || total.map(|t| end >= t).unwrap_or(false) {
        return None;
    }
    Some(ContentRange { start, end, total })
}

/// 416 响应的总长度（`Content-Range: bytes */N`）。
pub fn parse_unsatisfied_total(value: &str) -> Option<u64> {
    UNSATISFIED_RE
        .captures(value.trim())
        .and_then(|c| c.get(1))
        .and_then(|m| m.as_str().parse().ok())
}

pub fn content_range_matches(value: &str, requested_start: u64, requested_end: Option<u64>) -> bool {
    let Some(range) = parse_content_range(value) else {
        return false;
    };
    if range.start != requested_start {
        return false;
    }
    requested_end.map(|end| range.end == end).unwrap_or(true)
}

/// 服务器是否声明支持 Range（`Accept-Ranges: bytes` 或 206）。
pub fn accepts_ranges(accept_ranges_header: Option<&str>, status_code: u16) -> bool {
    accept_ranges_header
        .map(|h| h.to_ascii_lowercase().contains("bytes"))
        .unwrap_or(false)
        || status_code == 206
}

static FILE_NAME_STAR_RE: Lazy<Regex> = Lazy::new(|| Regex::new(r"(?i)filename\*\s*=\s*([^;]+)").unwrap());
static FILE_NAME_QUOTED_RE: Lazy<Regex> =
    Lazy::new(|| Regex::new(r#"(?i)filename\s*=\s*"((?:[^"\\]|\\.)*)""#).unwrap());
static FILE_NAME_PLAIN_RE: Lazy<Regex> = Lazy::new(|| Regex::new(r"(?i)filename\s*=\s*([^;\s]+)").unwrap());

fn url_decode(input: &str, charset: &str) -> Option<String> {
    let plus_fixed = input.replace('+', " ");
    let bytes = percent_encoding::percent_decode_str(&plus_fixed).collect::<Vec<u8>>();
    let normalized = charset.trim().to_ascii_lowercase();
    let decoded = match normalized.as_str() {
        "" | "utf-8" | "utf8" => String::from_utf8(bytes).ok()?,
        "iso-8859-1" | "latin1" | "latin-1" => bytes.iter().map(|&b| b as char).collect(),
        "gbk" | "gb2312" | "gb18030" => {
            let (text, _, _) = encoding_rs::GBK.decode(&bytes);
            text.to_string()
        }
        _ => String::from_utf8(bytes).ok()?,
    };
    Some(decoded)
}

/// 从 Content-Disposition 提取文件名：支持 `filename="a b.mp4"` 与 RFC 5987 `filename*=UTF-8''...`。
pub fn file_name_from_disposition(header: Option<&str>) -> Option<String> {
    let header = header?;
    if header.trim().is_empty() {
        return None;
    }
    if let Some(caps) = FILE_NAME_STAR_RE.captures(header) {
        let star = caps.get(1).map(|m| m.as_str().trim()).unwrap_or("");
        if !star.is_empty() {
            let value = star.trim_matches(|c| c == '"' || c == '\'');
            let (charset, encoded) = match value.split_once("''") {
                Some((cs, rest)) => {
                    let cs = cs.rsplit('\'').next().unwrap_or("").trim();
                    (if cs.is_empty() { "UTF-8" } else { cs }, rest)
                }
                None => ("UTF-8", value),
            };
            if let Some(decoded) = url_decode(encoded, charset) {
                if !decoded.trim().is_empty() {
                    return Some(decoded);
                }
            }
        }
    }
    let plain = FILE_NAME_QUOTED_RE
        .captures(header)
        .and_then(|c| c.get(1).map(|m| m.as_str().to_string()))
        .or_else(|| {
            FILE_NAME_PLAIN_RE
                .captures(header)
                .and_then(|c| c.get(1).map(|m| m.as_str().trim_matches('"').to_string()))
        });
    plain.map(|p| p.replace("\\\"", "\"")).filter(|p| !p.trim().is_empty())
}

/// 从 URL 提取最后一段路径作为文件名（去掉查询串 / 锚点，UTF-8 百分号解码）。
pub fn file_name_from_url(url: &str) -> Option<String> {
    let path = url.split('#').next().unwrap_or(url);
    let path = path.split('?').next().unwrap_or(path);
    let trimmed = path.trim_end_matches('/');
    let last = trimmed.rsplit('/').next().unwrap_or("");
    if last.trim().is_empty() {
        return None;
    }
    Some(url_decode(last, "UTF-8").unwrap_or_else(|| last.to_string()))
}

/// 失败重试退避（毫秒）：线性递增，最多 3 秒。
pub fn retry_delay_ms(attempt: i64) -> i64 {
    (500i64.saturating_mul(attempt.saturating_add(1))).min(3000)
}

// ---------------------------------------------------------------------------
// DigestUtil
// ---------------------------------------------------------------------------

pub fn hex(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for &b in bytes {
        out.push(HEX[(b >> 4) as usize] as char);
        out.push(HEX[(b & 0x0f) as usize] as char);
    }
    out
}

pub fn sha256_hex(bytes: &[u8]) -> String {
    let mut hasher = Sha256::new();
    hasher.update(bytes);
    hex(&hasher.finalize())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn download_headers_per_platform() {
        let q = download_headers(CloudPlatform::Quark, "tk=abc", "https://example.com/a", "");
        assert_eq!(q.get("Cookie").map(String::as_str), Some("tk=abc"));
        assert_eq!(q.get("Referer").map(String::as_str), Some("https://pan.quark.cn/"));
        assert!(!q.get("User-Agent").unwrap().is_empty());

        let uc_guest = download_headers(CloudPlatform::Uc, "", "https://example.com/a", "guest-tk=1");
        assert_eq!(uc_guest.get("Cookie").map(String::as_str), Some("guest-tk=1"));
        assert!(uc_guest.contains_key("Sec-Ch-Ua"));
        let uc_login = download_headers(CloudPlatform::Uc, "tk=login", "https://example.com/a", "");
        assert_eq!(uc_login.get("Cookie").map(String::as_str), Some("tk=login"));

        let xunlei = download_headers(CloudPlatform::Xunlei, "c=1", "https://example.com/a", "");
        assert_eq!(
            xunlei.keys().map(String::as_str).collect::<Vec<_>>(),
            vec!["User-Agent"]
        );

        let baidu = download_headers(CloudPlatform::Baidu, "BDUSS=1", "https://example.com/a", "");
        assert_eq!(baidu.get("Cookie").map(String::as_str), Some("BDUSS=1"));
        assert!(baidu.get("User-Agent").unwrap().contains("netdisk;12.24.6"));
        let baidu_p2p = download_headers(CloudPlatform::Baidu, "BDUSS=1", "baidu-p2p://abc", "");
        assert!(baidu_p2p.get("User-Agent").unwrap().contains("P2SP"));

        let c139 = download_headers(CloudPlatform::C139, "c=1", "https://example.com/a", "");
        assert_eq!(c139.keys().map(String::as_str).collect::<Vec<_>>(), vec!["User-Agent"]);

        let pan115 = download_headers(CloudPlatform::Pan115, "UID=1", "https://example.com/a", "");
        assert_eq!(pan115.get("Cookie").map(String::as_str), Some("UID=1"));
        assert_eq!(pan115.get("Referer").map(String::as_str), Some("https://115.com/"));
        assert_eq!(
            pan115.get("User-Agent").map(String::as_str),
            Some("Mozilla/5.0 115Browser/36.0.1")
        );

        let pan123 = download_headers(CloudPlatform::Pan123, "c=1", "https://example.com/a", "");
        assert!(!pan123.contains_key("Cookie"));
        assert!(pan123.get("Referer").unwrap().contains("123pan"));

        let guangya = download_headers(CloudPlatform::Guangya, "c=1", "https://example.com/a", "");
        assert!(guangya.get("Referer").unwrap().contains("guangyapan"));

        let ilanzou = download_headers(CloudPlatform::ILanzou, "c=1", "https://example.com/a", "");
        assert!(ilanzou.contains_key("Origin"));

        let lanzou = download_headers(CloudPlatform::Lanzou, "c=1", "https://example.com/a", "");
        assert_eq!(lanzou.get("Referer").map(String::as_str), Some("https://example.com/"));
        assert!(lanzou.contains_key("Cookie"));
    }

    #[test]
    fn default_dir_fids_stable() {
        assert_eq!(default_dir_fid(CloudPlatform::Quark), "0");
        assert_eq!(default_dir_fid(CloudPlatform::Uc), "0");
        assert_eq!(default_dir_fid(CloudPlatform::Xunlei), "0");
        assert_eq!(default_dir_fid(CloudPlatform::Baidu), "");
        assert_eq!(default_dir_fid(CloudPlatform::C139), "0");
        assert_eq!(default_dir_fid(CloudPlatform::Pan123), "0");
        assert_eq!(default_dir_fid(CloudPlatform::Pan115), "0");
        assert_eq!(default_dir_fid(CloudPlatform::Guangya), "");
        assert_eq!(default_dir_fid(CloudPlatform::ILanzou), "");
        assert_eq!(default_dir_fid(CloudPlatform::Lanzou), "");
    }

    #[test]
    fn content_range_policy() {
        let r = parse_content_range("bytes 0-99/1000").unwrap();
        assert_eq!((r.start, r.end, r.total), (0, 99, Some(1000)));
        assert_eq!(parse_content_range("bytes 0-99/*").unwrap().total, None);
        assert!(parse_content_range("bytes 10-5/100").is_none());
        assert!(parse_content_range("bytes 0-100/100").is_none());
        assert_eq!(parse_unsatisfied_total("bytes */12345"), Some(12345));
        assert!(content_range_matches("bytes 100-199/500", 100, Some(199)));
        assert!(!content_range_matches("bytes 100-199/500", 100, Some(200)));
        assert!(accepts_ranges(Some("bytes"), 200));
        assert!(accepts_ranges(None, 206));
        assert!(!accepts_ranges(Some("none"), 200));
        assert_eq!(retry_delay_ms(0), 500);
        assert_eq!(retry_delay_ms(5), 3000);
        assert_eq!(retry_delay_ms(100), 3000);
    }

    #[test]
    fn disposition_and_url_names() {
        assert_eq!(
            file_name_from_disposition(Some("attachment; filename=\"a b.mp4\"")).as_deref(),
            Some("a b.mp4")
        );
        assert_eq!(
            file_name_from_disposition(Some("attachment; filename*=UTF-8''%E4%B8%AD%E6%96%87.mp4")).as_deref(),
            Some("中文.mp4")
        );
        assert_eq!(
            file_name_from_disposition(Some("attachment; filename=plain.bin")).as_deref(),
            Some("plain.bin")
        );
        assert_eq!(file_name_from_disposition(Some("  ")), None);
        assert_eq!(
            file_name_from_url("https://cdn.example.com/a/%E6%BC%94%E7%A4%BA%20%E8%A7%86%E9%A2%91.mp4?x=1#k")
                .as_deref(),
            Some("演示 视频.mp4")
        );
        // 上游 HttpRangePolicy.fileNameFromUrl 先 trimEnd('/') 再 substringAfterLast('/')，
        // 因此根地址得到主机名而不是 null；此处保持 1:1。
        assert_eq!(
            file_name_from_url("https://cdn.example.com/").as_deref(),
            Some("cdn.example.com")
        );
        assert_eq!(hex(&[0, 15, 255]), "000fff");
        assert_eq!(
            sha256_hex(b"abc"),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
    }
}
