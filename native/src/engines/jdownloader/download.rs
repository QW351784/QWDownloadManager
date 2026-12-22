//! 逐行移植自 JDownloader 2 `src/jd/plugins/hoster/DirectHTTP.java` 的下载准备与失败重试决策：
//! `handleFree` 的 resume/chunks/ServerComaptibleForByteRangeRequest/streamMod/Cloudflare BGJ 判定，
//! `openDownload` 的 403/416/5xx/缺失 Content-Length 处理，以及下载异常后的 chunk/range 降级状态机。
//! 上游 Copyright (C) 2009 JD-Team support@jdownloader.org（GPL-3.0，按 AGPL-3.0-or-later 兼容移植）。
//! 实际连接由宿主下载器执行；本模块只产出/更新与上游一致的计划和动作。

use std::collections::{HashMap, HashSet};

use super::contract::{link_status, DownloadLink, LinkStatus, PluginException, PropertyValue};
use super::direct_http::{
    DirectHttp, BYPASS_CLOUDFLARE_BGJ, FORCE_NOCHUNKS, FORCE_NORESUME, FORCE_NOVERIFIEDFILESIZE,
    NOCHUNKS, NORESUME, PROPERTY_SERVER_COMPATIBLE_BYTE_RANGE,
};

const RANGE_FALLBACK_PROGRESS_BYTES: i64 = 128 * 1024;
const TEMPORARILY_UNAVAILABLE_DELAY_MS: i64 = 15 * 60 * 1000;

/// 对应 `handleFree` 在调用 `openDownload` 前计算出的下载计划。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DownloadPlan {
    pub url: String,
    pub headers: HashMap<String, String>,
    pub resume: bool,
    pub chunks: i32,
    pub server_compatible_for_byte_range: bool,
    pub ssl_trust_all: bool,
    pub stream_mod: Option<String>,
    pub custom_headers: bool,
}

/// 对应 `openDownload` 返回连接后的即时处理动作。
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum DownloadResponseAction {
    Continue,
    /// 返回 `ERROR_RETRY`，宿主应立即重新调用 `prepare_download`/`openDownload`。
    Retry(PluginException),
    /// 返回 `ERROR_TEMPORARILY_UNAVAILABLE`（15 分钟冷却）。
    TemporarilyUnavailable(PluginException),
}

/// 对应 `handleFree` 捕获下载异常后的重试/降级动作。
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum DownloadFailureAction {
    /// 对应 `instantRetry`（limitedRangeLength 有进度时立刻重试）。
    InstantRetry,
    /// 修改 link 状态后返回 `ERROR_RETRY`。
    Retry(PluginException),
    /// 放弃自动重试，将原始异常抛给宿主。
    Rethrow(PluginException),
}

impl DirectHttp {
    /// 对应 `handleFree` 中 `setCustomHeaders` 到 `getMaxChunks` 之间的全部状态判定。
    pub fn prepare_download_plan(
        &self,
        link: &mut DownloadLink,
        option_set: &mut HashSet<String>,
    ) -> Result<DownloadPlan, PluginException> {
        if link.get_boolean_property(NORESUME, false)
            || link.get_boolean_property(FORCE_NORESUME, false)
        {
            // Disable Resume
        }
        let mut resume = !(link.get_boolean_property(NORESUME, false)
            || link.get_boolean_property(FORCE_NORESUME, false));
        let mut chunks = 0;
        if link.get_boolean_property(NOCHUNKS, false)
            || link.get_boolean_property(FORCE_NOCHUNKS, false)
            || !resume
        {
            chunks = 1;
        }
        if link.get_boolean_property(FORCE_NOVERIFIEDFILESIZE, false) {
            chunks = 1;
            resume = false;
        }
        let stream_mod = link.get_string_property("streamMod", None);
        if stream_mod.is_some() {
            resume = true;
            link.set_property(
                PROPERTY_SERVER_COMPATIBLE_BYTE_RANGE,
                PropertyValue::Bool(true),
            );
        }
        let headers = self.build_request_headers(link, Some(option_set));
        let mut server_compatible_for_byte_range = resume && link.get_verified_file_size() > 0;
        if server_compatible_for_byte_range {
            link.set_property(
                PROPERTY_SERVER_COMPATIBLE_BYTE_RANGE,
                PropertyValue::Bool(true),
            );
        } else {
            link.set_property(
                PROPERTY_SERVER_COMPATIBLE_BYTE_RANGE,
                PropertyValue::Bool(false),
            );
        }
        if option_set.contains("avoidOpenRange") {
            server_compatible_for_byte_range = false;
            link.set_property(
                PROPERTY_SERVER_COMPATIBLE_BYTE_RANGE,
                PropertyValue::Bool(false),
            );
        }
        if link.get_property(BYPASS_CLOUDFLARE_BGJ).is_some() {
            resume = false;
            chunks = 1;
        }
        resume = self.is_resumable(link, Some(option_set), resume);
        chunks = self.get_max_chunks(link, Some(option_set), chunks);
        let url = self.get_download_url(link)?;
        Ok(DownloadPlan {
            url,
            headers,
            resume,
            chunks,
            server_compatible_for_byte_range,
            ssl_trust_all: self.is_ssl_trust_all(),
            stream_mod,
            custom_headers: true,
        })
    }

