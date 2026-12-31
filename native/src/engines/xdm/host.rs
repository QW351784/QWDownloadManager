//! 上游 `downloaders/DownloadHost.kt` 与 `downloaders/Models.kt` 中下载与进度类型的
//! 逐行移植。
//!
//! Kotlin 的 `DownloadHost : FileProvider` 接口在 Rust 里落成一个 trait：宿主负责
//! 目录可写检测、FAT32/exFAT 空洞检测、距里发布（rename）与所有进度回调。

#[cfg(windows)]
use std::os::windows::ffi::OsStrExt;
use std::path::Path;

use super::models::{AuthInfo, HeaderMap};
use super::progress::{SegmentProgress, SlotProgress};
use super::retry::DownloadError;

/// 上游 `DownloadType`。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DownloadType {
    Http,
    Hls,
    Dash,
    Torrent,
    Batch,
}

impl DownloadType {
    /// 上游 `StableId.id`。
    pub fn id(&self) -> i32 {
        match self {
            DownloadType::Http => 1,
            DownloadType::Hls => 2,
            DownloadType::Dash => 3,
            DownloadType::Torrent => 4,
            DownloadType::Batch => 5,
        }
    }
}

/// 上游 `AssemblyNote`：非标准合并方式时完成提示里的说明。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AssemblyNote {
    TsFallback,
    AsIs,
    PlaylistFolder,
    SeparateFiles,
}

/// 上游 `PauseEvent`。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PauseEvent {
    PausedByUser,
    PausedBySystem,
}

/// 上游 `CommitResult`。
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CommitResult {
    Success {
        file_name: String,
        output_dir: String,
    },
    Failed(DownloadError),
}

/// 上游 `HttpDownloadTaskInfo`，只保留 HTTP 下载用到的字段。
#[derive(Clone, Debug)]
pub struct HttpDownloadTaskInfo {
    pub id: i64,
    pub url: String,
    pub file_name: String,
    pub respect_file_name: bool,
    pub cookie: Option<String>,
    pub headers: Option<HeaderMap>,
    pub origin: Option<String>,
    pub category_id: Option<String>,
    /// 下载写入并发布的目录；分片文件路径由它与 id 派生。
    pub target_folder: String,
    pub max_piece: i32,
    /// 上游 `HttpDownloadTaskInfo.authInfo`：模型层保留，HTTP 下载器本身不读取。
    pub auth_info: Option<AuthInfo>,
    pub known_file_size: Option<i64>,
    /// 上游 `HttpDownloadTaskInfo.downloadInOrder`：按偏移从前往后分段下载。
    pub download_in_order: bool,
}

/// 上游 `partFileName(id)`：`.<id 十六进制>.xdm-part`，无真实扩展名。
pub fn part_file_name(id: i64) -> String {
    format!(".{:x}.xdm-part", id as u64)
}

/// 上游 `DownloadStatusInfo.InitInfo`。
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct InitInfo {
    pub id: i64,
    pub url: String,
    pub is_redirect: bool,
    pub file_size: Option<i64>,
    pub content_disposition: Option<String>,
    pub content_type: Option<String>,
    /// 流式任务（HLS/DASH）由 MuxContainer 推导的容器名（不带点），HTTP 为 None。
    pub video_ext: Option<String>,
}

/// 上游 `DownloadStatusInfo.ProgressInfo`（去掉 torrent/batch 专用计数）。
#[derive(Clone, Debug, Default, PartialEq)]
pub struct ProgressInfo {
    pub id: i64,
    pub progress: i32,
    pub speed: f32,
    pub eta: i64,
    pub downloaded: i64,
    pub segments: Vec<SegmentProgress>,
    pub slots: Vec<SlotProgress>,
    pub files_done: i32,
    pub failed_files: i32,
    pub files_total: i32,
    /// 全部连接都在等服务器时的下一次重试时刻（毫秒），0 表示没在等。
    pub retry_at: i64,
    /// QW 宿主扩展：当前已知/估算的总字节数（HTTP 总长或流式分段总长；`None` 表示未知）。
    /// 上游 `ProgressInfo` 没有该字段，放在末尾以免影响既有字段映射。
    pub total_size: Option<i64>,
}

