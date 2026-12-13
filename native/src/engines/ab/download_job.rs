//! 上游 `downloaditem/http/HttpDownloadJob.kt` 的编排逻辑（第一批）。
//!
//! 本批先落不依赖 coroutine/数据库的纯状态部分：分片创建与连续性校验、
//! `fetchDownloadInfoAndValidate` 的服务器信息校验、重试计数决策、
//! 盲分片完成时的长度回写。下载线程调度与持久化在下一批接入。

use std::time::UNIX_EPOCH;

use super::download_item::{DownloadJobStatus, HttpDownloadItem, LENGTH_UNKNOWN};
use super::part::{DownloadPart, RangedPart};
use super::response::HttpResponseInfo;
use super::split::split_to_range;

/// 上游 `HttpDownloadJob` 中可独立验证的编排状态。
#[derive(Clone, Debug)]
pub struct HttpDownloadJob {
    pub item: HttpDownloadItem,
    pub parts: Vec<RangedPart>,
    pub supports_concurrent: Option<bool>,
    pub server_last_modified: Option<i64>,
    pub strict_download: bool,
    pub status: DownloadJobStatus,
    pub failed_download_tries: u32,
    pub downloaded_size_before_retry: i64,
    pub max_allowed_retries: Option<u32>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum JobError {
    ServerResumeSupportChanged,
    GotAWebPage,
    LengthChanged { old: i64, new: i64 },
    ETagChanged { old: String, new: String },
    InvalidParts(String),
}

impl std::fmt::Display for JobError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::ServerResumeSupportChanged => write!(f, "server resume support changed"),
            Self::GotAWebPage => write!(f, "expected a file but got a web page"),
            Self::LengthChanged { old, new } => {
                write!(f, "file length changed from {old} to {new}")
            }
            Self::ETagChanged { old, new } => write!(f, "file etag changed from {old} to {new}"),
            Self::InvalidParts(message) => write!(f, "{message}"),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RetryDecision {
    Retry,
    Pause(String),
}

impl HttpDownloadJob {
    pub fn new(item: HttpDownloadItem) -> Self {
        Self {
            item,
            parts: Vec::new(),
            supports_concurrent: None,
            server_last_modified: None,
            strict_download: true,
            status: DownloadJobStatus::Idle,
            failed_download_tries: 0,
            downloaded_size_before_retry: 0,
            max_allowed_retries: None,
        }
    }

    /// 上游 `setParts`：已完成分片直接标 Completed。
    pub fn set_parts(&mut self, parts: Vec<RangedPart>) {
        self.parts = parts;
        for part in &mut self.parts {
            if part.is_completed() {
                part.status = super::part::PartDownloadStatus::Completed;
            }
        }
    }

    /// 上游 `getDownloadedSize()`。
    pub fn downloaded_size(&self) -> i64 {
        self.parts.iter().map(DownloadPart::how_much_proceed).sum()
    }

    /// 上游 `expectValid`：必须从 0 开始、到 size-1 结束、相邻分片无缝。
    pub fn expect_valid(size: i64, ranges: &[(i64, i64)]) -> Result<(), JobError> {
        let mut sorted = ranges.to_vec();
        sorted.sort_by_key(|range| range.0);
        if sorted.is_empty() {
            return Err(JobError::InvalidParts("parts must not be empty".into()));
        }
        if sorted[0].0 != 0 {
            return Err(JobError::InvalidParts("first part must start at 0".into()));
        }
        if sorted[sorted.len() - 1].1 != size - 1 {
            return Err(JobError::InvalidParts(format!(
                "last part must end at {}",
                size - 1
            )));
        }
        for pair in sorted.windows(2) {
            if pair[0].1 + 1 != pair[1].0 {
                return Err(JobError::InvalidParts(format!(
                    "parts {}..={} and {}..={} are not contiguous",
                    pair[0].0, pair[0].1, pair[1].0, pair[1].1
                )));
            }
        }
        Ok(())
    }

