//! 逐行移植自 JDownloader 2 `src/jd/plugins/download/DownloadLinkDownloadable.java`
//! 的纯逻辑部分：链接状态/大小/文件名/分片进度/哈希结果委托、`isServerComaptibleForByteRangeRequest`
//! 属性读取、磁盘空间预留大小计算（`createDiskSpaceReservation`）与
//! `checkAndReserve` 结果到 `SkipReason` 的映射。
//! 上游 Copyright (C) 2009 JD-Team support@jdownloader.org（GPL-3.0，按 AGPL-3.0-or-later 兼容移植）。
//! 未移植（依赖下载控制器/Browser/文件锁/磁盘管理器）：`getHost` 的连接 URL 分支、
//! `setLinkStatus`/`setLinkStatusText`/`getLinkStatus`、`checkIfWeCanWrite`、`lockFiles`/`unlockFiles`、
//! `setConnectionHandler`/`removeConnectionHandler`、`isDebug`、`validateLastChallengeResponse`、
//! `setHashResult` 的控制器转发、`rename` 磁盘空间管理器回调、`updateFinalFileName` 响应头解析。

use super::contract::{AvailableStatus, DownloadLink};
use super::direct_http::PROPERTY_SERVER_COMPATIBLE_BYTE_RANGE;
use super::hash::HashResult;
use super::link_view::DownloadLinkView;
use super::skip_reason::SkipReason;

/// 对应 `DownloadWatchDog.DISKSPACERESERVATIONRESULT`（`checkAndReserve` 使用的子集）。
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum DiskSpaceReservationResult {
    Ok,
    Failed,
    InvalidDestination,
    Unsupported,
}

/// 对应 `DownloadLinkDownloadable.checkAndReserve`：`FAILED` → `SKIP_REASON.DISK_FULL`，
/// `INVALIDDESTINATION` → `SKIP_REASON.INVALID_DESTINATION`，其余返回 `Ok(())`。
pub fn check_disk_space_reservation_result(
    result: DiskSpaceReservationResult,
) -> Result<(), SkipReason> {
    match result {
        DiskSpaceReservationResult::Failed => Err(SkipReason::DiskFull),
        DiskSpaceReservationResult::InvalidDestination => Err(SkipReason::InvalidDestination),
        DiskSpaceReservationResult::Ok | DiskSpaceReservationResult::Unsupported => Ok(()),
    }
}

/// 对应 `DownloadLinkDownloadable.createDiskSpaceReservation().getSize()`：
/// `doneSize = max(partFile 存在时的长度或 0, 已下载字节)`，
/// 返回 `knownDownloadSize - max(0, doneSize)`（未钳制下界，原样保留上游减法语义）。
pub fn disk_space_reservation_size(
    known_download_size: i64,
    part_file_size: Option<i64>,
    download_bytes_loaded: i64,
) -> i64 {
    let part_size = part_file_size.filter(|size| *size >= 0).unwrap_or(0);
    let done_size = part_size.max(download_bytes_loaded);
    known_download_size - done_size.max(0)
}

/// 对应 `jd.plugins.download.DownloadLinkDownloadable` 的只读/可写委托适配器。
pub struct DownloadLinkDownloadable<'a> {
    link: &'a mut DownloadLink,
}

impl<'a> DownloadLinkDownloadable<'a> {
    pub fn new(link: &'a mut DownloadLink) -> Self {
        Self { link }
    }

    pub fn get_download_link(&self) -> &DownloadLink {
        self.link
    }

    pub fn get_download_link_mut(&mut self) -> &mut DownloadLink {
        self.link
    }

    /// 对应 `getVerifiedFileSize()`：走 `link.getView().getBytesTotalVerified()`。
    pub fn get_verified_file_size(&self) -> i64 {
        self.link.get_view().get_bytes_total_verified()
    }

    /// 对应 `isServerComaptibleForByteRangeRequest()`：
    /// 读取 `DirectHTTP.PROPERTY_ServerComaptibleForByteRangeRequest`，默认 false。
    pub fn is_server_compatible_for_byte_range_request(&self) -> bool {
        self.link
            .get_boolean_property(PROPERTY_SERVER_COMPATIBLE_BYTE_RANGE, false)
    }

