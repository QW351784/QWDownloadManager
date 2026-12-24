//! 逐行移植自 JDownloader 2 `org.jdownloader.auth.AuthenticationInfo`、
//! `org.jdownloader.auth.Login` 与 `org.jdownloader.auth.AuthenticationController`：
//! 全局 HTTP/FTP 认证配置表、hostmask/realm 匹配、按优先级排序与校验时间更新。
//! 上游 JDownloader 2 以 GPL-3.0 发布，这里按 AGPL-3.0-or-later 兼容保留版权并移植。

use std::sync::atomic::{AtomicI64, Ordering};
use std::sync::{Mutex, OnceLock};
use std::time::{SystemTime, UNIX_EPOCH};

use regex::RegexBuilder;

static NEXT_AUTHENTICATION_ID: AtomicI64 = AtomicI64::new(1);

fn new_authentication_id() -> i64 {
    NEXT_AUTHENTICATION_ID.fetch_add(1, Ordering::Relaxed)
}

fn now_millis() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_millis() as i64)
        .unwrap_or(0)
}

/// 对应 `AuthenticationInfo.Type`。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AuthenticationType {
    Ftp,
    Http,
}

/// 对应 `org.jdownloader.auth.AuthenticationInfo`。
#[derive(Clone, Debug)]
pub struct AuthenticationInfo {
    id: i64,
    created: i64,
    last_validated: i64,
    enabled: bool,
    username: Option<String>,
    password: Option<String>,
    auth_type: AuthenticationType,
    hostmask: Option<String>,
    realm: Option<String>,
    always_flag: bool,
}

impl Default for AuthenticationInfo {
    fn default() -> Self {
        Self::new()
    }
}

impl AuthenticationInfo {
    pub fn new() -> Self {
        Self {
            id: new_authentication_id(),
            created: now_millis(),
            last_validated: -1,
            enabled: true,
            username: None,
            password: None,
            auth_type: AuthenticationType::Http,
            hostmask: None,
            realm: None,
            always_flag: false,
        }
    }

    pub fn set_id(&mut self, id: i64) {
        self.id = id;
    }

    pub fn get_id(&self) -> i64 {
        self.id
    }

    pub fn get_created(&self) -> i64 {
        self.created
    }

    pub fn set_created(&mut self, created: i64) {
        self.created = created;
    }

    pub fn get_last_validated(&self) -> i64 {
        self.last_validated
    }

    pub fn set_last_validated(&mut self, last_validated: i64) {
        self.last_validated = last_validated;
    }

    pub fn is_enabled(&self) -> bool {
        self.enabled
    }

    pub fn set_enabled(&mut self, enabled: bool) {
        self.enabled = enabled;
    }

    pub fn get_username(&self) -> Option<&str> {
        self.username.as_deref()
    }

    pub fn set_username(&mut self, username: Option<String>) {
        self.username = username;
    }

    pub fn get_password(&self) -> Option<&str> {
        self.password.as_deref()
    }

    pub fn set_password(&mut self, password: Option<String>) {
        self.password = password;
    }

    pub fn get_type(&self) -> AuthenticationType {
        self.auth_type
    }

    pub fn set_type(&mut self, auth_type: AuthenticationType) {
        self.auth_type = auth_type;
    }

    pub fn get_hostmask(&self) -> Option<&str> {
        self.hostmask.as_deref()
    }

    /// 上游 `setHostmask` 总是把 hostmask 归一化为英文小写。
    pub fn set_hostmask(&mut self, hostmask: Option<String>) {
        self.hostmask = hostmask.map(|value| value.to_lowercase());
    }

    pub fn get_realm(&self) -> Option<&str> {
        self.realm.as_deref()
    }

    pub fn set_realm(&mut self, realm: Option<String>) {
        self.realm = realm;
    }

    pub fn is_always_flag(&self) -> bool {
        self.always_flag
    }

    pub fn set_always_flag(&mut self, always_flag: bool) {
        self.always_flag = always_flag;
    }

    /// 上游 `equals` 只比较类型、用户名、密码、realm、hostmask，不比较 id/时间戳。
    pub fn same_credentials(&self, other: &Self) -> bool {
        self.auth_type == other.auth_type
            && self.username == other.username
            && self.password == other.password
            && self.realm == other.realm
            && self.hostmask == other.hostmask
    }
}

