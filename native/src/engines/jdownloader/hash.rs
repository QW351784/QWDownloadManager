//! 逐行移植自 JDownloader 2 `src/jd/plugins/download/HashInfo.java` 与 `HashResult.java`：
//! 哈希类型强弱顺序、`parse`/`importFromString`/`exportAsString`、Base64→Hex 规范化与
//! 大小写不敏感匹配，供 DirectHTTP 的 `newDownloadable` / 响应头 HashInfo 校验使用。
//! 上游 Copyright (C) JD-Team support@jdownloader.org（GPL-3.0，按 AGPL-3.0-or-later 兼容移植）。

use base64::Engine as _;
use std::collections::VecDeque;
use std::fmt;
use std::fs::File;
use std::io::{self, Read};
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Condvar, Mutex, OnceLock};

use sha2::Digest as ShaDigest;
use whirlpool::Digest as WhirlpoolDigest;

use super::contract::DownloadLink;

/// 对应 `DownloadLinkDownloadable.isHashCheckEnabled` 读取的逐链接开关。
pub const ALLOW_HASHCHECK: &str = "ALLOW_HASHCHECK";

static CRC_HASHING_ACTIVE: AtomicUsize = AtomicUsize::new(0);

struct CrcHashingGuard;

impl CrcHashingGuard {
    fn enter() -> Self {
        CRC_HASHING_ACTIVE.fetch_add(1, Ordering::SeqCst);
        Self
    }
}

impl Drop for CrcHashingGuard {
    fn drop(&mut self) {
        CRC_HASHING_ACTIVE.fetch_sub(1, Ordering::SeqCst);
    }
}

/// 对应 `DownloadLinkDownloadable.isCrcHashingInProgress()`：文件摘要计算期间返回 true。
pub fn is_crc_hashing_in_progress() -> bool {
    CRC_HASHING_ACTIVE.load(Ordering::SeqCst) > 0
}

/// 对应 `DownloadLinkDownloadable.setHashInfo`：仅接受可信摘要；已有摘要为空、相同或
/// 新摘要更强时才写回。
pub fn set_trustworthy_hash_info(link: &mut DownloadLink, hash_info: Option<HashInfo>) -> bool {
    let Some(hash_info) = hash_info else {
        return false;
    };
    if !hash_info.is_trustworthy() {
        return false;
    }
    let existing = link.get_hash_info();
    if existing.is_none()
        || existing.as_ref() == Some(&hash_info)
        || hash_info.is_stronger_than(existing.as_ref())
    {
        link.set_hash_info(Some(hash_info));
        return true;
    }
    false
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum HashType {
    // 顺序与上游 TYPE 枚举一致：ordinal 越小越强。
    Sha512,
    Whirlpool,
    Sha384,
    Sha256,
    Sha224,
    Sha1,
    Md5,
    Crc32c,
    Crc32,
    None,
}

impl HashType {
    pub const ALL: [HashType; 10] = [
        HashType::Sha512,
        HashType::Whirlpool,
        HashType::Sha384,
        HashType::Sha256,
        HashType::Sha224,
        HashType::Sha1,
        HashType::Md5,
        HashType::Crc32c,
        HashType::Crc32,
        HashType::None,
    ];

    pub fn digest(self) -> &'static str {
        match self {
            HashType::Sha512 => "SHA-512",
            HashType::Whirlpool => "WHIRLPOOL",
            HashType::Sha384 => "SHA-384",
            HashType::Sha256 => "SHA-256",
            HashType::Sha224 => "SHA-224",
            HashType::Sha1 => "SHA1",
            HashType::Md5 => "MD5",
            HashType::Crc32c => "CRC32C",
            HashType::Crc32 => "CRC32",
            HashType::None => "NONE",
        }
    }

    pub fn size(self) -> usize {
        match self {
            HashType::Sha512 => 128,
            HashType::Whirlpool => 128,
            HashType::Sha384 => 96,
            HashType::Sha256 => 64,
            HashType::Sha224 => 56,
            HashType::Sha1 => 40,
            HashType::Md5 => 32,
            HashType::Crc32c => 8,
            HashType::Crc32 => 8,
            HashType::None => 0,
        }
    }

    pub fn is_auto_mode(self) -> bool {
        !matches!(
            self,
            HashType::Whirlpool | HashType::Crc32c | HashType::None
        )
    }

    /// 对应 `TYPE.valueOf(name.replace("-", ""))`；禁止额外空白/大小写漂移。
    pub fn from_java_name(name: &str) -> Option<HashType> {
        let normalized = name.replace('-', "");
        match normalized.as_str() {
            "SHA512" => Some(HashType::Sha512),
            "WHIRLPOOL" => Some(HashType::Whirlpool),
            "SHA384" => Some(HashType::Sha384),
            "SHA256" => Some(HashType::Sha256),
            "SHA224" => Some(HashType::Sha224),
            "SHA1" => Some(HashType::Sha1),
            "MD5" => Some(HashType::Md5),
            "CRC32C" => Some(HashType::Crc32c),
            "CRC32" => Some(HashType::Crc32),
            "NONE" => Some(HashType::None),
            _ => None,
        }
    }
}

impl fmt::Display for HashType {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            HashType::Sha512 => "SHA512",
            HashType::Whirlpool => "WHIRLPOOL",
            HashType::Sha384 => "SHA384",
            HashType::Sha256 => "SHA256",
            HashType::Sha224 => "SHA224",
            HashType::Sha1 => "SHA1",
            HashType::Md5 => "MD5",
            HashType::Crc32c => "CRC32C",
            HashType::Crc32 => "CRC32",
            HashType::None => "NONE",
        })
    }
}

