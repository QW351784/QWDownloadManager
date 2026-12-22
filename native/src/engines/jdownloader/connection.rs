//! 逐行移植自 JDownloader 2 `src/jd/plugins/hoster/DirectHTTP.java#prepareConnection`
//! （606-717 行）：请求方法选择、`streamMod` 临时 `Range: bytes=0-` 头、
//! 403/404/405 的 `autoReferer`/`selfReferer` 递进重试、HEAD 降级 GET、
//! 以及 IOException 时的 HEAD→GET 与 http→https 回退决策。
//! 上游 Copyright (C) 2009 JD-Team support@jdownloader.org（GPL-3.0，按 AGPL-3.0-or-later 兼容移植）。

use std::collections::{HashMap, HashSet};

use super::contract::{DownloadLink, PropertyValue};
use super::direct_http::{
    DirectHttp, PROPERTY_AUTO_REFERER, PROPERTY_DISABLE_PREFIX, PROPERTY_ENABLE_PREFIX,
    PROPERTY_REQUEST_TYPE,
};

pub const SESSION_TRUST_HEAD: &str = "SESSION_TRUST_HEAD";
pub const SESSION_AUTHORIZATION: &str = "SESSION_AUTHORIZATION";
pub const OPEN_RANGE_HEADER_NAME: &str = "Range";
pub const OPEN_RANGE_HEADER_VALUE: &str = "bytes=0-";
pub const PROPERTY_STREAM_MOD: &str = "streamMod";
pub const OPTION_AVOID_OPEN_RANGE: &str = "avoidOpenRange";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RequestMethod {
    Head,
    Get,
    Post,
}

impl RequestMethod {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Head => "HEAD",
            Self::Get => "GET",
            Self::Post => "POST",
        }
    }
}

/// `prepareConnection` 发出的请求计划。`temporary_range_header=true` 表示宿主在请求结束后
/// 需要移除 `Range` 头（对应上游 `finally { br.getHeaders().remove(HEADER_REQUEST_RANGE) }`）。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PrepareRequestPlan {
    pub method: RequestMethod,
    pub url: String,
    pub headers: HashMap<String, String>,
    pub post_data: Option<String>,
    pub temporary_range_header: bool,
}

/// `prepareConnection` 收到响应后的下一步。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PrepareResponseAction {
    /// 返回当前连接。
    Return,
    /// 对应 `prepareConnection(... round + 1, requestType, optionSet)`。
    RetrySameMethod,
    /// 对应 HEAD 无支持/404 时 `prepareConnection(... round + 1, "GET", optionSet)`。
    RetryGet,
}

/// `prepareConnection` 捕获 `IOException` 后的下一步。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PrepareIoAction {
    /// HEAD 失败后改用 GET；若 GET 也失败且原 URL 是 http:// 则再升级 https 重试。
    TryGet { upgrade_https_on_failure: bool },
    /// 原请求不是 HEAD；若 URL 是 http:// 则升级为 https 重试。
    UpgradeHttps,
    /// 向上抛出异常。
    Propagate,
}

/// 对应 `StringUtils.startsWithCaseInsensitive(downloadURL, "http://")`，返回升级后的 URL。
pub fn upgrade_http_to_https(download_url: &str) -> Option<String> {
    if download_url.len() >= 7 && download_url[..7].eq_ignore_ascii_case("http://") {
        Some(format!("https://{}", &download_url[7..]))
    } else {
        None
    }
}

