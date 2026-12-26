//! 逐行移植自 JDownloader 2 `src/jd/controlling/downloadcontroller/DiskSpaceManager.java`、
//! `DiskSpaceChecker.java`、`DiskSpaceChecker17.java` 与 `DiskSpaceReservation.java`
//! 的磁盘空间检查/预留/释放纯逻辑。
//! 上游 Copyright (C) 2009 JD-Team support@jdownloader.org（GPL-3.0，按 AGPL-3.0-or-later 兼容移植）。
//!
//! 说明：
//! - Java 对象身份（`reservation ==`、`requestor ==`）用 `Arc<()>` 指针相等表达；
//!   克隆 `DiskSpaceReservation`/`DiskSpaceRequestor` 共享同一身份。
//! - 文件系统查询（根目录猜测、规范化、目录判定、可用空间）通过 `DiskSpaceFileSystem`
//!   注入；默认实现使用本机路径与 `statvfs`/`GetDiskFreeSpaceExW` 可用空间。
//! - 未移植：`DiskSpaceChecker17` 读取 `/proc/mounts`/fstab 的挂载点级根目录猜测与
//!   `InvalidPathException` 回退下载目录；日志输出；`HardwareType` 自动识别（由调用方设置
//!   `hardware_type`/`inside_docker`）。`checkAndReserve(null)` 的
//!   `IllegalArgumentException` 在 Rust 参数类型上不可表达。

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use super::download_link_downloadable::DiskSpaceReservationResult;

/// 对应 `DiskSpaceReservation`（`getLogger()` 日志对象未建模）。
#[derive(Clone, Debug)]
pub struct DiskSpaceReservation {
    identity: Arc<()>,
    owner: Option<DiskSpaceRequestor>,
    destination: Option<PathBuf>,
    size: i64,
}

impl DiskSpaceReservation {
    /// 对应匿名 `new DiskSpaceReservation()` 实现：保存 owner/destination/size。
    pub fn new(destination: Option<PathBuf>, size: i64, owner: Option<DiskSpaceRequestor>) -> Self {
        Self {
            identity: Arc::new(()),
            owner,
            destination,
            size,
        }
    }

    /// 对应 `getOwner()`。
    pub fn get_owner(&self) -> Option<&DiskSpaceRequestor> {
        self.owner.as_ref()
    }

    /// 对应 `getDestination()`。
    pub fn get_destination(&self) -> Option<&Path> {
        self.destination.as_deref()
    }

    /// 对应 `getSize()`。
    pub fn get_size(&self) -> i64 {
        self.size
    }
}

impl PartialEq for DiskSpaceReservation {
    fn eq(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.identity, &other.identity)
    }
}

impl Eq for DiskSpaceReservation {}

/// 对应 Java `Object requestor`/`getOwner()` 的对象身份令牌：克隆共享身份。
#[derive(Clone, Debug)]
pub struct DiskSpaceRequestor {
    identity: Arc<()>,
}

impl DiskSpaceRequestor {
    pub fn new() -> Self {
        Self {
            identity: Arc::new(()),
        }
    }
}

impl Default for DiskSpaceRequestor {
    fn default() -> Self {
        Self::new()
    }
}

impl PartialEq for DiskSpaceRequestor {
    fn eq(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.identity, &other.identity)
    }
}

impl Eq for DiskSpaceRequestor {}

/// 文件系统查询抽象（对应 `org.appwork.utils.Files`/`Files17` 被本模块用到的部分）。
pub trait DiskSpaceFileSystem: Send + Sync {
    /// 对应 `Files.guessRoot(File)`/`Files17.guessRoot(Path)`：返回路径所在根/挂载点。
    fn guess_root(&self, path: &Path) -> Option<String>;

    /// 对应 `File.getCanonicalFile()`/`Path.toRealPath()`：解析失败返回 None。
    fn canonical_path(&self, path: &Path) -> Option<PathBuf>;

    /// 对应 `new File(bestRootMatch).isDirectory()`。
    fn is_directory(&self, path: &Path) -> bool;

    /// 对应 `Files.getUsableSpace(dest)`：负数表示不受限制（如虚拟文件系统）。
    fn usable_space(&self, path: &Path) -> i64;