    /// 上游 `getRequestedPartitionCount()`。
    pub fn requested_partition_count(&self, default_thread_count: i32) -> i64 {
        self.item
            .preferred_connection_count
            .unwrap_or(default_thread_count) as i64
    }

    /// 上游 `createPartsIfNotCreated()`，返回值表示是否新建了分片。
    pub fn create_parts_if_not_created(
        &mut self,
        min_part_size: i64,
        default_thread_count: i32,
    ) -> Result<bool, JobError> {
        if !self.parts.is_empty() {
            return Ok(false);
        }
        let content_length = self.item.content_length;
        if content_length == LENGTH_UNKNOWN {
            self.set_parts(vec![RangedPart::new(0, None)]);
        } else if self.supports_concurrent == Some(true) {
            let ranges = split_to_range(
                content_length,
                min_part_size,
                self.requested_partition_count(default_thread_count),
            )
            .map_err(JobError::InvalidParts)?;
            self.set_parts(
                ranges
                    .into_iter()
                    .map(|(from, to)| RangedPart::new(from, Some(to)))
                    .collect(),
            );
        } else {
            let to = (content_length - 1)
                .checked_sub(0)
                .filter(|value| *value >= 0);
            self.set_parts(vec![RangedPart::new(0, to)]);
        }
        Ok(true)
    }

    /// 上游 `fetchDownloadInfoAndValidate`：校验续传能力、网页、长度与 ETag。
    pub fn fetch_download_info_and_validate(
        &mut self,
        response: &HttpResponseInfo,
    ) -> Result<(), JobError> {
        if self.supports_concurrent == Some(true) && !response.resume_support() {
            return Err(JobError::ServerResumeSupportChanged);
        }
        self.supports_concurrent = Some(response.resume_support());
        self.server_last_modified = response
            .last_modified()
            .and_then(|value| httpdate::parse_http_date(value).ok())
            .and_then(|time| time.duration_since(UNIX_EPOCH).ok())
            .map(|duration| duration.as_secs() as i64);

        if response.is_web_page() {
            if self.item.name.to_ascii_lowercase().ends_with(".html") {
                self.strict_download = false;
                self.supports_concurrent = Some(false);
                self.item.content_length = LENGTH_UNKNOWN;
                self.item.server_etag = None;
            } else {
                return Err(JobError::GotAWebPage);
            }
        }

        let total_length = response.total_length();
        let old_etag = self.item.server_etag.clone();
        let new_etag = response.etag().map(str::to_string);
        if self.item.content_length == LENGTH_UNKNOWN {
            self.item.content_length = total_length.unwrap_or(LENGTH_UNKNOWN);
            self.item.server_etag = new_etag;
        } else {
            let actual = total_length.unwrap_or(LENGTH_UNKNOWN);
            if actual != self.item.content_length {
                return Err(JobError::LengthChanged {
                    old: self.item.content_length,
                    new: actual,
                });
            }
            if let (Some(old), Some(new)) = (old_etag, new_etag) {
                if old != new {
                    return Err(JobError::ETagChanged { old, new });
                }
            }
        }
        Ok(())
    }

    /// 上游 `downloadFailedRetryOrPause` 的计数部分。
    ///
    /// `initial_network_error` 对应上游 `isInFirstResume && failedTries == 0
    /// && shouldRetryIfInitialFailed()` 条件下的网络/响应错误。
    pub fn retry_decision(
        &mut self,
        is_first_resume: bool,
        critical: bool,
        initial_network_error: bool,
        default_max_retries: u32,
    ) -> RetryDecision {
        if is_first_resume
            && self.failed_download_tries == 0
            && self.should_retry_if_initial_failed()
            && initial_network_error
        {
            return RetryDecision::Pause("initial network error".into());
        }
        if critical {
            return RetryDecision::Pause("critical validation error".into());
        }

        let downloaded = self.downloaded_size();
        if downloaded > self.downloaded_size_before_retry {
            self.failed_download_tries = 0;
        } else {
            self.failed_download_tries += 1;
        }
        self.downloaded_size_before_retry = downloaded;

        let retried_count = self.failed_download_tries.saturating_sub(1);
        let max_allowed = self.max_allowed_retries.unwrap_or(default_max_retries);
        if retried_count < max_allowed {
            RetryDecision::Retry
        } else {
            RetryDecision::Pause("too many errors".into())
        }
    }

