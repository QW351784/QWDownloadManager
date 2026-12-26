//! 逐行移植自 JDownloader 2 `src/jd/plugins/DownloadLinkStorable.java`：
//! DownloadLink 持久化 DTO 字段读写（UID/名称/可用状态/最终状态/linkStatus 映射/大小/进度/
//! URL/主机/分片进度/UrlProtection/启用/创建时间）、`PROTECTED_CONTAINER`/`PROTECTED_DECRYPTER`
//! URL 与属性表的 `CRYPTED:` AES 加解密（`JDCrypt`），以及 `_getDownloadLink` 的
//! `LinkCrawler.cleanURL` 清洗 container/referrer/origin/content URL 后返回入口。
//! 上游 Copyright (C) 2009 JD-Team support@jdownloader.org（GPL-3.0，按 AGPL-3.0-or-later 兼容移植）。
//! 说明：`getPropertiesString` 的 JSON 序列化使用 `account_data` 已移植的
//! `property_value_to_json`/`json_to_property_value` 语义；`_finalizeDeserialization` 仅做
//! 内存缓存失效/通知初始化，Rust 侧无对应瞬态字段。

use std::collections::HashMap;

use serde_json::Value;

use super::account_data::{json_to_property_value, property_value_to_json};
use super::clean_url::clean_url;
use super::contract::{link_status, AvailableStatus, DownloadLink, PropertyValue};
use super::final_link_state::FinalLinkState;
use super::jd_crypt::{
    base64_decode_fast, base64_encode, decrypt_string, encrypt, CRYPTED_PREFIX, JD_CRYPT_KEY,
};
use super::url_protection::UrlProtection;

/// 对应 `DownloadLinkStorable`：持有待序列化/反序列化的 DownloadLink。
#[derive(Clone, Debug, PartialEq)]
pub struct DownloadLinkStorable {
    link: DownloadLink,
}

impl DownloadLinkStorable {
    pub fn new(link: DownloadLink) -> Self {
        Self { link }
    }

    pub fn get_link(&self) -> &DownloadLink {
        &self.link
    }

    /// 对应 `_getDownloadLink()`：依次对 container/referrer/origin/content URL 执行
    /// `LinkCrawler.cleanURL` 写回（null/被过滤值会删除对应属性），再返回内部链接。
    pub fn into_download_link(mut self) -> DownloadLink {
        let container = clean_url(self.link.get_container_url());
        self.link.set_container_url_with(None, container.as_deref());
        let referrer = clean_url(self.link.get_referrer_url());
        self.link.set_referrer_url(referrer.unwrap_or_default());
        let origin = clean_url(self.link.get_origin_url());
        self.link.set_origin_url(origin.as_deref());
        let content = clean_url(self.link.get_content_url());
        self.link.set_content_url(content.as_deref());
        self.link
    }

    pub fn get_availablestatus(&self) -> AvailableStatus {
        self.link.get_available_status()
    }

    pub fn set_availablestatus(&mut self, availablestatus: Option<AvailableStatus>) {
        if let Some(status) = availablestatus {
            self.link.set_available_status(status);
        }
    }

    pub fn get_uid(&self) -> i64 {
        self.link.get_unique_id().get_id()
    }

    /// 对应 `setUID(long)`：`-1` 直接忽略。
    pub fn set_uid(&mut self, id: i64) {
        if id != -1 {
            self.link.set_unique_id_value(id);
        }
    }

    pub fn get_name(&self) -> String {
        self.link.get_name()
    }

    /// 对应 `setName(String)`：`link.setNameUnsafe(name)`。
    pub fn set_name(&mut self, name: Option<&str>) {
        self.link.set_name_unsafe(name);
    }

    /// 对应 `getProperties()`：受保护链接或空属性表返回 None。
    pub fn get_properties(&self) -> Option<&HashMap<String, PropertyValue>> {
        if self.crypt() {
            return None;
        }
        let properties = &self.link.properties;
        if properties.is_empty() {
            None
        } else {
            Some(properties)
        }
    }