    /// 对应 `CrossSystem.isWindows()`。
    fn is_windows(&self) -> bool {
        cfg!(windows)
    }
}

/// 默认文件系统实现：根目录取盘符/`/`，可用空间走已有的跨平台 `available_space`。
#[derive(Debug, Default)]
pub struct StdDiskSpaceFileSystem;

impl DiskSpaceFileSystem for StdDiskSpaceFileSystem {
    fn guess_root(&self, path: &Path) -> Option<String> {
        #[cfg(windows)]
        {
            use std::path::Component;
            let mut components = path.components();
            match components.next() {
                Some(Component::Prefix(prefix)) => {
                    Some(prefix.as_os_str().to_string_lossy().into_owned())
                }
                Some(Component::RootDir) => Some("\\".to_string()),
                _ => {
                    let mut current = path;
                    while let Some(parent) = current.parent() {
                        if parent == current {
                            break;
                        }
                        if parent.is_absolute() {
                            return self.guess_root(parent);
                        }
                        current = parent;
                    }
                    None
                }
            }
        }
        #[cfg(not(windows))]
        {
            if path.is_absolute() {
                Some("/".to_string())
            } else {
                None
            }
        }
    }

    fn canonical_path(&self, path: &Path) -> Option<PathBuf> {
        if let Ok(canonical) = std::fs::canonicalize(path) {
            return Some(canonical);
        }
        // Java getCanonicalFile 允许路径本身不存在，解析最近的存在祖先后拼回后缀。
        let mut suffix = Vec::new();
        let mut current = path.to_path_buf();
        loop {
            if let Ok(base) = std::fs::canonicalize(&current) {
                let mut result = base;
                for part in suffix.iter().rev() {
                    result.push(part);
                }
                return Some(result);
            }
            let name = current.file_name()?.to_os_string();
            suffix.push(name);
            if !current.pop() {
                return None;
            }
        }
    }

    fn is_directory(&self, path: &Path) -> bool {
        path.is_dir()
    }

    fn usable_space(&self, path: &Path) -> i64 {
        let mut current = path.to_path_buf();
        loop {
            if let Ok(available) =
                crate::engines::risuko::usenet_pipeline::available_space(&current)
            {
                return i64::try_from(available).unwrap_or(i64::MAX);
            }
            if !current.pop() {
                return -1;
            }
        }
    }
}

/// 对应 `GeneralSettings.isFreeSpaceCheckEnabled()` 默认 true 与
/// `GeneralSettings.getForcedFreeSpaceOnDisk()` 默认 128 MiB。
pub const DEFAULT_FREE_SPACE_CHECK_ENABLED: bool = true;
pub const DEFAULT_FORCED_FREE_SPACE_ON_DISK_MIB: i64 = 128;

/// 对应 `HardwareType.getHardwareType()` 中 `DiskSpaceManager` 特殊处理的两种 NAS。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DiskSpaceHardwareType {
    Other,
    Qnap,
    Synology,
}

/// 对应 `DiskSpaceChecker` / `DiskSpaceChecker17` 的根目录集合与检查状态。
#[derive(Clone)]
pub struct DiskSpaceChecker {
    disk_space_reservation: DiskSpaceReservation,
    requestor: Option<DiskSpaceRequestor>,
    roots: Vec<String>,
    file_system: Arc<dyn DiskSpaceFileSystem>,
}

impl DiskSpaceChecker {
    /// 对应 `DiskSpaceChecker(DiskSpaceReservation, Object)` 构造器（findRoots）。
    pub fn new(
        disk_space_reservation: DiskSpaceReservation,
        requestor: Option<DiskSpaceRequestor>,
        file_system: Arc<dyn DiskSpaceFileSystem>,
    ) -> Self {
        let mut checker = Self {
            disk_space_reservation,
            requestor,
            roots: Vec::new(),
            file_system,
        };
        checker.find_roots();
        checker
    }

    fn find_roots(&mut self) {
        let Some(dest) = self
            .disk_space_reservation
            .get_destination()
            .map(Path::to_path_buf)
        else {
            return;
        };
        if let Some(normal_root) = self.file_system.guess_root(&dest) {
            if !self.roots.contains(&normal_root) {
                self.roots.push(normal_root);
            }
        }
        if let Some(real_dest) = self.file_system.canonical_path(&dest) {
            if let Some(real_root) = self.file_system.guess_root(&real_dest) {
                if !self.roots.contains(&real_root) {
                    self.roots.push(real_root);
                }
            }
        }
    }