#[derive(Clone, Debug)]
pub struct HashInfo {
    hash: String,
    hash_type: HashType,
    trustworthy: bool,
    forced: bool,
    connection: bool,
}

impl PartialEq for HashInfo {
    fn eq(&self, other: &Self) -> bool {
        self.hash_type == other.hash_type && self.hash == other.hash
    }
}

impl Eq for HashInfo {}

impl std::hash::Hash for HashInfo {
    fn hash<H: std::hash::Hasher>(&self, state: &mut H) {
        // 对应 Java hashCode(): getHash().hashCode()
        self.hash.hash(state);
    }
}

impl HashInfo {
    /// 对应 `new HashInfo(hash, type, trustworthy, forced)`；错误文本与上游一致。
    pub fn new(
        hash: &str,
        hash_type: HashType,
        trustworthy: bool,
        forced: bool,
    ) -> Result<Self, String> {
        if hash_type == HashType::None {
            return Ok(Self {
                hash: String::new(),
                hash_type,
                trustworthy,
                forced,
                connection: false,
            });
        }
        if hash.is_empty() {
            return Err(format!("hash is empty:{hash_type}-{hash}"));
        }
        let hex_hash = if hash.len() >= 2 && hash.chars().all(|ch| ch.is_ascii_hexdigit()) {
            hash.to_string()
        } else if !hash.is_empty()
            && hash
                .chars()
                .all(|ch| ch.is_ascii_alphanumeric() || ch == '+' || ch == '/' || ch == '=')
            && hash.matches('=').count() <= 2
            && hash
                .find('=')
                .is_none_or(|index| hash[index..].chars().all(|ch| ch == '='))
        {
            let raw = base64::engine::general_purpose::STANDARD
                .decode(hash)
                .map_err(|_| format!("unsupported encoding:{hash_type}-{hash}"))?;
            let hex: String = raw.iter().map(|byte| format!("{byte:02x}")).collect();
            if hex.len() != hash_type.size() {
                return Err(format!("invalid hash size:{hash_type}-{hash}"));
            }
            hex
        } else {
            return Err(format!("unsupported encoding:{hash_type}-{hash}"));
        };
        if hex_hash.is_empty() {
            return Err(format!("hash is empty:{hash_type}-{hash}"));
        }
        let lower = hex_hash.to_ascii_lowercase();
        let normalized = if lower.len() < hash_type.size() {
            format!("{}{}", "0".repeat(hash_type.size() - lower.len()), lower)
        } else if lower.len() > hash_type.size() {
            return Err(format!("invalid hash size:{hash_type}-{hash}"));
        } else {
            lower
        };
        Ok(Self {
            hash: normalized,
            hash_type,
            trustworthy,
            forced,
            connection: false,
        })
    }

    /// 对应 `HTTPDownloader.ConnectionHashInfo(hash, type)`：
    /// trustworthy=true、forced=false，且 `isStrongerThan` 对任何普通 HashInfo 恒为 true。
    pub fn new_connection(hash: &str, hash_type: HashType) -> Result<Self, String> {
        let mut info = Self::new(hash, hash_type, true, false)?;
        info.connection = true;
        Ok(info)
    }

    pub fn is_connection_hash(&self) -> bool {
        self.connection
    }

    pub fn with_defaults(hash: &str, hash_type: HashType) -> Result<Self, String> {
        Self::new(hash, hash_type, true, false)
    }

    pub fn new_instance_safe(
        hash: &str,
        hash_type: HashType,
        trustworthy: bool,
        forced: bool,
    ) -> Option<Self> {
        Self::new(hash, hash_type, trustworthy, forced).ok()
    }

    pub fn hash(&self) -> &str {
        &self.hash
    }

    pub fn hash_type(&self) -> HashType {
        self.hash_type
    }

    pub fn is_none(&self) -> bool {
        self.hash_type == HashType::None
    }

    pub fn is_trustworthy(&self) -> bool {
        self.trustworthy
    }

    pub fn is_forced(&self) -> bool {
        self.forced
    }

    /// 对应 `isStrongerThan`：ConnectionHashInfo 对任何非 ConnectionHashInfo 恒为 true；
    /// 其余情况按 TYPE ordinal 更小更强；任何 HashInfo 强于 null。
    pub fn is_stronger_than(&self, other: Option<&HashInfo>) -> bool {
        match other {
            Some(other) => {
                if self.connection && !other.connection {
                    true
                } else {
                    self.hash_type < other.hash_type
                }
            }
            None => true,
        }
    }

    pub fn export_as_string(&self) -> String {
        format!(
            "{}|{}|{}|{}",
            self.hash_type,
            if self.trustworthy { 1 } else { 0 },
            if self.forced { 1 } else { 0 },
            self.hash
        )
    }

    /// 对应 `HashInfo.importFromString`。
    pub fn import_from_string(value: Option<&str>) -> Option<Self> {
        let value = value?;
        let parts: Vec<&str> = value.split('|').collect();
        match parts.len() {
            3 => {
                let hash_type = HashType::from_java_name(parts[0])?;
                let trustworthy = parts[1] == "1";
                Self::new_instance_safe(parts[2], hash_type, trustworthy, false)
            }
            4 => {
                let hash_type = HashType::from_java_name(parts[0])?;
                let trustworthy = parts[1] == "1";
                let forced = parts[2] == "1";
                Self::new_instance_safe(parts[3], hash_type, trustworthy, forced)
            }
            _ => None,
        }
    }

