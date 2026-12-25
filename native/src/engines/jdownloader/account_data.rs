//! 逐行移植自 JDownloader 2 `src/org/jdownloader/settings/AccountData.java`：
//! 账号持久化 DTO（账号/AccountInfo 字段、错误类型、临时禁用超时、属性表与 JSON 键名），
//! 并提供 `AccountController` 的账号表保存/恢复（`AccountSettings.accounts` JSON 顶层结构）。
//! 上游 Copyright (C) 2009 JD-Team support@jdownloader.org（GPL-3.0，按 AGPL-3.0-or-later 兼容移植）。
//! 说明：`PropertyValue` 仅保留 Bool/Int/Str/StringSet/Pairs/StrList，通用属性表中的其它 JSON 值
//! （对象/混合数组/浮点）以紧凑 JSON 字符串保存；`StringSet` 恢复为 `StrList`。
//! `AccountController.loadAccounts` 的 `PluginFinder` 插件归属与多主机白名单重写在 `account_controller.rs` 的
//! `load_accounts_with_plugin_finder` 中完成；真实磁盘文件导入导出外壳仍待补。

use std::collections::HashMap;

use serde::{Deserialize, Deserializer, Serialize};
use serde_json::Value;

use super::account::{Account, AccountError, AccountInfo};
use super::contract::PropertyValue;

/// 对应 `jd.plugins.Account.AccountError` 的持久化名称（`enumToString`）。
fn account_error_to_name(error: AccountError) -> &'static str {
    match error {
        AccountError::TempDisabled => "TempDisabled",
        AccountError::Expired => "Expired",
        AccountError::Invalid => "Invalid",
        AccountError::PluginError => "PluginError",
    }
}

/// 对应 `AccountError.valueOf(errorType)`；未知名称返回 `None`（上游 catch 后忽略）。
fn account_error_from_name(name: &str) -> Option<AccountError> {
    match name {
        "TempDisabled" => Some(AccountError::TempDisabled),
        "Expired" => Some(AccountError::Expired),
        "Invalid" => Some(AccountError::Invalid),
        "PluginError" => Some(AccountError::PluginError),
        _ => None,
    }
}

/// 把移植层 `PropertyValue` 转成 storable 属性表中的 JSON 值。
pub fn property_value_to_json(value: &PropertyValue) -> Value {
    match value {
        PropertyValue::Bool(value) => Value::Bool(*value),
        PropertyValue::Int(value) => Value::from(*value),
        PropertyValue::Str(value) => Value::String(value.clone()),
        PropertyValue::StringSet(values) => {
            let mut sorted: Vec<String> = values.iter().cloned().collect();
            sorted.sort();
            Value::Array(sorted.into_iter().map(Value::String).collect())
        }
        PropertyValue::Pairs(values) => Value::Array(
            values
                .iter()
                .map(|(key, value)| {
                    Value::Array(vec![
                        Value::String(key.clone()),
                        Value::String(value.clone()),
                    ])
                })
                .collect(),
        ),
        PropertyValue::StrList(values) => {
            Value::Array(values.iter().cloned().map(Value::String).collect())
        }
    }
}

/// 把 storable JSON 属性值还原为 `PropertyValue`；`null` 表示属性不存在。
/// 无法精确表达的值转成紧凑 JSON 字符串，保证不丢原始信息。
pub fn json_to_property_value(value: &Value) -> Option<PropertyValue> {
    match value {
        Value::Null => None,
        Value::Bool(value) => Some(PropertyValue::Bool(*value)),
        Value::Number(value) => Some(match value.as_i64() {
            Some(value) => PropertyValue::Int(value),
            None => PropertyValue::Str(value.to_string()),
        }),
        Value::String(value) => Some(PropertyValue::Str(value.clone())),
        Value::Array(items) => {
            if items.iter().all(Value::is_string) {
                let list = items
                    .iter()
                    .map(|item| item.as_str().unwrap_or_default().to_string())
                    .collect::<Vec<_>>();
                return Some(PropertyValue::StrList(list));
            }
            if items.iter().all(|item| {
                item.as_array().is_some_and(|pair| {
                    pair.len() == 2
                        && pair.first().is_some_and(Value::is_string)
                        && pair.get(1).is_some_and(Value::is_string)
                })
            }) {
                let pairs = items
                    .iter()
                    .map(|item| {
                        let pair = item.as_array().unwrap();
                        (
                            pair[0].as_str().unwrap_or_default().to_string(),
                            pair[1].as_str().unwrap_or_default().to_string(),
                        )
                    })
                    .collect::<Vec<_>>();
                return Some(PropertyValue::Pairs(pairs));
            }
            Some(PropertyValue::Str(value.to_string()))
        }
        Value::Object(_) => Some(PropertyValue::Str(value.to_string())),
    }
}

