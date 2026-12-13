//! 上游 `downloaditem/http/HttpDownloadJob.kt` 的编排逻辑（第一批）。
//!
//! 本批先落不依赖 coroutine/数据库的纯状态部分：分片创建与连续性校验、
//! `fetchDownloadInfoAndValidate` 的服务器信息校验、重试计数决策、
//! 盲分片完成时的长度回写。下载线程调度与持久化在下一批接入。

use std::io;
use std::time::UNIX_EPOCH;

use super::connection::HttpDownloaderClient;
use super::download_item::{DownloadJobStatus, HttpDownloadItem, LENGTH_UNKNOWN};
use super::part::{DownloadPart, PartDownloadStatus, PartSplitSupport, RangedPart};
use super::part_store::PartListFileStorage;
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
    pub last_saved_parts: Vec<RangedPart>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum JobError {
    ServerResumeSupportChanged,
    GotAWebPage,
    LengthChanged { old: i64, new: i64 },
    ETagChanged { old: String, new: String },
    InvalidParts(String),
    Network(String),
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
            Self::Network(message) => write!(f, "{message}"),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RetryDecision {
    Retry,
    Pause(String),
}

/// 上游 `partDownloaderList` 中一个下载器的可调度状态。
#[derive(Clone, Debug)]
pub struct PartSlot {
    pub support: PartSplitSupport,
    pub active: bool,
    pub injured: bool,
}

impl PartSlot {
    pub fn new(part: RangedPart, min_part_size: i64) -> Self {
        Self {
            support: PartSplitSupport::new(part, min_part_size),
            active: false,
            injured: false,
        }
    }

    pub fn part(&self) -> &RangedPart {
        &self.support.part
    }

    pub fn part_from(&self) -> i64 {
        self.support.part.from
    }

    pub fn remaining_length(&self) -> Option<i64> {
        self.support.part.remaining_length()
    }

    pub fn is_completed(&self) -> bool {
        self.support.part.is_completed()
    }

    pub fn can_split(&self) -> bool {
        self.support.can_split()
    }

    pub fn split_part(&mut self) -> Option<RangedPart> {
        self.support.split_part()
    }
}

/// 一次调度的结果：启动/停止的分片起点，以及动态切出来的新分片。
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SchedulePlan {
    pub started: Vec<i64>,
    pub stopped: Vec<i64>,
    pub split: Vec<RangedPart>,
}

/// 上游 `onPartStatusChanged` 对作业层的三种动作。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PartStatusAction {
    AllCompleted,
    Schedule,
    PartCanceled,
    None,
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
            last_saved_parts: Vec::new(),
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

    /// 上游 `fetchDownloadInfoAndValidate()` 的网络入口：先 `client.test()`
    /// 探测（HEAD 0-255，失败退全量 HEAD），再走纯校验。
    pub fn fetch_download_info(
        &mut self,
        client: &dyn HttpDownloaderClient,
    ) -> Result<(), JobError> {
        let response = client
            .probe(&self.item)
            .map_err(|error| JobError::Network(error.to_string()))?;
        if !response.is_successful() {
            return Err(JobError::Network(format!(
                "unexpected response status {}: {}",
                response.status_code, response.message
            )));
        }
        self.fetch_download_info_and_validate(&response)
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

    /// 上游 `beginDownloadParts()` 的纯调度部分：补足活动下载器、动态切分、
    /// 连接数减少时停掉最右侧的连接。返回需要启动/停止的分片起点。
    pub fn plan_download_parts(
        &self,
        slots: &mut Vec<PartSlot>,
        requested_count: i64,
        dynamic_part_creation: bool,
        min_part_size: i64,
    ) -> SchedulePlan {
        let mut plan = SchedulePlan::default();
        let active_count = slots.iter().filter(|slot| slot.active).count() as i64;
        let create_count = requested_count - active_count;
        if create_count > 0 {
            for _ in 0..create_count {
                let inactive = slots
                    .iter()
                    .enumerate()
                    .filter(|(_, slot)| !slot.active && !slot.is_completed())
                    .min_by_key(|(_, slot)| slot.part_from())
                    .map(|(index, _)| index);
                if let Some(index) = inactive {
                    slots[index].active = true;
                    plan.started.push(slots[index].part_from());
                    continue;
                }

                if self.supports_concurrent == Some(true) && dynamic_part_creation {
                    let candidate = slots
                        .iter()
                        .enumerate()
                        .filter(|(_, slot)| slot.can_split())
                        .max_by_key(|(_, slot)| slot.remaining_length().unwrap_or(0))
                        .map(|(index, _)| index);
                    if let Some(index) = candidate {
                        if let Some(new_part) = slots[index].split_part() {
                            let from = new_part.from;
                            plan.split.push(new_part.clone());
                            slots.push(PartSlot::new(new_part, min_part_size));
                            slots.sort_by_key(|slot| slot.part_from());
                            plan.started.push(from);
                            continue;
                        }
                    }
                }
                break;
            }
        } else if create_count < 0 {
            let mut active: Vec<usize> = slots
                .iter()
                .enumerate()
                .filter(|(_, slot)| slot.active)
                .map(|(index, _)| index)
                .collect();
            active.sort_by_key(|index| std::cmp::Reverse(slots[*index].part_from()));
            for index in active.into_iter().take((-create_count) as usize) {
                slots[index].active = false;
                plan.stopped.push(slots[index].part_from());
            }
        }
        plan
    }

    /// 上游 `onPartStatusChanged`：完成且全部分片完成就收尾，否则继续调度；
    /// 取消只通知目标文件，不自动重排。
    pub fn on_part_status(
        &self,
        slots: &[PartSlot],
        status: &PartDownloadStatus,
    ) -> PartStatusAction {
        match status {
            PartDownloadStatus::Completed => {
                if slots.iter().all(PartSlot::is_completed) {
                    PartStatusAction::AllCompleted
                } else {
                    PartStatusAction::Schedule
                }
            }
            PartDownloadStatus::Canceled(_) => PartStatusAction::PartCanceled,
            _ => PartStatusAction::None,
        }
    }

    /// 上游 `saveParts()` 的差异判断：分片没变就不重写。
    pub fn save_parts_if_changed(
        &mut self,
        store: &PartListFileStorage,
        id: i64,
    ) -> io::Result<bool> {
        if self.parts == self.last_saved_parts {
            return Ok(false);
        }
        store.set_parts(
            id,
            &super::part::Parts::Ranges {
                list: self.parts.clone(),
            },
        )?;
        self.last_saved_parts = self.parts.clone();
        Ok(true)
    }

    /// 上游 `actualRestoreState()` 的分片部分。
    pub fn restore_parts(&mut self, saved: Vec<RangedPart>) {
        self.set_parts(saved.clone());
        self.last_saved_parts = saved;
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

    struct ProbeClient(HttpResponseInfo);

    impl HttpDownloaderClient for ProbeClient {
        fn probe(
            &self,
            _credentials: &dyn super::super::connection::HttpCredentials,
        ) -> Result<HttpResponseInfo, super::super::connection::AbError> {
            Ok(self.0.clone())
        }

        fn connect(
            &self,
            _credentials: &dyn super::super::connection::HttpCredentials,
            _from: i64,
            _to: Option<i64>,
        ) -> Result<super::super::connection::Connection, super::super::connection::AbError>
        {
            Err(super::super::connection::AbError::Critical("unused".into()))
        }
    }

    #[test]
    fn fetch_download_info_sets_length_and_etag() {
        let mut job = HttpDownloadJob::new(item("file.bin", LENGTH_UNKNOWN));
        let client = ProbeClient(response(
            206,
            &[
                ("content-length", "256"),
                ("content-range", "bytes 0-255/1000"),
                ("etag", "\"abc\""),
            ],
        ));
        job.fetch_download_info(&client).unwrap();
        assert_eq!(job.item.content_length, 1000);
        assert_eq!(job.item.server_etag.as_deref(), Some("\"abc\""));
        assert_eq!(job.supports_concurrent, Some(true));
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

    #[test]
    fn scheduler_fills_inactive_slots_in_order() {
        let job = HttpDownloadJob::new(item("file.bin", 100));
        let mut slots = vec![
            PartSlot::new(RangedPart::new(0, Some(9)), 1),
            PartSlot::new(RangedPart::new(10, Some(19)), 1),
            PartSlot::new(RangedPart::new(20, Some(29)), 1),
        ];
        let plan = job.plan_download_parts(&mut slots, 2, false, 1);
        assert_eq!(plan.started, vec![0, 10]);
        assert_eq!(plan.stopped, Vec::<i64>::new());
        assert!(slots[0].active && slots[1].active && !slots[2].active);
    }

    #[test]
    fn scheduler_dynamically_splits_largest_part() {
        let mut job = HttpDownloadJob::new(item("file.bin", 1000));
        job.supports_concurrent = Some(true);
        let mut slots = vec![PartSlot::new(RangedPart::new(0, Some(999)), 10)];
        slots[0].active = true;
        let plan = job.plan_download_parts(&mut slots, 2, true, 10);
        assert_eq!(plan.started.len(), 1);
        assert_eq!(plan.split.len(), 1);
        assert_eq!(slots.len(), 2);
        assert_eq!(slots[0].part().from, 0);
        assert_eq!(slots[1].part().from, 500);
    }

    #[test]
    fn scheduler_stops_rightmost_active_slots() {
        let job = HttpDownloadJob::new(item("file.bin", 100));
        let mut slots = vec![
            PartSlot::new(RangedPart::new(0, Some(9)), 1),
            PartSlot::new(RangedPart::new(10, Some(19)), 1),
            PartSlot::new(RangedPart::new(20, Some(29)), 1),
        ];
        for slot in &mut slots {
            slot.active = true;
        }
        let plan = job.plan_download_parts(&mut slots, 1, false, 1);
        assert_eq!(plan.stopped, vec![20, 10]);
        assert!(slots[0].active && !slots[1].active && !slots[2].active);
    }

    #[test]
    fn part_status_completion_and_cancel_actions() {
        let job = HttpDownloadJob::new(item("file.bin", 100));
        let mut slots = vec![
            PartSlot::new(RangedPart::new(0, Some(9)), 1),
            PartSlot::new(RangedPart::new(10, Some(19)), 1),
        ];
        assert_eq!(
            job.on_part_status(&slots, &PartDownloadStatus::Completed),
            PartStatusAction::Schedule
        );
        slots[0].support.part.current = 10;
        slots[1].support.part.current = 20;
        assert_eq!(
            job.on_part_status(&slots, &PartDownloadStatus::Completed),
            PartStatusAction::AllCompleted
        );
        assert_eq!(
            job.on_part_status(&slots, &PartDownloadStatus::Canceled("x".into())),
            PartStatusAction::PartCanceled
        );
    }

    #[test]
    fn saves_only_changed_parts_and_restores() {
        let dir = std::env::temp_dir().join(format!("qw-ab-job-parts-{}", std::process::id()));
        let store = PartListFileStorage::new(&dir);
        let mut job = HttpDownloadJob::new(item("file.bin", 100));
        job.set_parts(vec![RangedPart::new(0, Some(99))]);
        assert!(job.save_parts_if_changed(&store, 1).unwrap());
        assert!(!job.save_parts_if_changed(&store, 1).unwrap());
        job.parts[0].current = 10;
        assert!(job.save_parts_if_changed(&store, 1).unwrap());
        let saved = store.get_parts(1).unwrap();
        let mut restored = HttpDownloadJob::new(item("file.bin", 100));
        match saved {
            super::super::part::Parts::Ranges { list } => restored.restore_parts(list),
            _ => panic!("expected ranges"),
        }
        assert_eq!(restored.parts[0].current, 10);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
