//! 逐行移植自 Ghost Downloader 3 `features/bili_pack/account.py` 的账号基础层：
//! Cookie 规范化、WBI mixin key 计算/参数签名、`fetchWbiMixinKey`、登录信息解析、
//! 账号状态（mixinKey 缓存、fetchAccountInfo / logout）以及二维码/短信登录 HTTP 流程。
//!
//! 上游：https://github.com/XiaoYouChR/Ghost-Downloader-3 （GPL-3.0）
//! 与本体一致按 AGPL-3.0-or-later 兼容方式移植，保留上游版权。

use std::collections::BTreeMap;
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use md5::{Digest, Md5};
use serde_json::Value;

use super::bili_config::{current_bili_config, update_bili_config};
use super::configure_ghost_client;
use super::task::TaskError;

pub const LOGIN_INFO_API: &str = "https://api.bilibili.com/x/web-interface/nav";
pub const LOGOUT_API: &str = "https://passport.bilibili.com/login/exit/v2";
pub const QR_GENERATE_API: &str =
    "https://passport.bilibili.com/x/passport-login/web/qrcode/generate";
pub const QR_POLL_API: &str = "https://passport.bilibili.com/x/passport-login/web/qrcode/poll";
pub const ZONE_API: &str = "https://api.bilibili.com/x/web-interface/zone";
pub const COUNTRY_LIST_API: &str = "https://passport.bilibili.com/web/generic/country/list";
pub const CAPTCHA_API: &str = "https://passport.bilibili.com/x/passport-login/captcha";
pub const SMS_SEND_API: &str = "https://passport.bilibili.com/x/passport-login/web/sms/send";
pub const SMS_LOGIN_API: &str = "https://passport.bilibili.com/x/passport-login/web/login/sms";
pub const SMS_SOURCE: &str = "main-fe-header";
pub const DEFAULT_ZONE: i64 = 86;
pub const QR_POLL_INTERVAL: f64 = 2.0;
pub const QR_GOT_URL: i64 = 0;
pub const QR_UNSCANNED: i64 = 86101;
pub const QR_SCANNED: i64 = 86090;
pub const QR_EXPIRED: i64 = 86038;
pub const QR_LOGIN_SUCCESS: i64 = 1;
pub const QR_LOGIN_FAILED: i64 = -1;
pub const COOKIE_ORDER: &[&str] = &[
    "SESSDATA",
    "bili_jct",
    "DedeUserID",
    "DedeUserID__ckMd5",
    "sid",
];

/// 上游 `account.py::MIXIN_KEY_ENC_TAB`。
pub const MIXIN_KEY_ENC_TAB: [usize; 64] = [
    46, 47, 18, 2, 53, 8, 23, 32, 15, 50, 10, 31, 58, 3, 45, 35, 27, 43, 5, 49, 33, 9, 42, 19, 29,
    28, 14, 39, 12, 38, 41, 13, 37, 48, 7, 16, 24, 55, 40, 61, 26, 17, 0, 1, 60, 51, 30, 4, 22, 25,
    54, 21, 56, 59, 6, 63, 57, 62, 11, 36, 20, 34, 44, 52,
];

static MIXIN_KEY: OnceLock<Mutex<String>> = OnceLock::new();

fn mixin_key_slot() -> &'static Mutex<String> {
    MIXIN_KEY.get_or_init(|| Mutex::new(String::new()))
}

/// 对应上游 `account.py::toCookie`：按 `COOKIE_ORDER` 优先排序并清理空白/空值。
pub fn to_cookie(raw: &str) -> String {
    let mut parts: Vec<(String, String)> = Vec::new();
    let normalized = raw.replace(['\r', '\n'], ";");
    for part in normalized.split(';') {
        let part = part.trim();
        if part.is_empty() || !part.contains('=') {
            continue;
        }
        let (name, value) = part.split_once('=').unwrap();
        let (name, value) = (name.trim(), value.trim());
        if name.is_empty() || value.is_empty() {
            continue;
        }
        if let Some(existing) = parts.iter_mut().find(|(key, _)| key == name) {
            existing.1 = value.to_string();
        } else {
            parts.push((name.to_string(), value.to_string()));
        }
    }
    if parts.is_empty() {
        return String::new();
    }
    let mut ordered: Vec<(String, String)> = Vec::new();
    for name in COOKIE_ORDER {
        if let Some(position) = parts.iter().position(|(key, _)| key == name) {
            ordered.push(parts.remove(position));
        }
    }
    ordered.extend(parts);
    ordered
        .into_iter()
        .map(|(name, value)| format!("{name}={value}"))
        .collect::<Vec<_>>()
        .join("; ")
}

fn text_of(value: Option<&Value>) -> String {
    match value {
        Some(Value::String(text)) => text.clone(),
        Some(Value::Number(number)) => number.to_string(),
        Some(Value::Bool(flag)) => flag.to_string(),
        _ => String::new(),
    }
}

/// 对应上游 `account.py::toMixinKey`。
pub fn to_mixin_key(data: &Value) -> String {
    let wbi_img = data.get("wbi_img");
    let img_url = text_of(wbi_img.and_then(|value| value.get("img_url")));
    let sub_url = text_of(wbi_img.and_then(|value| value.get("sub_url")));
    let key_of = |url: &str| -> String {
        if url.is_empty() {
            return String::new();
        }
        let last = url.rsplit('/').next().unwrap_or("");
        last.split('.').next().unwrap_or("").to_string()
    };
    let img_key = key_of(&img_url);
    let sub_key = key_of(&sub_url);
    if img_key.is_empty() || sub_key.is_empty() {
        return String::new();
    }
    let orig = format!("{img_key}{sub_key}");
    let chars: Vec<char> = orig.chars().collect();
    let mut out = String::new();
    for index in MIXIN_KEY_ENC_TAB {
        if let Some(ch) = chars.get(index) {
            out.push(*ch);
        }
    }
    out.chars().take(32).collect()
}

