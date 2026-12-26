//! 逐行移植自 JDownloader 2 `src/jd/plugins/download/DownloadLinkDownloadable.java`
//! 的纯逻辑部分：链接状态/大小/文件名/分片进度/哈希结果委托、`isServerComaptibleForByteRangeRequest`
//! 属性读取、磁盘空间预留大小计算（`createDiskSpaceReservation`）与
//! `checkAndReserve` 结果到 `SkipReason` 的映射。
//! 上游 Copyright (C) 2009 JD-Team support@jdownloader.org（GPL-3.0，按 AGPL-3.0-or-later 兼容移植）。
//! 未移植（依赖下载控制器/Browser/文件锁/磁盘管理器）：`checkIfWeCanWrite`、`lockFiles`/`unlockFiles`、
//! `setConnectionHandler`/`removeConnectionHandler`、`isDebug`、`setHashResult` 的控制器转发、
//! `rename` 的磁盘空间预留回退。`updateFinalFileName` 已以 `FinalFileNameContext` 注入连接头/
//! URL/扩展名/开关，纯逻辑 1:1 移植；`getHost` 提供连接 URL host 优先分支；`setLinkStatus`/
//! `setLinkStatusText`/`getLinkStatus` 以调用方持有的 `LinkStatus` 建模；`validateLastChallengeResponse`
//! 与 `rename` 分别委托插件钩子和 `download_executor::rename_output_file`。

use std::path::Path;

use super::contract::{AvailableStatus, DownloadLink, HostPlugin, LinkStatus};
use super::direct_http::PROPERTY_SERVER_COMPATIBLE_BYTE_RANGE;
use super::file_access::{FileAccessManager, FileLockError, FileLockHolder};
use super::hash::HashResult;
use super::headers::DispositionHeader;
use super::link_view::DownloadLinkView;
use super::plugin::{correct_or_apply_filename_extension, decode_uri_component_find_best_encoding};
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

/// `updateFinalFileName` 所需连接信息（对应上游 `URLConnectionAdapter` 与 `DownloadInterface` 开关）：
/// - `disposition_header`：`parseDispositionHeader(connection)` 结果；
/// - `allow_filename_from_url`：`DownloadInterface.allowFilenameFromURL`；
/// - `fix_wrong_content_disposition_header`：`DownloadInterface.fixWrongContentDispositionHeader`；
/// - `filename_from_url`：`Plugin.getFileNameFromURL(connection.getURL())`；
/// - `connection_extension`：`getExtensionFromConnection(connection)`。
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct FinalFileNameContext<'a> {
    pub disposition_header: Option<&'a DispositionHeader>,
    pub allow_filename_from_url: bool,
    pub fix_wrong_content_disposition_header: bool,
    pub filename_from_url: Option<&'a str>,
    pub connection_extension: Option<&'a str>,
}