    /// 对应 `setProperties(Map)`：null/空表直接返回，否则走 `link.setProperties`。
    pub fn set_properties(&mut self, props: HashMap<String, PropertyValue>) {
        if props.is_empty() {
            return;
        }
        self.link.set_properties(props);
    }

    /// 对应 `setFinalLinkState(String)`：无效名称忽略（上游 valueOf 抛异常后打印栈）。
    pub fn set_final_link_state(&mut self, state: Option<&str>) {
        if let Some(state) = state.and_then(FinalLinkState::from_name) {
            self.link.set_final_link_state_unsafe(Some(state));
        }
    }

    pub fn get_final_link_state(&self) -> Option<String> {
        self.link
            .get_final_link_state()
            .map(|state| state.as_str().to_string())
    }

    /// 对应 `setLinkStatus(Map<String,String>)`：只识别 `status` 键中的
    /// FINISHED / ERROR_FILE_NOT_FOUND / ERROR_FATAL 位并写最终状态。
    pub fn set_link_status(&mut self, status: Option<&HashMap<String, String>>) {
        let Some(status) = status else {
            return;
        };
        let Some(raw) = status.get("status") else {
            return;
        };
        let Ok(link_status_value) = raw.parse::<i32>() else {
            return;
        };
        if link_status_value == link_status::FINISHED
            || has_status(link_status_value, link_status::FINISHED)
        {
            self.link
                .set_final_link_state(Some(FinalLinkState::Finished));
        } else if link_status_value == link_status::ERROR_FILE_NOT_FOUND
            || has_status(link_status_value, link_status::ERROR_FILE_NOT_FOUND)
        {
            self.link
                .set_final_link_state(Some(FinalLinkState::Offline));
        } else if link_status_value == link_status::ERROR_FATAL
            || has_status(link_status_value, link_status::ERROR_FATAL)
        {
            self.link
                .set_final_link_state(Some(FinalLinkState::FailedFatal));
        }
    }

    /// 对应 `getSize()`：`link.getView().getBytesTotal()`。
    pub fn get_size(&self) -> i64 {
        use super::link_view::DownloadLinkView;
        self.link.get_view().get_bytes_total()
    }

    pub fn set_size(&mut self, size: i64) {
        self.link.set_download_size(size);
    }

    /// 对应 `getCurrent()`：`link.getView().getBytesLoaded()`。
    pub fn get_current(&self) -> i64 {
        use super::link_view::DownloadLinkView;
        self.link.get_view().get_bytes_loaded()
    }

    pub fn set_current(&mut self, current: i64) {
        self.link.set_download_current(current);
    }

    /// 对应 `getURL()`：受保护链接返回 `CRYPTED:` + AES(URL) 的 Base64。
    pub fn get_url(&self) -> String {
        let url = self.link.get_plugin_pattern_matcher();
        if !url.is_empty() && self.crypt() {
            if let Some(encrypted) = encrypt(url, &JD_CRYPT_KEY) {
                return format!("{CRYPTED_PREFIX}{}", base64_encode(&encrypted));
            }
        }
        url.to_string()
    }

    /// 对应 `setURL(String)`：空串/null 清空 pattern；`CRYPTED:` 前缀解密；否则原样写入。
    pub fn set_url(&mut self, url: Option<&str>) {
        match url {
            None | Some("") => self.link.set_plugin_pattern_matcher_unsafe(None),
            Some(value) if value.starts_with(CRYPTED_PREFIX) => {
                let decoded = base64_decode_fast(&value[CRYPTED_PREFIX.len()..])
                    .and_then(|bytes| decrypt_string(&bytes, &JD_CRYPT_KEY));
                self.link
                    .set_plugin_pattern_matcher_unsafe(decoded.as_deref());
            }
            Some(value) => self.link.set_plugin_pattern_matcher_unsafe(Some(value)),
        }
    }

    pub fn get_host(&self) -> &str {
        self.link.get_host()
    }