/// 向上游 `DownloadStatusInfo.FinalInfo` 提供的数据。
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct FinalInfo {
    pub id: i64,
    pub file_size: i64,
    pub final_file_name: String,
    pub final_output_folder: String,
    /// 仅批量任务使用：未能下载的文件数；批量任务仍会完成。
    pub failed_files: i32,
    pub note: Option<AssemblyNote>,
    pub note_detail: Option<String>,
}

/// 上游 `DownloadHost : FileProvider`。
pub trait DownloadHost: Send + Sync {
    fn app_dir(&self) -> &str;

    fn apply_speed_limit(&self) -> bool;

    fn speed_limit(&self) -> i64;

    fn on_download_activated(&self, id: i64);

    fn on_download_init(&self, data: &InitInfo, download_type: DownloadType);

    fn on_download_progress(&self, event: &ProgressInfo);

    fn on_download_success(&self, event: &FinalInfo);

    fn on_download_failed(&self, id: i64, error: DownloadError);

    fn on_download_paused(&self, id: i64, event: PauseEvent);

    fn on_allocate_progress(&self, _id: i64, _percent: i32) {}

    /// 上游 `partFile.folder.prepareForWriting()`。
    fn prepare_for_writing(&self, folder: &Path) -> bool;

    /// 上游 `folder.fillsGaps()`：磁盘无空洞（FAT32/exFAT）时为 true。
    fn fills_gaps(&self, folder: &Path) -> bool;

    /// 上游 `commitOutputFile(id, part, downloadType)`：把分片文件发布成最终名字。
    fn commit_output_file(&self, id: i64, part: &Path, download_type: DownloadType)
        -> CommitResult;

    /// 上游 `commitOutputFile(id, part, downloadType, container)`：容器可能由合并器改选（如 mkv）。
    fn commit_output_file_with_container(
        &self,
        id: i64,
        part: &Path,
        download_type: DownloadType,
        _container: Option<&str>,
    ) -> CommitResult {
        self.commit_output_file(id, part, download_type)
    }

    /// 上游 `commitOutputFolder`：把分段与播放列表文件夹发布到下载目录。
    fn commit_output_folder(
        &self,
        _id: i64,
        _folder: &Path,
        _entry: &str,
        _download_type: DownloadType,
    ) -> CommitResult {
        CommitResult::Failed(DownloadError::OutputWriteError)
    }

    /// 上游 `commitSidecar`：把未能合并的音轨/分段作为旁挂文件发布，返回生成的文件名。
    fn commit_sidecar(
        &self,
        _id: i64,
        _file: &Path,
        _output_dir: &str,
        _main_file_name: &str,
        _suffix: &str,
    ) -> Option<String> {
        None
    }

    /// 上游 `outputFile(id, downloadType, ext)`：流式成品写到目标目录内的部分文件；`ext` 带点。
    fn output_file(
        &self,
        _id: i64,
        _download_type: DownloadType,
        _ext: &str,
    ) -> Option<std::path::PathBuf> {
        None
    }

    /// 上游 `onAssembleStart`。
    fn on_assemble_start(&self, _id: i64) {}

    /// 上游 `onAssembleProgress(AssembleInfo)`。
    fn on_assemble_progress(&self, _id: i64, _progress: i32) {}

    /// 上游 `StorageFolder.setLastModified`：把成品文件修改时间设为服务器时间；失败返回 false，绝不抛错。
    fn set_last_modified(&self, _output_dir: &str, _file_name: &str, _millis: i64) -> bool {
        false
    }
}

/// 上游 `HeaderUtils.kt::httpDateMillis`：HTTP 日期（`Last-Modified`）转 epoch 毫秒；
/// 非日期或 1970 年及以前（服务器用 epoch 表示“未知”）返回 None。
pub fn http_date_millis(value: Option<&str>) -> Option<i64> {
    let value = value?.trim();
    let time = httpdate::parse_http_date(value).ok()?;
    let millis = time.duration_since(std::time::UNIX_EPOCH).ok()?.as_millis();
    let millis = millis.min(i64::MAX as u128) as i64;
    (millis > 0).then_some(millis)
}