/// 对应 `DownloadLinkDownloadable.fixWrongEncoding(connection, fileName)`：
/// `Plugin.decodeURIComponentFindBestEncoding(fileName).get(0)[1]`，无候选时返回原串。
fn fix_wrong_encoding(file_name: &str) -> String {
    decode_uri_component_find_best_encoding(Some(file_name), &[])
        .and_then(|results| results.into_iter().next())
        .map(|candidate| candidate.value)
        .unwrap_or_else(|| file_name.to_string())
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

    /// 对应 `getHost()` 完整分支：下载接口存在连接且连接 URL 有 host 时返回连接 URL host，
    /// 否则回退链接 host（`connection_url_host` 传 `Some(host)` 表示存在连接及其 URL host）。
    pub fn get_host_with_connection_url_host(&self, connection_url_host: Option<&str>) -> String {
        match connection_url_host {
            Some(host) => host.to_string(),
            None => self.get_host(),
        }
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

    /// 对应 `lockFiles(File...)`：逐个调用控制器 `lockFile`，遇错立即返回
    /// （已获得的锁不回滚，与上游循环语义一致）。
    pub fn lock_files(
        &self,
        manager: &FileAccessManager,
        files: &[&Path],
        holder: &FileLockHolder,
    ) -> Result<(), FileLockError> {
        for file in files {
            manager.lock(Some(file), Some(holder))?;
        }
        Ok(())
    }

    /// 对应 `unlockFiles(File...)`：逐个调用控制器 `unlockFile`，忽略返回值。
    pub fn unlock_files(
        &self,
        manager: &FileAccessManager,
        files: &[&Path],
        holder: &FileLockHolder,
    ) {
        for file in files {
            manager.unlock(Some(file), Some(holder));
        }
    }

    /// 对应 `setLinkStatus(int finished)` → 控制器 `LinkStatus.setStatus(finished)`。
    pub fn set_link_status(&self, status: &mut LinkStatus, finished: i32) {
        status.set_status(finished);
    }

    /// 对应 `setLinkStatusText(String label)` → 控制器 `LinkStatus.setStatusText(label)`。
    pub fn set_link_status_text(&self, status: &mut LinkStatus, label: Option<&str>) {
        status.set_status_text(label);
    }

    /// 对应 `getLinkStatus()` → 控制器 `LinkStatus.getStatus()`。
    pub fn get_link_status(&self, status: &LinkStatus) -> i32 {
        status.get_status()
    }

    /// 对应 `validateLastChallengeResponse()` → `getPlugin().validateLastChallengeResponse()`。
    pub fn validate_last_challenge_response(&self, plugin: &mut dyn HostPlugin) {
        plugin.validate_last_challenge_response();
    }

    /// 对应 `rename(File outputPartFile, File outputCompleteFile)`：复用下载收尾层
    /// 5×1s rename 重试 + 复制回退；磁盘空间预留回退由 `download_executor` 收尾流程承担。
    pub fn rename(&self, output_part_file: &Path, output_complete_file: &Path) -> bool {
        super::download_executor::rename_output_file(output_part_file, output_complete_file)
    }

    /// 对应 `DownloadLinkDownloadable.updateFinalFileName()`：
    /// 1. Content-Disposition 有非空 filename：现有最终名为空时才设置（encoding 为 null 且
    ///    `fixWrongContentDispositionHeader` 开启才尝试修编码），随后立即返回，永不改扩展名；
    /// 2. 无 disposition filename 且现有最终名为空、允许 URL 文件名且 URL 文件名非空时设置最终名；
    /// 3. `getName()` 非空时按 `correctOrApplyFileNameExtension(name, connectionExtension)` 纠错/
    ///    补扩展名；与函数开始捕获的 existingFinalFilename 相同则不改，否则写回最终名。
    pub fn update_final_file_name(&mut self, context: &FinalFileNameContext<'_>) {
        let existing_final_filename = self.get_final_file_name().map(str::to_string);
        if let Some(disposition) = context.disposition_header {
            if let Some(file_name_from_disposition_header) = disposition
                .filename
                .as_deref()
                .filter(|name| !name.is_empty())
            {
                if existing_final_filename.is_none() {
                    let new_final_filename = if disposition.encoding.is_none()
                        && context.fix_wrong_content_disposition_header
                    {
                        fix_wrong_encoding(file_name_from_disposition_header)
                    } else {
                        file_name_from_disposition_header.to_string()
                    };
                    self.set_final_file_name(new_final_filename);
                }
                return;
            }
        }
        if existing_final_filename.is_none() && context.allow_filename_from_url {
            if let Some(file_name_from_url) =
                context.filename_from_url.filter(|name| !name.is_empty())
            {
                let new_final_filename = if context.fix_wrong_content_disposition_header {
                    fix_wrong_encoding(file_name_from_url)
                } else {
                    file_name_from_url.to_string()
                };
                self.set_final_file_name(new_final_filename);
            }
        }
        let name = self.get_name();
        if !name.is_empty() {
            let new_final_filename = correct_or_apply_filename_extension(
                Some(&name),
                None,
                context.connection_extension,
            )
            .unwrap_or_else(|| name.clone());
            if existing_final_filename.as_deref() == Some(new_final_filename.as_str()) {
                return;
            }
            self.set_final_file_name(new_final_filename);
        }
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
    #[test]
    fn update_final_file_name_prefers_disposition_and_fixes_encoding_only_when_unset() {
        let mut link = self::link();
        let mut dl = DownloadLinkDownloadable::new(&mut link);

        // disposition 的 encoding 为空且开关开启：尝试修编码（%20 -> 空格）。
        let disposition = DispositionHeader {
            filename: Some("a%20b.txt".to_string()),
            encoding: None,
        };
        dl.update_final_file_name(&FinalFileNameContext {
            disposition_header: Some(&disposition),
            allow_filename_from_url: true,
            fix_wrong_content_disposition_header: true,
            filename_from_url: Some("url.bin"),
            connection_extension: Some("mp4"),
        });
        assert_eq!(dl.get_final_file_name(), Some("a b.txt"));
        assert_eq!(dl.get_name(), "a b.txt");

        // 已有最终名时不改；disposition filename encoding 非空时即使开关开启也不修编码。
        let mut link = self::link();
        let mut dl = DownloadLinkDownloadable::new(&mut link);
        let with_encoding = DispositionHeader {
            filename: Some("a%20b.txt".to_string()),
            encoding: Some("UTF-8".to_string()),
        };
        dl.update_final_file_name(&FinalFileNameContext {
            disposition_header: Some(&with_encoding),
            allow_filename_from_url: true,
            fix_wrong_content_disposition_header: true,
            filename_from_url: Some("url.bin"),
            connection_extension: Some("mp4"),
        });
        assert_eq!(dl.get_final_file_name(), Some("a%20b.txt"));

        dl.update_final_file_name(&FinalFileNameContext {
            disposition_header: Some(&disposition),
            allow_filename_from_url: true,
            fix_wrong_content_disposition_header: true,
            filename_from_url: Some("url.bin"),
            connection_extension: Some("mp4"),
        });
        assert_eq!(dl.get_final_file_name(), Some("a%20b.txt"));
    }

    #[test]
    fn update_final_file_name_uses_url_then_corrects_extension_from_name() {
        let mut link = DownloadLink::new("clip", "https://example.test/path/clip", "example.test");
        let mut dl = DownloadLinkDownloadable::new(&mut link);
        dl.update_final_file_name(&FinalFileNameContext {
            disposition_header: None,
            allow_filename_from_url: true,
            fix_wrong_content_disposition_header: false,
            filename_from_url: Some("clip"),
            connection_extension: Some("mp4"),
        });
        // URL 分支先写 clip；getName() 读取刚写入的最终名再按扩展名 mp4 补齐。
        assert_eq!(dl.get_final_file_name(), Some("clip.mp4"));

        // 允许 URL 文件名且名字为合法视频扩展名时，name 分支保持最终名不变。
        let mut link = DownloadLink::new(
            "clip.mp4",
            "https://example.test/path/clip.mp4",
            "example.test",
        );
        let mut dl = DownloadLinkDownloadable::new(&mut link);
        dl.update_final_file_name(&FinalFileNameContext {
            disposition_header: None,
            allow_filename_from_url: true,
            fix_wrong_content_disposition_header: true,
            filename_from_url: Some("url%20clip"),
            connection_extension: Some("mp4"),
        });
        assert_eq!(dl.get_final_file_name(), Some("url clip.mp4"));

        // disposition 存在但 filename 为空：落入后续分支。
        let mut link = DownloadLink::new("raw.bin", "https://example.test/raw.bin", "example.test");
        let mut dl = DownloadLinkDownloadable::new(&mut link);
        let empty = DispositionHeader {
            filename: Some(String::new()),
            encoding: Some("UTF-8".to_string()),
        };
        dl.update_final_file_name(&FinalFileNameContext {
            disposition_header: Some(&empty),
            allow_filename_from_url: false,
            fix_wrong_content_disposition_header: false,
            filename_from_url: Some("url.bin"),
            connection_extension: None,
        });
        assert_eq!(dl.get_final_file_name(), Some("raw.bin"));
    }
    #[test]
    fn get_host_prefers_connection_url_host() {
        let mut link = link();
        let dl = DownloadLinkDownloadable::new(&mut link);
        assert_eq!(dl.get_host(), "example.test");
        assert_eq!(
            dl.get_host_with_connection_url_host(Some("cdn.example.test")),
            "cdn.example.test"
        );
        assert_eq!(dl.get_host_with_connection_url_host(None), "example.test");
    }
    #[test]
    fn link_status_delegates_and_rename_match_upstream() {
        let mut link = self::link();
        let dl = DownloadLinkDownloadable::new(&mut link);
        let mut status = LinkStatus::new(0);
        assert_eq!(dl.get_link_status(&status), 0);
        dl.set_link_status(&mut status, super::super::contract::link_status::FINISHED);
        assert_eq!(
            dl.get_link_status(&status),
            super::super::contract::link_status::FINISHED
        );
        dl.set_link_status_text(&mut status, Some("running"));
        assert_eq!(status.get_status_text(), Some("running"));
        dl.set_link_status_text(&mut status, Some("running"));
        dl.set_link_status_text(&mut status, None);
        assert_eq!(status.get_status_text(), None);

        // rename 复用 5×1s 重试 + 复制回退：正常重命名立即成功并移除 part。
        let dir = std::env::temp_dir().join(format!(
            "qw_jd_dl_rename_{}_{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let part = dir.join("file.bin.part");
        let output = dir.join("file.bin");
        std::fs::write(&part, b"payload").unwrap();
        let mut link = self::link();
        let dl = DownloadLinkDownloadable::new(&mut link);
        assert!(dl.rename(&part, &output));
        assert_eq!(std::fs::read(&output).unwrap(), b"payload");
        assert!(!part.exists());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn lock_files_and_unlock_files_forward_in_order_and_stop_on_first_error() {
        let manager = FileAccessManager::new();
        let holder = FileLockHolder::new();
        let other = FileLockHolder::new();
        let a = Path::new("/downloads/a.bin");
        let b = Path::new("/downloads/b.bin");
        let mut link = self::link();
        let dl = DownloadLinkDownloadable::new(&mut link);
        // 先占住 b，再锁 [a,b]：a 已锁、b 失败返回 Locked(other)，a 不回滚。
        manager.lock(Some(b), Some(&other)).unwrap();
        assert_eq!(
            dl.lock_files(&manager, &[a, b], &holder),
            Err(FileLockError::Locked(other.clone()))
        );
        assert!(manager.is_locked_by(Some(a), Some(&holder)));
        assert!(manager.is_locked_by(Some(b), Some(&other)));
        dl.unlock_files(&manager, &[a, b], &holder);
        assert!(!manager.is_locked(Some(a)));
        assert!(manager.is_locked_by(Some(b), Some(&other)));
    }
}