    pub fn should_retry_if_initial_failed(&self) -> bool {
        true
    }

    /// 上游 `onDownloadFinishedBeforeSave`：盲分片收尾时回写文件长度。
    pub fn on_download_finished_before_save(&mut self) {
        if self.item.content_length == LENGTH_UNKNOWN && self.parts.len() == 1 {
            self.item.content_length = self.parts[0].how_much_proceed();
        }
    }

    pub fn is_webpage_name(&self) -> bool {
        self.item.name.to_ascii_lowercase().ends_with(".html")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engines::ab::response::HttpResponseInfo;
    use std::collections::HashMap;

    fn item(name: &str, content_length: i64) -> HttpDownloadItem {
        let mut item = HttpDownloadItem::new("https://example.com/file", 1, "/tmp", name);
        item.content_length = content_length;
        item
    }

    fn response(status: i32, headers: &[(&str, &str)]) -> HttpResponseInfo {
        HttpResponseInfo::new(
            status,
            "",
            "https://example.com/file",
            HashMap::new(),
            headers
                .iter()
                .map(|(key, value)| (key.to_string(), value.to_string()))
                .collect(),
        )
    }

    #[test]
    fn creates_concurrent_parts_or_single_part() {
        let mut job = HttpDownloadJob::new(item("file.bin", 100));
        job.supports_concurrent = Some(true);
        assert!(job.create_parts_if_not_created(10, 4).unwrap());
        assert_eq!(job.parts.len(), 4);
        assert_eq!(job.parts[0].from, 0);
        assert_eq!(job.parts[3].to, Some(99));

        let mut sequential = HttpDownloadJob::new(item("file.bin", 100));
        sequential.supports_concurrent = Some(false);
        sequential.create_parts_if_not_created(10, 4).unwrap();
        assert_eq!(sequential.parts.len(), 1);
        assert_eq!(sequential.parts[0].to, Some(99));

        let mut blind = HttpDownloadJob::new(item("file.bin", LENGTH_UNKNOWN));
        blind.create_parts_if_not_created(10, 4).unwrap();
        assert_eq!(blind.parts.len(), 1);
        assert!(blind.parts[0].is_blind());
    }

    #[test]
    fn expect_valid_requires_contiguous_coverage() {
        assert!(HttpDownloadJob::expect_valid(100, &[(0, 49), (50, 99)]).is_ok());
        assert!(HttpDownloadJob::expect_valid(100, &[(0, 49), (51, 99)]).is_err());
        assert!(HttpDownloadJob::expect_valid(100, &[(1, 49), (50, 99)]).is_err());
        assert!(HttpDownloadJob::expect_valid(100, &[(0, 49), (50, 98)]).is_err());
        assert!(HttpDownloadJob::expect_valid(100, &[]).is_err());
    }

    #[test]
    fn fetch_info_rejects_resume_support_loss() {
        let mut job = HttpDownloadJob::new(item("file.bin", 100));
        job.supports_concurrent = Some(true);
        let response = response(200, &[("Content-Length", "100")]);
        assert_eq!(
            job.fetch_download_info_and_validate(&response),
            Err(JobError::ServerResumeSupportChanged)
        );
    }

    #[test]
    fn fetch_info_handles_web_pages() {
        let mut html = HttpDownloadJob::new(item("page.html", LENGTH_UNKNOWN));
        let page = response(200, &[("Content-Type", "text/html")]);
        html.fetch_download_info_and_validate(&page).unwrap();
        assert!(!html.strict_download);
        assert_eq!(html.supports_concurrent, Some(false));
        assert_eq!(html.item.content_length, LENGTH_UNKNOWN);

        let mut binary = HttpDownloadJob::new(item("file.bin", LENGTH_UNKNOWN));
        assert_eq!(
            binary.fetch_download_info_and_validate(&page),
            Err(JobError::GotAWebPage)
        );
    }

    #[test]
    fn fetch_info_detects_length_and_etag_changes() {
        let mut job = HttpDownloadJob::new(item("file.bin", 100));
        job.item.server_etag = Some("\"v1\"".into());
        let changed_length = response(200, &[("Content-Length", "101"), ("ETag", "\"v1\"")]);
        assert_eq!(
            job.fetch_download_info_and_validate(&changed_length),
            Err(JobError::LengthChanged { old: 100, new: 101 })
        );

        let changed_etag = response(200, &[("Content-Length", "100"), ("ETag", "\"v2\"")]);
        assert_eq!(
            job.fetch_download_info_and_validate(&changed_etag),
            Err(JobError::ETagChanged {
                old: "\"v1\"".into(),
                new: "\"v2\"".into()
            })
        );
    }

    #[test]
    fn fetch_info_sets_length_and_etag_for_new_download() {
        let mut job = HttpDownloadJob::new(item("file.bin", LENGTH_UNKNOWN));
        let response = response(
            200,
            &[
                ("Content-Length", "123"),
                ("ETag", "\"v9\""),
                ("Last-Modified", "Wed, 21 Oct 2015 07:28:00 GMT"),
            ],
        );
        job.fetch_download_info_and_validate(&response).unwrap();
        assert_eq!(job.item.content_length, 123);
        assert_eq!(job.item.server_etag.as_deref(), Some("\"v9\""));
        assert!(job.server_last_modified.is_some());
        assert_eq!(job.supports_concurrent, Some(false));
    }

    #[test]
    fn retry_decision_resets_on_progress_and_stops_at_limit() {
        let mut job = HttpDownloadJob::new(item("file.bin", 100));
        job.set_parts(vec![RangedPart::new(0, Some(99))]);
        assert_eq!(
            job.retry_decision(false, false, false, 1),
            RetryDecision::Retry
        );
        assert_eq!(job.failed_download_tries, 1);

        job.parts[0].current = 10;
        assert_eq!(
            job.retry_decision(false, false, false, 1),
            RetryDecision::Retry
        );
        assert_eq!(job.failed_download_tries, 0);

        assert_eq!(
            job.retry_decision(false, false, false, 1),
            RetryDecision::Retry
        );
        assert_eq!(
            job.retry_decision(false, false, false, 1),
            RetryDecision::Pause("too many errors".into())
        );
    }

    #[test]
    fn retry_decision_pauses_on_initial_network_or_critical_error() {
        let mut job = HttpDownloadJob::new(item("file.bin", 100));
        assert_eq!(
            job.retry_decision(true, false, true, 3),
            RetryDecision::Pause("initial network error".into())
        );
        assert_eq!(
            job.retry_decision(false, true, false, 3),
            RetryDecision::Pause("critical validation error".into())
        );
    }

    #[test]
    fn blind_part_finish_writes_back_length() {
        let mut job = HttpDownloadJob::new(item("file.bin", LENGTH_UNKNOWN));
        job.set_parts(vec![RangedPart::new(0, None)]);
        job.parts[0].current = 42;
        job.on_download_finished_before_save();
        assert_eq!(job.item.content_length, 42);
    }

    #[test]
    fn downloaded_size_sums_parts() {
        let mut job = HttpDownloadJob::new(item("file.bin", 100));
        job.set_parts(vec![
            RangedPart::new(0, Some(49)),
            RangedPart::new(50, Some(99)),
        ]);
        job.parts[0].current = 20;
        job.parts[1].current = 70;
        assert_eq!(job.downloaded_size(), 40);
        assert_eq!(job.status, DownloadJobStatus::Idle);
    }
}