fn properties_to_json(properties: &HashMap<String, PropertyValue>) -> HashMap<String, Value> {
    properties
        .iter()
        .map(|(key, value)| (key.clone(), property_value_to_json(value)))
        .collect()
}

fn properties_from_json(properties: &HashMap<String, Value>) -> HashMap<String, PropertyValue> {
    properties
        .iter()
        .filter_map(|(key, value)| {
            json_to_property_value(value).map(|property| (key.clone(), property))
        })
        .collect()
}

/// 上游 Storable 可能把 `properties` 写成 `null`；按默认空表反序列化以兼容旧配置。
fn deserialize_null_default<'de, D, T>(deserializer: D) -> Result<T, D::Error>
where
    D: Deserializer<'de>,
    T: Default + Deserialize<'de>,
{
    Ok(Option::<T>::deserialize(deserializer)?.unwrap_or_default())
}

/// 对应 `org.jdownloader.settings.AccountData`（Storable）。
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct AccountData {
    #[serde(deserialize_with = "deserialize_null_default")]
    properties: HashMap<String, Value>,
    hoster: Option<String>,
    max_simultan_downloads: i32,
    password: Option<String>,
    info_properties: Option<HashMap<String, Value>>,
    create_time: i64,
    traffic_left: i64,
    traffic_max: i64,
    valid_until: i64,
    active: bool,
    enabled: bool,
    tmp_disabled_timeout: i64,
    hoster_history: Option<Vec<String>>,
    traffic_unlimited: bool,
    specialtraffic: bool,
    user: Option<String>,
    concurrent_use_possible: bool,
    id: i64,
    error_type: Option<String>,
    error_string: Option<String>,
    status_string: Option<String>,
    traffic_refill: bool,
}

impl Default for AccountData {
    fn default() -> Self {
        Self {
            properties: HashMap::new(),
            hoster: None,
            max_simultan_downloads: 0,
            password: None,
            info_properties: None,
            create_time: 0,
            traffic_left: 0,
            traffic_max: 0,
            valid_until: 0,
            active: false,
            enabled: false,
            tmp_disabled_timeout: -1,
            hoster_history: None,
            traffic_unlimited: false,
            specialtraffic: false,
            user: None,
            concurrent_use_possible: true,
            id: -1,
            error_type: None,
            error_string: None,
            status_string: None,
            traffic_refill: true,
        }
    }
}

impl AccountData {
    /// 对应 `AccountData.create(Account)`：只写入 storable/原始字段。
    pub fn create(account: &Account) -> Self {
        let mut ret = Self {
            properties: properties_to_json(&account.clone_properties()),
            id: account.get_id() as i64,
            error_type: account
                .get_error()
                .map(|error| account_error_to_name(error).to_string()),
            tmp_disabled_timeout: account.get_tmp_disabled_timeout(),
            error_string: account.get_error_string().map(str::to_string),
            hoster_history: account.get_hoster_history().map(|items| items.to_vec()),
            concurrent_use_possible: account.is_concurrent_use_possible(),
            enabled: account.is_enabled(),
            hoster: account.get_hoster().map(str::to_string),
            max_simultan_downloads: account.get_max_simultan_downloads(),
            password: account.get_pass(),
            user: account.get_user().map(str::to_string),
            ..Self::default()
        };
        if let Some(ai) = account.get_account_info() {
            ret.info_properties = Some(properties_to_json(ai.get_properties()));
            ret.traffic_refill = ai.is_traffic_refill();
            ret.create_time = ai.get_create_time();
            ret.traffic_left = ai.get_traffic_left();
            ret.traffic_max = ai.get_traffic_max();
            ret.valid_until = ai.get_valid_until();
            ret.traffic_unlimited = ai.is_unlimited_traffic();
            ret.specialtraffic = ai.is_special_traffic();
            ret.status_string = ai.get_status().map(str::to_string);
        }
        ret
    }