/// 上游 `LocalFolder.setLastModified`：用 `filetime` 设置修改时间，出错时返回 false。
pub fn set_file_mtime_millis(path: &Path, millis: i64) -> bool {
    if millis <= 0 {
        return false;
    }
    let millis_u = millis as u64;
    let ft = filetime::FileTime::from_unix_time(
        (millis_u / 1000) as i64,
        ((millis_u % 1000) * 1_000_000) as u32,
    );
    filetime::set_file_mtime(path, ft).is_ok()
}

/// 上游 `folder.fillsGaps()`：判断目标目录所在文件系统是否不能打洞（FAT32/exFAT）。
///
/// Linux 读 `/proc/mounts` 找最长匹配的挂载点与类型；其它平台先按“能打洞”处理。
pub fn fills_gaps_for(folder: &Path) -> bool {
    #[cfg(target_os = "linux")]
    {
        let Ok(mounts) = std::fs::read_to_string("/proc/mounts") else {
            return false;
        };
        let path = folder.to_string_lossy().replace("\\040", " ");
        let canonical = std::fs::canonicalize(folder)
            .map(|p| p.to_string_lossy().into_owned())
            .unwrap_or_else(|_| path.clone());
        let mut best: Option<(usize, String)> = None;
        for line in mounts.lines() {
            let mut parts = line.split_whitespace();
            let _dev = parts.next();
            let Some(point) = parts.next() else { continue };
            let Some(fstype) = parts.next() else { continue };
            let point = point.replace("\\040", " ");
            if canonical.starts_with(&point)
                && best.as_ref().map_or(true, |(len, _)| point.len() > *len)
            {
                best = Some((point.len(), fstype.to_string()));
            }
        }
        match best {
            Some((_, fstype)) => is_fills_gaps_fs(&fstype),
            None => false,
        }
    }
    #[cfg(windows)]
    {
        use windows::core::PCWSTR;
        use windows::Win32::Storage::FileSystem::{GetVolumeInformationW, GetVolumePathNameW};
        let wide: Vec<u16> = folder
            .as_os_str()
            .encode_wide()
            .chain(std::iter::once(0))
            .collect();
        let mut root = [0u16; 260];
        if unsafe { GetVolumePathNameW(PCWSTR(wide.as_ptr()), &mut root) }.is_err() {
            return false;
        }
        let mut fs_name = [0u16; 64];
        if unsafe {
            GetVolumeInformationW(
                PCWSTR(root.as_ptr()),
                None,
                None,
                None,
                None,
                Some(&mut fs_name),
            )
        }
        .is_err()
        {
            return false;
        }
        let len = fs_name
            .iter()
            .position(|&c| c == 0)
            .unwrap_or(fs_name.len());
        is_fills_gaps_fs(&String::from_utf16_lossy(&fs_name[..len]))
    }
    #[cfg(not(any(target_os = "linux", windows)))]
    {
        let _ = folder;
        false
    }
}

/// FAT32/FAT/exFAT 不支持稀疏空洞，写入必须显式填零。
pub(crate) fn is_fills_gaps_fs(file_system: &str) -> bool {
    matches!(
        file_system.to_ascii_lowercase().as_str(),
        "vfat" | "msdos" | "exfat" | "fat" | "fat32"
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn part_file_name_is_id_based_hex() {
        assert_eq!(part_file_name(255), ".ff.xdm-part");
        assert_eq!(part_file_name(1), ".1.xdm-part");
    }

    #[test]
    fn fills_gaps_fs_names_match_upstream_platform_checks() {
        for name in ["FAT32", "exFAT", "vfat", "msdos", "fat"] {
            assert!(is_fills_gaps_fs(name), "{name}");
        }
        for name in ["NTFS", "ext4", "apfs", "tmpfs"] {
            assert!(!is_fills_gaps_fs(name), "{name}");
        }
    }

    #[test]
    fn download_type_ids_match_upstream() {
        assert_eq!(DownloadType::Http.id(), 1);
        assert_eq!(DownloadType::Batch.id(), 5);
    }
}