/// Python `urllib.parse.quote_plus(value, safe="")` 语义。
fn quote_plus(value: &str) -> String {
    let mut out = String::new();
    for byte in value.as_bytes() {
        let ch = *byte as char;
        if ch.is_ascii_alphanumeric() || matches!(ch, '_' | '.' | '-' | '~') {
            out.push(ch);
        } else if ch == ' ' {
            out.push('+');
        } else {
            out.push_str(&format!("%{:02X}", byte));
        }
    }
    out
}

fn encode_params(params: &BTreeMap<String, String>) -> String {
    params
        .iter()
        .map(|(key, value)| format!("{}={}", quote_plus(key), quote_plus(value)))
        .collect::<Vec<_>>()
        .join("&")
}

/// 对应上游 `account.py::signWbiParams`（wts 由调用方给定以便确定性测试）。
pub fn sign_wbi_params_at(
    params: &BTreeMap<String, String>,
    mixin_key: &str,
    wts: i64,
) -> BTreeMap<String, String> {
    if mixin_key.is_empty() {
        return params.clone();
    }
    let mut signed = params.clone();
    signed.insert("wts".to_string(), wts.to_string());
    let cleaned: BTreeMap<String, String> = signed
        .into_iter()
        .map(|(key, value)| {
            let value = value
                .chars()
                .filter(|ch| !matches!(ch, '!' | '\'' | '(' | ')' | '*'))
                .collect::<String>();
            (key, value)
        })
        .collect();
    let query = encode_params(&cleaned);
    let mut hasher = Md5::new();
    hasher.update(format!("{query}{mixin_key}").as_bytes());
    let digest = hasher.finalize();
    let w_rid = digest
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect::<String>();
    let mut out = cleaned;
    out.insert("w_rid".to_string(), w_rid);
    out
}

/// 对应上游 `signWbiParams` 使用当前时间（`round(time.time())`）。
pub fn sign_wbi_params(
    params: &BTreeMap<String, String>,
    mixin_key: &str,
) -> BTreeMap<String, String> {
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_secs() as i64)
        .unwrap_or(0);
    sign_wbi_params_at(params, mixin_key, now)
}

/// 把签名字典序列化为查询串。
pub fn params_to_query(params: &BTreeMap<String, String>) -> String {
    encode_params(params)
}

/// 对应上游 `account.py::fetchWbiMixinKey`。
pub fn fetch_wbi_mixin_key() -> Result<String, TaskError> {
    let client = configure_ghost_client(reqwest::blocking::Client::builder())
        .connect_timeout(Duration::from_secs(15))
        .timeout(Duration::from_secs(30))
        .build()
        .map_err(|error| {
            TaskError::new("获取 Bilibili WBI 密钥失败").with_param("detail", error)
        })?;
    let response = client.get(LOGIN_INFO_API).send().map_err(|error| {
        TaskError::new("获取 Bilibili WBI 密钥失败").with_param("detail", error)
    })?;
    if !response.status().is_success() {
        return Err(TaskError::new("获取 Bilibili WBI 密钥失败")
            .with_param("status", response.status().as_u16()));
    }
    let payload: Value = response.json().map_err(|error| {
        TaskError::new("解析 Bilibili WBI 密钥失败").with_param("detail", error)
    })?;
    Ok(to_mixin_key(payload.get("data").unwrap_or(&Value::Null)))
}

/// 当前缓存的 WBI mixin key。
pub fn current_mixin_key() -> String {
    mixin_key_slot()
        .lock()
        .map(|guard| guard.clone())
        .unwrap_or_default()
}

pub fn set_mixin_key(key: &str) {
    if let Ok(mut guard) = mixin_key_slot().lock() {
        *guard = key.to_string();
    }
}

fn json_int(value: Option<&Value>, default: i64) -> i64 {
    match value {
        Some(Value::Number(number)) => number
            .as_i64()
            .or_else(|| number.as_u64().map(|v| v as i64))
            .or_else(|| number.as_f64().map(|v| v as i64))
            .unwrap_or(default),
        Some(Value::String(text)) => text.trim().parse().unwrap_or(default),
        Some(Value::Bool(flag)) => i64::from(*flag),
        _ => default,
    }
}

fn passport_headers() -> reqwest::header::HeaderMap {
    let mut headers = reqwest::header::HeaderMap::new();
    if let Ok(value) = reqwest::header::HeaderValue::from_str("https://www.bilibili.com/") {
        headers.insert(reqwest::header::REFERER, value);
    }
    if let Ok(value) = reqwest::header::HeaderValue::from_str("https://www.bilibili.com") {
        headers.insert(reqwest::header::ORIGIN, value);
    }
    headers
}

fn passport_client(cookie: Option<&str>) -> Result<reqwest::blocking::Client, TaskError> {
    let mut headers = passport_headers();
    if let Some(cookie) = cookie.filter(|value| !value.is_empty()) {
        if let Ok(value) = reqwest::header::HeaderValue::from_str(cookie) {
            headers.insert(reqwest::header::COOKIE, value);
        }
    }
    configure_ghost_client(reqwest::blocking::Client::builder())
        .connect_timeout(Duration::from_secs(15))
        .timeout(Duration::from_secs(30))
        .default_headers(headers)
        .build()
        .map_err(|error| TaskError::new("初始化 Bilibili 客户端失败").with_param("detail", error))
}

