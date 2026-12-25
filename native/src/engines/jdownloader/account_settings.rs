//! 逐行移植自 JDownloader 2 `src/org/jdownloader/settings/AccountSettings.java`：
//! 账号表 JSON 容器、`tempDisableOnErrorTimeout`（默认 5 分钟，最小 1 分钟）、
//! `autoAccountRefreshEnabled`（默认 true）、`listID`/`listVersion`（默认 -1）与首次初始化补 listID。
//! 上游 Copyright (C) JD-Team support@jdownloader.org（GPL-3.0，按 AGPL-3.0-or-later 兼容移植）。

use std::collections::HashMap;

use serde::{Deserialize, Serialize};

use super::account_data::AccountData;

/// 对应 `AccountSettings.getTempDisableOnErrorTimeout()` 的默认值（分钟）。
pub const DEFAULT_TEMP_DISABLE_ON_ERROR_TIMEOUT_MINUTES: i32 = 5;
/// `@SpinnerValidator(min = 1, max = Integer.MAX_VALUE)` 的最小值。
pub const MIN_TEMP_DISABLE_ON_ERROR_TIMEOUT_MINUTES: i32 = 1;

/// 对应 `org.jdownloader.settings.AccountSettings`（Storable 配置）。
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct AccountSettings {
    #[serde(rename = "Accounts", alias = "accounts")]
    pub accounts: HashMap<String, Vec<AccountData>>,
    #[serde(
        rename = "TempDisableOnErrorTimeout",
        alias = "tempDisableOnErrorTimeout"
    )]
    pub temp_disable_on_error_timeout: i32,
    #[serde(
        rename = "AutoAccountRefreshEnabled",
        alias = "autoAccountRefreshEnabled"
    )]
    pub auto_account_refresh_enabled: bool,
    #[serde(rename = "ListID", alias = "listID", alias = "listId")]
    pub list_id: i64,
    #[serde(rename = "ListVersion", alias = "listVersion")]
    pub list_version: i64,
}

impl Default for AccountSettings {
    fn default() -> Self {
        Self {
            accounts: HashMap::new(),
            temp_disable_on_error_timeout: DEFAULT_TEMP_DISABLE_ON_ERROR_TIMEOUT_MINUTES,
            auto_account_refresh_enabled: true,
            list_id: -1,
            list_version: -1,
        }
    }
}

impl AccountSettings {
    /// 对应构造器 `config = JsonConfig.create(AccountSettings.class)` 后
    /// `if (config.getListID() <= 0) config.setListID(System.currentTimeMillis())`。
    pub fn with_initialized_list_id(now_ms: i64) -> Self {
        let mut settings = Self::default();
        settings.ensure_list_id(now_ms);
        settings
    }

    /// 对应 `if (config.getListID() <= 0) config.setListID(timeStamp)`。
    pub fn ensure_list_id(&mut self, now_ms: i64) -> i64 {
        if self.list_id <= 0 {
            self.list_id = now_ms;
        }
        self.list_id
    }

    /// 对应 `getTempDisableOnErrorTimeout()` 的分钟值：SpinnerValidator 下限 1。
    pub fn effective_temp_disable_on_error_timeout_minutes(&self) -> i32 {
        self.temp_disable_on_error_timeout
            .max(MIN_TEMP_DISABLE_ON_ERROR_TIMEOUT_MINUTES)
    }

    /// 与上游 `CFG_GENERAL.getAccountTemporarilyDisabledDefaultTimeout()` 对接时使用的毫秒值。
    pub fn temp_disable_on_error_timeout_ms(&self) -> i64 {
        i64::from(self.effective_temp_disable_on_error_timeout_minutes()) * 60_000
    }

    pub fn set_temp_disable_on_error_timeout(&mut self, minutes: i32) {
        self.temp_disable_on_error_timeout = minutes;
    }

    pub fn is_auto_account_refresh_enabled(&self) -> bool {
        self.auto_account_refresh_enabled
    }

    pub fn set_auto_account_refresh_enabled(&mut self, enabled: bool) {
        self.auto_account_refresh_enabled = enabled;
    }

    pub fn get_accounts(&self) -> &HashMap<String, Vec<AccountData>> {
        &self.accounts
    }

    pub fn set_accounts(&mut self, accounts: HashMap<String, Vec<AccountData>>) {
        self.accounts = accounts;
    }

    pub fn get_list_id(&self) -> i64 {
        self.list_id
    }

    pub fn set_list_id(&mut self, list_id: i64) {
        self.list_id = list_id;
    }

    pub fn get_list_version(&self) -> i64 {
        self.list_version
    }

    pub fn set_list_version(&mut self, list_version: i64) {
        self.list_version = list_version;
    }

    pub fn to_json(&self) -> Result<String, String> {
        serde_json::to_string_pretty(self)
            .map_err(|error| format!("序列化 AccountSettings 失败: {error}"))
    }

    pub fn from_json(json: &str) -> Result<Self, String> {
        serde_json::from_str(json).map_err(|error| format!("解析 AccountSettings 失败: {error}"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn defaults_match_account_settings_annotations() {
        let settings = AccountSettings::default();
        assert_eq!(settings.temp_disable_on_error_timeout, 5);
        assert_eq!(settings.temp_disable_on_error_timeout_ms(), 300_000);
        assert!(settings.is_auto_account_refresh_enabled());
        assert_eq!(settings.get_list_id(), -1);
        assert_eq!(settings.get_list_version(), -1);
        assert!(settings.get_accounts().is_empty());

        // 首次初始化与 AccountController 构造器一致：listID<=0 写当前时间戳。
        let initialized = AccountSettings::with_initialized_list_id(1_700_000_000_000);
        assert_eq!(initialized.get_list_id(), 1_700_000_000_000);
        let mut kept = initialized.clone();
        assert_eq!(kept.ensure_list_id(1_800_000_000_000), 1_700_000_000_000);

        // SpinnerValidator 下限 1 分钟。
        let mut clamped = AccountSettings::default();
        clamped.set_temp_disable_on_error_timeout(0);
        assert_eq!(clamped.effective_temp_disable_on_error_timeout_minutes(), 1);
        assert_eq!(clamped.temp_disable_on_error_timeout_ms(), 60_000);
    }

    #[test]
    fn settings_json_accepts_camel_and_pascal_case_and_defaults_missing_fields() {
        let minimal = AccountSettings::from_json("{}").unwrap();
        assert_eq!(minimal, AccountSettings::default());

        let parsed = AccountSettings::from_json(
            r#"{
                "accounts": {"example.com": []},
                "tempDisableOnErrorTimeout": 7,
                "autoAccountRefreshEnabled": false,
                "listId": 12345,
                "listVersion": 67890,
                "unknownField": "ignored"
            }"#,
        )
        .unwrap();
        assert!(!parsed.is_auto_account_refresh_enabled());
        assert_eq!(parsed.temp_disable_on_error_timeout, 7);
        assert_eq!(parsed.temp_disable_on_error_timeout_ms(), 420_000);
        assert_eq!(parsed.list_id, 12_345);
        assert_eq!(parsed.list_version, 67_890);
        assert!(parsed.accounts.contains_key("example.com"));

        let json = parsed.to_json().unwrap();
        assert!(json.contains("\"TempDisableOnErrorTimeout\": 7"));
        assert!(json.contains("\"ListID\": 12345"));
        let roundtrip = AccountSettings::from_json(&json).unwrap();
        assert_eq!(roundtrip, parsed);
    }
}
