//! 逐行移植自 JDownloader 2 `src/jd/controlling/downloadcontroller/DownloadSession.java`
//! 的会话状态机纯逻辑：会话状态/速度限制暂存/强制与激活链接候选刷新/候选历史/
//! 文件已存在动作/停止标记（STOPMARK、DownloadLink、FilePackage）/控制器集合资源释放/
//! 代理历史与上一会话继承。
//! 上游 Copyright (C) 2009 JD-Team support@jdownloader.org（GPL-3.0，按 AGPL-3.0-or-later 兼容移植）。
//!
//! 说明：
//! - 上游 `DownloadLink`/`FilePackage`/`SingleDownloadController` 对象身份以 `UniqueAlltimeID`
//!   数值句柄表达；控制器集合为每个控制器分配唯一 id，并持有 `FileLockHolder` 与
//!   `DiskSpaceRequestor` 身份令牌，移除时按上游顺序释放磁盘预留并解锁文件。
//! - 上游 `WeakHashMap` 以 `HashMap` 模拟（调用方负责在删除链接/文件包时调用对应 remove）。
//! - `getAccountCache` 依赖借用型 `AccountCache<'a>` 与 `AccountController`/`PluginFinder`
//!   组合，以及 `getPlugin`/`getPluginClassLoaderChild` 依赖插件类加载器，暂未建模；
//!   `getDownloadWriteCache` 按上游 GeneralSettings 默认 500 KB / 120000ms 实现弱引用缓存。

use std::collections::{HashMap, HashSet};
use std::path::Path;
use std::sync::{Arc, Mutex, OnceLock, Weak};

use super::account_cache::{AccountCache, AccountGroupRule, CachedAccount, CachedAccountGroup};
use super::account_controller::AccountController;
use super::candidate_result::DownloadLinkCandidateResult;
use super::candidate_selector::{DownloadLinkCandidate, DownloadLinkCandidateHistory};
use super::contract::current_time_millis;
use super::contract::HostPlugin;
use super::disk_space_manager::{DiskSpaceManager, DiskSpaceRequestor, DiskSpaceReservation};
use super::file_access::FileAccessManager;
use super::file_bytes_cache::FileBytesCache;
use super::history_entry::HistoryResultKind;
use super::plugin_finder::PluginFinder;
use super::proxy_info_history::ProxyInfoHistory;
use super::unique_alltime_id::UniqueAlltimeID;

/// 对应 `GeneralSettings.getMaxBufferSize()` 默认 500 KB。
pub const DEFAULT_DOWNLOAD_WRITE_CACHE_SIZE_KB: usize = 500;
/// 对应 `GeneralSettings.getFlushBufferTimeout()` 默认 2 * 60 * 1000 ms。
pub const DEFAULT_DOWNLOAD_WRITE_CACHE_FLUSH_TIMEOUT_MS: i64 = 2 * 60 * 1000;

/// 对应 `DownloadSession.STOPMARK`。
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum StopMark {
    None,
    Hidden,
    Random,
}

/// 对应 `DownloadSession.SessionState`。
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum SessionState {
    Normal,
    ReconnectRequested,
    ReconnectRunning,
}

/// 对应 `CaptchaSettings.MODE`（`AUTO_ONLY`/`SKIP_MANUAL` 在上游已注释）。
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum CaptchaMode {
    Normal,
    SkipAll,
}

/// 对应 `IfFileExistsAction`。
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum IfFileExistsAction {
    OverwriteFile,
    SkipFile,
    AutoRename,
    AskForEachFile,
}

/// 停止标记/停止判断使用的节点类型（对应上游 `DownloadLink` 或 `FilePackage` 对象）。
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum SessionNode {
    Link(i64),
    Package(i64),
}

/// 对应 `DownloadSession.stopMark` 的存储值：STOPMARK 枚举、DownloadLink 或 FilePackage。
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum StopMarkEntry {
    Marker(StopMark),
    Link { id: i64, package_id: Option<i64> },
    Package(i64),
}

impl StopMarkEntry {
    pub fn none() -> Self {
        Self::Marker(StopMark::None)
    }
}

/// `DownloadSession.toggleStopMark(Object entry)` 的入参类型。
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum StopMarkToggle {
    Marker(StopMark),
    Node(SessionNode),
}

/// 对应 `DownloadSession.getOnFileExistsAction` 的 FilePackage 句柄。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FilePackageHandle {
    pub unique_id: i64,
}

impl FilePackageHandle {
    pub fn new(unique_id: i64) -> Self {
        Self { unique_id }
    }
}

/// 对应 `isStopMarkReached(DownloadLink, boolean)` 所需的链接纯状态快照。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StopMarkLinkState {
    pub link_id: i64,
    pub package_id: Option<i64>,
    /// `DownloadLink.isEnabled()`。
    pub enabled: bool,
    /// `DownloadLink.isSkipped()`。
    pub skipped: bool,
    /// `DownloadLink.getFinalLinkState() != null`。
    pub has_final_state: bool,
    /// `checkRemoved` 分支：`FilePackage.isDefaultFilePackage(fp) || fp == null || controller != fp.controlledBy`。
    pub package_removed_or_default: bool,
}

impl StopMarkLinkState {
    pub fn enabled(link_id: i64, package_id: Option<i64>) -> Self {
        Self {
            link_id,
            package_id,
            enabled: true,
            skipped: false,
            has_final_state: false,
            package_removed_or_default: false,
        }
    }
}

/// 对应 `SingleDownloadController` 在会话中的最小身份：`UniqueAlltimeID` + 文件锁持有者
/// + 磁盘空间预留请求者（上游同一个 SingleDownloadController 对象同时充当三者）。
#[derive(Clone, Debug)]
pub struct SessionController {
    pub id: i64,
    pub link_id: i64,
    pub package_id: Option<i64>,
    pub file_lock_holder: super::file_access::FileLockHolder,
    pub disk_requestor: DiskSpaceRequestor,
}

/// 对应 `DownloadSession`（`Property` 基类的任意属性表未建模，当前无属性读写调用方）。
pub struct DownloadSession {
    session_state: Mutex<SessionState>,
    account_cache_hosts: Mutex<HashSet<String>>,
    candidate_history: Mutex<HashMap<i64, DownloadLinkCandidateHistory>>,
    file_exists_actions: Mutex<HashMap<i64, IfFileExistsAction>>,
    downloads_started: Mutex<i32>,
    skip_counter: Mutex<i32>,
    speed_limit_before_pause: Mutex<Option<i32>>,
    speed_limited_before_pause: Mutex<Option<bool>>,
    forced_links: Mutex<Vec<i64>>,
    activation_requests: Mutex<Vec<i64>>,
    refresh_candidates: Mutex<bool>,
    activate_forces_only: Mutex<bool>,
    activator_rebuild_request: Mutex<i64>,
    captcha_mode: Mutex<CaptchaMode>,
    proxy_info_history: Arc<Mutex<ProxyInfoHistory>>,
    max_concurrent_downloads_per_host: Mutex<i32>,
    stop_mark: Mutex<StopMarkEntry>,
    use_accounts: Mutex<bool>,
    mirror_management: Mutex<bool>,
    controllers: Mutex<Vec<SessionController>>,
    link_controllers: Mutex<HashMap<i64, i64>>,
    create_time: i64,
}