    /// 对应 `HashInfo.parse(hash, requestedType, isTrustWorthy, isForced)`。
    pub fn parse(
        hash: &str,
        requested_type: Option<HashType>,
        is_trustworthy: bool,
        is_forced: bool,
    ) -> Option<Self> {
        let mut hash_text = hash.to_string();
        let mut requested = requested_type;
        if requested.is_none() && (hash.contains(':') || hash.contains(']')) {
            let regex =
                regex::Regex::new(r"^\s*(?:\[\s*(.*?)\s*]|(.*?)\s*:)\s*([a-fA-F0-9]+)").ok()?;
            let captures = regex.captures(&hash_text)?;
            let type_name = captures.get(1).or_else(|| captures.get(2))?.as_str().trim();
            requested = Some(HashType::from_java_name(type_name)?);
            hash_text = captures.get(3)?.as_str().to_string();
        }
        if requested.is_none() {
            let normalized = hash_text.trim().to_ascii_lowercase();
            for hash_type in HashType::ALL {
                if hash_type.is_auto_mode() && hash_type.size() == normalized.len() {
                    return Self::new(&normalized, hash_type, is_trustworthy, is_forced).ok();
                }
            }
            return None;
        }
        let hash_type = requested?;
        if hash_type.size() != hash_text.len() {
            return None;
        }
        Self::new(&hash_text, hash_type, is_trustworthy, is_forced).ok()
    }

    pub fn parse_simple(hash: &str) -> Option<Self> {
        Self::parse(hash, None, true, false)
    }
}

impl fmt::Display for HashInfo {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "HashInfo:TYPE:{}|Hash:{}|Trustworthy:{}|Forced:{}",
            self.hash_type, self.hash, self.trustworthy, self.forced
        )
    }
}

/// 对应 `jd.plugins.download.HashResult`；`FinalLinkState` 以简化的结果枚举表达。
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum HashFinalState {
    Finished(String),
    Failed(String),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HashResult {
    hash_info: HashInfo,
    file_hash: String,
}

impl HashResult {
    pub fn new(hash_info: HashInfo, file_hash: impl Into<String>) -> Self {
        Self {
            hash_info,
            file_hash: file_hash.into(),
        }
    }

    pub fn file_hash(&self) -> &str {
        &self.file_hash
    }

    pub fn hash_info(&self) -> &HashInfo {
        &self.hash_info
    }

    pub fn matches(&self) -> bool {
        self.hash_info.hash.eq_ignore_ascii_case(&self.file_hash)
    }

    pub fn final_link_state(&self) -> HashFinalState {
        let prefix = if self.matches() { "FINISHED" } else { "FAILED" };
        let suffix = match self.hash_info.hash_type {
            HashType::Whirlpool => "_WHIRLPOOL",
            HashType::Sha512 => "_SHA512",
            HashType::Sha384 => "_SHA384",
            HashType::Sha256 => "_SHA256",
            HashType::Sha224 => "_SHA224",
            HashType::Sha1 => "_SHA1",
            HashType::Md5 => "_MD5",
            HashType::Crc32 => "_CRC32",
            HashType::Crc32c | HashType::None => "",
        };
        let label = format!("{prefix}{suffix}");
        if self.matches() {
            HashFinalState::Finished(label)
        } else {
            HashFinalState::Failed(label)
        }
    }
}

impl fmt::Display for HashResult {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "HashInfo: {}|HashResult:{}={}",
            self.hash_info,
            self.file_hash,
            self.matches()
        )
    }
}

/// 逐块读取文件并回调每块数据与累计字节数（上游 `HashProgress.setCurrent`）。
fn stream_file(
    path: &Path,
    mut on_chunk: impl FnMut(&[u8]),
    mut on_progress: impl FnMut(i64),
) -> io::Result<()> {
    let mut file = File::open(path)?;
    let mut buffer = vec![0u8; 512 * 1024];
    let mut current = 0i64;
    loop {
        let read = file.read(&mut buffer)?;
        if read == 0 {
            break;
        }
        on_chunk(&buffer[..read]);
        current += read as i64;
        on_progress(current);
    }
    Ok(())
}

fn bytes_to_hex(bytes: &[u8]) -> String {
    let mut result = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        use fmt::Write as _;
        let _ = write!(&mut result, "{byte:02x}");
    }
    result
}