impl PartialEq for AuthenticationInfo {
    fn eq(&self, other: &Self) -> bool {
        self.same_credentials(other)
    }
}

impl Eq for AuthenticationInfo {}

/// 对应 `org.jdownloader.auth.Login`。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Login {
    auth_type: AuthenticationType,
    host: String,
    realm: Option<String>,
    username: Option<String>,
    password: Option<String>,
    always_flag: bool,
    source_id: Option<i64>,
}

impl Login {
    pub fn new(
        auth_type: AuthenticationType,
        host: String,
        realm: Option<String>,
        username: Option<String>,
        password: Option<String>,
        always_flag: bool,
    ) -> Self {
        Self {
            auth_type,
            host,
            realm,
            username,
            password,
            always_flag,
            source_id: None,
        }
    }

    fn with_source_id(mut self, id: i64) -> Self {
        self.source_id = Some(id);
        self
    }

    pub fn get_realm(&self) -> Option<&str> {
        self.realm.as_deref()
    }

    pub fn is_always_flag(&self) -> bool {
        self.always_flag
    }

    pub fn get_username(&self) -> Option<&str> {
        self.username.as_deref()
    }

    pub fn get_password(&self) -> Option<&str> {
        self.password.as_deref()
    }

    pub fn get_type(&self) -> AuthenticationType {
        self.auth_type
    }

    pub fn get_host(&self) -> &str {
        &self.host
    }

    pub fn source_id(&self) -> Option<i64> {
        self.source_id
    }

    pub fn is_remember_selected(&self) -> bool {
        true
    }

    /// 对应 `Login.validate`：更新底层 `AuthenticationInfo.lastValidated = now`。
    pub fn validate(&self) {
        if let Some(id) = self.source_id {
            AuthenticationController::mark_validated(id);
        }
    }
}

fn controller_state() -> &'static Mutex<Vec<AuthenticationInfo>> {
    static INFOS: OnceLock<Mutex<Vec<AuthenticationInfo>>> = OnceLock::new();
    INFOS.get_or_init(|| Mutex::new(Vec::new()))
}

fn is_blank(value: Option<&str>) -> bool {
    value.map_or(true, str::is_empty)
}

fn cleanup_valid(info: &AuthenticationInfo) -> bool {
    if is_blank(info.hostmask.as_deref()) {
        return false;
    }
    if is_blank(info.username.as_deref()) && is_blank(info.password.as_deref()) {
        return false;
    }
    true
}

fn equals_ignore_case(left: &str, right: &str) -> bool {
    left.eq_ignore_ascii_case(right) || left.to_lowercase() == right.to_lowercase()
}

fn host_matches(hostmask: &str, url_host: &str) -> bool {
    let url_host = url_host.to_lowercase();
    let hostmask = hostmask.to_lowercase();
    if hostmask.contains(['*', '[', '(', '|', '?', '{']) {
        let compile = |pattern: &str| {
            RegexBuilder::new(&format!("^(?:{pattern})$"))
                .case_insensitive(true)
                .build()
                .ok()
                .map(|regex| regex.is_match(&url_host))
        };
        let mut matches = compile(&hostmask);
        if matches != Some(true) {
            let simple = hostmask.replace('*', ".*");
            matches = compile(&simple);
        }
        matches == Some(true)
    } else if hostmask.len() > url_host.len() {
        // hostMask of AuthenticationInfo is longer
        hostmask.contains(&url_host)
    } else {
        // hostMask of urlHost is longer
        url_host.contains(&hostmask)
    }
}

fn protocol_type(url: &str) -> Option<AuthenticationType> {
    let parsed = url::Url::parse(url).ok()?;
    match parsed.scheme().to_ascii_lowercase().as_str() {
        "ftp" => Some(AuthenticationType::Ftp),
        "http" | "https" => Some(AuthenticationType::Http),
        _ => None,
    }
}

/// 对应单例 `org.jdownloader.auth.AuthenticationController`。
pub struct AuthenticationController;

impl AuthenticationController {
    pub fn list() -> Vec<AuthenticationInfo> {
        controller_state()
            .lock()
            .map(|infos| infos.clone())
            .unwrap_or_default()
    }