static FILE_ACCESS_MANAGER: OnceLock<Arc<Mutex<FileAccessManager>>> = OnceLock::new();
static DISK_SPACE_MANAGER: OnceLock<Arc<Mutex<DiskSpaceManager>>> = OnceLock::new();
static DOWNLOAD_WRITE_CACHE: OnceLock<Mutex<Weak<FileBytesCache>>> = OnceLock::new();

fn shared_file_access_manager() -> Arc<Mutex<FileAccessManager>> {
    FILE_ACCESS_MANAGER
        .get_or_init(|| Arc::new(Mutex::new(FileAccessManager::new())))
        .clone()
}

fn shared_disk_space_manager() -> Arc<Mutex<DiskSpaceManager>> {
    DISK_SPACE_MANAGER
        .get_or_init(|| Arc::new(Mutex::new(DiskSpaceManager::new())))
        .clone()
}

impl DownloadSession {
    pub fn new() -> Self {
        Self::new_inner(None).expect("new session without previous session never fails")
    }

    /// 对应 `DownloadSession(DownloadSession previousSession)`：
    /// previous 中存在活跃控制器时抛 `IllegalArgumentException("previousSession contains active controllers!")`；
    /// 共享 `ProxyInfoHistory`；继承未到达的停止标记、Captcha 模式、每 host 并发上限、
    /// useAccounts、mirrorManagement。
    pub fn new_with_previous(previous: &DownloadSession) -> Result<Self, String> {
        Self::new_inner(Some(previous))
    }

    fn new_inner(previous: Option<&DownloadSession>) -> Result<Self, String> {
        let proxy_info_history = match previous {
            None => Arc::new(Mutex::new(ProxyInfoHistory::new())),
            Some(previous) => {
                if !previous
                    .controllers
                    .lock()
                    .unwrap_or_else(|error| error.into_inner())
                    .is_empty()
                {
                    return Err("previousSession contains active controllers!".to_string());
                }
                let history = previous.proxy_info_history.clone();
                let mut session = Self {
                    session_state: Mutex::new(SessionState::Normal),
                    account_cache_hosts: Mutex::new(HashSet::new()),
                    candidate_history: Mutex::new(HashMap::new()),
                    file_exists_actions: Mutex::new(HashMap::new()),
                    downloads_started: Mutex::new(0),
                    skip_counter: Mutex::new(0),
                    speed_limit_before_pause: Mutex::new(None),
                    speed_limited_before_pause: Mutex::new(None),
                    forced_links: Mutex::new(Vec::new()),
                    activation_requests: Mutex::new(Vec::new()),
                    refresh_candidates: Mutex::new(false),
                    activate_forces_only: Mutex::new(false),
                    activator_rebuild_request: Mutex::new(1),
                    captcha_mode: Mutex::new(CaptchaMode::Normal),
                    proxy_info_history: history,
                    max_concurrent_downloads_per_host: Mutex::new(i32::MAX),
                    stop_mark: Mutex::new(StopMarkEntry::none()),
                    use_accounts: Mutex::new(true),
                    mirror_management: Mutex::new(true),
                    controllers: Mutex::new(Vec::new()),
                    link_controllers: Mutex::new(HashMap::new()),
                    create_time: current_time_millis(),
                };
                if previous.is_stop_mark_set() && !previous.is_stop_mark_reached_internal() {
                    session.set_stop_mark(previous.get_stop_mark());
                }
                session.set_captcha_mode(Some(previous.get_captcha_mode()));
                session.set_max_concurrent_downloads_per_host(
                    previous.get_max_concurrent_downloads_per_host(),
                );
                session.set_use_accounts_enabled(previous.is_use_accounts_enabled());
                session.set_mirror_management_enabled(previous.is_mirror_management_enabled());
                return Ok(session);
            }
        };
        Ok(Self {
            session_state: Mutex::new(SessionState::Normal),
            account_cache_hosts: Mutex::new(HashSet::new()),
            candidate_history: Mutex::new(HashMap::new()),
            file_exists_actions: Mutex::new(HashMap::new()),
            downloads_started: Mutex::new(0),
            skip_counter: Mutex::new(0),
            speed_limit_before_pause: Mutex::new(None),
            speed_limited_before_pause: Mutex::new(None),
            forced_links: Mutex::new(Vec::new()),
            activation_requests: Mutex::new(Vec::new()),
            refresh_candidates: Mutex::new(false),
            activate_forces_only: Mutex::new(false),
            activator_rebuild_request: Mutex::new(1),
            captcha_mode: Mutex::new(CaptchaMode::Normal),
            proxy_info_history,
            max_concurrent_downloads_per_host: Mutex::new(i32::MAX),
            stop_mark: Mutex::new(StopMarkEntry::none()),
            use_accounts: Mutex::new(true),
            mirror_management: Mutex::new(true),
            controllers: Mutex::new(Vec::new()),
            link_controllers: Mutex::new(HashMap::new()),
            create_time: current_time_millis(),
        })
    }

    /// 对应 `getDiskSpaceManager()`（静态共享单例）。
    pub fn get_disk_space_manager() -> Arc<Mutex<DiskSpaceManager>> {
        shared_disk_space_manager()
    }

    /// 对应 `getFileAccessManager()`（静态共享单例）。
    pub fn get_file_access_manager() -> Arc<Mutex<FileAccessManager>> {
        shared_file_access_manager()
    }

    /// 对应 `getDownloadWriteCache()`：弱引用缓存，弱引用失效时按 GeneralSettings 默认值
    /// `maxBufferSize * 1024` 与 `flushBufferTimeout` 重建。
    pub fn get_download_write_cache() -> Arc<FileBytesCache> {
        let slot = DOWNLOAD_WRITE_CACHE.get_or_init(|| Mutex::new(Weak::new()));
        let mut weak = slot.lock().unwrap_or_else(|error| error.into_inner());
        if let Some(cache) = weak.upgrade() {
            return cache;
        }
        let cache = Arc::new(FileBytesCache::new(
            DEFAULT_DOWNLOAD_WRITE_CACHE_SIZE_KB * 1024,
            DEFAULT_DOWNLOAD_WRITE_CACHE_FLUSH_TIMEOUT_MS,
        ));
        *weak = Arc::downgrade(&cache);
        cache
    }

    pub fn get_proxy_info_history(&self) -> Arc<Mutex<ProxyInfoHistory>> {
        self.proxy_info_history.clone()
    }

    /// 对应 `getCaptchaMode()` / `setCaptchaMode`：null 归一为 NORMAL。
    pub fn get_captcha_mode(&self) -> CaptchaMode {
        *self
            .captcha_mode
            .lock()
            .unwrap_or_else(|error| error.into_inner())
    }

    pub fn set_captcha_mode(&self, captcha_mode: Option<CaptchaMode>) {
        *self
            .captcha_mode
            .lock()
            .unwrap_or_else(|error| error.into_inner()) =
            captcha_mode.unwrap_or(CaptchaMode::Normal);
    }

    pub fn get_activator_rebuild_request(&self) -> i64 {
        *self
            .activator_rebuild_request
            .lock()
            .unwrap_or_else(|error| error.into_inner())
    }

    pub fn increment_activator_rebuild_request(&self) -> i64 {
        let mut value = self
            .activator_rebuild_request
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        *value = value.wrapping_add(1);
        *value
    }

    pub fn is_candidates_refresh_required(&self) -> bool {
        *self
            .refresh_candidates
            .lock()
            .unwrap_or_else(|error| error.into_inner())
    }