    /// 对应 `handleFree` 中 `openDownload` 后对 416/403/>=500/缺失 Content-Length 的处理。
    pub fn classify_download_response(
        &self,
        link: &mut DownloadLink,
        status: u16,
        has_range_request_header: bool,
        complete_content_length: i64,
    ) -> DownloadResponseAction {
        if (status == 416 || status == 403) && has_range_request_header {
            link.set_property(NORESUME, PropertyValue::Bool(true));
            return DownloadResponseAction::Retry(PluginException::new(link_status::ERROR_RETRY));
        }
        if status >= 500 {
            return DownloadResponseAction::TemporarilyUnavailable(PluginException::with_message(
                link_status::ERROR_TEMPORARILY_UNAVAILABLE,
                format!("HTTP {status}"),
            ));
        }
        if (status == 200 || status == 206)
            && complete_content_length == -1
            && link.get_verified_file_size() > 0
        {
            link.set_verified_file_size(-1);
            link.set_property(FORCE_NOVERIFIEDFILESIZE, PropertyValue::Bool(true));
            return DownloadResponseAction::Retry(PluginException::new(link_status::ERROR_RETRY));
        }
        DownloadResponseAction::Continue
    }

    /// 对应 `handleFree` 内层 catch 对下载异常的重试/降级判断。
    /// `range_headers_error` 对应异常消息以 “Server does not support chunkload” 开头；
    /// `hfs_400` 对应 400 + HFS 服务器；`stream_mod` 为下载前属性。
    pub fn handle_download_failure(
        &self,
        link: &mut DownloadLink,
        error: PluginException,
        stream_mod: Option<&str>,
        download_current_raw: i64,
        range_headers_error: bool,
        hfs_400: bool,
    ) -> DownloadFailureAction {
        if error.link_status.status == link_status::ERROR_ALREADYEXISTS
            || error.link_status.status == link_status::ERROR_TEMPORARILY_UNAVAILABLE
        {
            return DownloadFailureAction::Rethrow(error);
        }
        if error.link_status.status == link_status::ERROR_DOWNLOAD_INCOMPLETE {
            if stream_mod == Some("limitedRangeLength") {
                let now_current_raw = link.get_download_current();
                if now_current_raw > download_current_raw {
                    link.set_download_current_raw(now_current_raw);
                    return DownloadFailureAction::InstantRetry;
                }
            }
        }
        if range_headers_error || hfs_400 {
            if !link.get_boolean_property(NORESUME, false) {
                link.set_chunks_progress(None);
                link.set_property(NORESUME, PropertyValue::Bool(true));
                return DownloadFailureAction::Retry(PluginException::with_message(
                    link_status::ERROR_RETRY,
                    error.to_string(),
                ));
            }
            return DownloadFailureAction::Rethrow(error);
        }
        if !link.get_boolean_property(NOCHUNKS, false) {
            if link.get_download_current() > download_current_raw + RANGE_FALLBACK_PROGRESS_BYTES {
                return DownloadFailureAction::Rethrow(error);
            }
            link.set_property(NOCHUNKS, PropertyValue::Bool(true));
            return DownloadFailureAction::Retry(PluginException::with_message(
                link_status::ERROR_RETRY,
                error.to_string(),
            ));
        }
        if !link.get_boolean_property(NORESUME, false) {
            let mut disable_ranges = false;
            let progress = link.get_chunks_progress().map(|values| values.to_vec());
            if let Some(progress) = progress {
                if progress.len() > 1 {
                    link.set_chunks_progress(Some(vec![progress[0]]));
                    return DownloadFailureAction::Retry(PluginException::with_message(
                        link_status::ERROR_RETRY,
                        error.to_string(),
                    ));
                }
                if link.get_download_current() == download_current_raw {
                    disable_ranges = true;
                }
            } else {
                disable_ranges = true;
            }
            if disable_ranges {
                link.set_chunks_progress(None);
                link.set_property(NORESUME, PropertyValue::Bool(true));
                return DownloadFailureAction::Retry(PluginException::with_message(
                    link_status::ERROR_RETRY,
                    error.to_string(),
                ));
            }
        }
        DownloadFailureAction::Rethrow(error)
    }