    /// 对应 `getRoot()`：第一个根，空列表返回 None。
    pub fn get_root(&self) -> Option<&str> {
        self.roots.first().map(String::as_str)
    }

    /// 对应 `getRoots()`。
    pub fn get_roots(&self) -> &[String] {
        &self.roots
    }

    /// 对应 `getSize()`。
    pub fn get_size(&self) -> i64 {
        self.disk_space_reservation.get_size()
    }

    /// 对应 `getUsableSpace()`。
    pub fn get_usable_space(&self) -> i64 {
        match self.disk_space_reservation.get_destination() {
            Some(destination) => self.file_system.usable_space(destination),
            None => -1,
        }
    }

    /// 对应 `getDiskSpaceReservation()`。
    pub fn get_disk_space_reservation(&self) -> &DiskSpaceReservation {
        &self.disk_space_reservation
    }

    /// 对应 `getRequestor()`。
    pub fn get_requestor(&self) -> Option<&DiskSpaceRequestor> {
        self.requestor.as_ref()
    }

    /// 对应 `isSameRoot(String... root)`：集合交集判断；Windows 下额外尝试一次
    /// 忽略大小写匹配（保留上游只移除首个匹配即 break 的 quirk）。
    pub fn is_same_root(&self, root: &[&str]) -> bool {
        let mut remaining_roots: HashSet<String> = self.roots.iter().cloned().collect();
        let root_count = self.roots.len();
        let mut same_root = false;
        for other_root in root {
            if remaining_roots.remove(*other_root) {
                same_root = true;
            }
        }
        if self.file_system.is_windows() && !same_root {
            for other_root in root {
                let matching_root = remaining_roots
                    .iter()
                    .find(|test_root| test_root.eq_ignore_ascii_case(other_root))
                    .cloned();
                if let Some(matching_root) = matching_root {
                    if remaining_roots.remove(&matching_root) {
                        break;
                    }
                }
            }
            same_root = root_count > remaining_roots.len();
        }
        same_root
    }

    /// 对应 `isSameRoot(DiskSpaceChecker checker)`。
    pub fn is_same_root_checker(&self, checker: &DiskSpaceChecker) -> bool {
        let other_roots: Vec<&str> = checker.roots.iter().map(String::as_str).collect();
        self.is_same_root(&other_roots)
    }
}

fn requestor_matches(
    stored: Option<&DiskSpaceRequestor>,
    requestor: Option<&DiskSpaceRequestor>,
) -> bool {
    match (stored, requestor) {
        (None, None) => true,
        (Some(stored), Some(requestor)) => stored == requestor,
        _ => false,
    }
}

/// 对应 `DiskSpaceManager`：同步的预留列表由 `&mut self` 方法串行化。
pub struct DiskSpaceManager {
    reservations: Vec<DiskSpaceChecker>,
    file_system: Arc<dyn DiskSpaceFileSystem>,
    free_space_check_enabled: bool,
    forced_free_space_on_disk_mib: i64,
    hardware_type: Option<DiskSpaceHardwareType>,
    inside_docker: bool,
}

impl Default for DiskSpaceManager {
    fn default() -> Self {
        Self::new()
    }
}

impl DiskSpaceManager {
    pub fn new() -> Self {
        Self::new_with_file_system(Arc::new(StdDiskSpaceFileSystem))
    }

    /// 默认 `GeneralSettings` 配置：启用空闲空间检查、保留 128 MiB、无 NAS 识别。
    pub fn new_with_file_system(file_system: Arc<dyn DiskSpaceFileSystem>) -> Self {
        Self {
            reservations: Vec::new(),
            file_system,
            free_space_check_enabled: DEFAULT_FREE_SPACE_CHECK_ENABLED,
            forced_free_space_on_disk_mib: DEFAULT_FORCED_FREE_SPACE_ON_DISK_MIB,
            hardware_type: None,
            inside_docker: default_inside_docker(),
        }
    }

    pub fn set_free_space_check_enabled(&mut self, enabled: bool) {
        self.free_space_check_enabled = enabled;
    }

