//! 云析（YunX）输入识别：网盘分享 / 视频链接 / 口令 / 直链。
//!
//! 逐行移植自 YunX-Unified（AGPL-3.0-or-later，Copyright (C) 2026 CYQawa and YunX contributors）：
//! - `core/.../parse/InputDetection.kt`（LinkInputDetector / CloudPlatform / VideoSite / DetectedInput）
//! - `core/.../legacy/data/network/ShareLinkParser.kt`
//! - `core/.../legacy/data/network/C139Kouling.kt`（C139KoulingParser）
//! - `core/.../legacy/data/network/XunleiKouling.kt`
//! - `core/.../legacy/data/network/StarSeaApi.kt`（looksLikeCommand）
//! - `core/.../legacy/data/network/video/VideoLinkParser.kt`
//! - `core/.../cloud/LinkTextParser.kt`
//!
//! 纯逻辑、不联网；正则、匹配顺序、尾标点裁剪与两侧保持 1:1。

use once_cell::sync::Lazy;
use regex::Regex;
use serde_json::{json, Value};

/// 网盘平台（含 GitHub；10 平台枚举与旧版 SharePlatform 对齐）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum CloudPlatform {
    Quark,
    Uc,
    Xunlei,
    Baidu,
    C139,
    Pan123,
    Pan115,
    Guangya,
    ILanzou,
    Lanzou,
    Github,
}

impl CloudPlatform {
    pub const ALL: [CloudPlatform; 11] = [
        CloudPlatform::Quark,
        CloudPlatform::Uc,
        CloudPlatform::Xunlei,
        CloudPlatform::Baidu,
        CloudPlatform::C139,
        CloudPlatform::Pan123,
        CloudPlatform::Pan115,
        CloudPlatform::Guangya,
        CloudPlatform::ILanzou,
        CloudPlatform::Lanzou,
        CloudPlatform::Github,
    ];

    pub fn key(self) -> &'static str {
        match self {
            CloudPlatform::Quark => "quark",
            CloudPlatform::Uc => "uc",
            CloudPlatform::Xunlei => "xunlei",
            CloudPlatform::Baidu => "baidu",
            CloudPlatform::C139 => "c139",
            CloudPlatform::Pan123 => "pan123",
            CloudPlatform::Pan115 => "pan115",
            CloudPlatform::Guangya => "guangya",
            CloudPlatform::ILanzou => "ilanzou",
            CloudPlatform::Lanzou => "lanzou",
            CloudPlatform::Github => "github",
        }
    }

    /// 与 YunX `AppStrings` 的中文展示名保持一致。
    pub fn display_name(self) -> &'static str {
        match self {
            CloudPlatform::Quark => "夸克网盘",
            CloudPlatform::Uc => "UC 网盘",
            CloudPlatform::Xunlei => "迅雷网盘",
            CloudPlatform::Baidu => "百度网盘",
            CloudPlatform::C139 => "139 网盘",
            CloudPlatform::Pan123 => "123 云盘",
            CloudPlatform::Pan115 => "115 网盘",
            CloudPlatform::Guangya => "光鸭云盘",
            CloudPlatform::ILanzou => "蓝奏云优享版",
            CloudPlatform::Lanzou => "蓝奏云",
            CloudPlatform::Github => "GitHub",
        }
    }

    /// 10 个云析网盘平台（GitHub 归桌面端流 2，不在 parse.CloudPlatform 枚举内）。
    pub fn is_yunx_cloud(self) -> bool {
        !matches!(self, CloudPlatform::Github)
    }

    pub fn from_key(key: &str) -> Option<CloudPlatform> {
        let lower = key.trim().to_ascii_lowercase();
        CloudPlatform::ALL
            .into_iter()
            .find(|p| p.key().eq_ignore_ascii_case(&lower))
    }
}

/// 视频/内容平台（8 个，含微信公众平台）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum VideoSite {
    Douyin,
    Xhs,
    Kuaishou,
    Weibo,
    Acfun,
    Bilibili,
    Pixiv,
    WechatMp,
}

impl VideoSite {
    pub const ALL: [VideoSite; 8] = [
        VideoSite::Douyin,
        VideoSite::Xhs,
        VideoSite::Kuaishou,
        VideoSite::Weibo,
        VideoSite::Acfun,
        VideoSite::Bilibili,
        VideoSite::Pixiv,
        VideoSite::WechatMp,
    ];

    pub fn key(self) -> &'static str {
        match self {
            VideoSite::Douyin => "douyin",
            VideoSite::Xhs => "xhs",
            VideoSite::Kuaishou => "kuaishou",
            VideoSite::Weibo => "weibo",
            VideoSite::Acfun => "acfun",
            VideoSite::Bilibili => "bilibili",
            VideoSite::Pixiv => "pixiv",
            VideoSite::WechatMp => "wechat_mp",
        }
    }

    pub fn display_name(self) -> &'static str {
        match self {
            VideoSite::Douyin => "抖音",
            VideoSite::Xhs => "小红书",
            VideoSite::Kuaishou => "快手",
            VideoSite::Weibo => "微博",
            VideoSite::Acfun => "AcFun",
            VideoSite::Bilibili => "哔哩哔哩",
            VideoSite::Pixiv => "Pixiv",
            VideoSite::WechatMp => "微信公众号",
        }
    }

    pub fn from_key(key: &str) -> Option<VideoSite> {
        let lower = key.trim().to_ascii_lowercase();
        VideoSite::ALL
            .into_iter()
            .find(|s| s.key().eq_ignore_ascii_case(&lower))
    }
}

/// 网盘链接解析结果：share_id + 提取码 + 平台。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParsedShare {
    pub share_id: String,
    pub pwd: Option<String>,
    pub platform: CloudPlatform,
}