/// 对应 `DownloadLinkDownloadable.getHashResult` 的文件摘要计算：
/// 512KB 缓冲流式读取，支持 SHA-512/Whirlpool/SHA-384/SHA-256/SHA-224/SHA1/MD5/CRC32C/CRC32；
/// `HashType::None` 返回 `None`。文件读取错误按上游返回 `Err`。
pub fn hash_file_with_progress(
    path: &Path,
    hash_type: HashType,
    progress: &mut dyn FnMut(i64),
) -> io::Result<Option<String>> {
    if hash_type == HashType::None {
        return Ok(None);
    }
    let _crc_hashing_guard = CrcHashingGuard::enter();
    match hash_type {
        HashType::None => Ok(None),
        HashType::Md5 => {
            let mut hasher = md5::Md5::new();
            stream_file(
                path,
                |chunk| hasher.update(chunk),
                |current| progress(current),
            )?;
            Ok(Some(bytes_to_hex(&hasher.finalize())))
        }
        HashType::Sha1 => {
            let mut hasher = sha1::Sha1::new();
            stream_file(
                path,
                |chunk| hasher.update(chunk),
                |current| progress(current),
            )?;
            Ok(Some(bytes_to_hex(&hasher.finalize())))
        }
        HashType::Sha224 => {
            let mut hasher = sha2::Sha224::new();
            stream_file(
                path,
                |chunk| hasher.update(chunk),
                |current| progress(current),
            )?;
            Ok(Some(bytes_to_hex(&hasher.finalize())))
        }
        HashType::Sha256 => {
            let mut hasher = sha2::Sha256::new();
            stream_file(
                path,
                |chunk| hasher.update(chunk),
                |current| progress(current),
            )?;
            Ok(Some(bytes_to_hex(&hasher.finalize())))
        }
        HashType::Sha384 => {
            let mut hasher = sha2::Sha384::new();
            stream_file(
                path,
                |chunk| hasher.update(chunk),
                |current| progress(current),
            )?;
            Ok(Some(bytes_to_hex(&hasher.finalize())))
        }
        HashType::Sha512 => {
            let mut hasher = sha2::Sha512::new();
            stream_file(
                path,
                |chunk| hasher.update(chunk),
                |current| progress(current),
            )?;
            Ok(Some(bytes_to_hex(&hasher.finalize())))
        }
        HashType::Whirlpool => {
            let mut hasher = whirlpool::Whirlpool::new();
            stream_file(
                path,
                |chunk| WhirlpoolDigest::update(&mut hasher, chunk),
                |current| progress(current),
            )?;
            Ok(Some(bytes_to_hex(&WhirlpoolDigest::finalize(hasher))))
        }
        HashType::Crc32 => {
            let mut hasher = crc32fast::Hasher::new();
            stream_file(
                path,
                |chunk| hasher.update(chunk),
                |current| progress(current),
            )?;
            Ok(Some(format!("{:08x}", hasher.finalize())))
        }
        HashType::Crc32c => {
            let mut crc = 0u32;
            stream_file(
                path,
                |chunk| crc = crc32c::crc32c_append(crc, chunk),
                |current| progress(current),
            )?;
            Ok(Some(format!("{crc:08x}")))
        }
    }
}

/// 对应 `DownloadLinkDownloadable.isHashCheckEnabled`：
/// `ALLOW_HASHCHECK` 默认 true 且 hashInfo 存在且类型非 NONE。
pub fn is_hash_check_enabled(link: &DownloadLink) -> bool {
    if !link.get_boolean_property(ALLOW_HASHCHECK, true) {
        return false;
    }
    link.get_hash_info()
        .is_some_and(|hash_info| !hash_info.is_none())
}

/// 对应 `GeneralSettings.isHashCheckEnabled()` 的默认值 true。
pub const DEFAULT_HASH_CHECK_ENABLED: bool = true;
/// 对应 `GeneralSettings.getMaxConcurrentHashChecks()` 的默认值 1。
pub const DEFAULT_MAX_CONCURRENT_HASH_CHECKS: usize = 1;

static HASH_CHECK_ENABLED: AtomicBool = AtomicBool::new(DEFAULT_HASH_CHECK_ENABLED);
static MAX_CONCURRENT_HASH_CHECKS: AtomicUsize =
    AtomicUsize::new(DEFAULT_MAX_CONCURRENT_HASH_CHECKS);

/// 对应 `JsonConfig.create(GeneralSettings.class).isHashCheckEnabled()`。
pub fn is_global_hash_check_enabled() -> bool {
    HASH_CHECK_ENABLED.load(Ordering::Relaxed)
}

pub fn set_global_hash_check_enabled(enabled: bool) {
    HASH_CHECK_ENABLED.store(enabled, Ordering::Relaxed);
}

/// 对应 `GeneralSettings.getMaxConcurrentHashChecks()`：下限 1。
pub fn max_concurrent_hash_checks() -> usize {
    MAX_CONCURRENT_HASH_CHECKS.load(Ordering::Relaxed).max(1)
}

pub fn set_max_concurrent_hash_checks(max_concurrent: usize) {
    MAX_CONCURRENT_HASH_CHECKS.store(max_concurrent.max(1), Ordering::Relaxed);
    if let Some(limiter) = GLOBAL_HASH_CHECK_LIMITER.get() {
        limiter.notify_waiters();
    }
}

/// 对应 `DownloadInterface.HASHCHECK_QEUEU` + `MAX_CONCURRENT_HASH_CHECKS`：
/// 按提交顺序（FIFO）发放哈希检查名额；默认并发 1，超出的调用在条件变量上等待。
pub struct HashCheckLimiter {
    state: Mutex<HashCheckQueueState>,
    ready: Condvar,
}

#[derive(Default)]
struct HashCheckQueueState {
    active: usize,
    next_ticket: u64,
    waiting: VecDeque<u64>,
}

/// 持有期间占用一个并发哈希检查名额；Drop 时释放并唤醒排队者。
pub struct HashCheckPermit<'a> {
    limiter: &'a HashCheckLimiter,
}

impl Drop for HashCheckPermit<'_> {
    fn drop(&mut self) {
        if let Ok(mut state) = self.limiter.state.lock() {
            state.active = state.active.saturating_sub(1);
        }
        self.limiter.ready.notify_all();
    }
}

impl HashCheckLimiter {
    pub fn new() -> Self {
        Self {
            state: Mutex::new(HashCheckQueueState::default()),
            ready: Condvar::new(),
        }
    }