    /// 对应 `AccountData.toAccount()`：保留上游的调用顺序（先挂空 AccountInfo 再填字段，
    /// 错误先按相对超时设置再覆盖为保存的绝对 `tmpDisabledTimeout`）。
    pub fn to_account(&self) -> Account {
        let mut ret = Account::with_optional(self.user.as_deref(), self.password.as_deref());
        ret.set_properties(properties_from_json(&self.properties));
        if let Some(info_properties) = self.info_properties.as_ref() {
            ret.set_account_info(Some(AccountInfo::new()));
            let ai = ret.account_info_mut().expect("account info just installed");
            ai.set_properties(properties_from_json(info_properties));
            ai.set_create_time(self.create_time);
            ai.set_traffic_left(self.traffic_left);
            ai.set_traffic_max(self.traffic_max);
            ai.set_valid_until(self.valid_until);
            ai.set_status(self.status_string.as_deref());
            ai.set_traffic_refill(self.traffic_refill);
            if self.traffic_unlimited {
                ai.set_unlimited_traffic();
            }
            ai.set_special_traffic(self.specialtraffic);
        }
        ret.set_hoster_history(self.hoster_history.as_deref());
        if self.id > 0 {
            ret.set_id(self.id as u64);
        }
        ret.set_concurrent_use_possible(self.concurrent_use_possible);
        ret.set_enabled(self.enabled, false);
        ret.set_hoster(self.hoster.as_deref());
        ret.set_max_simultan_downloads(self.max_simultan_downloads);
        ret.set_pass(self.password.as_deref(), false);
        ret.set_user(self.user.as_deref());
        if let Some(error_type) = self.error_type.as_deref() {
            if !error_type.is_empty() {
                if let Some(error) = account_error_from_name(error_type) {
                    ret.set_error(
                        Some(error),
                        self.tmp_disabled_timeout,
                        self.error_string.as_deref(),
                        true,
                        super::account::current_time_millis(),
                    );
                }
            }
        }
        ret.set_tmp_disabled_timeout(self.tmp_disabled_timeout);
        ret
    }

    pub fn get_properties(&self) -> &HashMap<String, Value> {
        &self.properties
    }

    pub fn set_properties(&mut self, properties: HashMap<String, Value>) {
        self.properties = properties;
    }

    pub fn get_hoster(&self) -> Option<&str> {
        self.hoster.as_deref()
    }

    pub fn get_max_simultan_downloads(&self) -> i32 {
        self.max_simultan_downloads
    }

    pub fn get_password(&self) -> Option<&str> {
        self.password.as_deref()
    }

    pub fn get_info_properties(&self) -> Option<&HashMap<String, Value>> {
        self.info_properties.as_ref()
    }

    pub fn get_create_time(&self) -> i64 {
        self.create_time
    }

    pub fn get_traffic_left(&self) -> i64 {
        self.traffic_left
    }

    pub fn get_traffic_max(&self) -> i64 {
        self.traffic_max
    }

    pub fn get_valid_until(&self) -> i64 {
        self.valid_until
    }

    pub fn is_active(&self) -> bool {
        self.active
    }

    pub fn is_enabled(&self) -> bool {
        self.enabled
    }

    pub fn get_tmp_disabled_timeout(&self) -> i64 {
        self.tmp_disabled_timeout
    }

    pub fn get_hoster_history(&self) -> Option<&[String]> {
        self.hoster_history.as_deref()
    }