fn collect_response_cookies(response: &reqwest::blocking::Response) -> Vec<(String, String)> {
    response
        .cookies()
        .filter(|cookie| COOKIE_ORDER.contains(&cookie.name()) && !cookie.value().is_empty())
        .map(|cookie| (cookie.name().to_string(), cookie.value().to_string()))
        .collect()
}

fn cookie_from_items(items: &[(String, String)]) -> String {
    let raw = items
        .iter()
        .filter(|(name, value)| COOKIE_ORDER.contains(&name.as_str()) && !value.is_empty())
        .map(|(name, value)| format!("{name}={value}"))
        .collect::<Vec<_>>()
        .join("; ");
    to_cookie(&raw)
}

/// 对应上游从登录成功跳转 URL 的查询参数中回退提取 Cookie。
pub fn cookie_from_qr_url(success_url: &str) -> String {
    let Ok(parsed) = url::Url::parse(success_url) else {
        return String::new();
    };
    let items: Vec<(String, String)> = parsed
        .query_pairs()
        .filter(|(name, value)| COOKIE_ORDER.contains(&name.as_ref()) && !value.is_empty())
        .map(|(name, value)| (name.into_owned(), value.into_owned()))
        .collect();
    cookie_from_items(&items)
}

/// 对应上游二维码生成接口 payload 解析。
pub fn parse_qr_generate_payload(payload: &Value) -> Result<BiliQrCode, TaskError> {
    if let Some(code) = payload.get("code").and_then(Value::as_i64) {
        if code != 0 {
            let message = payload
                .get("message")
                .and_then(Value::as_str)
                .filter(|text| !text.is_empty())
                .unwrap_or("获取二维码失败");
            return Err(TaskError::new(message));
        }
    }
    let data = payload.get("data").unwrap_or(&Value::Null);
    let url = data
        .get("url")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim()
        .to_string();
    let qrcode_key = data
        .get("qrcode_key")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim()
        .to_string();
    if url.is_empty() || qrcode_key.is_empty() {
        return Err(TaskError::new("二维码接口返回了不完整的数据"));
    }
    Ok(BiliQrCode { url, qrcode_key })
}

/// 对应上游 `_pollQrLogin` 单次响应解析（纯函数）。
pub fn parse_qr_poll_payload(
    payload: &Value,
    response_cookie_items: &[(String, String)],
) -> QrPollOutcome {
    let data = payload.get("data").unwrap_or(&Value::Null);
    let status_code = json_int(data.get("code"), -1);
    let status_message = data
        .get("message")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    if status_code == QR_UNSCANNED || status_code == QR_SCANNED {
        return QrPollOutcome::Waiting {
            code: status_code,
            message: status_message,
        };
    }
    if status_code == QR_EXPIRED {
        return QrPollOutcome::Expired;
    }
    if status_code == 0 {
        let mut cookie = cookie_from_items(response_cookie_items);
        if cookie.is_empty() {
            let success_url = data.get("url").and_then(Value::as_str).unwrap_or("");
            cookie = cookie_from_qr_url(success_url);
        }
        if !cookie.is_empty() {
            return QrPollOutcome::Success { cookie };
        }
    }
    QrPollOutcome::Failed
}

/// 对应上游二维码生成接口调用。
pub fn request_qr_login() -> Result<BiliQrCode, TaskError> {
    let client = passport_client(None)?;
    let response = client
        .get(QR_GENERATE_API)
        .send()
        .map_err(|error| TaskError::new("获取 Bilibili 二维码失败").with_param("detail", error))?;
    if !response.status().is_success() {
        return Err(TaskError::new("获取 Bilibili 二维码失败")
            .with_param("status", response.status().as_u16()));
    }
    let payload: Value = response.json().map_err(|error| {
        TaskError::new("解析 Bilibili 二维码响应失败").with_param("detail", error)
    })?;
    parse_qr_generate_payload(&payload)
}

/// 对应上游二维码状态轮询（调用方按 `QR_POLL_INTERVAL` 间隔驱动）。
pub fn poll_qr_login(qrcode_key: &str) -> Result<QrPollOutcome, TaskError> {
    let client = passport_client(None)?;
    let response = client
        .get(QR_POLL_API)
        .query(&[("qrcode_key", qrcode_key)])
        .send()
        .map_err(|error| {
            TaskError::new("查询 Bilibili 二维码状态失败").with_param("detail", error)
        })?;
    if !response.status().is_success() {
        return Err(TaskError::new("查询 Bilibili 二维码状态失败")
            .with_param("status", response.status().as_u16()));
    }
    let cookie_items = collect_response_cookies(&response);
    let payload: Value = response.json().map_err(|error| {
        TaskError::new("解析 Bilibili 二维码状态失败").with_param("detail", error)
    })?;
    Ok(parse_qr_poll_payload(&payload, &cookie_items))
}