    /// 对应上游入队逻辑：当队列下标超过 `maxConcurrent - 1` 时等待；
    /// 只有队首且当前活跃数低于上限时才能获得名额。
    pub fn acquire(&self, max_concurrent: usize) -> HashCheckPermit<'_> {
        let limit = max_concurrent.max(1);
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        let ticket = state.next_ticket;
        state.next_ticket = state.next_ticket.wrapping_add(1);
        state.waiting.push_back(ticket);
        loop {
            let is_head = state.waiting.front() == Some(&ticket);
            if is_head && state.active < limit {
                state.waiting.pop_front();
                state.active += 1;
                return HashCheckPermit { limiter: self };
            }
            state = self
                .ready
                .wait(state)
                .unwrap_or_else(|poison| poison.into_inner());
        }
    }

    pub fn active_count(&self) -> usize {
        self.state.lock().map(|state| state.active).unwrap_or(0)
    }

    fn notify_waiters(&self) {
        self.ready.notify_all();
    }
}

impl Default for HashCheckLimiter {
    fn default() -> Self {
        Self::new()
    }
}

static GLOBAL_HASH_CHECK_LIMITER: OnceLock<HashCheckLimiter> = OnceLock::new();

fn global_hash_check_limiter() -> &'static HashCheckLimiter {
    GLOBAL_HASH_CHECK_LIMITER.get_or_init(HashCheckLimiter::new)
}

/// 综合逐链接开关与全局 `isHashCheckEnabled()`；`getHashResult` 外层门控。
pub fn hash_check_allowed(link_check_enabled: bool, global_check_enabled: bool) -> bool {
    link_check_enabled && global_check_enabled
}

/// 对应 `DownloadLinkDownloadable.getHashInfo` 的自动探测：
/// 1) link 已有 HashInfo 直接返回；
/// 2) 文件名 `[hex]` 括号摘要（非可信）；
/// 3) 下载目录中 `.sfv/.md5/.sha1/.sha256/.sha512` 侧车文件（小于 512KB，按行匹配
///    文件名且摘要位于行首/空白边界，可信），多候选按强弱与可信度择优。
pub fn resolve_hash_info(link: &DownloadLink, output_dir: Option<&Path>) -> Option<HashInfo> {
    if let Some(hash_info) = link.get_hash_info() {
        return Some(hash_info);
    }
    let name = link.get_final_file_name().unwrap_or(&link.name).to_string();
    let mut candidates: Vec<HashInfo> = Vec::new();
    for hash_type in HashType::ALL {
        if !hash_type.is_auto_mode() {
            continue;
        }
        let pattern = format!(r".*?\[([A-Fa-f0-9]{{{}}})\]", hash_type.size());
        if let Ok(regex) = regex::Regex::new(&pattern) {
            if let Some(captures) = regex.captures(&name) {
                if let Some(hash) = captures.get(1) {
                    if let Ok(info) = HashInfo::new(hash.as_str(), hash_type, false, false) {
                        candidates.push(info);
                    }
                }
            }
        }
    }
    if let Some(dir) = output_dir {
        let mut checksum_files: Vec<std::path::PathBuf> = Vec::new();
        if let Ok(entries) = std::fs::read_dir(dir) {
            for entry in entries.flatten() {
                let path = entry.path();
                let Some(file_name) = path.file_name().and_then(|value| value.to_str()) else {
                    continue;
                };
                let lower = file_name.to_ascii_lowercase();
                let is_checksum = lower.ends_with(".sfv")
                    || lower.ends_with(".md5")
                    || lower.ends_with(".sha1")
                    || lower.ends_with(".sha256")
                    || lower.ends_with(".sha512");
                if !is_checksum || !path.is_file() {
                    continue;
                }
                if !checksum_files.contains(&path) {
                    checksum_files.push(path);
                }
            }
        }
        checksum_files.sort();
        for checksum_file in checksum_files {
            let Ok(metadata) = std::fs::metadata(&checksum_file) else {
                continue;
            };
            if metadata.len() >= 512 * 1024 {
                continue;
            }
            let Ok(content) = std::fs::read_to_string(&checksum_file) else {
                continue;
            };
            if content.is_empty() {
                continue;
            }
            for raw_line in content.lines() {
                let line = raw_line.trim_end_matches('\r');
                if line.starts_with(';') || !line.contains(&name) {
                    continue;
                }
                for hash_type in HashType::ALL {
                    if !hash_type.is_auto_mode() {
                        continue;
                    }
                    let pattern =
                        format!(r"(?:^|\s+)([A-Fa-f0-9]{{{}}})(?:\s+|$)", hash_type.size());
                    if let Ok(regex) = regex::Regex::new(&pattern) {
                        if let Some(captures) = regex.captures(line) {
                            if let Some(hash) = captures.get(1) {
                                if let Ok(info) = HashInfo::with_defaults(hash.as_str(), hash_type)
                                {
                                    candidates.push(info);
                                }
                            }
                        }
                    }
                }
            }
        }
    }
    if candidates.len() == 1 {
        return candidates.pop();
    }
    if candidates.is_empty() {
        return None;
    }
    let mut best: Option<HashInfo> = None;
    for info in candidates {
        match &best {
            None => best = Some(info),
            Some(current) => {
                if info.is_stronger_than(Some(current))
                    && (info.is_trustworthy() || !current.is_trustworthy())
                {
                    best = Some(info);
                } else if info.is_trustworthy() && !current.is_trustworthy() {
                    best = Some(info);
                }
            }
        }
    }
    best
}