    /// 对应 `getHost()` 的链接 host 兜底分支（无连接 URL 覆盖）。
    pub fn get_host(&self) -> String {
        self.link.get_host().to_string()
    }

    /// 对应 `setDownloadTotalBytes(long)` → `DownloadLink.setDownloadSize(long)`。
    pub fn set_download_total_bytes(&mut self, length: i64) {
        self.link.set_download_size(length);
    }

    /// 对应 `setVerifiedFileSize(long)`。
    pub fn set_verified_file_size(&mut self, length: i64) {
        self.link.set_verified_file_size(length);
    }

    /// 对应 `setAvailable(AvailableStatus)`。
    pub fn set_available(&mut self, status: AvailableStatus) {
        self.link.set_available_status(status);
    }

    /// 对应 `getFinalFileName()` / `setFinalFileName(String)`。
    pub fn get_final_file_name(&self) -> Option<&str> {
        self.link.get_final_file_name()
    }

    pub fn set_final_file_name(&mut self, new_final_file_name: impl Into<String>) -> bool {
        self.link.set_final_file_name(new_final_file_name)
    }

    /// 对应 `addDownloadTime(long)`。
    pub fn add_download_time(&mut self, ms: i64) -> bool {
        self.link.add_download_time(ms)
    }

    /// 对应 `getDownloadTotalBytes()` → `getView().getBytesTotalEstimated()`。
    pub fn get_download_total_bytes(&self) -> i64 {
        self.link.get_view().get_bytes_total_estimated()
    }

    /// 对应 `setDownloadBytesLoaded(long)` → `DownloadLink.setDownloadCurrent(long)`。
    pub fn set_download_bytes_loaded(&mut self, bytes: i64) {
        self.link.set_download_current(bytes);
    }

    /// 对应 `getName()` → `getView().getDisplayName()`。
    pub fn get_name(&self) -> String {
        self.link.get_view().get_display_name()
    }

    /// 对应 `getKnownDownloadSize()` → `getView().getBytesTotal()`。
    pub fn get_known_download_size(&self) -> i64 {
        self.link.get_view().get_bytes_total()
    }

    /// 对应 `getChunksProgress()` / `setChunksProgress(long[])`。
    pub fn get_chunks_progress(&self) -> Option<Vec<i64>> {
        self.link.get_view().get_chunks_progress()
    }

    pub fn set_chunks_progress(&mut self, progress: Option<Vec<i64>>) {
        self.link.set_chunks_progress(progress);
    }

    /// 对应 `setHashResult(HashResult)` 的纯链接回写（上游控制器转发未建模）。
    pub fn set_hash_result(&mut self, result: Option<HashResult>) {
        self.link.set_hash_result(result);
    }

    /// 对应 `getFileOutput()` / `getFileOutputPart()` / `getFinalFileOutput()`。
    pub fn get_file_output(&self, download_directory: &str) -> Option<String> {
        self.link.get_file_output(download_directory, false, false)
    }

    pub fn get_file_output_part(&self, download_directory: &str) -> Option<String> {
        self.link.get_file_output_part(download_directory)
    }

    pub fn get_final_file_output(&self, download_directory: &str) -> Option<String> {
        self.link.get_final_file_output(download_directory)
    }

    /// 对应 `isResumable()` → `DownloadLink.isResumeable()`。
    pub fn is_resumable(&self) -> bool {
        self.link.is_resumeable()
    }

    /// 对应 `getChunks()`。
    pub fn get_chunks(&self) -> i32 {
        self.link.get_chunks()
    }

    /// 对应 `getDownloadBytesLoaded()` → `getView().getBytesLoaded()`。
    pub fn get_download_bytes_loaded(&self) -> i64 {
        self.link.get_view().get_bytes_loaded()
    }

    /// 对应 `createDiskSpaceReservation().getSize()`。
    pub fn disk_space_reservation_size(&self, part_file_size: Option<i64>) -> i64 {
        disk_space_reservation_size(
            self.get_known_download_size(),
            part_file_size,
            self.get_download_bytes_loaded(),
        )
    }