/// 对应上游 `fetchCaptcha` 的 payload 解析；返回 `(captcha, token)`。
pub fn parse_captcha_payload(payload: &Value) -> Result<(BiliCaptcha, String), TaskError> {
    if let Some(code) = payload.get("code").and_then(Value::as_i64) {
        if code != 0 {
            let message = payload
                .get("message")
                .and_then(Value::as_str)
                .filter(|text| !text.is_empty())
                .unwrap_or("获取验证码失败");
            return Err(TaskError::new(message));
        }
    }
    let data = payload.get("data").unwrap_or(&Value::Null);
    let geetest = data.get("geetest").unwrap_or(&Value::Null);
    let gt = text_of(geetest.get("gt"));
    let challenge = text_of(geetest.get("challenge"));
    let token = text_of(data.get("token"));
    if gt.is_empty() || challenge.is_empty() || token.is_empty() {
        return Err(TaskError::new("验证码接口返回了不完整的数据"));
    }
    Ok((BiliCaptcha { gt, challenge }, token))
}

/// 对应上游 `_fetchZone` 的 payload 解析。
pub fn parse_zone_payload(payload: &Value) -> i64 {
    let data = payload.get("data").unwrap_or(&Value::Null);
    let value = json_int(data.get("country_code"), DEFAULT_ZONE);
    if value == 0 {
        DEFAULT_ZONE
    } else {
        value
    }
}

/// 对应上游 `fetchCountries` 的 payload 解析（`default_cid` 来自 zone 探测）。
pub fn parse_country_list_payload(payload: &Value, default_cid: i64) -> BiliCountryList {
    let data = payload.get("data").unwrap_or(&Value::Null);
    let mut countries = Vec::new();
    for group in ["common", "others"] {
        let Some(entries) = data.get(group).and_then(Value::as_array) else {
            continue;
        };
        for entry in entries {
            let cid_text = text_of(entry.get("country_id"));
            if cid_text.is_empty() || !cid_text.chars().all(|ch| ch.is_ascii_digit()) {
                continue;
            }
            let Ok(cid) = cid_text.parse::<i64>() else {
                continue;
            };
            let name = entry
                .get("country_name")
                .and_then(Value::as_str)
                .unwrap_or("")
                .trim()
                .to_string();
            let label = if name.is_empty() {
                format!("+{cid}")
            } else {
                format!("{name} +{cid}")
            };
            countries.push(BiliCountry { cid, label });
        }
    }
    BiliCountryList {
        default_cid,
        countries,
    }
}

/// 对应上游 `sendSmsCode` 的响应解析；返回 `captcha_key`。
pub fn parse_sms_send_payload(payload: &Value) -> Result<String, TaskError> {
    let key = text_of(payload.get("data").and_then(|data| data.get("captcha_key")));
    if payload.get("code").and_then(Value::as_i64) != Some(0) || key.is_empty() {
        let message = payload
            .get("message")
            .and_then(Value::as_str)
            .filter(|text| !text.is_empty())
            .unwrap_or("验证码发送失败");
        return Err(TaskError::new(message));
    }
    Ok(key)
}

/// 对应上游 `loginSms` 的响应解析。
pub fn parse_sms_login_payload(payload: &Value) -> Result<(), TaskError> {
    let data = payload.get("data").unwrap_or(&Value::Null);
    if json_int(data.get("status"), -1) != 0 {
        let message = data
            .get("message")
            .and_then(Value::as_str)
            .filter(|text| !text.is_empty())
            .unwrap_or("登录失败");
        return Err(TaskError::new(message));
    }
    Ok(())
}

/// 对应上游 `BilibiliAccount` 中与任务解析相关的最小状态接口。
#[derive(Clone, Debug, Default)]
pub struct BilibiliAccount {
    pub username: String,
    pub mid: String,
    pub vip: String,
    pub mixin_key: String,
    pub captcha_token: String,
    pub sms_captcha_key: String,
}

/// 对应上游二维码生成接口返回的登录链接与轮询 key。
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct BiliQrCode {
    pub url: String,
    pub qrcode_key: String,
}

/// 对应上游 `_pollQrLogin` 一次轮询的结果。
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum QrPollOutcome {
    Waiting { code: i64, message: String },
    Expired,
    Success { cookie: String },
    Failed,
}

/// 对应上游极验初始化参数（`gt` + `challenge`）。
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct BiliCaptcha {
    pub gt: String,
    pub challenge: String,
}