    pub fn set_host(&mut self, host: &str) {
        self.link.set_host(host);
    }

    /// 对应 `getChunkProgress()`：已完成状态返回 null，否则返回分片进度副本。
    pub fn get_chunk_progress(&self) -> Option<Vec<i64>> {
        if FinalLinkState::check_finished(self.link.get_final_link_state()) {
            None
        } else {
            self.link.get_chunks_progress().map(<[i64]>::to_vec)
        }
    }

    /// 对应 `setChunkProgress(long[])`：已完成状态忽略写入。
    pub fn set_chunk_progress(&mut self, progress: Option<Vec<i64>>) {
        if !FinalLinkState::check_finished(self.link.get_final_link_state()) {
            self.link.set_chunks_progress(progress);
        }
    }

    /// 对应 `getUrlProtection()`：枚举名称；异常时回退 `UNSET`（Rust 枚举不会失败）。
    pub fn get_url_protection(&self) -> String {
        self.link.get_url_protection().as_str().to_string()
    }

    /// 对应 `setUrlProtection(String)`：未知名称回退 `UNSET`。
    pub fn set_url_protection(&mut self, protection_type: Option<&str>) {
        let protection = match protection_type {
            Some("PROTECTED_CONTAINER") => UrlProtection::ProtectedContainer,
            Some("PROTECTED_DECRYPTER") => UrlProtection::ProtectedDecrypter,
            _ => UrlProtection::Unset,
        };
        self.link.set_url_protection(Some(protection));
    }

    pub fn is_enabled(&self) -> bool {
        self.link.is_enabled()
    }

    pub fn set_enabled(&mut self, enabled: bool) {
        self.link.set_enabled(enabled);
    }

    pub fn get_created(&self) -> i64 {
        self.link.get_created()
    }

    pub fn set_created(&mut self, time: i64) {
        self.link.set_created(time);
    }

    fn crypt(&self) -> bool {
        matches!(
            self.link.get_url_protection(),
            UrlProtection::ProtectedContainer | UrlProtection::ProtectedDecrypter
        )
    }

    fn properties_to_json(properties: &HashMap<String, PropertyValue>) -> Value {
        let mut map = serde_json::Map::new();
        for (key, value) in properties {
            map.insert(key.clone(), property_value_to_json(value));
        }
        Value::Object(map)
    }

    /// 对应 `getPropertiesString()`：受保护链接非空属性表 AES 加密为 `CRYPTED:` + Base64(JSON)。
    pub fn get_properties_string(&self) -> Option<String> {
        if !self.crypt() {
            return None;
        }
        if self.link.properties.is_empty() {
            return None;
        }
        let json = Self::properties_to_json(&self.link.properties);
        let serialized = serde_json::to_string(&json).ok()?;
        let encrypted = encrypt(&serialized, &JD_CRYPT_KEY)?;
        Some(format!("{CRYPTED_PREFIX}{}", base64_encode(&encrypted)))
    }

    /// 对应 `setPropertiesString(String)`：仅处理 `CRYPTED:` 前缀，解密 JSON 后写入属性表。
    /// 返回是否成功应用（上游解析异常会向外抛出，这里以 false 表示忽略）。
    pub fn set_properties_string(&mut self, properties_string: Option<&str>) -> bool {
        let Some(value) = properties_string else {
            return false;
        };
        if !value.starts_with(CRYPTED_PREFIX) {
            return false;
        }
        let Some(decoded) = base64_decode_fast(&value[CRYPTED_PREFIX.len()..]) else {
            return false;
        };
        let Some(json) = decrypt_string(&decoded, &JD_CRYPT_KEY) else {
            return false;
        };
        let Ok(Value::Object(map)) = serde_json::from_str::<Value>(&json) else {
            return false;
        };
        let mut properties = HashMap::new();
        for (key, value) in map {
            if let Some(property) = json_to_property_value(&value) {
                properties.insert(key, property);
            }
        }
        self.set_properties(properties);
        true
    }
}