    /// 对应 `add`：去重（按 `AuthenticationInfo.equals`）并过滤无 hostmask/无账号项。
    pub fn add(info: &AuthenticationInfo) -> bool {
        if !cleanup_valid(info) {
            return false;
        }
        let Ok(mut infos) = controller_state().lock() else {
            return false;
        };
        if infos.iter().any(|existing| existing == info) {
            return false;
        }
        infos.push(info.clone());
        true
    }

    pub fn remove(info: &AuthenticationInfo) -> bool {
        let Ok(mut infos) = controller_state().lock() else {
            return false;
        };
        let before = infos.len();
        infos.retain(|existing| existing != info);
        infos.len() != before
    }

    pub fn remove_all(selected: &[AuthenticationInfo]) -> bool {
        let Ok(mut infos) = controller_state().lock() else {
            return false;
        };
        let before = infos.len();
        infos.retain(|existing| !selected.iter().any(|item| item == existing));
        infos.len() != before
    }

    /// 对应 `getBestLogin`：返回排序后的首个匹配登录。
    pub fn get_best_login(url: &str, realm: Option<&str>) -> Option<Login> {
        Self::get_sorted_logins_list(url, realm).into_iter().next()
    }

    /// 对应 `getSortedLoginsList`：协议/类型、realm、hostmask 过滤，再按
    /// resetrealm 长度、hostmask 长度、alwaysFlag、lastValidated、created 倒序稳定排序。
    pub fn get_sorted_logins_list(url: &str, realm: Option<&str>) -> Vec<Login> {
        let Some(auth_type) = protocol_type(url) else {
            return Vec::new();
        };
        let Ok(parsed) = url::Url::parse(url) else {
            return Vec::new();
        };
        let Some(url_host) = parsed.host_str() else {
            return Vec::new();
        };
        let Ok(infos) = controller_state().lock() else {
            return Vec::new();
        };
        let mut matched: Vec<&AuthenticationInfo> = infos
            .iter()
            .filter(|info| {
                if !info.enabled {
                    return false;
                }
                if realm.is_some_and(|realm| {
                    !info
                        .realm
                        .as_deref()
                        .is_some_and(|info_realm| equals_ignore_case(realm, info_realm))
                }) {
                    return false;
                }
                let Some(hostmask) = info.hostmask.as_deref() else {
                    return false;
                };
                if hostmask.is_empty() || info.auth_type != auth_type {
                    return false;
                }
                host_matches(hostmask, url_host)
            })
            .collect();
        matched.sort_by(|left, right| {
            let realm_len = |info: &AuthenticationInfo| {
                info.realm
                    .as_deref()
                    .map_or(0, |realm| realm.chars().count())
            };
            let hostmask_len = |info: &AuthenticationInfo| {
                info.hostmask
                    .as_deref()
                    .map_or(0, |mask| mask.chars().count())
            };
            realm_len(right)
                .cmp(&realm_len(left))
                .then_with(|| hostmask_len(right).cmp(&hostmask_len(left)))
                .then_with(|| right.always_flag.cmp(&left.always_flag))
                .then_with(|| right.last_validated.cmp(&left.last_validated))
                .then_with(|| right.created.cmp(&left.created))
        });
        matched
            .into_iter()
            .map(|info| {
                Login::new(
                    info.auth_type,
                    info.hostmask.clone().unwrap_or_default(),
                    info.realm.clone(),
                    info.username.clone(),
                    info.password.clone(),
                    info.always_flag,
                )
                .with_source_id(info.id)
            })
            .collect()
    }

    /// 对应 `Login.validate` 写回：`info.setLastValidated(System.currentTimeMillis())`。
    pub fn mark_validated(id: i64) {
        if let Ok(mut infos) = controller_state().lock() {
            if let Some(info) = infos.iter_mut().find(|info| info.id == id) {
                info.last_validated = now_millis();
            }
        }
    }