    pub fn is_free_space_check_enabled(&self) -> bool {
        self.free_space_check_enabled
    }

    pub fn set_forced_free_space_on_disk_mib(&mut self, mib: i64) {
        self.forced_free_space_on_disk_mib = mib;
    }

    pub fn get_forced_free_space_on_disk_mib(&self) -> i64 {
        self.forced_free_space_on_disk_mib
    }

    pub fn set_hardware_type(&mut self, hardware_type: Option<DiskSpaceHardwareType>) {
        self.hardware_type = hardware_type;
    }

    pub fn set_inside_docker(&mut self, inside_docker: bool) {
        self.inside_docker = inside_docker;
    }

    /// 对应 `check(DiskSpaceReservation)`：requestor 为 null，不写入预留。
    pub fn check(&mut self, reservation: &DiskSpaceReservation) -> DiskSpaceReservationResult {
        self.check_and_reserve(reservation, None)
    }

    /// 对应 `checkAndReserve(DiskSpaceReservation, Object)`。
    pub fn check_and_reserve(
        &mut self,
        reservation: &DiskSpaceReservation,
        requestor: Option<&DiskSpaceRequestor>,
    ) -> DiskSpaceReservationResult {
        let requestor_owned = requestor.cloned();
        let checker = DiskSpaceChecker::new(
            reservation.clone(),
            requestor_owned.clone(),
            Arc::clone(&self.file_system),
        );
        if !self.free_space_check_enabled {
            return DiskSpaceReservationResult::Ok;
        }
        let Some(destination) = reservation.get_destination() else {
            return DiskSpaceReservationResult::InvalidDestination;
        };
        let Some(best_root_match) = checker.get_root().map(str::to_string) else {
            return DiskSpaceReservationResult::InvalidDestination;
        };
        let root_path = Path::new(&best_root_match);
        if !self.file_system.is_directory(root_path) && root_path != destination {
            return DiskSpaceReservationResult::InvalidDestination;
        }
        if let Some(hardware_type) = self.hardware_type {
            if !self.inside_docker
                && matches!(
                    hardware_type,
                    DiskSpaceHardwareType::Qnap | DiskSpaceHardwareType::Synology
                )
                && checker.is_same_root(&["/"])
            {
                return DiskSpaceReservationResult::InvalidDestination;
            }
        }
        let forced_free_space_on_disk = self
            .forced_free_space_on_disk_mib
            .max(0)
            .saturating_mul(1024)
            .saturating_mul(1024);
        let mut requested_disk_space = reservation
            .get_size()
            .max(0)
            .saturating_add(forced_free_space_on_disk);
        for reserved_disk_space in &self.reservations {
            if reserved_disk_space.is_same_root_checker(&checker) {
                requested_disk_space =
                    requested_disk_space.saturating_add(reserved_disk_space.get_size().max(0));
            }
        }
        let free_disk_space = checker.get_usable_space();
        if free_disk_space >= 0 && free_disk_space < requested_disk_space {
            DiskSpaceReservationResult::Failed
        } else {
            if requestor_owned.is_some() {
                self.reservations.push(checker);
            }
            DiskSpaceReservationResult::Ok
        }
    }

    /// 对应 `getReservedDiskSpace(File path, Object requestor)`：路径无效返回 -1，
    /// 否则返回同根已有预留大小之和（不包含本次 0 大小占位）。
    pub fn get_reserved_disk_space(
        &self,
        path: &Path,
        requestor: Option<&DiskSpaceRequestor>,
    ) -> i64 {
        let reservation = DiskSpaceReservation::new(Some(path.to_path_buf()), 0, None);
        let checker = DiskSpaceChecker::new(
            reservation.clone(),
            requestor.cloned(),
            Arc::clone(&self.file_system),
        );
        let Some(best_root_match) = checker.get_root().map(str::to_string) else {
            return -1;
        };
        let root_path = Path::new(&best_root_match);
        if !self.file_system.is_directory(root_path) && root_path != path {
            return -1;
        }
        let mut requested_disk_space = reservation.get_size().max(0);
        for reserved_disk_space in &self.reservations {
            if reserved_disk_space.is_same_root_checker(&checker) {
                requested_disk_space =
                    requested_disk_space.saturating_add(reserved_disk_space.get_size().max(0));
            }
        }
        requested_disk_space
    }