fn has_status(is: i32, expected: i32) -> bool {
    (is & expected) != 0
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engines::jdownloader::contract::{
        URL_CONTENT, URL_CUSTOM, URL_ORIGIN, URL_REFERRER,
    };

    fn link() -> DownloadLink {
        DownloadLink::new(
            "movie.mp4",
            "https://example.test/movie.mp4",
            "example.test",
        )
    }

    #[test]
    fn basic_fields_and_link_status_mapping_match_upstream() {
        let mut storable = DownloadLinkStorable::new(link());
        storable.set_uid(123456);
        assert_eq!(storable.get_uid(), 123456);
        storable.set_uid(-1);
        assert_eq!(storable.get_uid(), 123456);
        storable.set_name(Some("renamed.bin"));
        assert_eq!(storable.get_name(), "renamed.bin");
        storable.set_availablestatus(Some(AvailableStatus::True));
        assert_eq!(storable.get_availablestatus(), AvailableStatus::True);
        storable.set_availablestatus(None);
        assert_eq!(storable.get_availablestatus(), AvailableStatus::True);

        storable.set_final_link_state(Some("FAILED_FATAL"));
        assert_eq!(
            storable.get_final_link_state().as_deref(),
            Some("FAILED_FATAL")
        );
        storable.set_final_link_state(Some("NOT_A_STATE"));
        assert_eq!(
            storable.get_final_link_state().as_deref(),
            Some("FAILED_FATAL")
        );
        storable.set_final_link_state(None);
        assert_eq!(
            storable.get_final_link_state().as_deref(),
            Some("FAILED_FATAL")
        );

        let mut status = HashMap::new();
        status.insert("status".to_string(), "6".to_string()); // FINISHED | ERROR_RETRY
        storable.set_link_status(Some(&status));
        assert_eq!(storable.get_final_link_state().as_deref(), Some("FINISHED"));
        status.insert("status".to_string(), "32".to_string()); // ERROR_FILE_NOT_FOUND
        storable.set_link_status(Some(&status));
        assert_eq!(storable.get_final_link_state().as_deref(), Some("OFFLINE"));
        status.insert("status".to_string(), "131072".to_string()); // ERROR_FATAL
        storable.set_link_status(Some(&status));
        assert_eq!(
            storable.get_final_link_state().as_deref(),
            Some("FAILED_FATAL")
        );
        status.insert("status".to_string(), "not-a-number".to_string());
        storable.set_link_status(Some(&status));
        assert_eq!(
            storable.get_final_link_state().as_deref(),
            Some("FAILED_FATAL")
        );
        storable.set_link_status(None);

        storable.set_size(1000);
        storable.set_current(250);
        assert_eq!(storable.get_size(), 1000);
        assert_eq!(storable.get_current(), 250);

        storable.set_chunk_progress(Some(vec![1, 2, 3]));
        assert_eq!(storable.get_chunk_progress(), Some(vec![1, 2, 3]));
        storable.set_final_link_state(Some("FINISHED"));
        assert_eq!(storable.get_chunk_progress(), None);
        storable.set_chunk_progress(Some(vec![9]));
        assert_eq!(storable.get_chunk_progress(), None);

        storable.set_enabled(false);
        assert!(!storable.is_enabled());
        storable.set_created(777);
        assert_eq!(storable.get_created(), 777);
        storable.set_host("other.test");
        assert_eq!(storable.get_host(), "other.test");

        storable.set_url_protection(Some("PROTECTED_DECRYPTER"));
        assert_eq!(storable.get_url_protection(), "PROTECTED_DECRYPTER");
        storable.set_url_protection(Some("garbage"));
        assert_eq!(storable.get_url_protection(), "UNSET");
    }

    #[test]
    fn protected_url_and_properties_encrypt_and_restore() {
        let mut link = link();
        link.set_property("flag", PropertyValue::Bool(true));
        link.set_property("count", PropertyValue::Int(42));
        link.set_property("label", PropertyValue::Str("中文".to_string()));
        link.set_property(
            "list",
            PropertyValue::StrList(vec!["a".to_string(), "b".to_string()]),
        );
        link.set_property(
            "pairs",
            PropertyValue::Pairs(vec![("k".to_string(), "v".to_string())]),
        );
        link.set_url_protection(Some(UrlProtection::ProtectedContainer));
        let mut storable = DownloadLinkStorable::new(link);

        let crypted_url = storable.get_url();
        assert!(crypted_url.starts_with(CRYPTED_PREFIX));
        assert!(!crypted_url.contains("example.test"));
        let plain_url_before = storable.get_link().get_plugin_pattern_matcher().to_string();

        let properties_string = storable.get_properties_string().unwrap();
        assert!(properties_string.starts_with(CRYPTED_PREFIX));

        // 新链接反序列化：密文 URL / 属性串恢复为原值。
        let mut restored = DownloadLinkStorable::new(DownloadLink::new("", "", "example.test"));
        restored.set_url(Some(&crypted_url));
        assert_eq!(
            restored.get_link().get_plugin_pattern_matcher(),
            plain_url_before
        );
        assert!(restored.set_properties_string(Some(&properties_string)));
        assert_eq!(
            restored.get_link().properties.get("flag"),
            Some(&PropertyValue::Bool(true))
        );
        assert_eq!(
            restored.get_link().properties.get("count"),
            Some(&PropertyValue::Int(42))
        );
        assert_eq!(
            restored.get_link().properties.get("label"),
            Some(&PropertyValue::Str("中文".to_string()))
        );
        assert_eq!(
            restored.get_link().properties.get("list"),
            Some(&PropertyValue::StrList(vec![
                "a".to_string(),
                "b".to_string()
            ]))
        );
        assert_eq!(
            restored.get_link().properties.get("pairs"),
            Some(&PropertyValue::Pairs(vec![(
                "k".to_string(),
                "v".to_string()
            )]))
        );

        // 非受保护状态：属性表明文可见，getPropertiesString 返回 None，URL 原样。
        restored.set_url_protection(Some("UNSET"));
        assert!(restored.get_properties().is_some());
        assert_eq!(restored.get_properties_string(), None);
        assert_eq!(restored.get_url(), plain_url_before);
        restored.set_properties(HashMap::new());
        assert!(restored.get_properties().is_some()); // 空表 setProperties 直接返回，旧属性保留
        assert!(!restored.set_properties_string(Some("plain-json")));
        restored.set_url(Some(""));
        restored.set_url(None);
        assert_eq!(restored.get_link().get_plugin_pattern_matcher(), "");
        restored.set_url(Some("https://plain.test/a"));
        assert_eq!(restored.get_url(), "https://plain.test/a");
    }

    #[test]
    fn into_download_link_cleans_all_four_url_properties() {
        let mut source = link();
        source.set_container_url_with(None, Some("directhttp://http://cdn.example.com/box"));
        source.set_referrer_url("m3u8://https://cdn.example.com/list.m3u8");
        source.set_origin_url(Some("https://decrypted.example.com/ref"));
        source.set_content_url(Some("https://cdn.example.com/content.mp4"));
        let cleaned = DownloadLinkStorable::new(source).into_download_link();
        assert_eq!(
            cleaned.get_container_url(),
            Some("http://cdn.example.com/box")
        );
        assert_eq!(
            cleaned.get_referrer_url(),
            Some("https://cdn.example.com/list.m3u8")
        );
        assert_eq!(cleaned.get_origin_url(), None);
        assert_eq!(
            cleaned.get_content_url(),
            Some("https://cdn.example.com/content.mp4")
        );
        // unsupported/uncleanable URL 同样清空属性。
        let mut link = link();
        link.set_origin_url(Some("www.example.com/not-a-url"));
        assert_eq!(
            DownloadLinkStorable::new(link)
                .into_download_link()
                .get_origin_url(),
            None
        );
    }
}