    pub fn is_use_accounts_enabled(&self) -> bool {
        *self
            .use_accounts
            .lock()
            .unwrap_or_else(|error| error.into_inner())
    }

    pub fn set_use_accounts_enabled(&self, enabled: bool) {
        *self
            .use_accounts
            .lock()
            .unwrap_or_else(|error| error.into_inner()) = enabled;
    }

    pub fn is_mirror_management_enabled(&self) -> bool {
        *self
            .mirror_management
            .lock()
            .unwrap_or_else(|error| error.into_inner())
    }

    pub fn set_mirror_management_enabled(&self, enabled: bool) {
        *self
            .mirror_management
            .lock()
            .unwrap_or_else(|error| error.into_inner()) = enabled;
    }

    pub fn get_max_concurrent_downloads_per_host(&self) -> i32 {
        *self
            .max_concurrent_downloads_per_host
            .lock()
            .unwrap_or_else(|error| error.into_inner())
    }

    /// 对应 `setMaxConcurrentDownloadsPerHost(int max)`：`max <= 0` 归一为 `Integer.MAX_VALUE`。
    pub fn set_max_concurrent_downloads_per_host(&self, max: i32) {
        *self
            .max_concurrent_downloads_per_host
            .lock()
            .unwrap_or_else(|error| error.into_inner()) = if max <= 0 { i32::MAX } else { max };
    }

    pub fn is_forced_only_mode_enabled(&self) -> bool {
        *self
            .activate_forces_only
            .lock()
            .unwrap_or_else(|error| error.into_inner())
    }

    pub fn get_skip_counter(&self) -> i32 {
        *self
            .skip_counter
            .lock()
            .unwrap_or_else(|error| error.into_inner())
    }

    pub fn set_skip_counter(&self, value: i32) {
        *self
            .skip_counter
            .lock()
            .unwrap_or_else(|error| error.into_inner()) = value;
    }

    /// 对应 `getSpeedLimitBeforePause()`：null 返回 -1，否则 `max(-1, value)`。
    pub fn get_speed_limit_before_pause(&self) -> i32 {
        match *self
            .speed_limit_before_pause
            .lock()
            .unwrap_or_else(|error| error.into_inner())
        {
            None => -1,
            Some(value) => value.max(-1),
        }
    }

    /// 对应 `setSpeedLimitBeforePause(int)`：允许记录任意值，读取时按 `max(-1, value)`。
    pub fn set_speed_limit_before_pause(&self, download_speed_limit: i32) {
        *self
            .speed_limit_before_pause
            .lock()
            .unwrap_or_else(|error| error.into_inner()) = Some(download_speed_limit);
    }

    /// 对应 `isSpeedWasLimitedBeforePauseEnabled()`（三态 Boolean）。
    pub fn is_speed_was_limited_before_pause_enabled(&self) -> Option<bool> {
        *self
            .speed_limited_before_pause
            .lock()
            .unwrap_or_else(|error| error.into_inner())
    }

    pub fn set_speed_was_limited_before_pause_enabled(&self, value: bool) {
        *self
            .speed_limited_before_pause
            .lock()
            .unwrap_or_else(|error| error.into_inner()) = Some(value);
    }

    /// 对应 `setActivationRequests(List<DownloadLink>)`：未要求刷新且列表变化时置刷新标记。
    pub fn set_activation_requests(&self, activation_requests: Vec<i64>) {
        if !self.is_candidates_refresh_required() {
            let current = self
                .activation_requests
                .lock()
                .unwrap_or_else(|error| error.into_inner());
            if *current != activation_requests {
                self.refresh_candidates();
            }
        }
        *self
            .activation_requests
            .lock()
            .unwrap_or_else(|error| error.into_inner()) = activation_requests;
    }

    pub fn refresh_candidates(&self) {
        *self
            .refresh_candidates
            .lock()
            .unwrap_or_else(|error| error.into_inner()) = true;
    }

    /// 对应 `setForcedLinks(CopyOnWriteArrayList<DownloadLink>)`。
    pub fn set_forced_links(&self, forced_links: Vec<i64>) {
        if !self.is_candidates_refresh_required() {
            let current = self
                .forced_links
                .lock()
                .unwrap_or_else(|error| error.into_inner());
            if *current != forced_links {
                self.refresh_candidates();
            }
        }
        *self
            .forced_links
            .lock()
            .unwrap_or_else(|error| error.into_inner()) = forced_links;
    }

    /// 对应 `removeActivationRequest(DownloadLink link)`：null 返回 false；从两个列表移除，
    /// 任一移除成功即 refreshCandidates 并返回 true。
    pub fn remove_activation_request(&self, link: Option<i64>) -> bool {
        let Some(link) = link else {
            return false;
        };
        let removed_activation = {
            let mut activation = self
                .activation_requests
                .lock()
                .unwrap_or_else(|error| error.into_inner());
            let before = activation.len();
            activation.retain(|existing| *existing != link);
            activation.len() != before
        };
        let removed_forced = {
            let mut forced = self
                .forced_links
                .lock()
                .unwrap_or_else(|error| error.into_inner());
            let before = forced.len();
            forced.retain(|existing| *existing != link);
            forced.len() != before
        };
        if removed_forced || removed_activation {
            self.refresh_candidates();
            true
        } else {
            false
        }
    }

    /// 对应 `removeActivationRequests(List<DownloadLink> links)`：null 返回 false；
    /// Java `List.removeAll` 语义一次移除列表中所有匹配项。
    pub fn remove_activation_requests(&self, links: Option<&[i64]>) -> bool {
        let Some(links) = links else {
            return false;
        };
        let remove_matching = |target: &mut Vec<i64>| {
            let before = target.len();
            target.retain(|existing| !links.contains(existing));
            target.len() != before
        };
        let removed_activation = {
            let mut activation = self
                .activation_requests
                .lock()
                .unwrap_or_else(|error| error.into_inner());
            remove_matching(&mut activation)
        };
        let removed_forced = {
            let mut forced = self
                .forced_links
                .lock()
                .unwrap_or_else(|error| error.into_inner());
            remove_matching(&mut forced)
        };
        if removed_forced || removed_activation {
            self.refresh_candidates();
            true
        } else {
            false
        }
    }

    pub fn get_forced_links(&self) -> Vec<i64> {
        self.forced_links
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .clone()
    }

    pub fn get_activation_requests(&self) -> Vec<i64> {
        self.activation_requests
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .clone()
    }

    pub fn is_forced_links_waiting(&self) -> bool {
        !self
            .forced_links
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .is_empty()
    }

    /// 对应 `isActivationRequestsWaiting()`：forcedOnly 模式只看 forcedLinks，
    /// 否则 forcedLinks 或 activationRequests 任一非空。
    pub fn is_activation_requests_waiting(&self) -> bool {
        let has_forced = self.is_forced_links_waiting();
        if self.is_forced_only_mode_enabled() {
            return has_forced;
        }
        has_forced
            || !self
                .activation_requests
                .lock()
                .unwrap_or_else(|error| error.into_inner())
                .is_empty()
    }

    pub fn set_forced_only_mode_enabled(&self, enabled: bool) {
        *self
            .activate_forces_only
            .lock()
            .unwrap_or_else(|error| error.into_inner()) = enabled;
    }

    pub fn get_create_time(&self) -> i64 {
        self.create_time
    }

    pub fn get_history(&self, link_id: i64) -> Option<DownloadLinkCandidateHistory> {
        self.candidate_history
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .get(&link_id)
            .cloned()
    }