    /// 对应 `newDownloadable` 的 hash 校验启用条件：
    /// 宿主基础开关关闭、无有效 HashInfo 时禁用；否则启用。
    pub fn is_hash_check_enabled(base_enabled: bool, has_valid_hash_info: bool) -> bool {
        base_enabled && has_valid_hash_info
    }

    /// 对应 `getHashResult` 的绕过逻辑：下载结果不匹配且存在 `bpCfBgj` 时，
    /// 上游会丢弃 HTTP 头提供的 HashInfo 并让宿主用纯文件哈希重新校核。
    /// 返回 true 表示需要改用 `HashInfo.parse(fileHash)` 重新校验。
    pub fn should_retry_hash_without_header(
        hash_result_matches: bool,
        bypass_cloudflare_bgj: bool,
    ) -> bool {
        !hash_result_matches && bypass_cloudflare_bgj
    }

    /// 临时不可用异常的延迟常量（毫秒）。
    pub const fn temporarily_unavailable_delay_ms() -> i64 {
        TEMPORARILY_UNAVAILABLE_DELAY_MS
    }
}

/// 便于调用方读取 LinkStatus 常量的辅助构造。
pub fn plugin_exception(status: i32, message: &str) -> PluginException {
    PluginException::with_message(status, message)
}

pub fn link_status_retry() -> LinkStatus {
    LinkStatus::default()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engines::jdownloader::direct_http::{
        POSSIBLE_URLPARAM, PROPERTY_AVOID_HEAD_REQUEST, PROPERTY_REQUEST_TYPE,
    };

    fn sample_link() -> DownloadLink {
        let mut link = DownloadLink::new("a.bin", "https://cdn.example/a.bin", "cdn.example");
        link.set_verified_file_size(1024);
        link
    }

    #[test]
    fn prepare_download_plan_applies_resume_and_chunk_flag_precedence() {
        let plugin = DirectHttp::new();
        let mut link = sample_link();
        let mut options = HashSet::new();
        let plan = plugin
            .prepare_download_plan(&mut link, &mut options)
            .unwrap();
        assert!(plan.resume);
        assert_eq!(plan.chunks, 0);
        assert!(plan.server_compatible_for_byte_range);
        assert_eq!(
            link.get_property(PROPERTY_SERVER_COMPATIBLE_BYTE_RANGE),
            Some(&PropertyValue::Bool(true))
        );

        link.set_property(NORESUME, PropertyValue::Bool(true));
        let plan = plugin
            .prepare_download_plan(&mut link, &mut options)
            .unwrap();
        assert!(!plan.resume);
        assert_eq!(plan.chunks, 1);
        assert!(!plan.server_compatible_for_byte_range);

        let mut link = sample_link();
        link.set_property(FORCE_NOCHUNKS, PropertyValue::Bool(true));
        let plan = plugin
            .prepare_download_plan(&mut link, &mut options)
            .unwrap();
        assert!(plan.resume);
        assert_eq!(plan.chunks, 1);

        let mut link = sample_link();
        link.set_property(FORCE_NOVERIFIEDFILESIZE, PropertyValue::Bool(true));
        let plan = plugin
            .prepare_download_plan(&mut link, &mut options)
            .unwrap();
        assert!(!plan.resume);
        assert_eq!(plan.chunks, 1);

        let mut link = sample_link();
        link.set_property("streamMod", PropertyValue::Str("X-Mod-H264".to_string()));
        link.set_property(NORESUME, PropertyValue::Bool(true));
        let plan = plugin
            .prepare_download_plan(&mut link, &mut options)
            .unwrap();
        assert!(plan.resume);
        assert!(plan.server_compatible_for_byte_range);
        assert_eq!(plan.stream_mod.as_deref(), Some("X-Mod-H264"));

        options.insert("avoidOpenRange".to_string());
        let plan = plugin
            .prepare_download_plan(&mut link, &mut options)
            .unwrap();
        assert!(!plan.server_compatible_for_byte_range);
        assert_eq!(
            link.get_property(PROPERTY_SERVER_COMPATIBLE_BYTE_RANGE),
            Some(&PropertyValue::Bool(false))
        );
    }

    #[test]
    fn prepare_download_plan_bypass_cloudflare_forces_single_stream() {
        let plugin = DirectHttp::new();
        let mut link = sample_link();
        link.set_property(BYPASS_CLOUDFLARE_BGJ, PropertyValue::Bool(true));
        let mut options = HashSet::new();
        let plan = plugin
            .prepare_download_plan(&mut link, &mut options)
            .unwrap();
        assert!(!plan.resume);
        assert_eq!(plan.chunks, 1);
        assert!(plan.url.contains("bpcfbgj="));
    }

    #[test]
    fn prepare_download_plan_builds_headers_from_option_set_and_referer() {
        let plugin = DirectHttp::new_with_ssl_trust_all(false);
        let mut link = sample_link();
        link.set_property(
            crate::engines::jdownloader::direct_http::PROPERTY_AUTO_REFERER,
            PropertyValue::Str("https://ref.example/".to_string()),
        );
        let mut options = HashSet::new();
        let plan = plugin
            .prepare_download_plan(&mut link, &mut options)
            .unwrap();
        assert_eq!(
            plan.headers.get("Referer").map(String::as_str),
            Some("https://ref.example/")
        );
        assert!(!plan.ssl_trust_all);
        assert!(plan.custom_headers);
    }

    #[test]
    fn classify_download_response_handles_range_and_length_workarounds() {
        let plugin = DirectHttp::new();
        let mut link = sample_link();
        assert!(matches!(
            plugin.classify_download_response(&mut link, 403, true, 100),
            DownloadResponseAction::Retry(_)
        ));
        assert!(link.get_boolean_property(NORESUME, false));

        let mut link = sample_link();
        assert!(matches!(
            plugin.classify_download_response(&mut link, 416, false, 100),
            DownloadResponseAction::Continue
        ));

        let mut link = sample_link();
        let action = plugin.classify_download_response(&mut link, 503, false, -1);
        match action {
            DownloadResponseAction::TemporarilyUnavailable(err) => {
                assert_eq!(
                    err.link_status.status,
                    link_status::ERROR_TEMPORARILY_UNAVAILABLE
                );
            }
            other => panic!("unexpected {other:?}"),
        }

        let mut link = sample_link();
        assert!(matches!(
            plugin.classify_download_response(&mut link, 200, false, -1),
            DownloadResponseAction::Retry(_)
        ));
        assert_eq!(link.get_verified_file_size(), -1);
        assert!(link.get_boolean_property(FORCE_NOVERIFIEDFILESIZE, false));
    }

    #[test]
    fn download_failure_degrades_chunks_then_range_then_rethrows() {
        let plugin = DirectHttp::new();
        let mut link = sample_link();
        let err = || PluginException::with_message(link_status::ERROR_DOWNLOAD_FAILED, "net");
        link.set_download_current(10);
        link.set_download_current_raw(0);
        let action = plugin.handle_download_failure(&mut link, err(), None, 0, false, false);
        assert!(matches!(action, DownloadFailureAction::Retry(_)));
        assert!(link.get_boolean_property(NOCHUNKS, false));

        let action = plugin.handle_download_failure(&mut link, err(), None, 0, false, false);
        assert!(matches!(action, DownloadFailureAction::Retry(_)));
        assert!(link.get_boolean_property(NORESUME, false));
        assert_eq!(link.get_chunks_progress(), None);

        // 已禁用 chunks 且只剩单个未前进分片时不再降级，直接抛出。
        let mut link = sample_link();
        link.set_property(NOCHUNKS, PropertyValue::Bool(true));
        link.set_chunks_progress(Some(vec![0]));
        link.set_download_current(20);
        link.set_download_current_raw(10);
        let action = plugin.handle_download_failure(&mut link, err(), None, 10, false, false);
        assert!(matches!(action, DownloadFailureAction::Rethrow(_)));
        assert!(!link.get_boolean_property(NORESUME, false));
    }

    #[test]
    fn download_failure_handles_range_headers_hfs_and_limited_range_retry() {
        let plugin = DirectHttp::new();
        let mut link = sample_link();
        let action = plugin.handle_download_failure(
            &mut link,
            PluginException::with_message(link_status::ERROR_DOWNLOAD_FAILED, "range"),
            None,
            0,
            true,
            false,
        );
        assert!(matches!(action, DownloadFailureAction::Retry(_)));
        assert!(link.get_boolean_property(NORESUME, false));
        assert_eq!(link.get_chunks_progress(), None);

        let mut link = sample_link();
        let action = plugin.handle_download_failure(
            &mut link,
            PluginException::with_message(link_status::ERROR_DOWNLOAD_FAILED, "hfs"),
            None,
            0,
            false,
            true,
        );
        assert!(matches!(action, DownloadFailureAction::Retry(_)));
        assert!(link.get_boolean_property(NORESUME, false));

        let mut link = sample_link();
        link.set_download_current(500);
        link.set_property(PROPERTY_REQUEST_TYPE, PropertyValue::Str("GET".to_string()));
        link.set_property(POSSIBLE_URLPARAM, PropertyValue::Str("?x".to_string()));
        let action = plugin.handle_download_failure(
            &mut link,
            PluginException::new(link_status::ERROR_DOWNLOAD_INCOMPLETE),
            Some("limitedRangeLength"),
            100,
            false,
            false,
        );
        assert_eq!(action, DownloadFailureAction::InstantRetry);
        assert_eq!(link.get_download_current_raw(), 500);

        let mut link = sample_link();
        link.set_property(PROPERTY_AVOID_HEAD_REQUEST, PropertyValue::Bool(true));
        link.set_property(NOCHUNKS, PropertyValue::Bool(true));
        link.set_property(NORESUME, PropertyValue::Bool(true));
        let action = plugin.handle_download_failure(
            &mut link,
            PluginException::new(link_status::ERROR_DOWNLOAD_INCOMPLETE),
            Some("limitedRangeLength"),
            100,
            false,
            false,
        );
        assert!(matches!(action, DownloadFailureAction::Rethrow(_)));
    }

    #[test]
    fn hash_override_helpers_match_new_downloadable_rules() {
        assert!(!DirectHttp::is_hash_check_enabled(false, true));
        assert!(!DirectHttp::is_hash_check_enabled(true, false));
        assert!(DirectHttp::is_hash_check_enabled(true, true));
        assert!(!DirectHttp::should_retry_hash_without_header(true, true));
        assert!(!DirectHttp::should_retry_hash_without_header(false, false));
        assert!(DirectHttp::should_retry_hash_without_header(false, true));
        assert_eq!(
            DirectHttp::temporarily_unavailable_delay_ms(),
            15 * 60 * 1000
        );
    }
}