    /// 对应 `DirectHTTP` 认证成功后的 remember 分支：按 host/realm/username/password
    /// 建立 `AuthenticationInfo`（Type.HTTP）并写入全局表。
    pub fn remember_http_login(
        url: &str,
        realm: Option<&str>,
        username: Option<&str>,
        password: Option<&str>,
    ) -> bool {
        let Ok(parsed) = url::Url::parse(url) else {
            return false;
        };
        let Some(host) = parsed.host_str() else {
            return false;
        };
        let mut info = AuthenticationInfo::new();
        info.set_realm(realm.map(str::to_string));
        info.set_username(username.map(str::to_string));
        info.set_password(password.map(str::to_string));
        info.set_hostmask(Some(host.to_string()));
        info.set_type(AuthenticationType::Http);
        Self::add(&info)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn info(
        hostmask: &str,
        realm: Option<&str>,
        username: &str,
        password: &str,
    ) -> AuthenticationInfo {
        let mut info = AuthenticationInfo::new();
        info.set_hostmask(Some(hostmask.to_string()));
        info.set_realm(realm.map(str::to_string));
        info.set_username(Some(username.to_string()));
        info.set_password(Some(password.to_string()));
        info
    }

    #[test]
    fn hostmask_wildcard_and_plain_matching_follow_upstream() {
        assert!(host_matches("*.example.com", "cdn.example.com"));
        assert!(host_matches("cdn.example.com", "cdn.example.com"));
        assert!(!host_matches("*.example.com", "example.org"));
        assert!(host_matches("example", "www.example.com"));
        assert!(host_matches("www.example.com", "example.com"));
        let mut regex_info = info("reg[0-9]+\\.example\\.com", Some("realm"), "u", "p");
        regex_info.set_realm(Some("realm".to_string()));
        assert!(AuthenticationController::add(&regex_info));
        let login = AuthenticationController::get_best_login(
            "https://reg42.example.com/file",
            Some("realm"),
        );
        assert_eq!(
            login.and_then(|login| login.get_username().map(str::to_string)),
            Some("u".to_string())
        );
        assert!(AuthenticationController::remove(&regex_info));
        assert!(AuthenticationController::get_best_login(
            "https://reg42.example.com/file",
            Some("realm")
        )
        .is_none());
    }

    #[test]
    fn sorted_logins_prefer_longer_realm_then_hostmask_then_always_flag_and_times() {
        let host = "sort-authentication-controller.test";
        let url = format!("https://{host}/path");
        let mut short_realm = info(host, Some("r"), "short-realm", "p");
        short_realm.set_created(100);
        let mut long_realm = info(host, Some("long-realm"), "long-realm", "p");
        long_realm.set_created(90);
        let mut short_mask = info(
            "sort-authentication-controller",
            Some("long-realm"),
            "short-mask",
            "p",
        );
        short_mask.set_created(999);
        assert!(AuthenticationController::add(&short_realm));
        assert!(AuthenticationController::add(&long_realm));
        assert!(AuthenticationController::add(&short_mask));
        let logins = AuthenticationController::get_sorted_logins_list(&url, None);
        let names: Vec<&str> = logins
            .iter()
            .filter_map(|login| login.get_username())
            .collect();
        assert_eq!(names, vec!["long-realm", "short-mask", "short-realm"]);
        assert_eq!(logins[0].get_realm(), Some("long-realm"));
        assert!(AuthenticationController::remove_all(&[
            short_realm.clone(),
            long_realm.clone(),
            short_mask.clone()
        ]));

        let mut older = info("sort-flag-authentication.test", None, "older-flag", "p");
        older.set_always_flag(false);
        older.set_last_validated(500);
        older.set_created(500);
        let mut newer = info(
            "sort-flag-authentication.test",
            None,
            "newer-validated",
            "p",
        );
        newer.set_always_flag(true);
        newer.set_last_validated(1);
        newer.set_created(1);
        let mut latest = info(
            "sort-flag-authentication.test",
            None,
            "latest-validated",
            "p",
        );
        latest.set_always_flag(false);
        latest.set_last_validated(999);
        latest.set_created(1);
        assert!(AuthenticationController::add(&older));
        assert!(AuthenticationController::add(&newer));
        assert!(AuthenticationController::add(&latest));
        let logins = AuthenticationController::get_sorted_logins_list(
            "https://sort-flag-authentication.test/x",
            None,
        );
        let names: Vec<&str> = logins
            .iter()
            .filter_map(|login| login.get_username())
            .collect();
        assert_eq!(
            names,
            vec!["newer-validated", "latest-validated", "older-flag"]
        );
        assert!(AuthenticationController::remove_all(&[
            older, newer, latest
        ]));
    }

    #[test]
    fn add_rejects_invalid_duplicates_and_remove_matches_equality() {
        let mut invalid = AuthenticationInfo::new();
        invalid.set_username(Some("u".to_string()));
        assert!(!AuthenticationController::add(&invalid));
        let mut empty_login = AuthenticationInfo::new();
        empty_login.set_hostmask(Some("auth-invalid.test".to_string()));
        empty_login.set_username(Some(String::new()));
        empty_login.set_password(Some(String::new()));
        assert!(!AuthenticationController::add(&empty_login));

        let first = info("auth-duplicate.test", None, "u", "p");
        let duplicate = info("AUTH-DUPLICATE.TEST", None, "u", "p");
        assert_eq!(first.get_hostmask(), Some("auth-duplicate.test"));
        assert!(AuthenticationController::add(&first));
        assert!(!AuthenticationController::add(&duplicate));
        assert!(AuthenticationController::remove(&duplicate));
        assert!(!AuthenticationController::remove(&first));
    }

    #[test]
    fn validate_updates_last_validated_and_realm_and_protocol_filter() {
        let mut http = info("validated-auth.test", Some("realm-x"), "http-user", "p");
        http.set_last_validated(10);
        let mut ftp = info("validated-auth.test", None, "ftp-user", "p");
        ftp.set_type(AuthenticationType::Ftp);
        assert!(AuthenticationController::add(&http));
        assert!(AuthenticationController::add(&ftp));
        let login = AuthenticationController::get_best_login(
            "http://validated-auth.test/a",
            Some("REALM-X"),
        )
        .unwrap();
        assert_eq!(login.get_username(), Some("http-user"));
        login.validate();
        let updated = AuthenticationController::list()
            .into_iter()
            .find(|item| item.get_username() == Some("http-user"))
            .unwrap();
        assert!(updated.get_last_validated() > 10);
        assert!(AuthenticationController::get_best_login(
            "http://validated-auth.test/a",
            Some("other-realm")
        )
        .is_none());
        let ftp_login =
            AuthenticationController::get_best_login("ftp://validated-auth.test/a", None).unwrap();
        assert_eq!(ftp_login.get_username(), Some("ftp-user"));
        assert!(
            AuthenticationController::get_best_login("file://validated-auth.test/a", None)
                .is_none()
        );
        let mut disabled = info("disabled-auth.test", None, "disabled-user", "p");
        disabled.set_enabled(false);
        assert!(AuthenticationController::add(&disabled));
        assert!(
            AuthenticationController::get_best_login("https://disabled-auth.test/a", None)
                .is_none()
        );
        assert!(AuthenticationController::remove_all(&[http, ftp, disabled]));
    }

    #[test]
    fn remember_http_login_adds_valid_entry_and_marks_login_validation() {
        let mut info = info(
            "remember-auth.test",
            Some("remember-realm"),
            "remember-u",
            "remember-p",
        );
        info.set_created(1);
        info.set_last_validated(1);
        assert!(AuthenticationController::add(&info));
        let login = AuthenticationController::get_best_login(
            "https://remember-auth.test/file",
            Some("remember-realm"),
        )
        .unwrap();
        login.validate();
        let validated = AuthenticationController::list()
            .into_iter()
            .find(|item| item.get_username() == Some("remember-u"))
            .unwrap();
        assert!(validated.get_last_validated() > 1);
        assert!(AuthenticationController::remove(&validated));
        assert!(AuthenticationController::remember_http_login(
            "https://remember-new-auth.test/file",
            Some("remember-new-realm"),
            Some("new-u"),
            Some("new-p"),
        ));
        let remembered = AuthenticationController::get_best_login(
            "https://remember-new-auth.test/other",
            Some("remember-new-realm"),
        )
        .unwrap();
        assert_eq!(remembered.get_username(), Some("new-u"));
        assert_eq!(remembered.get_password(), Some("new-p"));
        let stored = AuthenticationController::list()
            .into_iter()
            .find(|item| item.get_username() == Some("new-u"))
            .unwrap();
        assert!(AuthenticationController::remove(&stored));
    }
}