    pub fn get_histories(&self) -> Vec<DownloadLinkCandidateHistory> {
        self.candidate_history
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .values()
            .cloned()
            .collect()
    }

    /// 对应 `buildHistory(DownloadLink)`：不存在时创建空历史并缓存，返回缓存项。
    pub fn build_history(&self, link_id: i64) -> DownloadLinkCandidateHistory {
        self.candidate_history
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .entry(link_id)
            .or_default()
            .clone()
    }

    /// 对应 `DownloadLinkCandidateHistory.attach(candidate)` 写入会话缓存中的真实历史对象。
    pub fn attach_history(&self, link_id: i64, candidate: DownloadLinkCandidate) -> bool {
        self.candidate_history
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .entry(link_id)
            .or_default()
            .attach(candidate)
    }

    /// 对应 `DownloadLinkCandidateHistory.dettach(candidate, result)` 写入会话缓存中的真实历史对象。
    pub fn detach_history(
        &self,
        link_id: i64,
        candidate: &DownloadLinkCandidate,
        result: DownloadLinkCandidateResult,
    ) -> bool {
        self.candidate_history
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .get_mut(&link_id)
            .is_some_and(|history| history.dettach(candidate, result))
    }

    /// 对应 `removeHistory(DownloadLink)`：null 清空全部并返回 null；否则移除并返回旧值。
    pub fn remove_history(&self, link_id: Option<i64>) -> Option<DownloadLinkCandidateHistory> {
        let mut histories = self
            .candidate_history
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        match link_id {
            None => {
                histories.clear();
                None
            }
            Some(link_id) => histories.remove(&link_id),
        }
    }