    pub fn is_traffic_unlimited(&self) -> bool {
        self.traffic_unlimited
    }

    pub fn is_specialtraffic(&self) -> bool {
        self.specialtraffic
    }

    pub fn get_user(&self) -> Option<&str> {
        self.user.as_deref()
    }

    pub fn is_concurrent_use_possible(&self) -> bool {
        self.concurrent_use_possible
    }

    pub fn get_id(&self) -> i64 {
        self.id
    }

    pub fn get_error_type(&self) -> Option<&str> {
        self.error_type.as_deref()
    }

    pub fn get_error_string(&self) -> Option<&str> {
        self.error_string.as_deref()
    }

    pub fn get_status_string(&self) -> Option<&str> {
        self.status_string.as_deref()
    }

    pub fn is_traffic_refill(&self) -> bool {
        self.traffic_refill
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn account_data_roundtrip_preserves_fields_and_json_shape() {
        let mut account = Account::new("user", "pass");
        account.set_hoster(Some("example.com"));
        account.set_enabled(false, false);
        account.set_concurrent_use_possible(false);
        account.set_max_simultan_downloads(3);
        account.set_hoster_history(Some(&["a.com".to_string(), "b.com".to_string()]));
        account.set_property("accountBool".to_string(), Some(PropertyValue::Bool(true)));
        account.set_property("accountInt".to_string(), Some(PropertyValue::Int(77)));
        account.set_property(
            "accountList".to_string(),
            Some(PropertyValue::StrList(vec![
                "x".to_string(),
                "y".to_string(),
            ])),
        );
        let mut info = AccountInfo::new();
        info.set_create_time(1234);
        info.set_traffic_left(10);
        info.set_traffic_max(20);
        info.set_valid_until(9999);
        info.set_status(Some("Premium Account"));
        info.set_traffic_refill(false);
        info.set_special_traffic(true);
        info.set_unlimited_traffic();
        info.set_property(
            "multiHostSupport",
            Some(PropertyValue::StrList(vec![
                "hoster-a".to_string(),
                "hoster-b".to_string(),
            ])),
        );
        account.set_account_info(Some(info));
        account.set_error(
            Some(AccountError::TempDisabled),
            -1,
            Some("busy"),
            true,
            1_000,
        );
        account.set_tmp_disabled_timeout(123_456_789);

        let data = AccountData::create(&account);
        let value = serde_json::to_value(&data).unwrap();
        assert_eq!(value["maxSimultanDownloads"], 3);
        assert_eq!(value["concurrentUsePossible"], false);
        assert_eq!(value["tmpDisabledTimeout"], 123_456_789);
        assert_eq!(value["errorType"], "TempDisabled");
        assert_eq!(value["errorString"], "busy");
        assert_eq!(value["trafficUnlimited"], true);
        assert_eq!(value["specialtraffic"], true);
        assert_eq!(value["statusString"], "Premium Account");
        assert_eq!(value["infoProperties"]["multiHostSupport"][1], "hoster-b");
        assert_eq!(value["properties"]["accountBool"], true);
        assert_eq!(
            value["hosterHistory"],
            serde_json::json!(["a.com", "b.com"])
        );
        assert_eq!(value["id"], account.get_id() as i64);
        assert!(value.get("infoProperties").is_some());

        let raw = serde_json::to_string(&data).unwrap();
        let decoded: AccountData = serde_json::from_str(&raw).unwrap();
        let restored = decoded.to_account();
        assert_eq!(restored.get_user(), Some("user"));
        assert_eq!(restored.get_pass().as_deref(), Some("pass"));
        assert_eq!(restored.get_hoster(), Some("example.com"));
        assert!(!restored.is_enabled());
        assert!(!restored.is_concurrent_use_possible());
        assert_eq!(restored.get_max_simultan_downloads(), 3);
        assert_eq!(restored.get_hoster_history().unwrap().len(), 2);
        assert_eq!(restored.get_id(), account.get_id());
        assert_eq!(restored.get_error(), Some(AccountError::TempDisabled));
        assert_eq!(restored.get_error_string(), Some("busy"));
        assert_eq!(restored.get_tmp_disabled_timeout(), 123_456_789);
        assert_eq!(
            restored.get_property("accountBool"),
            Some(&PropertyValue::Bool(true))
        );
        assert_eq!(
            restored.get_property("accountInt"),
            Some(&PropertyValue::Int(77))
        );
        assert_eq!(
            restored.get_property("accountList"),
            Some(&PropertyValue::StrList(vec![
                "x".to_string(),
                "y".to_string()
            ]))
        );
        let restored_info = restored.get_account_info().unwrap();
        assert_eq!(restored_info.get_create_time(), 1234);
        assert_eq!(restored_info.get_traffic_max(), 20);
        assert_eq!(restored_info.get_valid_until(), 9999);
        assert_eq!(restored_info.get_status(), Some("Premium Account"));
        assert!(!restored_info.is_traffic_refill());
        assert!(restored_info.is_special_traffic());
        assert!(restored_info.is_unlimited_traffic());
        assert_eq!(
            restored_info.get_multi_host_support(),
            Some(["hoster-a".to_string(), "hoster-b".to_string()].as_slice())
        );
    }

    #[test]
    fn account_data_to_account_ignores_unknown_error_and_preserves_timeout() {
        let mut data = AccountData::default();
        data.user = Some("u".to_string());
        data.password = Some("p".to_string());
        data.hoster = Some("host".to_string());
        data.enabled = true;
        data.error_type = Some("NotARealError".to_string());
        data.tmp_disabled_timeout = 777;
        let restored = data.to_account();
        assert!(restored.get_account_info().is_none());
        assert_eq!(restored.get_error(), None);
        // 未知错误名被忽略，但 setTmpDisabledTimeout(getTmpDisabledTimeout()) 仍恢复保存值。
        assert_eq!(restored.get_tmp_disabled_timeout(), 777);

        let mut temp = AccountData::default();
        temp.enabled = true;
        temp.error_type = Some("TempDisabled".to_string());
        temp.tmp_disabled_timeout = 888;
        let restored = temp.to_account();
        assert_eq!(restored.get_error(), Some(AccountError::TempDisabled));
        assert_eq!(restored.get_tmp_disabled_timeout(), 888);
    }

    #[test]
    fn account_data_tolerates_null_properties_and_missing_fields() {
        let minimal =
            r#"{"user":"u","password":"p","hoster":"h","enabled":true,"properties":null}"#;
        let decoded: AccountData = serde_json::from_str(minimal).unwrap();
        assert!(decoded.get_properties().is_empty());
        assert_eq!(decoded.get_tmp_disabled_timeout(), -1);
        assert_eq!(decoded.get_id(), -1);
        assert!(decoded.is_concurrent_use_possible());
        assert!(decoded.is_traffic_refill());
        let account = decoded.to_account();
        assert_eq!(account.get_user(), Some("u"));
        assert_eq!(account.get_hoster(), Some("h"));
        assert!(account.is_enabled());
    }

    #[test]
    fn json_property_value_roundtrip_covers_supported_variants() {
        let cases = [
            (PropertyValue::Bool(false), Value::Bool(false)),
            (PropertyValue::Int(-5), Value::from(-5)),
            (
                PropertyValue::Str("s".to_string()),
                Value::String("s".to_string()),
            ),
            (
                PropertyValue::StrList(vec!["a".to_string(), "b".to_string()]),
                serde_json::json!(["a", "b"]),
            ),
            (
                PropertyValue::Pairs(vec![("k".to_string(), "v".to_string())]),
                serde_json::json!([["k", "v"]]),
            ),
        ];
        for (value, expected_json) in cases {
            let json = property_value_to_json(&value);
            assert_eq!(json, expected_json);
            assert_eq!(json_to_property_value(&json), Some(value));
        }
        assert_eq!(json_to_property_value(&Value::Null), None);
        assert_eq!(
            json_to_property_value(&serde_json::json!({"a": 1})),
            Some(PropertyValue::Str("{\"a\":1}".to_string()))
        );
    }
}