impl DirectHttp {
    /// 对应 `prepareConnection(br, downloadLink, optionSet)` 的请求构造部分。
    pub fn plan_prepare_connection(
        &self,
        link: &DownloadLink,
        option_set: &HashSet<String>,
    ) -> Result<PrepareRequestPlan, super::contract::PluginException> {
        let request_type = link
            .get_string_property(PROPERTY_REQUEST_TYPE, None)
            .unwrap_or_else(|| {
                if DirectHttp::is_prefer_head_request(Some(option_set)) {
                    "HEAD".to_string()
                } else {
                    "GET".to_string()
                }
            });
        let mut headers = self.build_request_headers(link, Some(option_set));
        let mut temporary_range_header = false;
        if (link.get_property(PROPERTY_STREAM_MOD).is_some()
            || option_set.contains(PROPERTY_STREAM_MOD))
            && !option_set.contains(OPTION_AVOID_OPEN_RANGE)
        {
            temporary_range_header = true;
            headers.insert(
                OPEN_RANGE_HEADER_NAME.to_string(),
                OPEN_RANGE_HEADER_VALUE.to_string(),
            );
        }
        let post_data = link.get_string_property("post", None);
        let trust_head_request = match self.get_session_value(link, SESSION_TRUST_HEAD) {
            Some(PropertyValue::Bool(value)) => Some(value),
            _ => None,
        };
        let (method, post_data) = if post_data.is_some() || request_type == "POST" {
            (RequestMethod::Post, post_data)
        } else if request_type == "GET" {
            (RequestMethod::Get, None)
        } else if trust_head_request != Some(false) && request_type == "HEAD" {
            (RequestMethod::Head, None)
        } else {
            (RequestMethod::Get, None)
        };
        let url = self.get_download_url(link)?;
        Ok(PrepareRequestPlan {
            method,
            url,
            headers,
            post_data,
            temporary_range_header,
        })
    }

    /// 对应 `prepareConnection` 收到响应码后的分支（含对 `optionSet` 的递进修改）。
    pub fn classify_prepare_response(
        &self,
        link: &DownloadLink,
        option_set: &mut HashSet<String>,
        request_method: RequestMethod,
        response_code: u16,
    ) -> PrepareResponseAction {
        if matches!(response_code, 403 | 404 | 405) {
            let mut retry = false;
            if link
                .get_string_property(PROPERTY_AUTO_REFERER, None)
                .is_some()
                && option_set.insert(format!("{PROPERTY_DISABLE_PREFIX}{PROPERTY_AUTO_REFERER}"))
            {
                retry = true;
            } else if option_set.insert(format!("{PROPERTY_ENABLE_PREFIX}selfReferer")) {
                retry = true;
            }
            if retry {
                return PrepareResponseAction::RetrySameMethod;
            }
        }
        if request_method == RequestMethod::Head {
            let trust_head_request = match self.get_session_value(link, SESSION_TRUST_HEAD) {
                Some(PropertyValue::Bool(value)) => Some(value),
                _ => None,
            };
            if trust_head_request == Some(true) {
                return PrepareResponseAction::Return;
            } else if response_code == 404 {
                return PrepareResponseAction::RetryGet;
            } else if response_code != 401 && response_code != 429 && response_code >= 300 {
                return PrepareResponseAction::RetryGet;
            }
        }
        PrepareResponseAction::Return
    }

    /// 对应 `prepareConnection` 的 `catch (IOException)` 回退分类；`download_url` 是
    /// 进入本次 `prepareConnection` 时 `getDownloadURL(downloadLink)` 的值。
    pub fn prepare_io_error_action(
        request_method: RequestMethod,
        download_url: &str,
    ) -> PrepareIoAction {
        let can_upgrade = upgrade_http_to_https(download_url).is_some();
        if request_method == RequestMethod::Head {
            PrepareIoAction::TryGet {
                upgrade_https_on_failure: can_upgrade,
            }
        } else if can_upgrade {
            PrepareIoAction::UpgradeHttps
        } else {
            PrepareIoAction::Propagate
        }
    }