    /// 对应 `isInterrupted()`：控制器未建模时恒为 false。
    pub fn is_interrupted(&self) -> bool {
        false
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engines::jdownloader::contract::PropertyValue;

    fn link() -> DownloadLink {
        DownloadLink::new("file.bin", "https://example.test/file.bin", "example.test")
    }

    #[test]
    fn byte_range_flag_reads_direct_http_property() {
        let mut link = link();
        let mut dl = DownloadLinkDownloadable::new(&mut link);
        assert!(!dl.is_server_compatible_for_byte_range_request());
        assert_eq!(dl.get_host(), "example.test");
        dl.get_download_link_mut().set_property(
            PROPERTY_SERVER_COMPATIBLE_BYTE_RANGE,
            PropertyValue::Bool(true),
        );
        assert!(dl.is_server_compatible_for_byte_range_request());
    }

    #[test]
    fn delegated_size_name_progress_and_file_outputs_match_link_view() {
        let mut link = link();
        let mut dl = DownloadLinkDownloadable::new(&mut link);
        dl.set_download_total_bytes(1_000);
        dl.set_verified_file_size(1_200);
        dl.set_download_bytes_loaded(250);
        assert_eq!(dl.get_verified_file_size(), 1_200);
        assert_eq!(dl.get_download_total_bytes(), 1_200);
        assert_eq!(dl.get_known_download_size(), 1_200);
        assert_eq!(dl.get_download_bytes_loaded(), 250);
        assert_eq!(dl.get_name(), "file.bin");
        assert_eq!(dl.get_final_file_name(), None);
        dl.set_final_file_name("final.bin");
        assert_eq!(dl.get_final_file_name(), Some("final.bin"));
        assert!(dl.add_download_time(150));
        assert_eq!(dl.get_download_link().get_download_time(), 150);
        dl.set_chunks_progress(Some(vec![1, 2]));
        assert_eq!(dl.get_chunks_progress(), Some(vec![1, 2]));
        dl.set_hash_result(None);
        assert!(dl.get_download_link().get_hash_result().is_none());
        assert_eq!(dl.get_chunks(), 0);
        assert!(!dl.is_resumable());
        dl.get_download_link_mut().set_resumeable(true);
        assert!(dl.is_resumable());
        assert!(!dl.is_interrupted());

        let part = dl.get_file_output_part("/out").unwrap();
        assert!(part.ends_with("final.bin.part"));
        let out = dl.get_file_output("/out").unwrap();
        assert!(out.ends_with("final.bin"));
        assert_eq!(dl.get_final_file_output("/out"), Some(out));
    }

    #[test]
    fn disk_space_reservation_size_and_check_result_mapping_match_upstream() {
        assert_eq!(disk_space_reservation_size(1_000, Some(400), 250), 600);
        assert_eq!(disk_space_reservation_size(1_000, Some(100), 250), 750);
        assert_eq!(disk_space_reservation_size(1_000, None, 250), 750);
        assert_eq!(disk_space_reservation_size(1_000, Some(-1), 250), 750);
        assert_eq!(disk_space_reservation_size(1_000, Some(1_500), 250), -500);
        assert_eq!(disk_space_reservation_size(1_000, Some(400), -100), 600);

        let mut link = link();
        link.set_download_size(1_000);
        link.set_download_current(250);
        let dl = DownloadLinkDownloadable::new(&mut link);
        assert_eq!(dl.disk_space_reservation_size(Some(400)), 600);

        assert_eq!(
            check_disk_space_reservation_result(DiskSpaceReservationResult::Failed),
            Err(SkipReason::DiskFull)
        );
        assert_eq!(
            check_disk_space_reservation_result(DiskSpaceReservationResult::InvalidDestination),
            Err(SkipReason::InvalidDestination)
        );
        assert_eq!(
            check_disk_space_reservation_result(DiskSpaceReservationResult::Ok),
            Ok(())
        );
        assert_eq!(
            check_disk_space_reservation_result(DiskSpaceReservationResult::Unsupported),
            Ok(())
        );
    }
}