/// 视频链接识别结果。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DetectedVideoLink {
    pub platform: VideoSite,
    pub kind: String,
    pub id: String,
    pub url: String,
    pub is_short_link: bool,
}

/// 输入识别结果（与 Kotlin `DetectedInput` 对应）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DetectedInput {
    CloudShare {
        platform: CloudPlatform,
        share_id: String,
        pwd: Option<String>,
        url: String,
        raw_text: String,
    },
    Video {
        site: VideoSite,
        kind: String,
        id: String,
        url: String,
        is_short_link: bool,
        raw_text: String,
    },
    C139Kouling {
        code: String,
        code_type: i32,
        password: String,
        raw_text: String,
    },
    XunleiKouling {
        keyword: String,
        raw_text: String,
    },
    StarSeaCommand {
        raw_text: String,
    },
    DirectUrl {
        url: String,
        file_name: String,
        mime: Option<String>,
        raw_text: String,
    },
    Unrecognized {
        raw_text: String,
    },
}

impl DetectedInput {
    pub fn raw_text(&self) -> &str {
        match self {
            DetectedInput::CloudShare { raw_text, .. }
            | DetectedInput::Video { raw_text, .. }
            | DetectedInput::C139Kouling { raw_text, .. }
            | DetectedInput::XunleiKouling { raw_text, .. }
            | DetectedInput::StarSeaCommand { raw_text }
            | DetectedInput::DirectUrl { raw_text, .. }
            | DetectedInput::Unrecognized { raw_text } => raw_text,
        }
    }

    /// 稳定的类别标识（供 FFI / Flutter 分支用，命名与 Kotlin sealed class 对应）。
    pub fn kind_key(&self) -> &'static str {
        match self {
            DetectedInput::CloudShare { .. } => "cloudShare",
            DetectedInput::Video { .. } => "video",
            DetectedInput::C139Kouling { .. } => "c139Kouling",
            DetectedInput::XunleiKouling { .. } => "xunleiKouling",
            DetectedInput::StarSeaCommand { .. } => "starSeaCommand",
            DetectedInput::DirectUrl { .. } => "directUrl",
            DetectedInput::Unrecognized { .. } => "unrecognized",
        }
    }

    pub fn to_json(&self) -> Value {
        match self {
            DetectedInput::CloudShare {
                platform,
                share_id,
                pwd,
                url,
                raw_text,
            } => json!({
                "kind": "cloudShare",
                "kindLabel": "网盘分享",
                "rawText": raw_text,
                "platform": platform.key(),
                "platformName": platform.display_name(),
                "shareId": share_id,
                "pwd": pwd.clone().unwrap_or_default(),
                "url": url,
            }),
            DetectedInput::Video {
                site,
                kind,
                id,
                url,
                is_short_link,
                raw_text,
            } => json!({
                "kind": "video",
                "kindLabel": "视频链接",
                "rawText": raw_text,
                "site": site.key(),
                "siteName": site.display_name(),
                "videoKind": kind,
                "id": id,
                "url": url,
                "isShortLink": is_short_link,
            }),
            DetectedInput::C139Kouling {
                code,
                code_type,
                password,
                raw_text,
            } => json!({
                "kind": "c139Kouling",
                "kindLabel": "139 口令",
                "rawText": raw_text,
                "code": code,
                "codeType": code_type,
                "password": password,
            }),
            DetectedInput::XunleiKouling { keyword, raw_text } => json!({
                "kind": "xunleiKouling",
                "kindLabel": "迅雷口令",
                "rawText": raw_text,
                "keyword": keyword,
            }),
            DetectedInput::StarSeaCommand { raw_text } => json!({
                "kind": "starSeaCommand",
                "kindLabel": "星海口令",
                "rawText": raw_text,
            }),
            DetectedInput::DirectUrl {
                url,
                file_name,
                mime,
                raw_text,
            } => json!({
                "kind": "directUrl",
                "kindLabel": "直链",
                "rawText": raw_text,
                "url": url,
                "fileName": file_name,
                "mime": mime.clone().unwrap_or_default(),
            }),
            DetectedInput::Unrecognized { raw_text } => json!({
                "kind": "unrecognized",
                "kindLabel": "未识别",
                "rawText": raw_text,
            }),
        }
    }
}

// ---------------------------------------------------------------------------
// 共享正则（对应 Kotlin 各 object 中的 private val）
// ---------------------------------------------------------------------------