    /// 对应 `DownloadSession.getAccountCache(PluginForHost, DownloadLink)`：
    /// 由 `PluginFinder` 重写 host 得到目标插件，再从 `AccountController` 取该插件 host 与
    /// 支持它的多主机账号，按 ORDER 组构造 `AccountCache`。上游缓存对象的是插件/账号引用，
    /// Rust 侧以借用 controller/registry 的零拷贝视图构造并记录 `accountCacheHosts` 键。
    pub fn get_account_cache<'a>(
        &'a self,
        host: &str,
        controller: &'a AccountController,
        registry: &'a super::contract::HostPluginRegistry,
    ) -> AccountCache<'a> {
        let now = crate::engines::jdownloader::contract::current_time_millis();
        let mut finder = PluginFinder::new(registry);
        let plugin_host = finder
            .assign_host(host)
            .unwrap_or_else(|| host.to_ascii_lowercase());
        let plugin = registry.find_exact_host(&plugin_host);
        let mut group = CachedAccountGroup::new(AccountGroupRule::Order);
        let accounts = if plugin.is_some() {
            controller.get_valid_accounts(&plugin_host, now)
        } else {
            controller.get_valid_accounts(host, now)
        };
        for account in accounts {
            group.push(CachedAccount::new(&plugin_host, Some(account), plugin));
        }
        if let Some(plugin) = plugin {
            for account in controller.get_multi_host_accounts(&plugin_host) {
                if account.is_enabled() && account.is_valid() {
                    group.push(CachedAccount::new(
                        &plugin_host,
                        Some(account),
                        Some(plugin),
                    ));
                }
            }
        }
        self.remember_account_cache_host(host);
        AccountCache::new(vec![group])
    }

    /// 对应 `DownloadSession.getPlugin(String host)`：经 `PluginFinder` 重写链查找插件原型。
    pub fn get_plugin<'a>(
        &self,
        host: &str,
        registry: &'a super::contract::HostPluginRegistry,
    ) -> Option<&'a dyn HostPlugin> {
        let mut finder = PluginFinder::new(registry);
        let assigned = finder.assign_host(host);
        assigned
            .and_then(|host| registry.find_exact_host(&host))
            .or_else(|| registry.find_exact_host(host))
    }

    /// 对应 `DownloadSession.getPlugin(DownloadLink)`：优先按链接当前 URL 匹配已注册插件，
    /// 再回退 host 重写链。
    pub fn get_plugin_for_link<'a>(
        &self,
        link: &super::contract::DownloadLink,
        registry: &'a super::contract::HostPluginRegistry,
    ) -> Option<&'a dyn HostPlugin> {
        registry
            .find_by_url(link.get_download_url())
            .or_else(|| self.get_plugin(link.get_host(), registry))
    }

    /// 对应 `removeAccountCache(String host)`：置 refreshCandidates；空 host 清空全部缓存键，
    /// 否则移除小写 host 键。`getAccountCache` 的账号/插件组装待后续批次接入，此处维护缓存键集合。
    pub fn remove_account_cache(&self, host: &str) {
        self.refresh_candidates();
        let mut hosts = self
            .account_cache_hosts
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        if host.is_empty() {
            hosts.clear();
        } else {
            hosts.remove(&host.to_ascii_lowercase());
        }
    }

    /// 测试/诊断用：标记某个 host 已有缓存键（对应 accountCache.put(host, ret)）。
    pub fn remember_account_cache_host(&self, host: &str) {
        self.account_cache_hosts
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .insert(host.to_ascii_lowercase());
    }

    pub fn has_account_cache_host(&self, host: &str) -> bool {
        self.account_cache_hosts
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .contains(&host.to_ascii_lowercase())
    }

    /// 对应 `isStopMark(Object item)`：stopMark 为 STOPMARK 枚举时返回 false；
    /// 节点相等返回 true；stopMark 为 DownloadLink 且 item 是其 FilePackage 时返回 true。
    pub fn is_stop_mark(&self, item: SessionNode) -> bool {
        let stop_mark = *self
            .stop_mark
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        match stop_mark {
            StopMarkEntry::Marker(_) => false,
            StopMarkEntry::Link { id, .. } => match item {
                SessionNode::Link(link_id) => link_id == id,
                SessionNode::Package(package_id) => {
                    if let StopMarkEntry::Link {
                        package_id: Some(stop_package),
                        ..
                    } = stop_mark
                    {
                        package_id == stop_package
                    } else {
                        false
                    }
                }
            },
            StopMarkEntry::Package(package_id) => item == SessionNode::Package(package_id),
        }
    }

    pub fn is_stop_mark_set(&self) -> bool {
        !matches!(
            *self
                .stop_mark
                .lock()
                .unwrap_or_else(|error| error.into_inner()),
            StopMarkEntry::Marker(StopMark::None)
        )
    }

    pub fn get_stop_mark(&self) -> StopMarkEntry {
        *self
            .stop_mark
            .lock()
            .unwrap_or_else(|error| error.into_inner())
    }

    /// 对应 `isStopMarkReached(DownloadLink link, boolean checkRemoved)`：
    /// 链接禁用/跳过/已有最终状态直接 true；有候选历史时，最后结果若为 60 秒内 IP_BLOCKED
    /// 返回 false，否则返回 true；无历史时 checkRemoved 为 true 才判断 link 所属文件包是否已移除。
    pub fn is_stop_mark_reached(&self, link: &StopMarkLinkState, check_removed: bool) -> bool {
        self.is_stop_mark_reached_at(link, check_removed, current_time_millis())
    }

    pub fn is_stop_mark_reached_at(
        &self,
        link: &StopMarkLinkState,
        check_removed: bool,
        now_ms: i64,
    ) -> bool {
        if !link.enabled || link.skipped || link.has_final_state {
            return true;
        }
        if let Some(history) = self.get_history(link.link_id) {
            let results = history.select_results(None);
            if let Some(last) = results.last() {
                if last.get_result() == HistoryResultKind::IpBlocked
                    && now_ms.saturating_sub(last.get_time_stamp()) < 60 * 1000
                {
                    return false;
                }
            }
            return true;
        }
        if check_removed {
            return link.package_removed_or_default;
        }
        false
    }

    /// 对应无参 `isStopMarkReached()`：None false；Hidden true；Link 使用调用方提供的状态快照；
    /// Package 在文件包未被移除时必须所有子链接均到达。
    pub fn is_stop_mark_reached_internal(&self) -> bool {
        match self.get_stop_mark() {
            StopMarkEntry::Marker(StopMark::None) => false,
            StopMarkEntry::Marker(StopMark::Hidden) => true,
            StopMarkEntry::Marker(StopMark::Random) => false,
            StopMarkEntry::Link { .. } | StopMarkEntry::Package(_) => false,
        }
    }

    /// 对应 `isStopMarkReached()` 的完整节点快照版本（上游访问真实 DownloadLink/FilePackage）。
    pub fn is_stop_mark_reached_with(
        &self,
        link_state: Option<&StopMarkLinkState>,
        package_removed_or_default: bool,
        package_children: &[StopMarkLinkState],
        now_ms: i64,
    ) -> bool {
        match self.get_stop_mark() {
            StopMarkEntry::Marker(StopMark::None) => false,
            StopMarkEntry::Marker(StopMark::Hidden) => true,
            StopMarkEntry::Marker(StopMark::Random) => false,
            StopMarkEntry::Link { .. } => match link_state {
                Some(state) => self.is_stop_mark_reached_at(state, true, now_ms),
                None => true,
            },
            StopMarkEntry::Package(_) => {
                if !package_removed_or_default
                    && package_children
                        .iter()
                        .any(|child| !self.is_stop_mark_reached_at(child, false, now_ms))
                {
                    return false;
                }
                true
            }
        }
    }

    /// 对应 `setStopMark(Object stopEntry)`：
    /// null/NONE -> NONE；RANDOM -> 首个活跃控制器的 link，否则 HIDDEN；其余原样保存。
    /// 上游随后向 DownloadWatchDog 事件发送器广播 PROPERTY_CHANGE(STOPSIGN)，本模型通过
    /// 返回值/调用方读取 get_stop_mark 表达。
    pub fn set_stop_mark(&self, stop_entry: StopMarkEntry) {
        let mut entry = stop_entry;
        if matches!(entry, StopMarkEntry::Marker(StopMark::None)) {
            entry = StopMarkEntry::Marker(StopMark::None);
        }
        if matches!(entry, StopMarkEntry::Marker(StopMark::Random)) {
            entry = {
                let controllers = self
                    .controllers
                    .lock()
                    .unwrap_or_else(|error| error.into_inner());
                match controllers.first() {
                    Some(controller) => StopMarkEntry::Link {
                        id: controller.link_id,
                        package_id: controller.package_id,
                    },
                    None => StopMarkEntry::Marker(StopMark::Hidden),
                }
            };
        }
        *self
            .stop_mark
            .lock()
            .unwrap_or_else(|error| error.into_inner()) = entry;
    }

    /// 对应 `toggleStopMark(Object entry)`：
    /// entry 为 RANDOM 且当前已有 stopMark 时等价 null（清除）；null/当前 stopMark 相同/NONE 时
    /// 设为 NONE；否则设为 entry。
    pub fn toggle_stop_mark(&self, entry: StopMarkToggle) {
        let stop_mark = self.get_stop_mark();
        let mut entry = entry;
        if entry == StopMarkToggle::Marker(StopMark::Random)
            && !matches!(stop_mark, StopMarkEntry::Marker(StopMark::None))
        {
            entry = StopMarkToggle::Marker(StopMark::None);
        }
        let should_clear = entry == StopMarkToggle::Marker(StopMark::None)
            || match (entry, stop_mark) {
                (StopMarkToggle::Marker(StopMark::Random), _) => false,
                (
                    StopMarkToggle::Node(SessionNode::Link(id)),
                    StopMarkEntry::Link { id: stop_id, .. },
                ) => id == stop_id,
                (
                    StopMarkToggle::Node(SessionNode::Package(id)),
                    StopMarkEntry::Package(stop_id),
                ) => id == stop_id,
                _ => false,
            };
        if should_clear {
            self.set_stop_mark(StopMarkEntry::none());
        } else {
            let stop_entry = match entry {
                StopMarkToggle::Marker(marker) => StopMarkEntry::Marker(marker),
                StopMarkToggle::Node(SessionNode::Link(id)) => StopMarkEntry::Link {
                    id,
                    package_id: None,
                },
                StopMarkToggle::Node(SessionNode::Package(id)) => StopMarkEntry::Package(id),
            };
            self.set_stop_mark(stop_entry);
        }
    }

    /// `toggleStopMark` 的带 packageId 链接版本：用于 isStopMark(Package) 语义测试。
    pub fn toggle_stop_mark_link(&self, link_id: i64, package_id: Option<i64>) {
        let stop_mark = self.get_stop_mark();
        if let StopMarkEntry::Link { id, .. } = stop_mark {
            if id == link_id {
                self.set_stop_mark(StopMarkEntry::none());
                return;
            }
        }
        self.set_stop_mark(StopMarkEntry::Link {
            id: link_id,
            package_id,
        });
    }

    pub fn get_on_file_exists_action(
        &self,
        file_package: &FilePackageHandle,
    ) -> Option<IfFileExistsAction> {
        self.file_exists_actions
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .get(&file_package.unique_id)
            .copied()
    }

    /// 对应 `setOnFileExistsAction(FilePackage, IfFileExistsAction)`：
    /// filePackage 为 null 清空全部；doAction 为 null 只移除该包；否则写入。
    pub fn set_on_file_exists_action(
        &self,
        file_package: Option<&FilePackageHandle>,
        do_action: Option<IfFileExistsAction>,
    ) {
        let mut actions = self
            .file_exists_actions
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        match (file_package, do_action) {
            (None, _) => actions.clear(),
            (Some(package), None) => {
                actions.remove(&package.unique_id);
            }
            (Some(package), Some(action)) => {
                actions.insert(package.unique_id, action);
            }
        }
    }

    pub fn get_downloads_started(&self) -> i32 {
        *self
            .downloads_started
            .lock()
            .unwrap_or_else(|error| error.into_inner())
    }

    pub fn get_controllers(&self) -> Vec<SessionController> {
        self.controllers
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .clone()
    }

    pub fn get_link_controller(&self, link_id: i64) -> Option<i64> {
        self.link_controllers
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .get(&link_id)
            .copied()
    }

    /// 对应 `controllers.add(SingleDownloadController e)`：
    /// downloadsStarted 先自增；`e.getDownloadLinkCandidate().getLink().setDownloadLinkController(e)`；
    /// 再加入集合。返回新分配的控制器句柄（身份 id 用 UniqueAlltimeID，锁/磁盘令牌同对象）。
    pub fn add_controller(&self, link_id: i64, package_id: Option<i64>) -> SessionController {
        {
            let mut started = self
                .downloads_started
                .lock()
                .unwrap_or_else(|error| error.into_inner());
            *started = started.saturating_add(1);
        }
        let controller = SessionController {
            id: UniqueAlltimeID::next(),
            link_id,
            package_id,
            file_lock_holder: super::file_access::FileLockHolder::new(),
            disk_requestor: DiskSpaceRequestor::new(),
        };
        self.link_controllers
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .insert(link_id, controller.id);
        self.controllers
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .push(controller.clone());
        controller
    }

    /// 对应 `controllers.remove(Object e)`：
    /// 先尝试 `diskSpaceManager.freeAllReservationsBy(e)`（异常吞掉）；
    /// 再 `fileAccessManager.unlockAllHeldby(e)`，成功后把 link 的 downloadLinkController 置 null；
    /// 返回是否移除成功。
    pub fn remove_controller(&self, controller_id: i64) -> bool {
        let removed = {
            let mut controllers = self
                .controllers
                .lock()
                .unwrap_or_else(|error| error.into_inner());
            if let Some(index) = controllers.iter().position(|item| item.id == controller_id) {
                controllers.remove(index)
            } else {
                return false;
            }
        };
        let _ = std::panic::catch_unwind(|| {
            let mut manager = shared_disk_space_manager();
            manager
                .lock()
                .unwrap_or_else(|error| error.into_inner())
                .free_all_reservations_by(Some(&removed.disk_requestor));
        });
        let file_access = shared_file_access_manager();
        file_access
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .unlock_all_held_by(Some(&removed.file_lock_holder));
        self.link_controllers
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .remove(&removed.link_id);
        true
    }

    pub fn get_session_state(&self) -> SessionState {
        *self
            .session_state
            .lock()
            .unwrap_or_else(|error| error.into_inner())
    }

    /// 对应 `compareAndSetSessionState(expect, update)`。
    pub fn compare_and_set_session_state(
        &self,
        expect: SessionState,
        update: SessionState,
    ) -> bool {
        let mut state = self
            .session_state
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        if *state == expect {
            *state = update;
            true
        } else {
            false
        }
    }

    pub fn set_session_state(&self, state: SessionState) {
        *self
            .session_state
            .lock()
            .unwrap_or_else(|error| error.into_inner()) = state;
    }

    /// 对应 `setCandidatesRefreshRequired(boolean b)`：返回旧值（getAndSet）。
    pub fn set_candidates_refresh_required(&self, value: bool) -> bool {
        let mut refresh = self
            .refresh_candidates
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        std::mem::replace(&mut *refresh, value)
    }

    /// 测试/调用方辅助：按控制器身份构造并登记其在共享磁盘管理器中的预留。
    pub fn reserve_disk_for_controller(
        &self,
        controller: &SessionController,
        destination: Option<&Path>,
        size: i64,
    ) -> DiskSpaceReservation {
        DiskSpaceReservation::new(
            destination.map(Path::to_path_buf),
            size,
            Some(controller.disk_requestor.clone()),
        )
    }

    /// 测试/调用方辅助：用控制器持有的 FileLockHolder 锁定路径。
    pub fn lock_file_for_controller(
        &self,
        controller: &SessionController,
        path: &Path,
    ) -> Result<(), super::file_access::FileLockError> {
        DownloadSession::get_file_access_manager()
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .lock(Some(path), Some(&controller.file_lock_holder))
    }
}