/// 对应 `DownloadInterface.getHashResult` + `DownloadLinkDownloadable.getHashResult`：
/// 不启用或非法 HashInfo 返回 `None`；文件读取异常时与上游一致返回空摘要的 `HashResult`。
pub fn get_download_hash_result(
    link: &DownloadLink,
    path: &Path,
    progress: &mut dyn FnMut(i64),
) -> io::Result<Option<HashResult>> {
    if !hash_check_allowed(is_hash_check_enabled(link), is_global_hash_check_enabled()) {
        return Ok(None);
    }
    // 对应 DownloadInterface.getHashResult：进入全局并发哈希检查队列，默认最多 1 个。
    let _permit = global_hash_check_limiter().acquire(max_concurrent_hash_checks());
    let Some(hash_info) = link.get_hash_info() else {
        return Ok(None);
    };
    match hash_file_with_progress(path, hash_info.hash_type(), progress) {
        Ok(Some(file_hash)) => Ok(Some(HashResult::new(hash_info, file_hash))),
        Ok(None) => Ok(None),
        Err(_) => Ok(Some(HashResult::new(hash_info, String::new()))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hash_type_sizes_and_strength_order_match_upstream() {
        assert_eq!(HashType::Sha512.size(), 128);
        assert_eq!(HashType::Md5.size(), 32);
        assert_eq!(HashType::None.size(), 0);
        assert!(HashType::Sha512.is_auto_mode());
        assert!(!HashType::Whirlpool.is_auto_mode());
        assert!(!HashType::Crc32c.is_auto_mode());
        assert!(HashType::Sha256 < HashType::Md5);
        let sha = HashInfo::with_defaults(&"a".repeat(64), HashType::Sha256).unwrap();
        let md5 = HashInfo::with_defaults(&"b".repeat(32), HashType::Md5).unwrap();
        assert!(sha.is_stronger_than(Some(&md5)));
        assert!(!md5.is_stronger_than(Some(&sha)));
        assert!(md5.is_stronger_than(None));
    }

    fn temp_hash_file(tag: &str, contents: &[u8]) -> std::path::PathBuf {
        let path = std::env::temp_dir().join(format!(
            "qw-jd-hash-{tag}-{}-{}.bin",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::write(&path, contents).unwrap();
        path
    }

    #[test]
    fn hash_file_matches_upstream_vectors_for_all_algorithms() {
        let abc = temp_hash_file("abc", b"abc");
        let mut progress_calls = 0u64;
        let mut progress = |current: i64| {
            progress_calls += 1;
            assert!(current > 0);
        };
        let vectors = [
            (
                HashType::Md5,
                "900150983cd24fb0d6963f7d28e17f72",
            ),
            (
                HashType::Sha1,
                "a9993e364706816aba3e25717850c26c9cd0d89d",
            ),
            (
                HashType::Sha224,
                "23097d223405d8228642a477bda255b32aadbce4bda0b3f7e36c9da7",
            ),
            (
                HashType::Sha256,
                "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad",
            ),
            (
                HashType::Sha384,
                "cb00753f45a35e8bb5a03d699ac65007272c32ab0eded1631a8b605a43ff5bed8086072ba1e7cc2358baeca134c825a7",
            ),
            (
                HashType::Sha512,
                "ddaf35a193617abacc417349ae20413112e6fa4e89a97ea20a9eeee64b55d39a2192992a274fc1a836ba3c23a3feebbd454d4423643ce80e2a9ac94fa54ca49f",
            ),
            (
                HashType::Whirlpool,
                "4e2448a4c6f486bb16b6562c73b4020bf3043e3a731bce721ae1b303d97e6d4c7181eebdb6c57e277d0e34957114cbd6c797fc9d95d8b582d225292076d4eef5",
            ),
        ];
        for (hash_type, expected) in vectors {
            let actual = hash_file_with_progress(&abc, hash_type, &mut progress)
                .unwrap()
                .unwrap();
            assert_eq!(actual, expected, "algorithm={hash_type}");
        }
        assert_eq!(
            hash_file_with_progress(&abc, HashType::None, &mut progress).unwrap(),
            None
        );
        let _ = std::fs::remove_file(&abc);

        let digits = temp_hash_file("digits", b"123456789");
        let crc32 = hash_file_with_progress(&digits, HashType::Crc32, &mut progress)
            .unwrap()
            .unwrap();
        let crc32c = hash_file_with_progress(&digits, HashType::Crc32c, &mut progress)
            .unwrap()
            .unwrap();
        assert_eq!(crc32, "cbf43926");
        assert_eq!(crc32c, "e3069283");
        drop(progress);
        assert!(progress_calls >= 8);
        let _ = std::fs::remove_file(&digits);
    }

    #[test]
    fn download_hash_result_respects_allow_hashcheck_and_reports_match() {
        use crate::engines::jdownloader::contract::DownloadLink;
        let path = temp_hash_file("link", b"hello");
        let mut link = DownloadLink::new("file.bin", "https://example.com/file.bin", "example.com");
        link.set_hash_info(Some(
            HashInfo::with_defaults("5d41402abc4b2a76b9719d911017c592", HashType::Md5).unwrap(),
        ));
        let mut progress = |_current: i64| {};
        let result = get_download_hash_result(&link, &path, &mut progress)
            .unwrap()
            .unwrap();
        assert!(result.matches());
        link.set_property(
            ALLOW_HASHCHECK,
            crate::engines::jdownloader::contract::PropertyValue::Bool(false),
        );
        assert!(get_download_hash_result(&link, &path, &mut progress)
            .unwrap()
            .is_none());
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn resolve_hash_info_reads_bracket_name_and_sidecar_files() {
        use crate::engines::jdownloader::contract::DownloadLink;
        let dir = std::env::temp_dir().join(format!(
            "qw-jd-hash-resolve-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let mut named = DownloadLink::new(
            "file [5d41402abc4b2a76b9719d911017c592].bin",
            "https://example.com/file.bin",
            "example.com",
        );
        let from_name = resolve_hash_info(&named, Some(&dir)).unwrap();
        assert_eq!(from_name.hash_type(), HashType::Md5);
        assert!(!from_name.is_trustworthy());

        let mut sidecar =
            DownloadLink::new("file.bin", "https://example.com/file.bin", "example.com");
        std::fs::write(
            dir.join("file.bin.md5"),
            "5d41402abc4b2a76b9719d911017c592  file.bin\n",
        )
        .unwrap();
        let from_md5 = resolve_hash_info(&sidecar, Some(&dir)).unwrap();
        assert_eq!(from_md5.hash_type(), HashType::Md5);
        assert!(from_md5.is_trustworthy());

        std::fs::write(
            dir.join("file.bin.sha256"),
            "; comment\nba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad  file.bin\n",
        )
        .unwrap();
        let strongest = resolve_hash_info(&sidecar, Some(&dir)).unwrap();
        assert_eq!(strongest.hash_type(), HashType::Sha256);
        assert!(strongest.is_trustworthy());
        // 已有 HashInfo 优先，不扫描目录。
        sidecar.set_hash_info(Some(
            HashInfo::with_defaults("00000000000000000000000000000000", HashType::Md5).unwrap(),
        ));
        let explicit = resolve_hash_info(&sidecar, Some(&dir)).unwrap();
        assert_eq!(explicit.hash_type(), HashType::Md5);
        named.set_hash_info(None);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn parse_auto_detects_hex_and_normalizes_case_and_zero_padding() {
        let hash = "ABCDEF0123456789ABCDEF0123456789ABCDEF0123456789ABCDEF0123456789";
        let parsed = HashInfo::parse_simple(hash).unwrap();
        assert_eq!(parsed.hash_type(), HashType::Sha256);
        assert_eq!(parsed.hash(), hash.to_ascii_lowercase());
        assert!(parsed.is_trustworthy());
        assert!(!parsed.is_forced());

        let odd = "1".repeat(63);
        assert!(HashInfo::parse_simple(&odd).is_none());
        let padded = HashInfo::new(&odd, HashType::Sha256, true, false).unwrap();
        assert_eq!(padded.hash(), format!("0{odd}"));
        let oversized = "a".repeat(65);
        assert!(HashInfo::new(&oversized, HashType::Sha256, true, false).is_err());

        let colon = format!("SHA-256:{hash}");
        let parsed = HashInfo::parse(&colon, None, false, true).unwrap();
        assert_eq!(parsed.hash_type(), HashType::Sha256);
        assert_eq!(parsed.hash(), hash.to_ascii_lowercase());
        assert!(!parsed.is_trustworthy());
        assert!(parsed.is_forced());

        let bracket = format!("[MD5] {}", "A".repeat(32));
        let parsed = HashInfo::parse(&bracket, None, true, false).unwrap();
        assert_eq!(parsed.hash_type(), HashType::Md5);
        assert!(HashInfo::parse_simple("1234").is_none());
        assert!(HashInfo::parse_simple("xyz").is_none());
        assert!(HashInfo::parse_simple(&"a".repeat(33)).is_none());
    }

    #[test]
    fn parse_accepts_base64_and_rejects_bad_sizes_or_encodings() {
        let raw = [0xabu8; 32];
        let b64 = base64::engine::general_purpose::STANDARD.encode(raw);
        // 上游 parse 要求 length == type.size，Base64 由构造器解码。
        assert!(HashInfo::parse(&b64, Some(HashType::Sha256), true, false).is_none());
        let parsed = HashInfo::new(&b64, HashType::Sha256, true, false).unwrap();
        assert_eq!(parsed.hash(), "ab".repeat(32));
        // 上游 hex 正则 ^[a-fA-F0-9]{2,}$，短串按左补零处理。
        assert_eq!(
            HashInfo::new("abc", HashType::Md5, true, false)
                .unwrap()
                .hash(),
            format!("{}abc", "0".repeat(29))
        );
        assert!(HashInfo::new("xyz", HashType::Md5, true, false).is_err());
        let err = HashInfo::new("!", HashType::Md5, true, false).unwrap_err();
        assert!(err.contains("unsupported encoding"));
        let err = HashInfo::new("", HashType::Md5, true, false).unwrap_err();
        assert!(err.contains("hash is empty"));
        let none = HashInfo::new("ignored", HashType::None, true, false).unwrap();
        assert!(none.is_none());
        assert_eq!(none.hash(), "");
    }

    #[test]
    fn import_export_roundtrip_and_result_matching() {
        let info = HashInfo::new(&"a".repeat(32), HashType::Md5, false, true).unwrap();
        let exported = info.export_as_string();
        assert_eq!(exported, format!("MD5|0|1|{}", "a".repeat(32)));
        let imported = HashInfo::import_from_string(Some(&exported)).unwrap();
        assert_eq!(imported, info);
        assert!(imported.is_forced());
        assert!(!imported.is_trustworthy());
        let three =
            HashInfo::import_from_string(Some(&format!("SHA1|1|{}", "b".repeat(40)))).unwrap();
        assert_eq!(three.hash_type(), HashType::Sha1);
        assert!(!three.is_forced());
        assert!(HashInfo::import_from_string(Some("BAD|1|abc")).is_none());
        assert!(HashInfo::import_from_string(Some("MD5|1")).is_none());
        assert!(HashInfo::import_from_string(None).is_none());

        let result = HashResult::new(info.clone(), "A".repeat(32));
        assert!(result.matches());
        assert_eq!(
            result.final_link_state(),
            HashFinalState::Finished("FINISHED_MD5".to_string())
        );
        let mismatch = HashResult::new(info, "c".repeat(32));
        assert!(!mismatch.matches());
        assert_eq!(
            mismatch.final_link_state(),
            HashFinalState::Failed("FAILED_MD5".to_string())
        );
        assert!(mismatch.to_string().contains("=false"));
        let crc32c = HashInfo::new(&"a".repeat(8), HashType::Crc32c, true, false).unwrap();
        let crc_result = HashResult::new(crc32c, "a".repeat(8));
        assert_eq!(
            crc_result.final_link_state(),
            HashFinalState::Finished("FINISHED".to_string())
        );
        let none_result =
            HashResult::new(HashInfo::new("", HashType::None, true, false).unwrap(), "");
        assert_eq!(
            none_result.final_link_state(),
            HashFinalState::Finished("FINISHED".to_string())
        );
    }

    #[test]
    fn hash_check_limiter_serializes_when_limit_is_one() {
        let limiter = HashCheckLimiter::new();
        let active = AtomicUsize::new(0);
        let peak = AtomicUsize::new(0);
        std::thread::scope(|scope| {
            for _ in 0..3 {
                scope.spawn(|| {
                    let _permit = limiter.acquire(1);
                    let now = active.fetch_add(1, Ordering::SeqCst) + 1;
                    peak.fetch_max(now, Ordering::SeqCst);
                    std::thread::sleep(std::time::Duration::from_millis(15));
                    active.fetch_sub(1, Ordering::SeqCst);
                });
            }
        });
        assert_eq!(peak.load(Ordering::SeqCst), 1);
        assert_eq!(limiter.active_count(), 0);
    }

    #[test]
    fn hash_check_limiter_allows_multiple_slots_up_to_limit() {
        let limiter = HashCheckLimiter::new();
        let barrier = std::sync::Barrier::new(2);
        std::thread::scope(|scope| {
            for _ in 0..2 {
                scope.spawn(|| {
                    let _permit = limiter.acquire(2);
                    barrier.wait();
                });
            }
        });
        assert_eq!(limiter.active_count(), 0);
    }

    #[test]
    fn hash_check_global_switches_and_allowed_gate() {
        assert_eq!(DEFAULT_HASH_CHECK_ENABLED, true);
        assert_eq!(DEFAULT_MAX_CONCURRENT_HASH_CHECKS, 1);
        assert!(is_global_hash_check_enabled());
        assert_eq!(max_concurrent_hash_checks(), 1);
        set_max_concurrent_hash_checks(0);
        assert_eq!(max_concurrent_hash_checks(), 1);
        set_max_concurrent_hash_checks(4);
        assert_eq!(max_concurrent_hash_checks(), 4);
        set_max_concurrent_hash_checks(1);
        assert!(hash_check_allowed(true, true));
        assert!(!hash_check_allowed(true, false));
        assert!(!hash_check_allowed(false, true));
        assert!(!hash_check_allowed(false, false));
    }

    #[test]
    fn hash_progress_reports_crc_hashing_in_progress() {
        let path = temp_hash_file("crc-flag", b"abc");
        let mut saw_in_progress = false;
        let mut progress = |_current: i64| {
            saw_in_progress = is_crc_hashing_in_progress();
        };
        hash_file_with_progress(&path, HashType::Md5, &mut progress).unwrap();
        assert!(saw_in_progress);
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn trustworthy_hash_info_only_overwrites_with_equal_or_stronger() {
        let mut link = DownloadLink::new(
            "file.bin",
            "https://hash-info.example.com/file.bin",
            "hash-info.example.com",
        );
        let untrusted = HashInfo::new(&"a".repeat(32), HashType::Md5, false, false).unwrap();
        assert!(!set_trustworthy_hash_info(&mut link, Some(untrusted)));
        assert!(link.get_hash_info().is_none());
        let md5 = HashInfo::new(&"b".repeat(32), HashType::Md5, true, false).unwrap();
        assert!(set_trustworthy_hash_info(&mut link, Some(md5.clone())));
        assert_eq!(link.get_hash_info(), Some(md5.clone()));
        let sha256 = HashInfo::new(&"c".repeat(64), HashType::Sha256, true, false).unwrap();
        assert!(set_trustworthy_hash_info(&mut link, Some(sha256.clone())));
        assert_eq!(link.get_hash_info(), Some(sha256.clone()));
        let weaker = HashInfo::new(&"d".repeat(32), HashType::Md5, true, false).unwrap();
        assert!(!set_trustworthy_hash_info(&mut link, Some(weaker)));
        assert_eq!(link.get_hash_info(), Some(sha256.clone()));
        assert!(set_trustworthy_hash_info(&mut link, Some(sha256.clone())));
        assert!(!set_trustworthy_hash_info(&mut link, None));
    }
}