    /// 对应 `free(DiskSpaceReservation, Object requestor)`：仅同一 reservation 且同一
    /// requestor 时才移除。
    pub fn free(
        &mut self,
        reservation: &DiskSpaceReservation,
        requestor: Option<&DiskSpaceRequestor>,
    ) -> bool {
        let Some(index) = self
            .reservations
            .iter()
            .position(|checker| checker.get_disk_space_reservation() == reservation)
        else {
            return false;
        };
        if !requestor_matches(self.reservations[index].get_requestor(), requestor) {
            return false;
        }
        self.reservations.remove(index);
        true
    }

    /// 对应 `isReservedBy(DiskSpaceReservation, Object requestor)`。
    pub fn is_reserved_by(
        &self,
        reservation: &DiskSpaceReservation,
        requestor: Option<&DiskSpaceRequestor>,
    ) -> bool {
        self.get_disk_space_checker(reservation)
            .is_some_and(|checker| requestor_matches(checker.get_requestor(), requestor))
    }

    /// 对应 `holdsReservations(Object requestor)`。
    pub fn holds_reservations(&self, requestor: Option<&DiskSpaceRequestor>) -> bool {
        self.reservations
            .iter()
            .any(|checker| requestor_matches(checker.get_requestor(), requestor))
    }

    /// 对应 `freeAllReservationsBy(Object requestor)`。
    pub fn free_all_reservations_by(&mut self, requestor: Option<&DiskSpaceRequestor>) {
        self.reservations
            .retain(|checker| !requestor_matches(checker.get_requestor(), requestor));
    }

    fn get_disk_space_checker(
        &self,
        reservation: &DiskSpaceReservation,
    ) -> Option<&DiskSpaceChecker> {
        self.reservations
            .iter()
            .find(|checker| checker.get_disk_space_reservation() == reservation)
    }

    /// 对应 `isReserved(DiskSpaceReservation)`。
    pub fn is_reserved(&self, reservation: &DiskSpaceReservation) -> bool {
        self.get_disk_space_checker(reservation).is_some()
    }

    /// 返回当前预留项数量（测试/查询辅助，对应 `reservations.size()`）。
    pub fn reservation_count(&self) -> usize {
        self.reservations.len()
    }
}