impl Default for DownloadSession {
    fn default() -> Self {
        Self::new()
    }
}

impl StopMarkEntry {
    pub fn is_none(self) -> bool {
        matches!(self, Self::Marker(StopMark::None))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engines::jdownloader::candidate_result::DownloadLinkCandidateResult;
    use crate::engines::jdownloader::candidate_selector::DownloadLinkCandidate;
    use crate::engines::jdownloader::disk_space_manager::DiskSpaceReservation;
    use crate::engines::jdownloader::history_entry::HistoryResultKind;

    #[test]
    fn defaults_and_scalar_accessors_match_upstream() {
        let session = DownloadSession::new();
        assert_eq!(session.get_session_state(), SessionState::Normal);
        assert_eq!(session.get_captcha_mode(), CaptchaMode::Normal);
        assert_eq!(session.get_activator_rebuild_request(), 1);
        assert_eq!(session.increment_activator_rebuild_request(), 2);
        assert!(!session.is_candidates_refresh_required());
        assert!(session.is_use_accounts_enabled());
        assert!(session.is_mirror_management_enabled());
        assert_eq!(session.get_max_concurrent_downloads_per_host(), i32::MAX);
        assert!(!session.is_forced_only_mode_enabled());
        assert_eq!(session.get_skip_counter(), 0);
        assert_eq!(session.get_speed_limit_before_pause(), -1);
        assert_eq!(session.is_speed_was_limited_before_pause_enabled(), None);
        assert_eq!(session.get_downloads_started(), 0);
        assert!(!session.is_stop_mark_set());
        assert!(!session.is_stop_mark(SessionNode::Link(1)));
        assert!(session.get_create_time() > 0);

        session.set_max_concurrent_downloads_per_host(0);
        assert_eq!(session.get_max_concurrent_downloads_per_host(), i32::MAX);
        session.set_max_concurrent_downloads_per_host(2);
        assert_eq!(session.get_max_concurrent_downloads_per_host(), 2);
        session.set_max_concurrent_downloads_per_host(-1);
        assert_eq!(session.get_max_concurrent_downloads_per_host(), i32::MAX);

        session.set_captcha_mode(Some(CaptchaMode::SkipAll));
        assert_eq!(session.get_captcha_mode(), CaptchaMode::SkipAll);
        session.set_captcha_mode(None);
        assert_eq!(session.get_captcha_mode(), CaptchaMode::Normal);

        session.set_speed_limit_before_pause(-5);
        assert_eq!(session.get_speed_limit_before_pause(), -1);
        session.set_speed_limit_before_pause(0);
        assert_eq!(session.get_speed_limit_before_pause(), 0);
        session.set_speed_limit_before_pause(12345);
        assert_eq!(session.get_speed_limit_before_pause(), 12345);
        session.set_speed_was_limited_before_pause_enabled(true);
        assert_eq!(
            session.is_speed_was_limited_before_pause_enabled(),
            Some(true)
        );
        session.set_use_accounts_enabled(false);
        assert!(!session.is_use_accounts_enabled());
        session.set_mirror_management_enabled(false);
        assert!(!session.is_mirror_management_enabled());
        session.set_skip_counter(3);
        assert_eq!(session.get_skip_counter(), 3);

        assert!(session
            .compare_and_set_session_state(SessionState::Normal, SessionState::ReconnectRequested));
        assert!(!session
            .compare_and_set_session_state(SessionState::Normal, SessionState::ReconnectRunning));
        assert_eq!(
            session.get_session_state(),
            SessionState::ReconnectRequested
        );
        session.set_session_state(SessionState::ReconnectRunning);
        assert_eq!(session.get_session_state(), SessionState::ReconnectRunning);

        assert!(!session.set_candidates_refresh_required(true));
        assert!(session.is_candidates_refresh_required());
        assert!(session.set_candidates_refresh_required(false));
        assert!(!session.is_candidates_refresh_required());

        session.remember_account_cache_host("Example.COM");
        assert!(session.has_account_cache_host("example.com"));
        session.remove_account_cache("example.com");
        assert!(!session.has_account_cache_host("EXAMPLE.com"));
        assert!(session.is_candidates_refresh_required());
        session.set_candidates_refresh_required(false);
        session.remember_account_cache_host("a.com");
        session.remember_account_cache_host("b.com");
        session.remove_account_cache("");
        assert!(!session.has_account_cache_host("a.com"));
        assert!(!session.has_account_cache_host("b.com"));
        assert!(session.is_candidates_refresh_required());
    }

    #[test]
    fn activation_requests_and_forced_links_refresh_semantics_match_upstream() {
        let session = DownloadSession::new();
        assert!(!session.is_forced_links_waiting());
        assert!(!session.is_activation_requests_waiting());

        // 列表变化会置 refresh；已有 refresh 时后续变化不再重复比较（保持 true）。
        session.set_activation_requests(vec![1, 2]);
        assert!(session.is_candidates_refresh_required());
        assert_eq!(session.get_activation_requests(), vec![1, 2]);
        assert!(session.is_activation_requests_waiting());
        assert!(session.set_candidates_refresh_required(false));
        session.set_activation_requests(vec![1, 2]);
        assert!(!session.is_candidates_refresh_required());
        session.set_activation_requests(vec![2, 1]);
        assert!(session.is_candidates_refresh_required());
        session.set_candidates_refresh_required(false);

        session.set_forced_links(vec![8]);
        assert!(session.is_candidates_refresh_required());
        assert!(session.is_forced_links_waiting());
        assert_eq!(session.get_forced_links(), vec![8]);
        assert!(session.set_candidates_refresh_required(false));
        session.set_forced_only_mode_enabled(true);
        assert!(session.is_activation_requests_waiting());
        session.remove_activation_request(Some(9));
        assert!(!session.is_candidates_refresh_required());
        assert!(session.remove_activation_request(Some(1)));
        assert!(session.is_candidates_refresh_required());
        assert_eq!(session.get_activation_requests(), vec![2]);
        assert_eq!(session.get_forced_links(), vec![8]);
        session.set_candidates_refresh_required(false);

        assert!(session.remove_activation_requests(Some(&[2, 8])));
        assert_eq!(session.get_activation_requests(), Vec::<i64>::new());
        assert_eq!(session.get_forced_links(), Vec::<i64>::new());
        assert!(session.is_candidates_refresh_required());
        assert!(!session.is_activation_requests_waiting());
        assert!(!session.remove_activation_requests(None));
        assert!(!session.remove_activation_request(None));
        assert!(!session.remove_activation_request(Some(42)));

        session.set_forced_links(vec![5]);
        session.set_forced_only_mode_enabled(false);
        assert!(session.is_activation_requests_waiting());
        session.set_forced_only_mode_enabled(true);
        session.set_forced_links(Vec::new());
        session.set_activation_requests(vec![1]);
        assert!(!session.is_activation_requests_waiting());
        session.set_forced_only_mode_enabled(false);
        assert!(session.is_activation_requests_waiting());
    }

    #[test]
    fn stop_mark_toggle_and_reached_rules_match_upstream() {
        let session = DownloadSession::new();
        session.toggle_stop_mark(StopMarkToggle::Node(SessionNode::Link(10)));
        assert_eq!(
            session.get_stop_mark(),
            StopMarkEntry::Link {
                id: 10,
                package_id: None
            }
        );
        assert!(session.is_stop_mark_set());
        assert!(session.is_stop_mark(SessionNode::Link(10)));
        assert!(!session.is_stop_mark(SessionNode::Package(10)));
        session.toggle_stop_mark(StopMarkToggle::Node(SessionNode::Link(10)));
        assert!(!session.is_stop_mark_set());
        assert_eq!(
            session.get_stop_mark(),
            StopMarkEntry::Marker(StopMark::None)
        );

        // RANDOM：无控制器 -> HIDDEN；有控制器 -> 首个控制器链接；已有 stopMark 时 toggle 清除。
        session.set_stop_mark(StopMarkEntry::Marker(StopMark::Random));
        assert_eq!(
            session.get_stop_mark(),
            StopMarkEntry::Marker(StopMark::Hidden)
        );
        assert!(session.is_stop_mark_reached_internal());
        session.set_stop_mark(StopMarkEntry::none());
        let controller = session.add_controller(7, Some(70));
        session.set_stop_mark(StopMarkEntry::Marker(StopMark::Random));
        assert_eq!(
            session.get_stop_mark(),
            StopMarkEntry::Link {
                id: 7,
                package_id: Some(70)
            }
        );
        assert!(session.is_stop_mark(SessionNode::Link(7)));
        assert!(session.is_stop_mark(SessionNode::Package(70)));
        session.toggle_stop_mark(StopMarkToggle::Marker(StopMark::Random));
        assert_eq!(
            session.get_stop_mark(),
            StopMarkEntry::Marker(StopMark::None)
        );

        session.toggle_stop_mark_link(11, Some(110));
        assert!(session.is_stop_mark(SessionNode::Package(110)));
        session.toggle_stop_mark_link(11, Some(110));
        assert!(!session.is_stop_mark_set());
        let _ = controller;

        // isStopMarkReached 链接快照与候选历史规则。
        let state = StopMarkLinkState::enabled(20, Some(200));
        assert!(!session.is_stop_mark_reached_at(&state, false, 1_000));
        assert!(!session.is_stop_mark_reached_at(&state, true, 1_000));
        let mut removed = state.clone();
        removed.package_removed_or_default = true;
        assert!(session.is_stop_mark_reached_at(&removed, true, 1_000));
        assert!(!session.is_stop_mark_reached_at(&removed, false, 1_000));
        let mut disabled = state.clone();
        disabled.enabled = false;
        assert!(session.is_stop_mark_reached_at(&disabled, false, 1_000));
        let mut skipped = state.clone();
        skipped.skipped = true;
        assert!(session.is_stop_mark_reached_at(&skipped, false, 1_000));
        let mut final_state = state.clone();
        final_state.has_final_state = true;
        assert!(session.is_stop_mark_reached_at(&final_state, false, 1_000));

        // 历史：最后结果 IP_BLOCKED 且 < 60s -> 未到达；>= 60s 或其它结果 -> 已到达。
        let candidate = DownloadLinkCandidate::new(Some(20), false);
        let ip_history = {
            let mut h = DownloadLinkCandidateHistory::new();
            assert!(h.attach(candidate.clone()));
            let r =
                DownloadLinkCandidateResult::new(HistoryResultKind::IpBlocked, None, None, false);
            assert!(h.dettach(&candidate, r));
            h
        };
        let ip_timestamp = ip_history
            .select_results(None)
            .last()
            .unwrap()
            .get_time_stamp();
        let ip_session = DownloadSession::new();
        ip_session
            .candidate_history
            .lock()
            .unwrap()
            .insert(20, ip_history);
        assert!(!ip_session.is_stop_mark_reached_at(&state, false, ip_timestamp + 59_999));
        assert!(ip_session.is_stop_mark_reached_at(&state, false, ip_timestamp + 60_000));

        let other_history = {
            let mut h = DownloadLinkCandidateHistory::new();
            assert!(h.attach(candidate.clone()));
            let r = DownloadLinkCandidateResult::new(HistoryResultKind::Retry, None, None, false);
            assert!(h.dettach(&candidate, r));
            h
        };
        let other_session = DownloadSession::new();
        other_session
            .candidate_history
            .lock()
            .unwrap()
            .insert(20, other_history);
        assert!(other_session.is_stop_mark_reached_at(&state, false, ip_timestamp + 500));

        // isStopMarkReached() 节点版本：Package 子链接全部到达才 true；包被移除直接 true。
        let session2 = DownloadSession::new();
        session2.set_stop_mark(StopMarkEntry::Package(300));
        let child = StopMarkLinkState::enabled(30, Some(300));
        assert!(!session2.is_stop_mark_reached_with(Some(&child), false, &[child.clone()], 1_000));
        let mut reached = child.clone();
        reached.skipped = true;
        assert!(session2.is_stop_mark_reached_with(None, false, &[reached.clone()], 1_000));
        assert!(session2.is_stop_mark_reached_with(None, true, &[child], 1_000));
    }

    #[test]
    fn histories_file_actions_and_controllers_release_resources() {
        let session = DownloadSession::new();
        assert!(session.get_history(1).is_none());
        let built = session.build_history(1);
        assert_eq!(built.size(), 0);
        assert!(session.get_history(1).is_some());
        assert_eq!(session.get_histories().len(), 1);
        assert!(session.remove_history(Some(1)).is_some());
        assert!(session.get_history(1).is_none());
        session.build_history(2);
        assert!(session.remove_history(None).is_none());
        assert!(session.get_histories().is_empty());

        let package = FilePackageHandle::new(88);
        assert_eq!(session.get_on_file_exists_action(&package), None);
        session.set_on_file_exists_action(Some(&package), Some(IfFileExistsAction::AutoRename));
        assert_eq!(
            session.get_on_file_exists_action(&package),
            Some(IfFileExistsAction::AutoRename)
        );
        session.set_on_file_exists_action(Some(&package), None);
        assert_eq!(session.get_on_file_exists_action(&package), None);
        session.set_on_file_exists_action(Some(&package), Some(IfFileExistsAction::SkipFile));
        session.set_on_file_exists_action(None, Some(IfFileExistsAction::OverwriteFile));
        assert_eq!(session.get_on_file_exists_action(&package), None);

        let controller = session.add_controller(50, Some(500));
        assert_eq!(session.get_downloads_started(), 1);
        assert_eq!(session.get_link_controller(50), Some(controller.id));
        assert_eq!(session.get_controllers().len(), 1);

        let dir = std::env::temp_dir().join(format!(
            "qw-jd-session-{}-{}",
            std::process::id(),
            UniqueAlltimeID::next()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("part.bin");
        std::fs::write(&path, b"x").unwrap();
        session
            .lock_file_for_controller(&controller, &path)
            .unwrap();
        assert!(DownloadSession::get_file_access_manager()
            .lock()
            .unwrap()
            .holds_locks(Some(&controller.file_lock_holder)));

        let reservation = session.reserve_disk_for_controller(&controller, Some(&dir), 1);
        let disk_manager = DownloadSession::get_disk_space_manager();
        let mut disk = disk_manager.lock().unwrap();
        disk.set_free_space_check_enabled(true);
        disk.set_forced_free_space_on_disk_mib(0);
        let result = disk.check_and_reserve(&reservation, Some(&controller.disk_requestor));
        assert!(matches!(
            result,
            crate::engines::jdownloader::download_link_downloadable::DiskSpaceReservationResult::Ok
        ));
        assert!(disk.holds_reservations(Some(&controller.disk_requestor)));
        drop(disk);

        // 再放一个未持有的磁盘预留，确认 remove 只清该控制器自己的预留。
        let other = session.add_controller(51, None);
        let other_reservation = session.reserve_disk_for_controller(&other, Some(&dir), 1);
        {
            let disk_manager = DownloadSession::get_disk_space_manager();
            let mut disk = disk_manager.lock().unwrap();
            let _ = disk.check_and_reserve(&other_reservation, Some(&other.disk_requestor));
        }

        assert!(session.remove_controller(controller.id));
        assert!(!session.remove_controller(controller.id));
        assert_eq!(session.get_link_controller(50), None);
        assert_eq!(session.get_controllers().len(), 1);
        assert!(!DownloadSession::get_file_access_manager()
            .lock()
            .unwrap()
            .holds_locks(Some(&controller.file_lock_holder)));
        assert!(!DownloadSession::get_disk_space_manager()
            .lock()
            .unwrap()
            .holds_reservations(Some(&controller.disk_requestor)));
        assert!(DownloadSession::get_disk_space_manager()
            .lock()
            .unwrap()
            .holds_reservations(Some(&other.disk_requestor)));
        // 清理其它控制器和临时文件。
        let _ = other_reservation;
        session.remove_controller(other.id);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn previous_session_inheritance_and_active_controller_guard() {
        let previous = DownloadSession::new();
        previous.set_captcha_mode(Some(CaptchaMode::SkipAll));
        previous.set_max_concurrent_downloads_per_host(4);
        previous.set_use_accounts_enabled(false);
        previous.set_mirror_management_enabled(false);
        previous.set_stop_mark(StopMarkEntry::Marker(StopMark::Hidden));
        let previous_create = previous.get_create_time();
        let previous_history = previous.get_proxy_info_history();

        let next = DownloadSession::new_with_previous(&previous).unwrap();
        assert!(next.get_create_time() >= previous_create);
        assert!(Arc::ptr_eq(
            &next.get_proxy_info_history(),
            &previous_history
        ));
        assert_eq!(next.get_captcha_mode(), CaptchaMode::SkipAll);
        assert_eq!(next.get_max_concurrent_downloads_per_host(), 4);
        assert!(!next.is_use_accounts_enabled());
        assert!(!next.is_mirror_management_enabled());
        // HIDDEN 的 isStopMarkReached() 为 true，因此不会继承。
        assert!(!next.is_stop_mark_set());

        // 无节点上下文的 Package 停止标记在内部判断中视为未到达，因此会继承。
        previous.set_stop_mark(StopMarkEntry::Package(9));
        let inherited = DownloadSession::new_with_previous(&previous).unwrap();
        assert_eq!(inherited.get_stop_mark(), StopMarkEntry::Package(9));

        let active = DownloadSession::new();
        let controller = active.add_controller(1, None);
        assert_eq!(
            DownloadSession::new_with_previous(&active).err().as_deref(),
            Some("previousSession contains active controllers!")
        );
        active.remove_controller(controller.id);
        assert!(DownloadSession::new_with_previous(&active).is_ok());
    }

    #[test]
    fn write_cache_is_shared_while_strong_reference_exists() {
        let first = DownloadSession::get_download_write_cache();
        let second = DownloadSession::get_download_write_cache();
        assert!(Arc::ptr_eq(&first, &second));
    }

    #[test]
    fn account_cache_and_plugin_accessor_resolve_builtin_registry() {
        let session = DownloadSession::new();
        let registry = crate::engines::jdownloader::builtin_host_plugin_registry();
        let link = crate::engines::jdownloader::DownloadLink::new(
            "clip.bin",
            "https://example.com/download/clip.bin",
            "example.com",
        );
        let plugin = session.get_plugin_for_link(&link, &registry);
        assert!(
            plugin.is_some(),
            "DirectHTTP fallback should match http links"
        );
        assert!(plugin.unwrap().is_direct_http_plugin());
        assert!(session.get_plugin("example.com", &registry).is_none());

        let controller = AccountController::new();
        let cache = session.get_account_cache("example.com", &controller, &registry);
        assert_eq!(cache.iter().count(), 0);
        assert!(session.has_account_cache_host("example.com"));
        session.remove_account_cache("example.com");
        assert!(!session.has_account_cache_host("example.com"));
    }
}