/// 对应上游 `sendSmsCode` 接收的极验校验结果。
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct CaptchaSolution {
    pub challenge: String,
    pub validate: String,
    pub seccode: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BiliCountry {
    pub cid: i64,
    pub label: String,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct BiliCountryList {
    pub default_cid: i64,
    pub countries: Vec<BiliCountry>,
}

/// 对应上游 `_fetchAccountInfo` 的解析结果。
#[derive(Clone, Debug, Default, PartialEq)]
pub struct BiliAccountInfo {
    pub is_logged_in: bool,
    pub uname: String,
    pub mid: String,
    pub vip: String,
    pub wbi_data: Option<Value>,
}

impl BilibiliAccount {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn cookie(&self) -> String {
        current_bili_config().user_cookie
    }

    pub fn is_logged_in(&self) -> bool {
        !self.cookie().is_empty()
    }

    pub fn sign_params(&self, params: &BTreeMap<String, String>) -> BTreeMap<String, String> {
        let key = if self.mixin_key.is_empty() {
            current_mixin_key()
        } else {
            self.mixin_key.clone()
        };
        sign_wbi_params(params, &key)
    }

    /// 对应上游 `fetchWbiKeys`：缓存为空时请求 nav 接口。
    pub fn fetch_wbi_keys(&mut self) -> Result<String, TaskError> {
        let key = if self.mixin_key.is_empty() {
            fetch_wbi_mixin_key()?
        } else {
            self.mixin_key.clone()
        };
        if !key.is_empty() {
            self.mixin_key = key.clone();
            set_mixin_key(&key);
        }
        Ok(key)
    }

    pub fn apply_account_info(&mut self, info: &BiliAccountInfo) {
        self.username = info.uname.clone();
        self.mid = info.mid.clone();
        self.vip = info.vip.clone();
        if let Some(data) = &info.wbi_data {
            let key = to_mixin_key(data);
            if !key.is_empty() {
                self.mixin_key = key.clone();
                set_mixin_key(&key);
            }
        }
    }

    /// 对应上游 `_fetchAccountInfo`：无 Cookie 返回未登录；-101 或 `isLogin=false` 也视为未登录。
    pub fn fetch_account_info(&mut self) -> Result<BiliAccountInfo, TaskError> {
        let cookie = self.cookie();
        if cookie.is_empty() {
            return Ok(BiliAccountInfo::default());
        }
        let client = configure_ghost_client(reqwest::blocking::Client::builder())
            .connect_timeout(Duration::from_secs(15))
            .timeout(Duration::from_secs(30))
            .default_headers({
                let mut headers = reqwest::header::HeaderMap::new();
                if let Ok(value) = reqwest::header::HeaderValue::from_str(&cookie) {
                    headers.insert(reqwest::header::COOKIE, value);
                }
                headers
            })
            .build()
            .map_err(|error| {
                TaskError::new("获取 Bilibili 登录信息失败").with_param("detail", error)
            })?;
        let response = client.get(LOGIN_INFO_API).send().map_err(|error| {
            TaskError::new("获取 Bilibili 登录信息失败").with_param("detail", error)
        })?;
        if !response.status().is_success() {
            return Err(TaskError::new("获取 Bilibili 登录信息失败")
                .with_param("status", response.status().as_u16()));
        }
        let payload: Value = response.json().map_err(|error| {
            TaskError::new("解析 Bilibili 登录信息失败").with_param("detail", error)
        })?;
        let info = parse_account_info_payload(&payload)?;
        self.apply_account_info(&info);
        Ok(info)
    }

    fn write_user_cookie(cookie: &str) -> Result<(), TaskError> {
        let mut config = current_bili_config();
        config.user_cookie = cookie.to_string();
        update_bili_config(config).map(|_| ()).map_err(|error| {
            TaskError::new("保存 Bilibili Cookie 失败").with_param("detail", error)
        })
    }

    /// 对应上游 `setCookie`：旧 Cookie 不同则先尽力退出，写回配置后再拉取账号信息。
    pub fn set_cookie(&mut self, cookie: &str) -> Result<String, TaskError> {
        let cookie = to_cookie(cookie);
        let old_cookie = self.cookie();
        if !old_cookie.is_empty() && old_cookie != cookie {
            let _ = logout_request(&old_cookie);
        }
        Self::write_user_cookie(&cookie)?;
        if !cookie.is_empty() {
            let _ = self.fetch_account_info();
        }
        Ok(cookie)
    }

    /// 对应上游 `logout`：服务端确认清除（或缺少关键 Cookie）后清空本地配置与资料。
    pub fn logout(&mut self) -> Result<bool, TaskError> {
        let cookie = self.cookie();
        let should_clear = logout_request(&cookie)?;
        if should_clear {
            Self::write_user_cookie("")?;
            self.username.clear();
            self.mid.clear();
            self.vip.clear();
        }
        Ok(should_clear)
    }

    /// 对应上游 `fetchCaptcha`：请求极验初始参数并记录 `captcha_token`。
    pub fn fetch_captcha(&mut self) -> Result<BiliCaptcha, TaskError> {
        let client = passport_client(None)?;
        let response = client
            .get(CAPTCHA_API)
            .query(&[("source", SMS_SOURCE)])
            .send()
            .map_err(|error| {
                TaskError::new("获取 Bilibili 验证码失败").with_param("detail", error)
            })?;
        if !response.status().is_success() {
            return Err(TaskError::new("获取 Bilibili 验证码失败")
                .with_param("status", response.status().as_u16()));
        }
        let payload: Value = response.json().map_err(|error| {
            TaskError::new("解析 Bilibili 验证码响应失败").with_param("detail", error)
        })?;
        let (captcha, token) = parse_captcha_payload(&payload)?;
        self.captcha_token = token;
        Ok(captcha)
    }

    fn fetch_zone_with_client(client: &reqwest::blocking::Client) -> i64 {
        let Ok(response) = client.get(ZONE_API).send() else {
            return DEFAULT_ZONE;
        };
        if !response.status().is_success() {
            return DEFAULT_ZONE;
        }
        let Ok(payload) = response.json::<Value>() else {
            return DEFAULT_ZONE;
        };
        parse_zone_payload(&payload)
    }

    /// 对应上游 `fetchCountries`：合并 common/others 并附带 zone 探测的默认区号。
    pub fn fetch_countries(&mut self) -> Result<BiliCountryList, TaskError> {
        let client = passport_client(None)?;
        let response = client.get(COUNTRY_LIST_API).send().map_err(|error| {
            TaskError::new("获取 Bilibili 区号列表失败").with_param("detail", error)
        })?;
        if !response.status().is_success() {
            return Err(TaskError::new("获取 Bilibili 区号列表失败")
                .with_param("status", response.status().as_u16()));
        }
        let payload: Value = response.json().map_err(|error| {
            TaskError::new("解析 Bilibili 区号列表失败").with_param("detail", error)
        })?;
        let default_cid = Self::fetch_zone_with_client(&client);
        Ok(parse_country_list_payload(&payload, default_cid))
    }

    /// 对应上游 `sendSmsCode`：发送短信验证码并记录返回的 `captcha_key`。
    pub fn send_sms_code(
        &mut self,
        cid: i64,
        tel: &str,
        captcha: &CaptchaSolution,
    ) -> Result<String, TaskError> {
        let client = passport_client(None)?;
        let response = client
            .post(SMS_SEND_API)
            .query(&[
                ("cid", cid.to_string()),
                ("tel", tel.to_string()),
                ("token", self.captcha_token.clone()),
                ("source", SMS_SOURCE.to_string()),
                ("challenge", captcha.challenge.clone()),
                ("validate", captcha.validate.clone()),
                ("seccode", captcha.seccode.clone()),
            ])
            .send()
            .map_err(|error| {
                TaskError::new("发送 Bilibili 短信验证码失败").with_param("detail", error)
            })?;
        if !response.status().is_success() {
            return Err(TaskError::new("发送 Bilibili 短信验证码失败")
                .with_param("status", response.status().as_u16()));
        }
        let payload: Value = response.json().map_err(|error| {
            TaskError::new("解析 Bilibili 短信验证码响应失败").with_param("detail", error)
        })?;
        let key = parse_sms_send_payload(&payload)?;
        self.sms_captcha_key = key.clone();
        Ok(key)
    }

    /// 对应上游 `loginSms`：校验短信登录响应并写入提取到的 Cookie。
    pub fn login_sms(&mut self, cid: i64, tel: &str, code: &str) -> Result<String, TaskError> {
        let client = passport_client(None)?;
        let response = client
            .post(SMS_LOGIN_API)
            .query(&[
                ("cid", cid.to_string()),
                ("tel", tel.to_string()),
                ("code", code.to_string()),
                ("source", SMS_SOURCE.to_string()),
                ("captcha_key", self.sms_captcha_key.clone()),
                ("keep", "true".to_string()),
            ])
            .send()
            .map_err(|error| TaskError::new("Bilibili 短信登录失败").with_param("detail", error))?;
        if !response.status().is_success() {
            return Err(TaskError::new("Bilibili 短信登录失败")
                .with_param("status", response.status().as_u16()));
        }
        let cookie_items = collect_response_cookies(&response);
        let payload: Value = response.json().map_err(|error| {
            TaskError::new("解析 Bilibili 短信登录响应失败").with_param("detail", error)
        })?;
        parse_sms_login_payload(&payload)?;
        let cookie = cookie_from_items(&cookie_items);
        if cookie.is_empty() {
            return Err(TaskError::new("登录成功，但未能提取到有效 Cookie"));
        }
        self.set_cookie(&cookie)
    }
}

/// 对应上游 `_fetchAccountInfo` 的 payload 解析（纯函数，便于单测）。
pub fn parse_account_info_payload(payload: &Value) -> Result<BiliAccountInfo, TaskError> {
    let data = payload.get("data").unwrap_or(&Value::Null);
    let code = payload.get("code").and_then(Value::as_i64).unwrap_or(0);
    let is_login = data
        .get("isLogin")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    if code == -101 || !is_login {
        return Ok(BiliAccountInfo::default());
    }
    if code != 0 {
        let message = payload
            .get("message")
            .and_then(Value::as_str)
            .filter(|text| !text.is_empty())
            .unwrap_or("获取登录信息失败");
        return Err(TaskError::new(message));
    }
    let vip_payload = data.get("vip").unwrap_or(&Value::Null);
    let vip_status = data
        .get("vipStatus")
        .and_then(Value::as_i64)
        .or_else(|| vip_payload.get("status").and_then(Value::as_i64))
        .unwrap_or(0);
    let vip = if vip_status != 1 {
        "未开通".to_string()
    } else {
        let label = vip_payload
            .get("label")
            .and_then(|label| label.get("text"))
            .and_then(Value::as_str)
            .or_else(|| {
                data.get("vip_label")
                    .and_then(|label| label.get("text"))
                    .and_then(Value::as_str)
            })
            .unwrap_or("")
            .trim()
            .to_string();
        if !label.is_empty() {
            label
        } else {
            let vip_type = data
                .get("vipType")
                .and_then(Value::as_i64)
                .or_else(|| vip_payload.get("type").and_then(Value::as_i64))
                .unwrap_or(0);
            match vip_type {
                1 => "月度大会员".to_string(),
                2 => "年度大会员".to_string(),
                _ => "大会员".to_string(),
            }
        }
    };
    Ok(BiliAccountInfo {
        is_logged_in: true,
        uname: data
            .get("uname")
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim()
            .to_string(),
        mid: text_of(data.get("mid")),
        vip,
        wbi_data: Some(data.clone()),
    })
}

fn cookie_parts(cookie: &str) -> BTreeMap<String, String> {
    let mut parts = BTreeMap::new();
    for part in cookie.split(';') {
        let part = part.trim();
        if let Some((name, value)) = part.split_once('=') {
            parts.insert(name.trim().to_string(), value.trim().to_string());
        }
    }
    parts
}

/// 对应上游 `_logout`：缺少必要 Cookie 时直接算已清除；成功 code=0 && status=true 或有 Cookie 时也按上游
/// 返回 `Ok(true)` 处理，其余返回错误文案。
pub fn logout_request(cookie: &str) -> Result<bool, TaskError> {
    let parts = cookie_parts(cookie);
    let required = ["DedeUserID", "bili_jct", "SESSDATA"];
    if required
        .iter()
        .any(|name| parts.get(*name).map(|v| v.is_empty()).unwrap_or(true))
    {
        return Ok(true);
    }
    let client = configure_ghost_client(reqwest::blocking::Client::builder())
        .connect_timeout(Duration::from_secs(15))
        .timeout(Duration::from_secs(30))
        .default_headers({
            let mut headers = reqwest::header::HeaderMap::new();
            if let Ok(value) = reqwest::header::HeaderValue::from_str(cookie) {
                headers.insert(reqwest::header::COOKIE, value);
            }
            if let Ok(value) = reqwest::header::HeaderValue::from_str("https://www.bilibili.com/") {
                headers.insert(reqwest::header::REFERER, value);
            }
            if let Ok(value) = reqwest::header::HeaderValue::from_str("https://www.bilibili.com") {
                headers.insert(reqwest::header::ORIGIN, value);
            }
            headers
        })
        .build()
        .map_err(|error| TaskError::new("退出登录失败").with_param("detail", error))?;
    let csrf = parts.get("bili_jct").cloned().unwrap_or_default();
    let response = client
        .post(LOGOUT_API)
        .form(&[
            ("biliCSRF", csrf.as_str()),
            ("gourl", "https://www.bilibili.com/"),
        ])
        .send()
        .map_err(|error| TaskError::new("退出登录失败").with_param("detail", error))?;
    if !response.status().is_success() {
        return Err(TaskError::new("退出登录失败").with_param("status", response.status().as_u16()));
    }
    let content_type = response
        .headers()
        .get("content-type")
        .and_then(|value| value.to_str().ok())
        .unwrap_or("")
        .to_ascii_lowercase();
    if !content_type.contains("application/json") {
        return Ok(true);
    }
    let payload: Value = response
        .json()
        .map_err(|error| TaskError::new("退出登录失败").with_param("detail", error))?;
    if payload.get("code").and_then(Value::as_i64) == Some(0)
        && payload.get("status").and_then(Value::as_bool) == Some(true)
    {
        return Ok(true);
    }
    Err(TaskError::new(
        payload
            .get("message")
            .and_then(Value::as_str)
            .filter(|text| !text.is_empty())
            .unwrap_or("退出登录失败"),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn cookie_is_normalized_and_ordered() {
        assert_eq!(
            to_cookie("foo=1;\n bili_jct=abc ; SESSDATA = s ; empty= ; DedeUserID=42;foo=2"),
            "SESSDATA=s; bili_jct=abc; DedeUserID=42; foo=2"
        );
        assert_eq!(to_cookie(" ; = ; "), "");
    }

    #[test]
    fn mixin_key_and_wbi_signature_match_reference_vector() {
        let data = json!({
            "wbi_img": {
                "img_url": "https://i0.hdslb.com/bfs/wbi/7cd084941338484aae1ad9425b84077c.png",
                "sub_url": "https://i0.hdslb.com/bfs/wbi/4932caff0ff746eab6f01bf08b70ac45.png"
            }
        });
        let key = to_mixin_key(&data);
        assert_eq!(key, "ea1db124af3c7062474693fa704f4ff8");
        let mut params = BTreeMap::new();
        params.insert("foo".to_string(), "114!514".to_string());
        params.insert("bar".to_string(), "1919810".to_string());
        let signed = sign_wbi_params_at(&params, &key, 1702204169);
        assert_eq!(signed.get("foo").map(String::as_str), Some("114514"));
        assert_eq!(signed.get("wts").map(String::as_str), Some("1702204169"));
        assert_eq!(
            signed.get("w_rid").map(String::as_str),
            Some("b65f0113252d1a564c9f59f5a8fb2064")
        );
        // 无 mixinKey 时原样返回（不加 wts/w_rid）。
        let unsigned = sign_wbi_params_at(&params, "", 123);
        assert_eq!(unsigned, params);
    }

    #[test]
    fn account_info_payload_variants() {
        let logged_out = parse_account_info_payload(&json!({"code": -101, "data": {}})).unwrap();
        assert!(!logged_out.is_logged_in);

        let info = parse_account_info_payload(&json!({
            "code": 0,
            "data": {
                "isLogin": true,
                "uname": " 测试用户 ",
                "mid": 123,
                "vipStatus": 1,
                "vip": {"type": 2, "label": {"text": "年度大会员"}},
                "wbi_img": {
                    "img_url": "https://i0.hdslb.com/bfs/wbi/7cd084941338484aae1ad9425b84077c.png",
                    "sub_url": "https://i0.hdslb.com/bfs/wbi/4932caff0ff746eab6f01bf08b70ac45.png"
                }
            }
        }))
        .unwrap();
        assert!(info.is_logged_in);
        assert_eq!(info.uname, "测试用户");
        assert_eq!(info.mid, "123");
        assert_eq!(info.vip, "年度大会员");
        let mut account = BilibiliAccount::default();
        account.apply_account_info(&info);
        assert_eq!(account.mixin_key, "ea1db124af3c7062474693fa704f4ff8");

        let error = parse_account_info_payload(
            &json!({"code": 1234, "message": "坏了", "data": {"isLogin": true}}),
        )
        .unwrap_err();
        assert_eq!(error.to_string(), "坏了");
    }

    #[test]
    fn qr_generate_and_poll_payloads() {
        let code = parse_qr_generate_payload(&json!({
            "code": 0,
            "data": {"url": "https://passport.bilibili.com/h5-app/passport/login/scan?navhide=1&qrcode_key=abc", "qrcode_key": "abc"}
        }))
        .unwrap();
        assert_eq!(code.qrcode_key, "abc");
        assert!(code.url.contains("qrcode_key=abc"));
        assert_eq!(
            parse_qr_generate_payload(&json!({"code": 0, "data": {"url": "x"}}))
                .unwrap_err()
                .to_string(),
            "二维码接口返回了不完整的数据"
        );
        assert_eq!(
            parse_qr_generate_payload(&json!({"code": 1, "message": "被限制"}))
                .unwrap_err()
                .to_string(),
            "被限制"
        );

        let waiting =
            parse_qr_poll_payload(&json!({"data": {"code": 86101, "message": "未扫码"}}), &[]);
        assert_eq!(
            waiting,
            QrPollOutcome::Waiting {
                code: QR_UNSCANNED,
                message: "未扫码".to_string()
            }
        );
        assert_eq!(
            parse_qr_poll_payload(&json!({"data": {"code": 86090}}), &[]),
            QrPollOutcome::Waiting {
                code: QR_SCANNED,
                message: String::new()
            }
        );
        assert_eq!(
            parse_qr_poll_payload(&json!({"data": {"code": 86038}}), &[]),
            QrPollOutcome::Expired
        );
        assert_eq!(
            parse_qr_poll_payload(&json!({"data": {"code": 0}}), &[]),
            QrPollOutcome::Failed
        );
        // 优先使用响应 Set-Cookie 中的登录 Cookie，并按 COOKIE_ORDER 归一化顺序。
        let from_headers = parse_qr_poll_payload(
            &json!({"data": {"code": 0}}),
            &[
                ("DedeUserID".to_string(), "42".to_string()),
                ("bili_jct".to_string(), "csrf".to_string()),
                ("SESSDATA".to_string(), "sess".to_string()),
                ("ignored".to_string(), "x".to_string()),
            ],
        );
        assert_eq!(
            from_headers,
            QrPollOutcome::Success {
                cookie: "SESSDATA=sess; bili_jct=csrf; DedeUserID=42".to_string()
            }
        );
        // 无 Set-Cookie 时从成功跳转 URL 解析并做百分号解码。
        let from_url = parse_qr_poll_payload(
            &json!({"data": {"code": 0, "url": "https://www.bilibili.com/?DedeUserID=42&bili_jct=c%2B1&SESSDATA=a%2Cb"}}),
            &[],
        );
        assert_eq!(
            from_url,
            QrPollOutcome::Success {
                cookie: "SESSDATA=a,b; bili_jct=c+1; DedeUserID=42".to_string()
            }
        );
        assert_eq!(cookie_from_qr_url("not a url"), "");
    }

    #[test]
    fn captcha_country_and_sms_payloads() {
        let (captcha, token) = parse_captcha_payload(&json!({
            "code": 0,
            "data": {"geetest": {"gt": "g", "challenge": "c"}, "token": "t"}
        }))
        .unwrap();
        assert_eq!(
            captcha,
            BiliCaptcha {
                gt: "g".to_string(),
                challenge: "c".to_string()
            }
        );
        assert_eq!(token, "t");
        assert_eq!(
            parse_captcha_payload(&json!({"code": 1, "message": "风控"}))
                .unwrap_err()
                .to_string(),
            "风控"
        );
        assert_eq!(
            parse_captcha_payload(&json!({"code": 0, "data": {"token": "t"}}))
                .unwrap_err()
                .to_string(),
            "验证码接口返回了不完整的数据"
        );
        assert_eq!(parse_zone_payload(&json!({"data": {"country_code": 1}})), 1);
        assert_eq!(parse_zone_payload(&json!({"data": {}})), DEFAULT_ZONE);
        assert_eq!(
            parse_zone_payload(&json!({"data": {"country_code": "86"}})),
            86
        );

        let list = parse_country_list_payload(
            &json!({
                "data": {
                    "common": [
                        {"country_id": 86, "country_name": "中国大陆"},
                        {"country_id": "bad", "country_name": "跳过"}
                    ],
                    "others": [
                        {"country_id": "1", "country_name": " 美国 "},
                        {"country_id": 81, "country_name": ""}
                    ]
                }
            }),
            86,
        );
        assert_eq!(list.default_cid, 86);
        assert_eq!(
            list.countries,
            vec![
                BiliCountry {
                    cid: 86,
                    label: "中国大陆 +86".to_string()
                },
                BiliCountry {
                    cid: 1,
                    label: "美国 +1".to_string()
                },
                BiliCountry {
                    cid: 81,
                    label: "+81".to_string()
                },
            ]
        );

        assert_eq!(
            parse_sms_send_payload(&json!({"code": 0, "data": {"captcha_key": "k"}})).unwrap(),
            "k"
        );
        assert_eq!(
            parse_sms_send_payload(&json!({"code": 0, "data": {}}))
                .unwrap_err()
                .to_string(),
            "验证码发送失败"
        );
        assert_eq!(
            parse_sms_send_payload(&json!({"code": 123, "message": "太频繁"}))
                .unwrap_err()
                .to_string(),
            "太频繁"
        );
        parse_sms_login_payload(&json!({"data": {"status": 0}})).unwrap();
        assert_eq!(
            parse_sms_login_payload(&json!({"data": {"status": 2, "message": "验证码错误"}}))
                .unwrap_err()
                .to_string(),
            "验证码错误"
        );
        assert_eq!(
            parse_sms_login_payload(&json!({"data": {}}))
                .unwrap_err()
                .to_string(),
            "登录失败"
        );
    }
}