fn default_inside_docker() -> bool {
    #[cfg(unix)]
    {
        Path::new("/.dockerenv").exists() || Path::new("/run/.containerenv").exists()
    }
    #[cfg(not(unix))]
    {
        false
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct FakeDiskSpaceFileSystem {
        root_map: Vec<(PathBuf, String)>,
        dirs: HashSet<PathBuf>,
        usable_space: i64,
        canonical: HashMap<PathBuf, PathBuf>,
        windows: bool,
    }

    impl FakeDiskSpaceFileSystem {
        fn simple(usable_space: i64) -> Self {
            Self {
                root_map: vec![(PathBuf::from("/data"), "/data".to_string())],
                dirs: HashSet::from([PathBuf::from("/data")]),
                usable_space,
                canonical: HashMap::new(),
                windows: false,
            }
        }
    }

    impl DiskSpaceFileSystem for FakeDiskSpaceFileSystem {
        fn guess_root(&self, path: &Path) -> Option<String> {
            let path_text = path.to_string_lossy();
            self.root_map
                .iter()
                .filter(|(base, _)| {
                    let base_text = base.to_string_lossy();
                    if base_text.contains('\\') {
                        path_text == base_text || path_text.starts_with(&format!("{base_text}\\"))
                    } else {
                        path == base || path.starts_with(base)
                    }
                })
                .max_by_key(|(base, _)| base.as_os_str().len())
                .map(|(_, root)| root.clone())
        }

        fn canonical_path(&self, path: &Path) -> Option<PathBuf> {
            self.canonical.get(path).cloned()
        }

        fn is_directory(&self, path: &Path) -> bool {
            self.dirs.contains(path)
        }

        fn usable_space(&self, _path: &Path) -> i64 {
            self.usable_space
        }

        fn is_windows(&self) -> bool {
            self.windows
        }
    }

    fn make_manager(fs: FakeDiskSpaceFileSystem) -> DiskSpaceManager {
        let mut manager = DiskSpaceManager::new_with_file_system(Arc::new(fs));
        manager.set_forced_free_space_on_disk_mib(0);
        manager.set_inside_docker(false);
        manager
    }

    fn reservation(path: &str, size: i64) -> DiskSpaceReservation {
        DiskSpaceReservation::new(Some(PathBuf::from(path)), size, None)
    }

    #[test]
    fn check_and_reserve_accumulates_same_root_and_free_matches_requestor() {
        let mut manager = make_manager(FakeDiskSpaceFileSystem::simple(1000));
        let requestor_a = DiskSpaceRequestor::new();
        let requestor_b = DiskSpaceRequestor::new();
        let first = reservation("/data/a/file.bin", 600);
        let second = reservation("/data/b/file.bin", 500);

        assert_eq!(
            manager.check_and_reserve(&first, Some(&requestor_a)),
            DiskSpaceReservationResult::Ok
        );
        assert!(manager.is_reserved(&first));
        // 克隆共享对象身份。
        assert!(manager.is_reserved(&first.clone()));
        assert!(manager.is_reserved_by(&first, Some(&requestor_a)));
        assert!(!manager.is_reserved_by(&first, Some(&requestor_b)));
        assert!(manager.holds_reservations(Some(&requestor_a)));
        assert!(!manager.holds_reservations(Some(&requestor_b)));
        assert_eq!(manager.reservation_count(), 1);

        // 600 + 500 > 1000 -> FAILED，不占位。
        assert_eq!(
            manager.check_and_reserve(&second, Some(&requestor_a)),
            DiskSpaceReservationResult::Failed
        );
        assert_eq!(manager.reservation_count(), 1);

        // 600 + 400 == 1000 -> OK（free < requested 才失败）。
        let second_ok = reservation("/data/b/file.bin", 400);
        assert_eq!(
            manager.check_and_reserve(&second_ok, Some(&requestor_a)),
            DiskSpaceReservationResult::Ok
        );
        assert_eq!(manager.reservation_count(), 2);
        assert_eq!(
            manager.get_reserved_disk_space(Path::new("/data/x"), None),
            1000
        );

        // 错误 requestor 不能释放；新对象相同字段也不是同一 reservation。
        assert!(!manager.free(&first, Some(&requestor_b)));
        assert!(!manager.free(&reservation("/data/a/file.bin", 600), Some(&requestor_a)));
        assert!(manager.free(&first, Some(&requestor_a)));
        assert!(!manager.is_reserved(&first));
        assert_eq!(
            manager.get_reserved_disk_space(Path::new("/data/x"), None),
            400
        );
    }

    #[test]
    fn check_without_requestor_does_not_reserve_or_hold() {
        let mut manager = make_manager(FakeDiskSpaceFileSystem::simple(1000));
        let first = reservation("/data/a.bin", 900);
        let second = reservation("/data/b.bin", 900);
        assert_eq!(manager.check(&first), DiskSpaceReservationResult::Ok);
        assert!(!manager.is_reserved(&first));
        assert!(!manager.holds_reservations(None));
        // 未写入预留，所以第二次仍是 900 <= 1000。
        assert_eq!(manager.check(&second), DiskSpaceReservationResult::Ok);
        assert_eq!(manager.reservation_count(), 0);
        assert_eq!(
            manager.get_reserved_disk_space(Path::new("/data/x"), None),
            0
        );
    }

    #[test]
    fn forced_free_space_is_added_to_requested_size() {
        let mut manager = make_manager(FakeDiskSpaceFileSystem::simple(1024 * 1024));
        manager.set_forced_free_space_on_disk_mib(1);
        let requestor = DiskSpaceRequestor::new();
        let too_big = reservation("/data/a.bin", 1);
        // requested = 1 + 1 MiB > 1 MiB。
        assert_eq!(
            manager.check_and_reserve(&too_big, Some(&requestor)),
            DiskSpaceReservationResult::Failed
        );
        // 负的 forced 配置按 max(0, ...) 处理。
        manager.set_forced_free_space_on_disk_mib(-5);
        let ok = reservation("/data/a.bin", 1024 * 1024);
        assert_eq!(
            manager.check_and_reserve(&ok, Some(&requestor)),
            DiskSpaceReservationResult::Ok
        );
    }

    #[test]
    fn free_space_check_disabled_skips_checks_and_reservation() {
        let mut manager = make_manager(FakeDiskSpaceFileSystem::simple(0));
        manager.set_free_space_check_enabled(false);
        let requestor = DiskSpaceRequestor::new();
        let huge = DiskSpaceReservation::new(None, i64::MAX, None);
        assert_eq!(
            manager.check_and_reserve(&huge, Some(&requestor)),
            DiskSpaceReservationResult::Ok
        );
        assert_eq!(manager.reservation_count(), 0);
    }

    #[test]
    fn unlimited_free_space_always_ok() {
        let mut manager = make_manager(FakeDiskSpaceFileSystem::simple(-1));
        let requestor = DiskSpaceRequestor::new();
        let huge = reservation("/data/a.bin", 1_000_000_000_000);
        assert_eq!(
            manager.check_and_reserve(&huge, Some(&requestor)),
            DiskSpaceReservationResult::Ok
        );
        assert!(manager.is_reserved(&huge));
    }

    #[test]
    fn invalid_destination_when_missing_or_root_not_directory() {
        let mut manager = make_manager(FakeDiskSpaceFileSystem::simple(1000));
        let requestor = DiskSpaceRequestor::new();

        let no_destination = DiskSpaceReservation::new(None, 1, None);
        assert_eq!(
            manager.check_and_reserve(&no_destination, Some(&requestor)),
            DiskSpaceReservationResult::InvalidDestination
        );

        let no_root = reservation("/unknown/file.bin", 1);
        assert_eq!(
            manager.check_and_reserve(&no_root, Some(&requestor)),
            DiskSpaceReservationResult::InvalidDestination
        );

        // 根存在但不是目录，且 destination 不等于根。
        let fake = FakeDiskSpaceFileSystem {
            root_map: vec![(PathBuf::from("/missing"), "/missing".to_string())],
            dirs: HashSet::new(),
            usable_space: 1000,
            canonical: HashMap::new(),
            windows: false,
        };
        let mut manager = make_manager(fake);
        let file_at_root = reservation("/missing/file.bin", 1);
        assert_eq!(
            manager.check_and_reserve(&file_at_root, Some(&requestor)),
            DiskSpaceReservationResult::InvalidDestination
        );
        // destination 恰好等于根时跳过 isDirectory 判定（上游 `!isDirectory && !equals(dest)`）。
        let root_itself = reservation("/missing", 1);
        assert_eq!(
            manager.check_and_reserve(&root_itself, Some(&requestor)),
            DiskSpaceReservationResult::Ok
        );
        assert_eq!(
            manager.get_reserved_disk_space(Path::new("/unknown/x"), None),
            -1
        );
    }

    #[test]
    fn windows_root_matching_is_case_insensitive_but_other_systems_are_sensitive() {
        let build_fs = |windows| FakeDiskSpaceFileSystem {
            root_map: vec![
                (PathBuf::from("C:\\Downloads"), "C:\\Downloads".to_string()),
                (PathBuf::from("c:\\downloads"), "c:\\downloads".to_string()),
            ],
            dirs: HashSet::from([
                PathBuf::from("C:\\Downloads"),
                PathBuf::from("c:\\downloads"),
            ]),
            usable_space: 1000,
            canonical: HashMap::new(),
            windows,
        };

        let mut windows_manager = make_manager(build_fs(true));
        let requestor = DiskSpaceRequestor::new();
        let first =
            DiskSpaceReservation::new(Some(PathBuf::from("C:\\Downloads\\a.bin")), 600, None);
        let second =
            DiskSpaceReservation::new(Some(PathBuf::from("c:\\downloads\\b.bin")), 500, None);
        assert_eq!(
            windows_manager.check_and_reserve(&first, Some(&requestor)),
            DiskSpaceReservationResult::Ok
        );
        assert_eq!(
            windows_manager.check_and_reserve(&second, Some(&requestor)),
            DiskSpaceReservationResult::Failed
        );

        // 非 Windows：大小写不同视为不同根，不累加 600。
        let mut linux_manager = make_manager(build_fs(false));
        assert_eq!(
            linux_manager.check_and_reserve(&first, Some(&requestor)),
            DiskSpaceReservationResult::Ok
        );
        assert_eq!(
            linux_manager.check_and_reserve(&second, Some(&requestor)),
            DiskSpaceReservationResult::Ok
        );
    }

    #[test]
    fn qnap_and_synology_reject_slash_root_unless_in_docker() {
        let build_fs = || FakeDiskSpaceFileSystem {
            root_map: vec![(PathBuf::from("/"), "/".to_string())],
            dirs: HashSet::from([PathBuf::from("/")]),
            usable_space: 1000,
            canonical: HashMap::new(),
            windows: false,
        };
        let requestor = DiskSpaceRequestor::new();
        let res = reservation("/file.bin", 1);
        for hardware in [DiskSpaceHardwareType::Qnap, DiskSpaceHardwareType::Synology] {
            let mut manager = make_manager(build_fs());
            manager.set_hardware_type(Some(hardware));
            assert_eq!(
                manager.check_and_reserve(&res, Some(&requestor)),
                DiskSpaceReservationResult::InvalidDestination
            );
            manager.set_inside_docker(true);
            assert_eq!(
                manager.check_and_reserve(&res, Some(&requestor)),
                DiskSpaceReservationResult::Ok
            );
        }
        let mut manager = make_manager(build_fs());
        manager.set_hardware_type(Some(DiskSpaceHardwareType::Other));
        assert_eq!(
            manager.check_and_reserve(&res, Some(&requestor)),
            DiskSpaceReservationResult::Ok
        );
    }

    #[test]
    fn reserved_disk_space_query_and_free_all_by_requestor() {
        let mut manager = make_manager(FakeDiskSpaceFileSystem::simple(5000));
        let requestor_a = DiskSpaceRequestor::new();
        let requestor_b = DiskSpaceRequestor::new();
        let first = reservation("/data/a.bin", 600);
        let second = reservation("/data/b.bin", -100); // 负数按 max(0,size) 累计为 0。
        let third = reservation("/data/c.bin", 300);
        for item in [&first, &second] {
            assert_eq!(
                manager.check_and_reserve(item, Some(&requestor_a)),
                DiskSpaceReservationResult::Ok
            );
        }
        assert_eq!(
            manager.check_and_reserve(&third, Some(&requestor_b)),
            DiskSpaceReservationResult::Ok
        );
        assert_eq!(
            manager.get_reserved_disk_space(Path::new("/data/x"), None),
            900
        );
        assert_eq!(
            manager.get_reserved_disk_space(Path::new("/unknown/x"), None),
            -1
        );

        manager.free_all_reservations_by(Some(&requestor_a));
        assert!(!manager.is_reserved(&first));
        assert!(!manager.is_reserved(&second));
        assert!(manager.is_reserved_by(&third, Some(&requestor_b)));
        assert_eq!(
            manager.get_reserved_disk_space(Path::new("/data/x"), None),
            300
        );
        // requestor 为 null 的对象匹配语义：没有存储 null requestor 的预留，清理无效果。
        manager.free_all_reservations_by(None);
        assert!(manager.is_reserved(&third));
    }

    #[test]
    fn canonical_root_alias_shares_reservations() {
        let fs = FakeDiskSpaceFileSystem {
            root_map: vec![
                (PathBuf::from("/data"), "/data".to_string()),
                (PathBuf::from("/alias"), "/alias".to_string()),
            ],
            dirs: HashSet::from([PathBuf::from("/data"), PathBuf::from("/alias")]),
            usable_space: 1000,
            canonical: HashMap::from([(
                PathBuf::from("/alias/b.bin"),
                PathBuf::from("/data/b.bin"),
            )]),
            windows: false,
        };
        let mut manager = make_manager(fs);
        let requestor = DiskSpaceRequestor::new();
        let first = reservation("/data/a.bin", 600);
        let second = reservation("/alias/b.bin", 500);
        assert_eq!(
            manager.check_and_reserve(&first, Some(&requestor)),
            DiskSpaceReservationResult::Ok
        );
        // /alias/b.bin 的 roots = [/alias, /data]，与第一项 /data 相交 -> 累加 600 后超限。
        assert_eq!(
            manager.check_and_reserve(&second, Some(&requestor)),
            DiskSpaceReservationResult::Failed
        );
    }
}