    /// HEAD 的 GET 回退成功时对应上游：`downloadLink.setProperty(PROPERTY_REQUEST_TYPE, "GET")`
    /// + `putSessionValue(downloadLink, SESSION_TRUST_HEAD, Boolean.FALSE)`。
    pub fn remember_head_fallback_to_get(&self, link: &mut DownloadLink) {
        link.set_property(PROPERTY_REQUEST_TYPE, PropertyValue::Str("GET".to_string()));
        self.put_session_value(
            link,
            Some(SESSION_TRUST_HEAD),
            Some(PropertyValue::Bool(false)),
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engines::jdownloader::contract::DownloadLink;
    use crate::engines::jdownloader::direct_http::DirectHttp;

    fn link(url: &str) -> DownloadLink {
        let host = url::Url::parse(url)
            .ok()
            .and_then(|parsed| parsed.host_str().map(ToString::to_string))
            .unwrap_or_else(|| "example.invalid".to_string());
        DownloadLink::new("x", url.to_string(), host)
    }

    #[test]
    fn plan_selects_method_and_temporary_range_header() {
        let plugin = DirectHttp::default();
        let mut dl = link("http://plan.example.com/file.bin");
        let mut options = HashSet::new();
        let plan = plugin.plan_prepare_connection(&dl, &options).unwrap();
        assert_eq!(plan.method, RequestMethod::Head);
        assert!(!plan.temporary_range_header);
        assert!(!plan.headers.contains_key(OPEN_RANGE_HEADER_NAME));

        // streamMod 属性触发临时 Range: bytes=0-；avoidOpenRange 抑制。
        dl.set_property(PROPERTY_STREAM_MOD, PropertyValue::Bool(true));
        let plan = plugin.plan_prepare_connection(&dl, &options).unwrap();
        assert!(plan.temporary_range_header);
        assert_eq!(
            plan.headers.get(OPEN_RANGE_HEADER_NAME).map(String::as_str),
            Some(OPEN_RANGE_HEADER_VALUE)
        );
        options.insert(OPTION_AVOID_OPEN_RANGE.to_string());
        let plan = plugin.plan_prepare_connection(&dl, &options).unwrap();
        assert!(!plan.temporary_range_header);
        assert!(!plan.headers.contains_key(OPEN_RANGE_HEADER_NAME));
        options.clear();

        // 显式 GET/POST 与 post 属性。
        dl.set_property(PROPERTY_REQUEST_TYPE, PropertyValue::Str("GET".to_string()));
        assert_eq!(
            plugin
                .plan_prepare_connection(&dl, &options)
                .unwrap()
                .method,
            RequestMethod::Get
        );
        dl.set_property("post", PropertyValue::Str("a=1&b=2".to_string()));
        let plan = plugin.plan_prepare_connection(&dl, &options).unwrap();
        assert_eq!(plan.method, RequestMethod::Post);
        assert_eq!(plan.post_data.as_deref(), Some("a=1&b=2"));
        dl.remove_property("post");
        dl.set_property(
            PROPERTY_REQUEST_TYPE,
            PropertyValue::Str("POST".to_string()),
        );
        let plan = plugin.plan_prepare_connection(&dl, &options).unwrap();
        assert_eq!(plan.method, RequestMethod::Post);
        assert_eq!(plan.post_data, None);

        // optionSet 的 streamMod 也触发 Range。
        dl.remove_property(PROPERTY_STREAM_MOD);
        dl.set_property(PROPERTY_REQUEST_TYPE, PropertyValue::Str("GET".to_string()));
        let mut stream_options = HashSet::from([PROPERTY_STREAM_MOD.to_string()]);
        let plan = plugin
            .plan_prepare_connection(&dl, &stream_options)
            .unwrap();
        assert_eq!(plan.method, RequestMethod::Get);
        assert!(plan.temporary_range_header);
        stream_options.clear();

        // 会话 trust=false 时 HEAD 变 GET；avoidHeadRequest 选项让默认变 GET。
        dl.remove_property(PROPERTY_REQUEST_TYPE);
        plugin.put_session_value(
            &dl,
            Some(SESSION_TRUST_HEAD),
            Some(PropertyValue::Bool(false)),
        );
        assert_eq!(
            plugin
                .plan_prepare_connection(&dl, &options)
                .unwrap()
                .method,
            RequestMethod::Get
        );
        plugin.put_session_value(&dl, Some(SESSION_TRUST_HEAD), None);
        DirectHttp::set_prefer_head_request(Some(&mut options), false);
        assert_eq!(
            plugin
                .plan_prepare_connection(&dl, &options)
                .unwrap()
                .method,
            RequestMethod::Get
        );
        plugin.put_session_value(&dl, None, None);
    }

    #[test]
    fn response_rules_escalate_auto_referer_then_self_referer_then_head_fallback() {
        let plugin = DirectHttp::default();
        let mut dl = link("https://resp.example.com/file.bin");
        let mut options = HashSet::new();
        dl.set_property(
            PROPERTY_AUTO_REFERER,
            PropertyValue::Str("https://ref.example/".to_string()),
        );
        assert_eq!(
            plugin.classify_prepare_response(&dl, &mut options, RequestMethod::Get, 403),
            PrepareResponseAction::RetrySameMethod
        );
        assert!(options.contains(&format!("{PROPERTY_DISABLE_PREFIX}{PROPERTY_AUTO_REFERER}")));
        assert_eq!(
            plugin.classify_prepare_response(&dl, &mut options, RequestMethod::Get, 403),
            PrepareResponseAction::RetrySameMethod
        );
        assert!(options.contains(&format!("{PROPERTY_ENABLE_PREFIX}selfReferer")));
        // 两种重试都已消耗，403 对 GET 原样返回。
        assert_eq!(
            plugin.classify_prepare_response(&dl, &mut options, RequestMethod::Get, 403),
            PrepareResponseAction::Return
        );
        // 无 autoReferer 时直接进入 selfReferer。
        let mut dl2 = link("https://resp.example.com/file.bin");
        let mut options2 = HashSet::new();
        assert_eq!(
            plugin.classify_prepare_response(&dl2, &mut options2, RequestMethod::Head, 404),
            PrepareResponseAction::RetrySameMethod
        );
        assert!(options2.contains(&format!("{PROPERTY_ENABLE_PREFIX}selfReferer")));
        // 第二轮 404 无新选项，HEAD 走 GET 回退。
        assert_eq!(
            plugin.classify_prepare_response(&dl2, &mut options2, RequestMethod::Head, 404),
            PrepareResponseAction::RetryGet
        );
        // 401/429 的 HEAD 返回连接交给上层认证/限流；其余 >=300 降级 GET。
        let mut options3 = HashSet::new();
        let mut dl3 = link("https://resp.example.com/file.bin");
        assert_eq!(
            plugin.classify_prepare_response(&dl3, &mut options3, RequestMethod::Head, 401),
            PrepareResponseAction::Return
        );
        assert_eq!(
            plugin.classify_prepare_response(&dl3, &mut options3, RequestMethod::Head, 429),
            PrepareResponseAction::Return
        );
        assert_eq!(
            plugin.classify_prepare_response(&dl3, &mut options3, RequestMethod::Head, 500),
            PrepareResponseAction::RetryGet
        );
        // trustHeadRequest=TRUE 时即使 404/500 也不降级 GET（但仍先消耗 referer 重试）。
        let mut options4 = HashSet::new();
        plugin.put_session_value(
            &dl3,
            Some(SESSION_TRUST_HEAD),
            Some(PropertyValue::Bool(true)),
        );
        assert_eq!(
            plugin.classify_prepare_response(&dl3, &mut options4, RequestMethod::Head, 500),
            PrepareResponseAction::Return
        );
        plugin.put_session_value(&dl3, None, None);
    }

    #[test]
    fn io_error_and_https_upgrade_rules_match_upstream() {
        assert_eq!(
            upgrade_http_to_https("HTTP://Example.com/a"),
            Some("https://Example.com/a".to_string())
        );
        assert_eq!(upgrade_http_to_https("https://example.com/a"), None);
        assert_eq!(
            DirectHttp::prepare_io_error_action(RequestMethod::Head, "http://example.com/a"),
            PrepareIoAction::TryGet {
                upgrade_https_on_failure: true
            }
        );
        assert_eq!(
            DirectHttp::prepare_io_error_action(RequestMethod::Head, "https://example.com/a"),
            PrepareIoAction::TryGet {
                upgrade_https_on_failure: false
            }
        );
        assert_eq!(
            DirectHttp::prepare_io_error_action(RequestMethod::Get, "http://example.com/a"),
            PrepareIoAction::UpgradeHttps
        );
        assert_eq!(
            DirectHttp::prepare_io_error_action(RequestMethod::Post, "https://example.com/a"),
            PrepareIoAction::Propagate
        );
        let plugin = DirectHttp::default();
        let mut dl = link("https://io.example.com/a");
        plugin.put_session_value(
            &dl,
            Some(SESSION_TRUST_HEAD),
            Some(PropertyValue::Bool(true)),
        );
        plugin.remember_head_fallback_to_get(&mut dl);
        assert_eq!(
            dl.get_string_property(PROPERTY_REQUEST_TYPE, None)
                .as_deref(),
            Some("GET")
        );
        assert!(matches!(
            plugin.get_session_value(&dl, SESSION_TRUST_HEAD),
            Some(PropertyValue::Bool(false))
        ));
        plugin.put_session_value(&dl, None, None);
    }
}