static URL_RE: Lazy<Regex> = Lazy::new(|| Regex::new(r"https?://[^\s]+").unwrap());
static URL_NO_QUOTES_RE: Lazy<Regex> = Lazy::new(|| Regex::new(r#"(?i)https?://[^\s<>"']+"#).unwrap());

const SHARE_TRAILING: &[char] = &['。', '，', ',', '；', ';', ')', ']', '}', '"', '\''];
const DETECT_TRAILING: &[char] = &[
    '。', '，', ',', '；', ';', ')', ']', '}', '"', '\'', '、', '！', '？', '…',
];

// 分享链接（ShareLinkParser.kt）
static QUARK_SHARE_ID_RE: Lazy<Regex> = Lazy::new(|| Regex::new(r"(?i)pan\.quark\.cn/s/([A-Za-z0-9]+)").unwrap());
static UC_SHARE_ID_RE: Lazy<Regex> = Lazy::new(|| Regex::new(r"(?i)drive\.uc\.cn/s/([A-Za-z0-9]+)").unwrap());
static XUNLEI_SHARE_ID_RE: Lazy<Regex> = Lazy::new(|| Regex::new(r"(?i)pan\.xunlei\.com/s/([A-Za-z0-9_-]+)").unwrap());
static BAIDU_SHARE_ID_RE: Lazy<Regex> = Lazy::new(|| Regex::new(r"(?i)pan\.baidu\.com/s/(1[A-Za-z0-9_-]+)").unwrap());
static C139_SHARE_ID_RE: Lazy<Regex> =
    Lazy::new(|| Regex::new(r"(?i)yun\.139\.com/shareweb/.*?/w/i/([A-Za-z0-9_-]+)").unwrap());
static PAN123_SHARE_ID_RE: Lazy<Regex> =
    Lazy::new(|| Regex::new(r"(?i)123(?:865|pan)\.(?:com|cn)/s/([A-Za-z0-9]+-[A-Za-z0-9]+)").unwrap());
static PAN123_SHARE_SUB_RE: Lazy<Regex> =
    Lazy::new(|| Regex::new(r"(?i)share\.123pan\.cn/123pan/([A-Za-z0-9-]+)").unwrap());
static PAN123_SRR_RE: Lazy<Regex> = Lazy::new(|| Regex::new(r"(?i)api/srr\?sk=([A-Za-z0-9-]+)").unwrap());
static PAN115_SHARE_ID_RE: Lazy<Regex> =
    Lazy::new(|| Regex::new(r"(?i)115(?:cdn|rc)?\.com/s/(sw[A-Za-z0-9]+)").unwrap());
static PAN115_COMMAND_RE: Lazy<Regex> =
    Lazy::new(|| Regex::new(r"(?i)115(?:cdn|rc)?\.com/(sw[A-Za-z0-9]{8,})-([A-Za-z0-9]{4,8})").unwrap());
static PAN115_PASSWORD_IN_URL_RE: Lazy<Regex> = Lazy::new(|| Regex::new(r"[?&]password=([A-Za-z0-9]+)").unwrap());
static GUANGYA_SHARE_ID_RE: Lazy<Regex> = Lazy::new(|| Regex::new(r"(?i)guangyapan\.com/s/([A-Za-z0-9_-]+)").unwrap());
static ILANZOU_SHARE_ID_RE: Lazy<Regex> =
    Lazy::new(|| Regex::new(r"(?i)(?:^|[/.])ilanzou\.(?:com|net|org|cn)/s/([A-Za-z0-9_-]+)").unwrap());
static LANZOU_SHARE_ID_RE: Lazy<Regex> = Lazy::new(|| {
    Regex::new(r"(?i)(?:^|[/.])(?:lanzou[a-z0-9-]*|lan[zs]o[ux]|lanzn)\.(?:com|net|org|cn)/([A-Za-z0-9]+)").unwrap()
});
static PWD_IN_LANZOU_URL_RE: Lazy<Regex> =
    Lazy::new(|| Regex::new(r"(?i)[?&](?:pwd|pass|passcode|password)=([A-Za-z0-9]+)").unwrap());
static PWD_IN_URL_RE: Lazy<Regex> = Lazy::new(|| Regex::new(r"[?&]pwd=([A-Za-z0-9]+)").unwrap());
static PWD_IN_TEXT_RE: Lazy<Regex> =
    Lazy::new(|| Regex::new(r"(?:提取码|访问码|密码)[：:]\s*([A-Za-z0-9]{4,8})").unwrap());

// 139 口令（C139Kouling.kt）
static C139_COMMAND_RE: Lazy<Regex> = Lazy::new(|| Regex::new(r"/\*([\p{L}\p{N}_-]{1,64}):/").unwrap());
static C139_EXPLICIT_PASSWORD_RE: Lazy<Regex> =
    Lazy::new(|| Regex::new(r"(?i)(?:提取码|访问码|密码)\s*[：:]\s*([A-Za-z0-9]{4,8})").unwrap());

fn first_group(re: &Regex, text: &str) -> Option<String> {
    re.captures(text)
        .and_then(|caps| caps.get(1))
        .map(|m| m.as_str().to_string())
}

fn extract_share_url(text: &str) -> Option<String> {
    URL_RE
        .find(text.trim())
        .map(|m| m.as_str().trim_end_matches(|c| SHARE_TRAILING.contains(&c)).to_string())
}

/// 从整段分享文案里取首个 http(s) 链接并去掉尾部标点（LinkInputDetector.extractFirstUrl）。
pub fn extract_first_url(text: &str) -> Option<String> {
    URL_RE.find(text).map(|m| {
        m.as_str()
            .trim_end_matches(|c| DETECT_TRAILING.contains(&c))
            .to_string()
    })
}

fn pwd_from_url_or_text(url: &str, text: &str) -> Option<String> {
    first_group(&PWD_IN_URL_RE, url).or_else(|| first_group(&PWD_IN_TEXT_RE, text))
}

fn pwd_from_lanzou(url: &str, text: &str) -> Option<String> {
    first_group(&PWD_IN_LANZOU_URL_RE, url).or_else(|| first_group(&PWD_IN_TEXT_RE, text))
}

/// 从分享链接或整段分享文案中提取 share_id 与提取码（ShareLinkParser.parse 1:1）。
pub fn parse_share(text: &str) -> Option<ParsedShare> {
    let url = extract_share_url(text)?;

    if let Some(sid) = first_group(&QUARK_SHARE_ID_RE, &url) {
        return Some(ParsedShare {
            share_id: sid,
            pwd: pwd_from_url_or_text(&url, text),
            platform: CloudPlatform::Quark,
        });
    }
    if let Some(sid) = first_group(&UC_SHARE_ID_RE, &url) {
        return Some(ParsedShare {
            share_id: sid,
            pwd: pwd_from_url_or_text(&url, text),
            platform: CloudPlatform::Uc,
        });
    }
    if let Some(sid) = first_group(&XUNLEI_SHARE_ID_RE, &url) {
        return Some(ParsedShare {
            share_id: sid,
            pwd: pwd_from_url_or_text(&url, text),
            platform: CloudPlatform::Xunlei,
        });
    }
    if let Some(sid) = first_group(&BAIDU_SHARE_ID_RE, &url) {
        // 百度 surl 不包含开头的 "1"（verify/list 接口用 1 后面的部分）
        let surl = sid.strip_prefix('1').unwrap_or(&sid).to_string();
        return Some(ParsedShare {
            share_id: surl,
            pwd: pwd_from_url_or_text(&url, text),
            platform: CloudPlatform::Baidu,
        });
    }
    if let Some(sid) = first_group(&C139_SHARE_ID_RE, &url) {
        return Some(ParsedShare {
            share_id: sid,
            pwd: pwd_from_url_or_text(&url, text),
            platform: CloudPlatform::C139,
        });
    }
    for re in [&*PAN123_SHARE_ID_RE, &*PAN123_SHARE_SUB_RE, &*PAN123_SRR_RE] {
        if let Some(sid) = first_group(re, &url) {
            return Some(ParsedShare {
                share_id: sid,
                pwd: pwd_from_url_or_text(&url, text),
                platform: CloudPlatform::Pan123,
            });
        }
    }
    if let Some(sid) = first_group(&PAN115_SHARE_ID_RE, &url) {
        let pwd = first_group(&PAN115_PASSWORD_IN_URL_RE, &url).or_else(|| first_group(&PWD_IN_TEXT_RE, text));
        return Some(ParsedShare {
            share_id: sid,
            pwd,
            platform: CloudPlatform::Pan115,
        });
    }
    if let Some(caps) = PAN115_COMMAND_RE.captures(&url) {
        return Some(ParsedShare {
            share_id: caps.get(1).map(|m| m.as_str().to_string()).unwrap_or_default(),
            pwd: caps.get(2).map(|m| m.as_str().to_string()),
            platform: CloudPlatform::Pan115,
        });
    }
    if let Some(sid) = first_group(&GUANGYA_SHARE_ID_RE, &url) {
        return Some(ParsedShare {
            share_id: sid,
            pwd: pwd_from_url_or_text(&url, text),
            platform: CloudPlatform::Guangya,
        });
    }
    if let Some(sid) = first_group(&ILANZOU_SHARE_ID_RE, &url) {
        return Some(ParsedShare {
            share_id: sid,
            pwd: pwd_from_lanzou(&url, text),
            platform: CloudPlatform::ILanzou,
        });
    }
    if let Some(sid) = first_group(&LANZOU_SHARE_ID_RE, &url) {
        return Some(ParsedShare {
            share_id: sid,
            pwd: pwd_from_lanzou(&url, text),
            platform: CloudPlatform::Lanzou,
        });
    }
    None
}

// ---------------------------------------------------------------------------
// 139 口令 / 迅雷口令 / 星海口令
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct C139Kouling {
    pub code: String,
    pub code_type: i32,
    pub password: String,
}

/// 139 云盘口令纯文本识别（C139KoulingParser.parse 1:1）。
pub fn parse_c139_kouling(text: &str) -> Option<C139Kouling> {
    let code = first_group(&C139_COMMAND_RE, text)?;
    let password = first_group(&C139_EXPLICIT_PASSWORD_RE, text).unwrap_or_default();
    let code_type = if code.chars().all(|c| ('\u{4e00}'..='\u{9fff}').contains(&c)) {
        2
    } else {
        1
    };
    Some(C139Kouling {
        code,
        code_type,
        password,
    })
}

/// 迅雷口令两侧装饰符号（XunleiKouling.DECORATIONS）。
const XUNLEI_DECORATIONS: &[char] = &[
    '「', '」', '『', '』', '【', '】', '《', '》', '〈', '〉', '“', '”', '‘', '’', '"', '\'', '`', '(', ')', '（',
    '）', '[', ']', '{', '}', '<', '>', '.', ',', '，', '。', ';', '；', ':', '：', '!', '！', '?', '？', '、', '|',
];

/// 迅雷口令规范化（XunleiKouling.normalize）。
pub fn normalize_xunlei_kouling(text: &str) -> String {
    text.trim()
        .trim_matches(|c| XUNLEI_DECORATIONS.contains(&c))
        .trim()
        .to_string()
}

/// 迅雷中文口令判定（XunleiKouling.looksLikeKouling 1:1）。
pub fn looks_like_xunlei_kouling(text: &str) -> bool {
    let t = normalize_xunlei_kouling(text);
    if t.is_empty() || t.chars().count() > 64 {
        return false;
    }
    if !t.chars().all(|c| c.is_alphanumeric()) {
        return false;
    }
    t.chars().any(|c| ('\u{4e00}'..='\u{9fff}').contains(&c))
}

/// 星海口令判定（StarSeaApi.looksLikeCommand；MAX_COMMAND_LENGTH = 120）。
pub fn looks_like_starsea_command(text: &str) -> bool {
    let t = text.trim();
    if t.is_empty() || t.chars().count() > 120 {
        return false;
    }
    let lower = t.to_ascii_lowercase();
    if lower.contains("http://") || lower.contains("https://") {
        return false;
    }
    true
}

// ---------------------------------------------------------------------------
// 视频链接（VideoLinkParser.kt）
// ---------------------------------------------------------------------------

struct VideoRule {
    platform: VideoSite,
    kind: &'static str,
    regex: Regex,
}

fn video_rules() -> &'static Vec<VideoRule> {
    static RULES: Lazy<Vec<VideoRule>> = Lazy::new(|| {
        let r = |platform, kind, pattern: &str| VideoRule {
            platform,
            kind,
            regex: Regex::new(pattern).unwrap(),
        };
        vec![
            // ---------- 抖音 ----------
            r(VideoSite::Douyin, "short", r"(?i)v\.douyin\.com/[A-Za-z0-9_\-]+"),
            r(VideoSite::Douyin, "short", r"(?i)jx\.douyin\.com/[A-Za-z0-9_\-]+"),
            r(
                VideoSite::Douyin,
                "video",
                r"(?i)(?:www\.)?douyin\.com/(video|note)/(\d{10,})",
            ),
            r(
                VideoSite::Douyin,
                "video",
                r"(?i)douyin\.com/[^\s]*[?&]modal_id=(\d{10,})",
            ),
            r(
                VideoSite::Douyin,
                "video",
                r"(?i)iesdouyin\.com/share/(?:slides|video|note)/(\d{10,})",
            ),
            r(
                VideoSite::Douyin,
                "video",
                r"(?i)m\.douyin\.com/share/(?:slides|video|note)/(\d{10,})",
            ),
            r(
                VideoSite::Douyin,
                "video",
                r"(?i)jingxuan\.douyin\.com/m/(?:slides|video|note)/(\d{10,})",
            ),
            // ---------- 小红书 ----------
            r(
                VideoSite::Xhs,
                "short",
                r"(?i)xhslink\.(?:com|cn)/[A-Za-z0-9._?%&+=/#@\-]+",
            ),
            r(
                VideoSite::Xhs,
                "note",
                r"(?i)xiaohongshu\.com/(?:explore|discovery/item|discovery)/([0-9a-zA-Z]{10,})",
            ),
            // ---------- 快手 ----------
            r(
                VideoSite::Kuaishou,
                "short",
                r"(?i)v\.kuaishou\.com/[A-Za-z\d._?%&+\-=/#]+",
            ),
            r(
                VideoSite::Kuaishou,
                "photo",
                r"(?i)(?:www\.)?kuaishou\.com/(?:short-video|fw/photo|fw/long-video)/([A-Za-z\d]+)",
            ),
            r(
                VideoSite::Kuaishou,
                "photo",
                r"(?i)(?:www\.)?kuaishou\.com/f/([A-Za-z\d]+)",
            ),
            r(
                VideoSite::Kuaishou,
                "photo",
                r"(?i)(?:v\.m\.)?chenzhongtech\.com/fw/(?:photo|long-video)/([A-Za-z\d]+)",
            ),
            // ---------- 微博 ----------
            r(VideoSite::Weibo, "tv", r"(?i)weibo\.com/tv/show/\d{4}:\d+\?mid=(\d+)"),
            r(VideoSite::Weibo, "fid", r"(?i)video\.weibo\.com/show\?fid=(\d+:\d+)"),
            r(
                VideoSite::Weibo,
                "status",
                r"(?i)weibo\.cn/(?:status|statuses|detail)/([0-9a-zA-Z]+)",
            ),
            r(VideoSite::Weibo, "status", r"(?i)weibo\.com/\d+/([0-9a-zA-Z]{6,})"),
            // ---------- AcFun ----------
            r(VideoSite::Acfun, "ac", r"(?i)acfun\.cn/.*(?:ac=|/ac)(\d+)"),
            // ---------- 哔哩哔哩 ----------
            r(VideoSite::Bilibili, "short", r"(?i)b23\.tv/[A-Za-z\d]+"),
            r(VideoSite::Bilibili, "short", r"(?i)bili2233\.cn/[A-Za-z\d]+"),
            r(
                VideoSite::Bilibili,
                "video",
                r"(?i)bilibili\.com/(?:[a-z]{2}(?:-[a-z]{2,4})?/)?video/(BV[0-9a-zA-Z]{10}|av\d+)",
            ),
            // ---------- Pixiv ----------
            r(
                VideoSite::Pixiv,
                "artwork",
                r"(?i)pixiv\.net/(?:[a-z]{2}/)?artworks/(\d+)",
            ),
            r(
                VideoSite::Pixiv,
                "artwork",
                r"(?i)pixiv\.net/member_illust\.php\?[^\s]*illust_id=(\d+)",
            ),
            // ---------- 微信：视频号分享链接 ----------
            r(VideoSite::WechatMp, "sph", r"(?i)weixin\.qq\.com/sph/([A-Za-z0-9_\-]+)"),
            r(
                VideoSite::WechatMp,
                "sph",
                r"(?i)channels\.weixin\.qq\.com/finder-preview/pages/sph\?[^\s]*\bid=([A-Za-z0-9_\-]+)",
            ),
            // ---------- 微信：公众号文章 ----------
            r(
                VideoSite::WechatMp,
                "article",
                r"(?i)mp\.weixin\.qq\.com/s/([A-Za-z0-9_\-]{6,})",
            ),
            r(
                VideoSite::WechatMp,
                "article",
                r"(?i)mp\.weixin\.qq\.com/s\?[^\s]*\b__biz=([^&\s#]+)",
            ),
            // ---------- 微信：媒体直链 ----------
            r(
                VideoSite::WechatMp,
                "direct",
                r"(?i)finder\.video\.qq\.com/[^\s]*stodownload[^\s]*",
            ),
            r(VideoSite::WechatMp, "direct", r#"(?i)mpvideo\.qpic\.cn/[^\s"'<>]+"#),
            r(VideoSite::WechatMp, "direct", r#"(?i)mmbiz\.qpic\.cn/[^\s"'<>]+"#),
        ]
    });
    &RULES
}

/// 从文本里识别视频平台链接（VideoLinkParser.parse 1:1）。
/// 只在链接上做匹配（不看链接外的文案），避免分享文案里的数字误判。
pub fn parse_video_link(text: &str) -> Option<DetectedVideoLink> {
    let raw = URL_RE.find(text.trim())?.as_str();
    let url = raw.trim_end_matches(|c| DETECT_TRAILING.contains(&c));
    for rule in video_rules() {
        let Some(caps) = rule.regex.captures(url) else {
            continue;
        };
        // 短链没有独立 id：资源标识要等重定向之后才有
        let id = caps
            .iter()
            .skip(1)
            .flatten()
            .map(|m| m.as_str())
            .filter(|s| !s.is_empty())
            .last()
            .unwrap_or("")
            .to_string();
        let is_short = rule.kind == "short";
        let final_url = if url.starts_with("http") {
            url.to_string()
        } else {
            format!("https://{url}")
        };
        return Some(DetectedVideoLink {
            platform: rule.platform,
            kind: if is_short {
                "short".to_string()
            } else {
                rule.kind.to_string()
            },
            id: if is_short { String::new() } else { id },
            url: final_url,
            is_short_link: is_short,
        });
    }
    None
}

/// 剪贴板建议用：这段文本里有没有可解析的视频链接。
pub fn looks_like_video_link(text: &str) -> bool {
    parse_video_link(text).is_some()
}

// ---------------------------------------------------------------------------
// 直链识别
// ---------------------------------------------------------------------------

/// 按扩展名推断 MIME（近似 java.net.URLConnection.guessContentTypeFromName 的常用表）。
pub fn guess_mime_from_name(name: &str) -> Option<String> {
    let lower = name.to_ascii_lowercase();
    let ext = lower.rsplit_once('.').map(|(_, e)| e).unwrap_or("");
    let mime = match ext {
        "jpg" | "jpeg" => "image/jpeg",
        "png" => "image/png",
        "gif" => "image/gif",
        "bmp" => "image/bmp",
        "webp" => "image/webp",
        "svg" => "image/svg+xml",
        "ico" => "image/x-icon",
        "mp4" | "m4v" => "video/mp4",
        "webm" => "video/webm",
        "mkv" => "video/x-matroska",
        "mov" => "video/quicktime",
        "avi" => "video/x-msvideo",
        "flv" => "video/x-flv",
        "ts" => "video/mp2t",
        "m3u8" => "application/vnd.apple.mpegurl",
        "mpd" => "application/dash+xml",
        "mp3" => "audio/mpeg",
        "m4a" => "audio/mp4",
        "aac" => "audio/aac",
        "wav" => "audio/wav",
        "ogg" => "audio/ogg",
        "flac" => "audio/flac",
        "zip" => "application/zip",
        "7z" => "application/x-7z-compressed",
        "rar" => "application/x-rar-compressed",
        "gz" | "tgz" => "application/gzip",
        "tar" => "application/x-tar",
        "pdf" => "application/pdf",
        "txt" => "text/plain",
        "html" | "htm" => "text/html",
        "css" => "text/css",
        "js" => "application/javascript",
        "json" => "application/json",
        "xml" => "application/xml",
        "apk" => "application/vnd.android.package-archive",
        "exe" => "application/x-msdownload",
        "dmg" => "application/x-apple-diskimage",
        "iso" => "application/x-iso9660-image",
        _ => return None,
    };
    Some(mime.to_string())
}

/// 从 URL 提取最后一段路径作为文件名（Kotlin: URIDecoder UTF-8 + 非法字符替换 + 180 截断）。
pub fn file_name_from_url(url: &str) -> String {
    let path_part = url.split('#').next().unwrap_or(url);
    let path_part = path_part.split('?').next().unwrap_or(path_part);
    let trimmed = path_part.trim_end_matches('/');
    let last = trimmed.rsplit('/').next().unwrap_or("");
    let last = last.trim();
    let decoded = percent_encoding::percent_decode_str(&last.replace('+', " "))
        .decode_utf8_lossy()
        .to_string();
    let decoded = if decoded.trim().is_empty() {
        "download.bin".to_string()
    } else {
        decoded
    };
    let cleaned: String = decoded
        .chars()
        .map(|c| match c {
            '\\' | '/' | ':' | '*' | '?' | '"' | '<' | '>' | '|' => '_',
            other => other,
        })
        .collect();
    cleaned.chars().take(180).collect()
}

/// 统一输入识别（LinkInputDetector.detect 1:1）。
/// 识别顺序：139 口令 → 视频 → 网盘分享 → 迅雷口令 → 星海中文口令 → 普通直链。
pub fn detect(raw: &str) -> DetectedInput {
    let text = raw.trim();
    if text.is_empty() {
        return DetectedInput::Unrecognized {
            raw_text: text.to_string(),
        };
    }
    if let Some(kouling) = parse_c139_kouling(text) {
        return DetectedInput::C139Kouling {
            code: kouling.code,
            code_type: kouling.code_type,
            password: kouling.password,
            raw_text: text.to_string(),
        };
    }
    if let Some(link) = parse_video_link(text) {
        return DetectedInput::Video {
            site: link.platform,
            kind: link.kind,
            id: link.id,
            url: link.url,
            is_short_link: link.is_short_link,
            raw_text: text.to_string(),
        };
    }
    if let Some(share) = parse_share(text) {
        if share.platform.is_yunx_cloud() {
            let url = extract_first_url(text).unwrap_or_else(|| text.to_string());
            return DetectedInput::CloudShare {
                platform: share.platform,
                share_id: share.share_id,
                pwd: share.pwd,
                url,
                raw_text: text.to_string(),
            };
        }
    }
    if looks_like_xunlei_kouling(text) {
        return DetectedInput::XunleiKouling {
            keyword: normalize_xunlei_kouling(text),
            raw_text: text.to_string(),
        };
    }
    if looks_like_starsea_command(text) {
        return DetectedInput::StarSeaCommand {
            raw_text: text.to_string(),
        };
    }
    if let Some(url) = extract_first_url(text) {
        let file_name = file_name_from_url(&url);
        let mime = guess_mime_from_name(&file_name);
        return DetectedInput::DirectUrl {
            url,
            file_name,
            mime,
            raw_text: text.to_string(),
        };
    }
    DetectedInput::Unrecognized {
        raw_text: text.to_string(),
    }
}

// ---------------------------------------------------------------------------
// LinkTextParser（cloud/LinkTextParser.kt）
// ---------------------------------------------------------------------------

/// 从若干候选文本里提取第一个网址。
pub fn extract_url_from_candidates(candidates: &[Option<&str>]) -> Option<String> {
    candidates
        .iter()
        .flatten()
        .find_map(|text| URL_NO_QUOTES_RE.find(text).map(|m| m.as_str().to_string()))
}

/// 链接域名 → 平台（不抢处理列表之外的链接）。
pub fn platform_of(url: &str) -> Option<CloudPlatform> {
    let has = |needle: &str| url.contains(needle);
    if has("pan.quark.cn") {
        Some(CloudPlatform::Quark)
    } else if has("drive.uc.cn") {
        Some(CloudPlatform::Uc)
    } else if has("pan.xunlei.com") {
        Some(CloudPlatform::Xunlei)
    } else if has("pan.baidu.com") || has("yun.baidu.com") {
        Some(CloudPlatform::Baidu)
    } else if has("yun.139.com") {
        Some(CloudPlatform::C139)
    } else if has("www.123pan.com") || has("123pan.cn") {
        Some(CloudPlatform::Pan123)
    } else if has("115.com") || has("115cdn.com") {
        Some(CloudPlatform::Pan115)
    } else if has("guangya") {
        Some(CloudPlatform::Guangya)
    } else if has("www.ilanzou.com") {
        Some(CloudPlatform::ILanzou)
    } else if has("lanzou") || has("woozooo.com") {
        Some(CloudPlatform::Lanzou)
    } else {
        None
    }
}

/// 深链接按平台开关处理（LinkTextParser.handle）。
pub fn handle_link<F: Fn(CloudPlatform) -> bool>(
    candidates: &[Option<&str>],
    enabled: F,
) -> Option<(CloudPlatform, String)> {
    let url = extract_url_from_candidates(candidates)?;
    let platform = platform_of(&url)?;
    if enabled(platform) {
        Some((platform, url))
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn detects_all_ten_cloud_platforms() {
        let cases = [
            ("https://pan.quark.cn/s/abc123XYZ 提取码：qwer", CloudPlatform::Quark),
            ("https://drive.uc.cn/s/AbCd123?pwd=12ab", CloudPlatform::Uc),
            ("https://pan.xunlei.com/s/VNabc_123-X?pwd=z9y8", CloudPlatform::Xunlei),
            ("https://pan.baidu.com/s/1abcdefGHIJKL?pwd=8888", CloudPlatform::Baidu),
            (
                "https://yun.139.com/shareweb/#/w/i/0a5CJ2xYz 提取码: abcd",
                CloudPlatform::C139,
            ),
            ("https://www.123pan.com/s/2785Vv-T4Ded?pwd=abcd", CloudPlatform::Pan123),
            ("https://115.com/s/sws8lxs36jf?password=n307", CloudPlatform::Pan115),
            (
                "https://www.guangyapan.com/s/abcDEF_123?pwd=qwer",
                CloudPlatform::Guangya,
            ),
            ("https://www.ilanzou.com/s/abc123", CloudPlatform::ILanzou),
            ("https://wwx.lanzoui.com/iAbc123?pwd=1234", CloudPlatform::Lanzou),
        ];
        for (text, platform) in cases {
            match detect(text) {
                DetectedInput::CloudShare { platform: got, .. } => assert_eq!(got, platform, "{text}"),
                other => panic!("expected CloudShare for {text}, got {other:?}"),
            }
        }
        match detect(cases[0].0) {
            DetectedInput::CloudShare { pwd, .. } => assert_eq!(pwd.as_deref(), Some("qwer")),
            other => panic!("{other:?}"),
        }
        match detect(cases[3].0) {
            DetectedInput::CloudShare { share_id, .. } => assert_eq!(share_id, "abcdefGHIJKL"),
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn detects_all_eight_video_sites() {
        let cases = [
            ("https://v.douyin.com/abc123/", VideoSite::Douyin),
            ("https://xhslink.com/a/abc", VideoSite::Xhs),
            ("https://v.kuaishou.com/abc123", VideoSite::Kuaishou),
            ("https://weibo.com/1234567890/AbCdEf", VideoSite::Weibo),
            ("https://www.acfun.cn/v/ac12345678", VideoSite::Acfun),
            ("https://www.bilibili.com/video/BV1xx411c7mD", VideoSite::Bilibili),
            ("https://www.pixiv.net/artworks/12345678", VideoSite::Pixiv),
            ("https://mp.weixin.qq.com/s/AbCdEf123456", VideoSite::WechatMp),
        ];
        for (text, site) in cases {
            match detect(text) {
                DetectedInput::Video { site: got, .. } => assert_eq!(got, site, "{text}"),
                other => panic!("expected Video for {text}, got {other:?}"),
            }
        }
    }

    #[test]
    fn detects_kouling_direct_and_unrecognized() {
        let c139 = detect("139 盘口令：/*abc123:/ 提取码: abcd 复制打开");
        match &c139 {
            DetectedInput::C139Kouling {
                code,
                password,
                code_type,
                ..
            } => {
                assert_eq!(code, "abc123");
                assert_eq!(password, "abcd");
                assert_eq!(*code_type, 1);
            }
            other => panic!("got {other:?}"),
        }
        assert!(matches!(detect("迅雷口令abc123"), DetectedInput::XunleiKouling { .. }));
        assert!(matches!(
            detect("星海口令 123456"),
            DetectedInput::StarSeaCommand { .. }
        ));

        match detect("https://cdn.example.com/video/演示%20视频.mp4?token=1") {
            DetectedInput::DirectUrl {
                file_name, mime, url, ..
            } => {
                assert_eq!(file_name, "演示 视频.mp4");
                assert_eq!(mime.as_deref(), Some("video/mp4"));
                assert!(url.contains("演示%20视频.mp4"));
            }
            other => panic!("got {other:?}"),
        }
        match detect("https://cdn.example.com/a%20b.zip") {
            DetectedInput::DirectUrl { url, .. } => assert!(url.contains("a%20b.zip")),
            other => panic!("got {other:?}"),
        }
        assert!(matches!(
            detect(&"hello world ".repeat(20)),
            DetectedInput::Unrecognized { .. }
        ));
    }

    #[test]
    fn share_parser_edge_cases() {
        // 115 口令形式 code-pwd
        let p = parse_share("https://115cdn.com/sws8lxs36jf-n307/").unwrap();
        assert_eq!(p.platform, CloudPlatform::Pan115);
        assert_eq!(p.share_id, "sws8lxs36jf");
        assert_eq!(p.pwd.as_deref(), Some("n307"));
        // 123 两种形态
        assert_eq!(
            parse_share("https://www.123865.com/s/2785Vv-T4Ded?pwd=ab12")
                .unwrap()
                .platform,
            CloudPlatform::Pan123
        );
        assert_eq!(
            parse_share("https://share.123pan.cn/123pan/2785Vv-T4Ded")
                .unwrap()
                .platform,
            CloudPlatform::Pan123
        );
        assert_eq!(
            parse_share("https://www.123pan.cn/api/srr?sk=2785Vv-T4Ded&st=s")
                .unwrap()
                .platform,
            CloudPlatform::Pan123
        );
        // lanzn 新域名族
        assert_eq!(
            parse_share("https://abc.lanzn.com/iXnuF4c8sqmb").unwrap().platform,
            CloudPlatform::Lanzou
        );
        // ilanzou 不能被 lanzou 抢走
        assert_eq!(
            parse_share("https://www.ilanzou.com/s/abc123").unwrap().platform,
            CloudPlatform::ILanzou
        );
        // 链接尾部中文标点
        let p = parse_share("看看这个 https://pan.quark.cn/s/abc123。").unwrap();
        assert_eq!(p.share_id, "abc123");
    }

    #[test]
    fn video_link_kinds_and_short_links() {
        let short = parse_video_link("https://v.douyin.com/abc123/").unwrap();
        assert_eq!(short.kind, "short");
        assert!(short.is_short_link);
        assert!(short.id.is_empty());

        let bili = parse_video_link("https://www.bilibili.com/video/BV1xx411c7mD").unwrap();
        assert_eq!(bili.kind, "video");
        assert_eq!(bili.id, "BV1xx411c7mD");
        assert!(!bili.is_short_link);

        let modal = parse_video_link("https://www.douyin.com/user/self?modal_id=7123456789012345678").unwrap();
        assert_eq!(modal.id, "7123456789012345678");

        let wechat = parse_video_link("https://mp.weixin.qq.com/s/AbCdEf123456").unwrap();
        assert_eq!(wechat.kind, "article");
        assert_eq!(wechat.id, "AbCdEf123456");

        assert!(parse_video_link("just some text").is_none());
    }

    #[test]
    fn link_text_parser_matches_kotlin() {
        let url = extract_url_from_candidates(&[
            None,
            Some("看看 https://pan.quark.cn/s/xyz 提取码 1234"),
            Some("https://x.com"),
        ]);
        assert_eq!(url.as_deref(), Some("https://pan.quark.cn/s/xyz"));
        assert_eq!(platform_of("https://pan.baidu.com/s/1x"), Some(CloudPlatform::Baidu));
        assert_eq!(platform_of("https://www.123pan.cn/s/1"), Some(CloudPlatform::Pan123));
        assert_eq!(platform_of("https://example.com/a"), None);
        assert_eq!(
            handle_link(&[Some("https://pan.quark.cn/s/xyz")], |p| p == CloudPlatform::Quark),
            Some((CloudPlatform::Quark, "https://pan.quark.cn/s/xyz".to_string()))
        );
        assert_eq!(handle_link(&[Some("https://pan.quark.cn/s/xyz")], |_| false), None);
    }

    #[test]
    fn xunlei_and_starsea_kouling_rules() {
        assert!(looks_like_xunlei_kouling("迅雷口令abc123"));
        assert!(looks_like_xunlei_kouling("「好资源」"));
        assert!(!looks_like_xunlei_kouling("https://pan.xunlei.com/s/abc"));
        assert!(!looks_like_xunlei_kouling("abc123"));
        assert_eq!(normalize_xunlei_kouling(" 「资源名」 "), "资源名");
        assert!(looks_like_starsea_command("星海口令 123456"));
        assert!(!looks_like_starsea_command("https://example.com"));
        assert!(!looks_like_starsea_command(&"字".repeat(121)));
    }
}
