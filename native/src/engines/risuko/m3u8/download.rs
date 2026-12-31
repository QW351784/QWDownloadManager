//! 移植自 Risuko `crates/risuko-engine/src/engine/m3u8/download.rs`（MIT，Copyright 2018-present Dr_rOot / 2026-present YueMiyuki）。
//! 当前批次先落 `parser` 拉取所需的 `RequestHeaders`/`NetrcStamp`/`select_variant`；
//! 完整 HLS 下载管线（解密、分片并发、合并）后续批次继续 1:1 搬运。

use std::hash::{Hash, Hasher};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, AtomicU64, Ordering};
use std::sync::Arc;

use serde_json::{Map, Value};

use super::parser;
use super::parser::{ParsedPlaylist, Variant};
use crate::engines::risuko::http;
use crate::engines::risuko::limits::RateLimiter;
use crate::engines::risuko::mirror::Mutex;
use crate::engines::risuko::netrc::Netrc;

#[derive(Clone)]
pub(super) struct RequestHeaders {
    base: reqwest::header::HeaderMap,
    primary: String,
    options: Map<String, Value>,
    cache: Arc<Mutex<std::collections::HashMap<String, reqwest::header::HeaderMap>>>,
    netrc_cache: Arc<Mutex<Option<(NetrcStamp, Arc<Netrc>)>>>,
}

impl RequestHeaders {
    pub(super) fn new(options: &Map<String, Value>, primary: &str) -> Self {
        Self {
            base: http::build_headers(options),
            primary: primary.to_string(),
            options: options.clone(),
            cache: Arc::new(Mutex::new(std::collections::HashMap::new())),
            netrc_cache: Arc::new(Mutex::new(None)),
        }
    }

    fn load_netrc_cached(&self, path: &Path) -> Option<Arc<Netrc>> {
        let Some(stamp) = netrc_stamp(path) else {
            *self.netrc_cache.lock() = None;
            return None;
        };
        if let Some((cached_stamp, cached_netrc)) = self.netrc_cache.lock().as_ref() {
            if *cached_stamp == stamp {
                return Some(Arc::clone(cached_netrc));
            }
        }
        let parsed = Netrc::from_path(path).ok().map(Arc::new);
        let mut guard = self.netrc_cache.lock();
        *guard = parsed.as_ref().map(|n| (stamp, Arc::clone(n)));
        parsed
    }

    pub(super) fn for_url(&self, url: &str) -> reqwest::header::HeaderMap {
        let key = header_cache_key(url);
        let cached = self.cache.lock().get(&key).cloned();
        let mut headers = match cached {
            Some(cached) => cached,
            None => {
                let computed =
                    http::static_headers_for_uri(&self.base, url, &self.primary, &self.options);
                let mut cache = self.cache.lock();
                if cache.len() < 64 {
                    cache.insert(key, computed.clone());
                }
                computed
            }
        };
        http::apply_netrc_auth_with(&mut headers, url, &self.options, |path| {
            self.load_netrc_cached(path)
        });
        headers
    }
}

fn header_cache_key(url: &str) -> String {
    if let Ok(parsed) = reqwest::Url::parse(url) {
        let scheme = parsed.scheme();
        let user = parsed.username();
        let pass = parsed.password().unwrap_or_default();
        let host = parsed.host_str().unwrap_or_default();
        let port = parsed.port_or_known_default().unwrap_or(0);
        format!("{scheme}://{user}:{pass}@{host}:{port}")
    } else {
        url.to_string()
    }
}

#[allow(dead_code)]
fn select_variant<'a>(variants: &'a [Variant], options: &Map<String, Value>) -> &'a Variant {
    if let Some(chosen_url) = options.get("m3u8-variant-url").and_then(|v| v.as_str()) {
        if let Some(v) = variants.iter().find(|v| v.url == chosen_url) {
            return v;
        }
    }

    variants
        .iter()
        .max_by_key(|v| v.bandwidth)
        .unwrap_or(&variants[0])
}

#[derive(Clone, PartialEq, Eq)]
struct NetrcStamp {
    path: PathBuf,
    len: u64,
    modified: Option<std::time::SystemTime>,
    #[cfg(unix)]
    ino: u64,
    #[cfg(unix)]
    ctime_nsec: i64,
}

fn netrc_stamp(path: &Path) -> Option<NetrcStamp> {
    let meta = std::fs::metadata(path).ok()?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        Some(NetrcStamp {
            path: path.to_path_buf(),
            len: meta.len(),
            modified: meta.modified().ok(),
            ino: meta.ino(),
            ctime_nsec: meta.ctime_nsec(),
        })
    }
    #[cfg(not(unix))]
    {
        Some(NetrcStamp {
            path: path.to_path_buf(),
            len: meta.len(),
            modified: meta.modified().ok(),
        })
    }
}

// ---- 临时目录/租约/迁移辅助（同步部分 1:1 移植） ----
#[derive(Clone, PartialEq, Eq)]
pub(crate) struct StagingLeaseKey {
    dir: PathBuf,
    name: String,
    name_lower: String,
    case_sensitive: bool,
}

impl StagingLeaseKey {
    fn new(dir_path: &Path, dir_name: &str) -> Self {
        let dir = std::fs::canonicalize(dir_path).unwrap_or_else(|_| dir_path.to_path_buf());
        let case_sensitive = dir_case_insensitivity(&dir) == Some(false);
        Self {
            dir,
            name: dir_name.to_string(),
            name_lower: dir_name.to_lowercase(),
            case_sensitive,
        }
    }

    fn conflicts_with(&self, other: &Self) -> bool {
        if self.dir != other.dir {
            return false;
        }
        if self.case_sensitive && other.case_sensitive {
            self.name == other.name
        } else {
            self.name_lower == other.name_lower
        }
    }
}

struct ActiveStagingLease {
    id: u64,
    key: StagingLeaseKey,
}

#[derive(Default)]
pub(crate) struct M3u8StagingLeases {
    next_id: AtomicU64,
    active: crate::engines::risuko::mirror::Mutex<Vec<ActiveStagingLease>>,
}

pub(crate) struct M3u8StagingLeaseGuard {
    leases: Arc<M3u8StagingLeases>,
    entries: Vec<(u64, StagingLeaseKey)>,
}

impl M3u8StagingLeaseGuard {
    fn release_key(&mut self, key: &StagingLeaseKey) {
        if let Some(pos) = self.entries.iter().position(|(_, k)| k == key) {
            let (id, _) = self.entries.remove(pos);
            self.leases.active.lock().retain(|entry| entry.id != id);
        }
    }
}

impl Drop for M3u8StagingLeaseGuard {
    fn drop(&mut self) {
        let mut active = self.leases.active.lock();
        for (id, _) in &self.entries {
            active.retain(|entry| entry.id != *id);
        }
    }
}

impl M3u8StagingLeases {
    pub(crate) fn try_acquire_single(
        self: &Arc<Self>,
        key: StagingLeaseKey,
    ) -> Option<M3u8StagingLeaseGuard> {
        let mut active = self.active.lock();
        if active.iter().any(|entry| entry.key.conflicts_with(&key)) {
            return None;
        }
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        active.push(ActiveStagingLease {
            id,
            key: key.clone(),
        });
        Some(M3u8StagingLeaseGuard {
            leases: Arc::clone(self),
            entries: vec![(id, key)],
        })
    }

    pub(crate) fn try_acquire_pair(
        self: &Arc<Self>,
        first: StagingLeaseKey,
        second: StagingLeaseKey,
    ) -> Option<M3u8StagingLeaseGuard> {
        let mut active = self.active.lock();
        if active
            .iter()
            .any(|entry| entry.key.conflicts_with(&first) || entry.key.conflicts_with(&second))
        {
            return None;
        }
        let first_id = self.next_id.fetch_add(1, Ordering::Relaxed);
        active.push(ActiveStagingLease {
            id: first_id,
            key: first.clone(),
        });
        if second != first {
            let second_id = self.next_id.fetch_add(1, Ordering::Relaxed);
            active.push(ActiveStagingLease {
                id: second_id,
                key: second.clone(),
            });
            Some(M3u8StagingLeaseGuard {
                leases: Arc::clone(self),
                entries: vec![(first_id, first), (second_id, second)],
            })
        } else {
            Some(M3u8StagingLeaseGuard {
                leases: Arc::clone(self),
                entries: vec![(first_id, first)],
            })
        }
    }
}

fn infer_filename_from_uri(uri: &str) -> String {
    let path = uri.split('?').next().unwrap_or(uri);
    let path = path.split('#').next().unwrap_or(path);
    let name = path.rsplit('/').next().unwrap_or("download");

    if let Some(stem) = name
        .strip_suffix(".m3u8")
        .or_else(|| name.strip_suffix(".m3u"))
    {
        format!("{stem}.ts")
    } else if name.is_empty() {
        "download.ts".to_string()
    } else {
        format!("{name}.ts")
    }
}

fn playlist_hash(playlist_url: &str, segments: &[parser::Segment], media_sequence: u64) -> u64 {
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    playlist_url.hash(&mut hasher);
    media_sequence.hash(&mut hasher);
    for seg in segments {
        seg.url.hash(&mut hasher);
        if let Some(br) = &seg.byte_range {
            br.offset.hash(&mut hasher);
            br.length.hash(&mut hasher);
        }
    }
    hasher.finish()
}

const MAX_DIR_NAME_BYTES: usize = 255;

fn gid_component(gid: &str) -> String {
    gid.chars()
        .filter(|c| c.is_ascii_alphanumeric())
        .collect::<String>()
}

fn temp_dir_file_component(filename: &str, gid: &str) -> String {
    let safe = crate::engines::risuko::filename::safe_filename(filename, "download");
    let fixed = ".m3u8_".len() + 1 + gid_component(gid).len() + 1 + 16;
    crate::engines::risuko::filename::truncate_filename(
        &safe,
        MAX_DIR_NAME_BYTES.saturating_sub(fixed),
    )
}

fn temp_dir_name_for(
    gid: &str,
    filename: &str,
    playlist_url: &str,
    segments: &[parser::Segment],
    media_sequence: u64,
) -> String {
    format!(
        ".m3u8_{}_{}_{:016x}",
        temp_dir_file_component(filename, gid),
        gid_component(gid),
        playlist_hash(playlist_url, segments, media_sequence)
    )
}

fn legacy_temp_dir_name_for(
    filename: &str,
    playlist_url: &str,
    segments: &[parser::Segment],
    media_sequence: u64,
) -> String {
    format!(
        ".m3u8_{}_{:016x}",
        crate::engines::risuko::filename::safe_filename(filename, "download"),
        playlist_hash(playlist_url, segments, media_sequence)
    )
}

fn is_real_dir(path: &Path) -> bool {
    std::fs::symlink_metadata(path)
        .is_ok_and(|meta| !meta.file_type().is_symlink() && meta.is_dir())
}

fn path_is_absent(path: &Path) -> bool {
    matches!(
        std::fs::symlink_metadata(path),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound
    )
}

const MIGRATED_FROM_MARKER: &str = ".risuko-migrated-from";

fn migration_marker_value(old_gid: &str, new_gid: &str) -> String {
    format!("{old_gid}->{new_gid}")
}

fn read_regular_marker(marker: &Path) -> Option<String> {
    use std::io::Read;
    let meta = std::fs::symlink_metadata(marker).ok()?;
    if meta.file_type().is_symlink() || !meta.is_file() {
        return None;
    }
    let mut opts = std::fs::OpenOptions::new();
    opts.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.custom_flags(libc::O_NOFOLLOW);
    }
    let mut file = opts.open(marker).ok()?;
    if !file.metadata().ok()?.is_file() {
        return None;
    }
    let mut content = String::new();
    file.read_to_string(&mut content).ok()?;
    Some(content)
}

fn has_migration_marker(dir: &Path, expected: &str) -> bool {
    let marker = dir.join(MIGRATED_FROM_MARKER);
    read_regular_marker(&marker).as_deref() == Some(expected)
}

fn create_new_marker(marker: &Path, expected: &str) -> std::io::Result<()> {
    use std::io::Write;
    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(marker)?;
    if let Err(e) = file.write_all(expected.as_bytes()) {
        drop(file);
        let _ = std::fs::remove_file(marker);
        return Err(e);
    }
    Ok(())
}

fn write_migration_marker(dir: &Path, expected: &str) -> std::io::Result<bool> {
    if !is_real_dir(dir) {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "migration directory is not a real directory",
        ));
    }
    let marker = dir.join(MIGRATED_FROM_MARKER);
    match create_new_marker(&marker, expected) {
        Ok(()) => Ok(true),
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
            let meta = std::fs::symlink_metadata(&marker)?;
            if meta.file_type().is_symlink() || !meta.is_file() {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::InvalidInput,
                    "migration marker path is not a regular file",
                ));
            }
            if read_regular_marker(&marker).as_deref() == Some(expected) {
                return Ok(false);
            }
            std::fs::remove_file(&marker)?;
            create_new_marker(&marker, expected)?;
            Ok(true)
        }
        Err(e) => Err(e),
    }
}

fn remove_migration_marker_if_regular(dir: &Path) {
    let marker = dir.join(MIGRATED_FROM_MARKER);
    if let Ok(meta) = std::fs::symlink_metadata(&marker) {
        if !meta.file_type().is_symlink() && meta.is_file() {
            let _ = std::fs::remove_file(&marker);
        }
    }
}

fn is_valid_migration_dir_name(name: &str) -> bool {
    let mut comps = Path::new(name).components();
    let Some(std::path::Component::Normal(seg)) = comps.next() else {
        return false;
    };
    if comps.next().is_some() || seg.to_str() != Some(name) {
        return false;
    }
    name.starts_with(".m3u8_")
        && name
            .rsplit_once('_')
            .is_some_and(|(_, hash)| is_hash16(hash))
}

pub(crate) fn has_migration_marker_for(
    dir: &str,
    name: &str,
    old_gid: &str,
    new_gid: &str,
) -> bool {
    if !is_valid_migration_dir_name(name) {
        return false;
    }
    let target = Path::new(dir).join(name);
    is_real_dir(&target) && has_migration_marker(&target, &migration_marker_value(old_gid, new_gid))
}

pub(crate) fn clear_migration_markers(dir: &str, dirs: &[String]) {
    let root = Path::new(dir);
    for name in dirs {
        if !is_valid_migration_dir_name(name) {
            continue;
        }
        let target = root.join(name);
        if is_real_dir(&target) {
            remove_migration_marker_if_regular(&target);
        }
    }
}

fn flip_first_ascii_alpha(name: &str) -> Option<String> {
    let mut out = String::with_capacity(name.len());
    let mut flipped = false;
    for ch in name.chars() {
        if !flipped && ch.is_ascii_alphabetic() {
            out.push(if ch.is_ascii_lowercase() {
                ch.to_ascii_uppercase()
            } else {
                ch.to_ascii_lowercase()
            });
            flipped = true;
        } else {
            out.push(ch);
        }
    }
    flipped.then_some(out)
}

fn same_fs_entry(a: &Path, b: &Path) -> Option<bool> {
    let a_meta = std::fs::symlink_metadata(a).ok()?;
    let b_meta = match std::fs::symlink_metadata(b) {
        Ok(m) => m,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Some(false),
        Err(_) => return None,
    };
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        Some(a_meta.dev() == b_meta.dev() && a_meta.ino() == b_meta.ino())
    }
    #[cfg(not(unix))]
    {
        let _ = (a_meta, b_meta);
        match (std::fs::canonicalize(a), std::fs::canonicalize(b)) {
            (Ok(ca), Ok(cb)) => Some(ca == cb),
            _ => None,
        }
    }
}

pub(crate) fn dir_case_insensitivity(dir: &Path) -> Option<bool> {
    #[cfg(any(target_os = "macos", target_os = "ios"))]
    {
        use std::ffi::CString;
        use std::os::unix::ffi::OsStrExt;
        if let Ok(c_dir) = CString::new(dir.as_os_str().as_bytes()) {
            // SAFETY: c_dir is a valid NUL-terminated path for the duration of pathconf
            let res = unsafe { libc::pathconf(c_dir.as_ptr(), libc::_PC_CASE_SENSITIVE) };
            if res == 0 {
                return Some(true);
            }
            if res > 0 {
                return Some(false);
            }
        }
    }

    #[cfg(any(target_os = "linux", target_os = "android"))]
    {
        use std::os::unix::io::AsRawFd;
        const FS_CASEFOLD_FL: libc::c_int = 0x4000_0000;
        if let Ok(file) = std::fs::File::open(dir) {
            let mut flags: libc::c_int = 0;
            // SAFETY: file descriptor is open and flags points to writable c_int storage
            let ioctl_rc =
                unsafe { libc::ioctl(file.as_raw_fd(), libc::FS_IOC_GETFLAGS, &mut flags) };
            if ioctl_rc == 0 && (flags & FS_CASEFOLD_FL) != 0 {
                return Some(true);
            }
            // SAFETY: libc::statfs is a plain C struct valid when zero-initialized
            let mut st: libc::statfs = unsafe { std::mem::zeroed() };
            // SAFETY: file descriptor is open and st points to writable statfs storage
            if unsafe { libc::fstatfs(file.as_raw_fd(), &mut st) } == 0 {
                #[allow(clippy::unnecessary_cast)]
                let fs_type = (st.f_type as u64) & 0xFFFF_FFFF;
                match fs_type {
                    0x0000_4D44 | 0x2011_BAB0 | 0xFF53_4D42 | 0xFE53_4D42 | 0x0000_517B
                    | 0x5346_544E | 0x7366_746E => return Some(true),
                    0x0000_EF53 | 0xF2F5_2010 | 0x0102_1994 if ioctl_rc == 0 => {
                        return Some(false);
                    }
                    0x5846_5342 | 0x9123_683E => return Some(false),
                    _ => {}
                }
            }
        }
    }

    if let Ok(entries) = std::fs::read_dir(dir) {
        for entry in entries.flatten().take(64) {
            let name = entry.file_name();
            let Some(name) = name.to_str() else { continue };
            let Some(flipped) = flip_first_ascii_alpha(name) else {
                continue;
            };
            if let Some(same) = same_fs_entry(&entry.path(), &dir.join(flipped)) {
                return Some(same);
            }
        }
    }

    None
}

fn strip_prefix_case<'a>(name: &'a str, prefix: &str, case_insensitive: bool) -> Option<&'a str> {
    if !case_insensitive {
        return name.strip_prefix(prefix);
    }
    let mut name_chars = name.char_indices();
    for p_ch in prefix.chars() {
        let (_, n_ch) = name_chars.next()?;
        if !n_ch.to_lowercase().eq(p_ch.to_lowercase()) {
            return None;
        }
    }
    let rest_start = name_chars.next().map_or(name.len(), |(idx, _)| idx);
    Some(&name[rest_start..])
}

fn canonical_lease_key(dir_path: &Path, dir_name: &str) -> StagingLeaseKey {
    StagingLeaseKey::new(dir_path, dir_name)
}

fn dir_is_empty(path: &Path) -> bool {
    std::fs::read_dir(path).is_ok_and(|mut entries| entries.next().is_none())
}
fn is_hash16(s: &str) -> bool {
    s.len() == 16 && s.bytes().all(|b| b.is_ascii_hexdigit())
}

fn resolved_filename(uri: &str, out: &str) -> String {
    if out.is_empty() {
        infer_filename_from_uri(uri)
    } else {
        out.to_string()
    }
}

fn temp_dir_prefix_for_filename(gid: &str, filename: &str) -> String {
    format!(
        ".m3u8_{}_{}_",
        temp_dir_file_component(filename, gid),
        gid_component(gid)
    )
}

pub(crate) fn temp_dir_prefix(gid: &str, uri: &str, out: &str) -> String {
    let filename = resolved_filename(uri, out);
    temp_dir_prefix_for_filename(gid, &filename)
}

pub(crate) fn legacy_temp_dir_prefix(uri: &str, out: &str) -> String {
    let filename = resolved_filename(uri, out);
    format!(
        ".m3u8_{}_",
        crate::engines::risuko::filename::safe_filename(&filename, "download")
    )
}

#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct TempDirMigrationOutcome {
    pub migrated: usize,
    pub failed: usize,
    pub read_failed: bool,
    pub migrated_dirs: Vec<String>,
    pub blocked_dirs: Vec<String>,
}

impl TempDirMigrationOutcome {
    pub fn is_complete(&self) -> bool {
        !self.read_failed && self.failed == 0
    }
}

pub fn migrate_temp_dirs(
    old_gid: &str,
    new_gid: &str,
    dir: &str,
    uri: &str,
    out: &str,
) -> TempDirMigrationOutcome {
    let mut outcome = TempDirMigrationOutcome::default();
    let filename = resolved_filename(uri, out);
    let old_prefix = temp_dir_prefix_for_filename(old_gid, &filename);
    let new_prefix = temp_dir_prefix_for_filename(new_gid, &filename);
    let case_insensitive = dir_case_insensitivity(Path::new(dir)) == Some(true);
    if old_prefix == new_prefix
        || (case_insensitive && old_prefix.to_lowercase() == new_prefix.to_lowercase())
    {
        return outcome;
    }
    let entries = match std::fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return outcome,
        Err(e) => {
            eprintln!("[m3u8] Failed to read temp dir container {dir}: {e}");
            outcome.read_failed = true;
            return outcome;
        }
    };
    let expected_marker = migration_marker_value(old_gid, new_gid);
    let mut old_entries: Vec<(PathBuf, String)> = Vec::new();
    for entry in entries {
        let entry = match entry {
            Ok(entry) => entry,
            Err(e) => {
                eprintln!("[m3u8] Failed to read directory entry in {dir}: {e}");
                outcome.read_failed = true;
                continue;
            }
        };
        let name = entry.file_name();
        let Some(name) = name.to_str() else { continue };
        if let Some(hash) = strip_prefix_case(name, &old_prefix, case_insensitive) {
            if !is_hash16(hash) {
                continue;
            }
            match entry.file_type() {
                Ok(t) if t.is_dir() => old_entries.push((entry.path(), hash.to_string())),
                Ok(_) => {}
                Err(e) => {
                    eprintln!(
                        "[m3u8] Failed to inspect temp dir {}: {e}",
                        entry.path().display()
                    );
                    outcome.failed += 1;
                }
            }
            continue;
        }
        if let Some(hash) = strip_prefix_case(name, &new_prefix, case_insensitive) {
            if !is_hash16(hash) {
                continue;
            }
            if entry.file_type().is_ok_and(|t| t.is_dir())
                && has_migration_marker(&entry.path(), &expected_marker)
            {
                outcome.migrated_dirs.push(name.to_string());
            }
        }
    }
    for (old_path, hash) in old_entries {
        let target_name = format!("{new_prefix}{hash}");
        let target = Path::new(dir).join(&target_name);
        match std::fs::symlink_metadata(&target) {
            Ok(_) => {
                eprintln!(
                    "[m3u8] Cannot migrate temp dir {} -> {}: target already exists",
                    old_path.display(),
                    target.display()
                );
                outcome.failed += 1;
                outcome.blocked_dirs.push(target_name);
                continue;
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => {
                eprintln!(
                    "[m3u8] Failed to check migration target {}: {e}",
                    target.display()
                );
                outcome.failed += 1;
                continue;
            }
        }
        let marker_created = match write_migration_marker(&old_path, &expected_marker) {
            Ok(created) => created,
            Err(e) => {
                eprintln!(
                    "[m3u8] Failed to write migration marker in {}: {e}",
                    old_path.display()
                );
                outcome.failed += 1;
                continue;
            }
        };
        match std::fs::rename(&old_path, &target) {
            Ok(()) => {
                outcome.migrated += 1;
                outcome.migrated_dirs.push(target_name);
            }
            Err(e) => {
                if marker_created {
                    remove_migration_marker_if_regular(&old_path);
                }
                eprintln!(
                    "[m3u8] Failed to migrate temp dir {} -> {}: {e}",
                    old_path.display(),
                    target.display()
                );
                outcome.failed += 1;
            }
        }
    }
    outcome.migrated_dirs.sort();
    outcome.migrated_dirs.dedup();
    outcome.blocked_dirs.sort();
    outcome.blocked_dirs.dedup();
    outcome
}

pub(crate) fn remove_temp_dirs_for(
    dir: &str,
    uri: &str,
    out: &str,
    gid_prefixes: &[String],
    exact_owner: Option<(&str, &[String])>,
    include_legacy: bool,
) {
    let filename = resolved_filename(uri, out);
    let case_insensitive = dir_case_insensitivity(Path::new(dir)) == Some(true);
    let legacy_prefix = include_legacy.then(|| {
        format!(
            ".m3u8_{}_",
            crate::engines::risuko::filename::safe_filename(&filename, "download")
        )
    });
    let prefixes: Vec<String> = gid_prefixes
        .iter()
        .map(|gid| temp_dir_prefix_for_filename(gid, &filename))
        .collect();
    let exact = exact_owner.map(|(gid, dirs)| {
        (
            temp_dir_prefix_for_filename(gid, &filename),
            dirs.iter()
                .map(|d| {
                    if case_insensitive {
                        d.to_lowercase()
                    } else {
                        d.clone()
                    }
                })
                .collect::<std::collections::HashSet<String>>(),
        )
    });
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(name) = name.to_str() else { continue };
        let by_prefix = prefixes
            .iter()
            .any(|prefix| strip_prefix_case(name, prefix, case_insensitive).is_some_and(is_hash16));
        let by_exact = exact.as_ref().is_some_and(|(prefix, dirs)| {
            let key_matches = if case_insensitive {
                dirs.contains(&name.to_lowercase())
            } else {
                dirs.contains(name)
            };
            key_matches && strip_prefix_case(name, prefix, case_insensitive).is_some_and(is_hash16)
        });
        let by_legacy = legacy_prefix.as_deref().is_some_and(|prefix| {
            strip_prefix_case(name, prefix, case_insensitive).is_some_and(is_hash16)
        });
        if !(by_prefix || by_exact || by_legacy) {
            continue;
        }
        if entry.file_type().map(|t| t.is_dir()).unwrap_or(false) {
            if let Err(e) = std::fs::remove_dir_all(entry.path()) {
                eprintln!("[m3u8] Failed to remove {}: {e}", entry.path().display());
            }
        }
    }
}

#[cfg(test)]
pub fn remove_temp_dirs(gid: &str, dir: &str, uri: &str, out: &str) {
    remove_temp_dirs_for(dir, uri, out, &[gid.to_string()], None, true);
}

#[derive(Clone, Default)]
pub(crate) struct M3u8StagingResume {
    pub source_gid: Option<String>,
    pub blocked_dirs: Vec<String>,
    pub can_adopt_source: bool,
    pub leases: Option<Arc<M3u8StagingLeases>>,
    pub resolved_dir:
        Option<Arc<crate::engines::risuko::mirror::Mutex<Option<ResolvedM3u8TempDir>>>>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ResolvedM3u8TempDir {
    pub dir_name: String,
    pub adopted_from_source: bool,
    pub used_own_gid: bool,
}

fn adopt_temp_dir(dir: &Path, old_name: &str, new_name: &str) -> bool {
    let old = dir.join(old_name);
    let new = dir.join(new_name);
    if !is_real_dir(&old) || !path_is_absent(&new) {
        return false;
    }
    match std::fs::rename(&old, &new) {
        Ok(()) => {
            eprintln!("[m3u8] Adopted temp dir {old_name} as {new_name}");
            true
        }
        Err(e) => {
            eprintln!("[m3u8] Failed to adopt temp dir {old_name}: {e}");
            false
        }
    }
}

fn adopt_legacy_temp_dir(dir: &Path, legacy_name: &str, new_name: &str) {
    let _ = adopt_temp_dir(dir, legacy_name, new_name);
}

pub(crate) fn resolve_m3u8_temp_dir(
    dir_path: &Path,
    gid: &str,
    filename: &str,
    media_playlist_url: &str,
    segments: &[parser::Segment],
    media_sequence: u64,
    resume: Option<&M3u8StagingResume>,
) -> Result<(PathBuf, ResolvedM3u8TempDir, Option<M3u8StagingLeaseGuard>), String> {
    let new_name = temp_dir_name_for(gid, filename, media_playlist_url, segments, media_sequence);
    let legacy_name =
        legacy_temp_dir_name_for(filename, media_playlist_url, segments, media_sequence);
    let source_gid = resume.and_then(|r| r.source_gid.as_deref());
    let source_name = source_gid
        .map(|old| temp_dir_name_for(old, filename, media_playlist_url, segments, media_sequence))
        .filter(|src| src != &new_name);
    let case_insensitive = dir_case_insensitivity(dir_path) != Some(false);
    let new_name_lower = case_insensitive.then(|| new_name.to_lowercase());
    let new_path = dir_path.join(&new_name);
    let new_owned_by_marker = source_gid.is_some_and(|old| {
        is_real_dir(&new_path) && has_migration_marker(&new_path, &migration_marker_value(old, gid))
    });
    let new_is_blocked = !new_owned_by_marker
        && resume.is_some_and(|r| {
            r.blocked_dirs.iter().any(|blocked| {
                blocked == &new_name
                    || new_name_lower
                        .as_deref()
                        .is_some_and(|lower| blocked.to_lowercase() == lower)
            })
        });
    let can_adopt = resume.is_none_or(|r| r.can_adopt_source);
    let leases = resume.and_then(|r| r.leases.as_ref());

    let new_key = canonical_lease_key(dir_path, &new_name);

    if new_is_blocked && !path_is_absent(&new_path) {
        if !can_adopt {
            return Err(format!(
                "M3U8 staging directory conflict for {gid}: target {new_name} is occupied and source staging directory is owned by another task"
            ));
        }
        let Some(src_name) = source_name else {
            return Err(format!(
                "M3U8 staging directory conflict for {gid}: target {new_name} is occupied"
            ));
        };
        let src_path = dir_path.join(&src_name);
        if !path_is_absent(&src_path) && !is_real_dir(&src_path) {
            return Err(format!(
                "M3U8 staging directory conflict for {gid}: target {new_name} is occupied and source directory {src_name} is not a real directory"
            ));
        }
        let src_key = canonical_lease_key(dir_path, &src_name);
        let guard = match leases {
            Some(leases) => Some(leases.try_acquire_single(src_key).ok_or_else(|| {
                format!(
                    "M3U8 staging directory conflict for {gid}: target {new_name} is occupied and source directory {src_name} is in use"
                )
            })?),
            None => None,
        };
        return Ok((
            src_path,
            ResolvedM3u8TempDir {
                dir_name: src_name,
                adopted_from_source: false,
                used_own_gid: false,
            },
            guard,
        ));
    }

    if let Some(src_name) = source_name.as_deref() {
        let src_path = dir_path.join(src_name);
        if can_adopt
            && is_real_dir(&src_path)
            && (path_is_absent(&new_path) || (is_real_dir(&new_path) && dir_is_empty(&new_path)))
        {
            let src_key = canonical_lease_key(dir_path, src_name);
            let pair_guard = match leases {
                Some(leases) => leases.try_acquire_pair(new_key.clone(), src_key.clone()),
                None => None,
            };
            if leases.is_none() || pair_guard.is_some() {
                let mut guard = pair_guard;
                let can_try_adopt = if is_real_dir(&new_path) {
                    std::fs::remove_dir(&new_path).is_ok()
                } else {
                    path_is_absent(&new_path)
                };
                if can_try_adopt && is_real_dir(&src_path) {
                    let marker_state = source_gid.map(|old| {
                        let expected = migration_marker_value(old, gid);
                        write_migration_marker(&src_path, &expected)
                    });
                    let marker_ok = match &marker_state {
                        Some(Ok(_)) | None => true,
                        Some(Err(e)) => {
                            eprintln!(
                                "[m3u8] Failed to write migration marker before adopting {}: {e}",
                                src_path.display()
                            );
                            false
                        }
                    };
                    if marker_ok && adopt_temp_dir(dir_path, src_name, &new_name) {
                        if let Some(g) = guard.as_mut() {
                            g.release_key(&src_key);
                        }
                        return Ok((
                            new_path,
                            ResolvedM3u8TempDir {
                                dir_name: new_name,
                                adopted_from_source: true,
                                used_own_gid: true,
                            },
                            guard,
                        ));
                    }
                    if matches!(marker_state, Some(Ok(true))) {
                        remove_migration_marker_if_regular(&src_path);
                    }
                    if is_real_dir(&src_path) && path_is_absent(&new_path) {
                        if let Some(g) = guard.as_mut() {
                            g.release_key(&new_key);
                        }
                        return Ok((
                            src_path,
                            ResolvedM3u8TempDir {
                                dir_name: src_name.to_string(),
                                adopted_from_source: false,
                                used_own_gid: false,
                            },
                            guard,
                        ));
                    }
                }
                if let Some(g) = guard.as_mut() {
                    g.release_key(&src_key);
                }
                if path_is_absent(&new_path) {
                    adopt_legacy_temp_dir(dir_path, &legacy_name, &new_name);
                }
                return Ok((
                    new_path,
                    ResolvedM3u8TempDir {
                        dir_name: new_name,
                        adopted_from_source: false,
                        used_own_gid: true,
                    },
                    guard,
                ));
            }
        }
    }

    let guard = match leases {
        Some(leases) => Some(leases.try_acquire_single(new_key).ok_or_else(|| {
            format!("M3U8 staging directory {new_name} is already in use by another worker")
        })?),
        None => None,
    };
    if path_is_absent(&new_path) {
        adopt_legacy_temp_dir(dir_path, &legacy_name, &new_name);
    }

    Ok((
        new_path,
        ResolvedM3u8TempDir {
            dir_name: new_name,
            adopted_from_source: false,
            used_own_gid: true,
        },
        guard,
    ))
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn run_m3u8_download_with_resume(
    gid: &str,
    uri: &str,
    dir: &str,
    out: &str,
    options: &Map<String, Value>,
    total: Arc<AtomicU64>,
    completed: Arc<AtomicU64>,
    speed: Arc<AtomicU64>,
    connections: Arc<AtomicU32>,
    cancel_token: crate::engines::risuko::mirror::CancelToken,
    global_limiter: Arc<RateLimiter>,
    task_limiter: Arc<RateLimiter>,
    staging_resume: Option<M3u8StagingResume>,
) -> Result<PathBuf, String> {
    eprintln!(
        "[m3u8] Starting download: uri={}, dir={dir}, out={out}",
        crate::engines::risuko::util::redact_url(uri)
    );

    let dir_path = Path::new(dir);
    std::fs::create_dir_all(dir_path).map_err(|e| format!("Failed to create dir: {e}"))?;

    let headers = RequestHeaders::new(options, uri);
    let client = build_client(options)?;

    let playlist = parser::fetch_and_parse_playlist(uri, &client, &headers)?;

    let (media_playlist_url, media_playlist) = match playlist {
        ParsedPlaylist::Master { variants } => {
            if variants.is_empty() {
                return Err("Master playlist has no variants".to_string());
            }
            let variant = select_variant(&variants, options);
            if variant.separate_audio {
                eprintln!(
                    "[m3u8] Variant uses a separate audio rendition, which is not downloaded; the output has no audio"
                );
            }
            eprintln!(
                "[m3u8] Selected variant: bandwidth={}, url={}",
                variant.bandwidth,
                crate::engines::risuko::util::redact_url(&variant.url)
            );
            let media = parser::fetch_and_parse_playlist(&variant.url, &client, &headers)?;
            (variant.url.clone(), media)
        }
        media @ ParsedPlaylist::Media { .. } => (uri.to_string(), media),
    };

    let ParsedPlaylist::Media {
        segments,
        media_sequence,
        end_list,
    } = media_playlist
    else {
        return Err("Expected media playlist after variant resolution".to_string());
    };

    if !end_list {
        return Err("Live streams (no #EXT-X-ENDLIST) are not supported".to_string());
    }

    if segments.is_empty() {
        return Err("Media playlist has no segments".to_string());
    }

    check_cancelled(&cancel_token)?;

    let total_segments = segments.len();
    eprintln!(
        "[m3u8] Downloading {total_segments} segments from {}",
        crate::engines::risuko::util::redact_url(&media_playlist_url)
    );

    let split = options
        .get("split")
        .and_then(|v| {
            v.as_u64()
                .or_else(|| v.as_str().and_then(|s| s.parse().ok()))
        })
        .unwrap_or(5)
        .max(1) as usize;

    let mut filename = if out.is_empty() {
        infer_filename_from_uri(uri)
    } else {
        out.to_string()
    };
    // fMP4/CMAF 清单带 EXT-X-MAP：默认产物是拼接后的 .mp4，而不是 MPEG-TS。
    if out.is_empty() && segments.iter().any(|s| s.is_init) && filename.ends_with(".ts") {
        filename.truncate(filename.len() - 3);
        filename.push_str(".mp4");
    }
    let (temp_dir, resolved, _staging_lease) = resolve_m3u8_temp_dir(
        dir_path,
        gid,
        &filename,
        &media_playlist_url,
        &segments,
        media_sequence,
        staging_resume.as_ref(),
    )?;
    if let Some(slot) = staging_resume
        .as_ref()
        .and_then(|r| r.resolved_dir.as_ref())
    {
        *slot.lock() = Some(resolved);
    }

    let speed_completed = completed.clone();
    let speed_val = speed.clone();
    let speed_cancel = cancel_token.clone();
    let speed_stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let speed_stop_thread = speed_stop.clone();
    let speed_tracker = std::thread::spawn(move || {
        run_speed_tracker(speed_completed, speed_val, speed_cancel, speed_stop_thread);
    });

    let segments_result = super::segment::download_segments(
        &segments,
        media_sequence,
        &temp_dir,
        &client,
        &headers,
        total.clone(),
        completed.clone(),
        connections.clone(),
        cancel_token.clone(),
        global_limiter,
        task_limiter,
        split,
    );

    let (seg_paths, progress) = match segments_result {
        Ok(result) => result,
        Err(e) => {
            cancel_token.cancel();
            speed_stop.store(true, Ordering::Relaxed);
            speed.store(0, Ordering::Relaxed);
            let _ = speed_tracker.join();
            return Err(e);
        }
    };

    speed.store(0, Ordering::Relaxed);
    speed_stop.store(true, Ordering::Relaxed);
    let _ = speed_tracker.join();

    check_cancelled(&cancel_token)?;

    let final_ts_path = concatenate_segments_unique(&seg_paths, dir_path, &filename)?;

    if let Ok(meta) = std::fs::metadata(&final_ts_path) {
        let file_size = meta.len();
        total.store(file_size, Ordering::Relaxed);
        completed.store(file_size, Ordering::Relaxed);
    }

    let output_format = options
        .get("m3u8-output-format")
        .and_then(|v| v.as_str())
        .unwrap_or("ts");

    let final_path = if output_format == "mp4" {
        match remux_to_mp4(&final_ts_path, &cancel_token) {
            Ok(mp4_path) => {
                let _ = std::fs::remove_file(&final_ts_path);
                mp4_path
            }
            Err(e) if e == "cancelled" => return Err(e),
            Err(e) => {
                eprintln!("[m3u8] ffmpeg remux failed, keeping .ts output: {e}");
                final_ts_path
            }
        }
    } else {
        final_ts_path
    };

    super::segment::cleanup_progress(&progress);
    let _ = std::fs::remove_dir_all(&temp_dir);
    speed.store(0, Ordering::Relaxed);

    eprintln!("[m3u8] Download complete: {}", final_path.display());
    Ok(final_path)
}

#[cfg(test)]
mod temp_dir_tests {
    use super::*;

    struct TempDir(PathBuf);
    impl TempDir {
        fn new() -> Self {
            let p = std::env::temp_dir().join(format!(
                "risuko-m3u8-{}-{}",
                std::process::id(),
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .unwrap()
                    .as_nanos()
            ));
            std::fs::create_dir_all(&p).unwrap();
            Self(p)
        }
        fn path(&self) -> &Path {
            &self.0
        }
    }
    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn test_infer_filename_from_uri() {
        assert_eq!(
            infer_filename_from_uri("https://example.com/video.m3u8"),
            "video.ts"
        );
        assert_eq!(
            infer_filename_from_uri("https://example.com/live/stream.m3u8?token=abc"),
            "stream.ts"
        );
        assert_eq!(
            infer_filename_from_uri("https://example.com/path/"),
            "download.ts"
        );
        assert_eq!(
            infer_filename_from_uri("https://example.com/video.m3u"),
            "video.ts"
        );
    }

    fn seg(url: &str) -> parser::Segment {
        parser::Segment {
            url: url.to_string(),
            byte_range: None,
            encryption: None,
            is_init: false,
        }
    }

    #[test]
    fn temp_dir_names_are_stable_per_playlist() {
        let one = [seg("https://e.com/1.ts")];
        let a = temp_dir_name_for("g1", "video.ts", "https://e.com/p.m3u8", &one, 0);
        let b = temp_dir_name_for("g1", "video.ts", "https://e.com/p.m3u8", &one, 0);
        let changed = [seg("https://e.com/2.ts")];
        let c = temp_dir_name_for("g1", "video.ts", "https://e.com/p.m3u8", &changed, 0);
        assert!(a.starts_with(".m3u8_video.ts_g1_"));
        assert_eq!(a, b);
        assert_ne!(a, c);
    }

    #[test]
    fn two_tasks_with_same_inputs_get_different_temp_dirs() {
        let one = [seg("https://e.com/1.ts")];
        let a = temp_dir_name_for("aaaa", "video.ts", "https://e.com/p.m3u8", &one, 0);
        let b = temp_dir_name_for("bbbb", "video.ts", "https://e.com/p.m3u8", &one, 0);
        assert_ne!(a, b);
        let legacy = legacy_temp_dir_name_for("video.ts", "https://e.com/p.m3u8", &one, 0);
        assert!(a.ends_with(&legacy[".m3u8_video.ts".len()..]));
        assert_ne!(a, legacy);
    }

    #[test]
    fn remove_temp_dirs_only_matches_own_and_legacy_dirs() {
        let dir = std::env::temp_dir().join(format!("risuko-m3u8-rm-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let mine = dir.join(".m3u8_video.ts_gidone_00000000000000ab");
        let legacy = dir.join(".m3u8_video.ts_00000000000000cd");
        let sibling = dir.join(".m3u8_video.ts_gidtwo_00000000000000ab");
        let other = dir.join(".m3u8_other.ts_gidone_00000000000000ab");
        let bad = dir.join(".m3u8_video.ts_gidone_notahash");
        for d in [&mine, &legacy, &sibling, &other, &bad] {
            std::fs::create_dir_all(d).unwrap();
        }
        remove_temp_dirs(
            "gidone",
            dir.to_str().unwrap(),
            "https://e.com/p.m3u8",
            "video.ts",
        );
        assert!(!mine.exists());
        assert!(!legacy.exists());
        assert!(sibling.exists());
        assert!(other.exists());
        assert!(bad.exists());
        let inferred = dir.join(".m3u8_p.ts_gidone_0000000000000001");
        std::fs::create_dir_all(&inferred).unwrap();
        remove_temp_dirs("gidone", dir.to_str().unwrap(), "https://e.com/p.m3u8", "");
        assert!(!inferred.exists());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn temp_dir_names_fit_in_a_single_path_component() {
        let one = [seg("https://e.com/1.ts")];
        for name in [
            format!("{}.ts", "a".repeat(240)),
            format!("{}.ts", "字".repeat(100)),
        ] {
            let dir_name =
                temp_dir_name_for("0123456789abcdef", &name, "https://e.com/p.m3u8", &one, 0);
            assert!(dir_name.len() <= MAX_DIR_NAME_BYTES, "{}", dir_name.len());
        }
    }

    #[test]
    fn long_named_temp_dirs_are_removed_with_the_task() {
        let root = TempDir::new();
        let one = [seg("https://e.com/1.ts")];
        let gid = "0123456789abcdef";
        let url = "https://e.com/p.m3u8";
        let long_name = format!("{}.ts", "a".repeat(240));
        let temp = root
            .path()
            .join(temp_dir_name_for(gid, &long_name, url, &one, 0));
        std::fs::create_dir_all(&temp).unwrap();
        remove_temp_dirs(gid, root.path().to_str().unwrap(), url, &long_name);
        assert!(!temp.exists());
    }

    #[cfg(unix)]
    #[test]
    fn clear_migration_markers_ignores_traversal_absolute_and_symlink_paths() {
        let root = TempDir::new();
        let download_dir = root.path().join("downloads");
        let outside_dir = root.path().join("outside");
        let valid_name = ".m3u8_a.ts_0123456789abcdef_fedcba9876543210";
        let valid_dir = download_dir.join(valid_name);
        std::fs::create_dir_all(&valid_dir).unwrap();
        std::fs::create_dir_all(&outside_dir).unwrap();

        let outside_marker = outside_dir.join(MIGRATED_FROM_MARKER);
        let valid_marker = valid_dir.join(MIGRATED_FROM_MARKER);
        std::fs::write(&outside_marker, b"keep-outside").unwrap();
        std::fs::write(&valid_marker, b"clear-me").unwrap();

        let mut names = vec![
            "../outside".to_string(),
            outside_dir.to_string_lossy().into_owned(),
            valid_name.to_string(),
        ];
        #[cfg(unix)]
        {
            let link_name = ".m3u8_a.ts_1111111111111111_2222222222222222";
            std::os::unix::fs::symlink(&outside_dir, download_dir.join(link_name)).unwrap();
            names.push(link_name.to_string());
        }

        clear_migration_markers(download_dir.to_str().unwrap(), &names);
        assert!(outside_marker.exists());
        assert!(!valid_marker.exists());
    }

    #[test]
    fn staging_leases_block_case_variant_when_acquired_under_unknown_case_mode() {
        let leases = Arc::new(M3u8StagingLeases::default());
        let dir = PathBuf::from("/tmp/nonexistent-case-mode-dir");
        let unknown_key = StagingLeaseKey {
            dir: dir.clone(),
            name: ".m3u8_Video.ts_dup_0123456789abcdef".to_string(),
            name_lower: ".m3u8_video.ts_dup_0123456789abcdef".to_string(),
            case_sensitive: false,
        };
        let later_sensitive_key = StagingLeaseKey {
            dir,
            name: ".m3u8_video.ts_dup_0123456789abcdef".to_string(),
            name_lower: ".m3u8_video.ts_dup_0123456789abcdef".to_string(),
            case_sensitive: true,
        };
        let _guard = leases.try_acquire_single(unknown_key).unwrap();
        assert!(leases.try_acquire_single(later_sensitive_key).is_none());
    }

    #[cfg(unix)]
    #[test]
    fn migrate_temp_dirs_refuses_symlink_migration_marker() {
        let root = TempDir::new();
        let url = "https://e.com/p.m3u8";
        let one = [seg("https://e.com/1.ts")];
        let old_dir = root
            .path()
            .join(temp_dir_name_for("old", "video.ts", url, &one, 0));
        let new_dir = root.path().join(temp_dir_name_for(
            "0123456789abcdef",
            "video.ts",
            url,
            &one,
            0,
        ));
        std::fs::create_dir_all(&old_dir).unwrap();
        let victim = root.path().join("victim.txt");
        std::fs::write(&victim, b"untouched").unwrap();
        std::os::unix::fs::symlink(&victim, old_dir.join(MIGRATED_FROM_MARKER)).unwrap();

        let outcome = migrate_temp_dirs(
            "old",
            "0123456789abcdef",
            root.path().to_str().unwrap(),
            url,
            "video.ts",
        );
        assert_eq!(
            outcome,
            TempDirMigrationOutcome {
                migrated: 0,
                failed: 1,
                read_failed: false,
                migrated_dirs: Vec::new(),
                blocked_dirs: Vec::new(),
            }
        );
        assert!(!outcome.is_complete());
        assert!(old_dir.exists());
        assert!(!new_dir.exists());
        assert_eq!(std::fs::read(&victim).unwrap(), b"untouched");
        assert!(
            std::fs::symlink_metadata(old_dir.join(MIGRATED_FROM_MARKER))
                .unwrap()
                .file_type()
                .is_symlink()
        );
    }

    #[test]
    fn migrate_temp_dirs_distinguishes_missing_dir_from_read_failure() {
        let root = TempDir::new();
        let url = "https://e.com/p.m3u8";
        let missing = root.path().join("does-not-exist");
        let missing_outcome = migrate_temp_dirs(
            "old",
            "0123456789abcdef",
            missing.to_str().unwrap(),
            url,
            "video.ts",
        );
        assert_eq!(missing_outcome, TempDirMigrationOutcome::default());
        assert!(missing_outcome.is_complete());

        let not_a_dir = root.path().join("file-not-dir");
        std::fs::write(&not_a_dir, b"x").unwrap();
        let read_err = migrate_temp_dirs(
            "old",
            "0123456789abcdef",
            not_a_dir.to_str().unwrap(),
            url,
            "video.ts",
        );
        assert_eq!(
            read_err,
            TempDirMigrationOutcome {
                migrated: 0,
                failed: 0,
                read_failed: true,
                migrated_dirs: Vec::new(),
                blocked_dirs: Vec::new(),
            }
        );
        assert!(!read_err.is_complete());
    }
}

// ---- 合并/转封装/输出预留/速度跟踪（阻塞版移植） ----

pub(crate) fn check_cancelled(
    cancel_token: &crate::engines::risuko::mirror::CancelToken,
) -> Result<(), String> {
    if cancel_token.is_cancelled() {
        return Err("cancelled".to_string());
    }
    Ok(())
}

pub(crate) fn run_speed_tracker(
    completed: Arc<AtomicU64>,
    speed: Arc<AtomicU64>,
    cancel_token: crate::engines::risuko::mirror::CancelToken,
    stop: Arc<std::sync::atomic::AtomicBool>,
) {
    use crate::engines::risuko::limits::{SpeedEma, MIN_EMA_SAMPLE_SECS};
    let mut last_bytes = completed.load(Ordering::Relaxed);
    let mut last_time = std::time::Instant::now();
    let mut ema = SpeedEma::new();
    loop {
        if stop.load(Ordering::Relaxed) || cancel_token.is_cancelled() {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(100));
        if stop.load(Ordering::Relaxed) || cancel_token.is_cancelled() {
            break;
        }
        let now = std::time::Instant::now();
        let elapsed = now.duration_since(last_time).as_secs_f64();
        let current = completed.load(Ordering::Relaxed);
        if elapsed >= MIN_EMA_SAMPLE_SECS {
            let delta = current.saturating_sub(last_bytes);
            speed.store(ema.update(delta, elapsed), Ordering::Relaxed);
            last_bytes = current;
            last_time = now;
        }
    }
}

fn client_headers(options: &Map<String, Value>) -> reqwest::header::HeaderMap {
    let mut headers = http::build_headers(options);
    headers.remove(reqwest::header::AUTHORIZATION);
    headers.remove(reqwest::header::COOKIE);
    headers
}

pub(crate) fn build_client(
    options: &Map<String, Value>,
) -> Result<reqwest::blocking::Client, String> {
    // 认证头/Cookie 已由 RequestHeaders 按请求源逐一条目注入，这里只保留通用客户端设置。
    let _ = client_headers(options);
    http::build_client(options, false, false, None)
}

fn final_path_candidate(dir: &Path, filename: &str, n: u32) -> PathBuf {
    let sanitized = crate::engines::risuko::filename::safe_filename(filename, "download");
    if n == 0 {
        return dir.join(sanitized);
    }

    let (stem, ext) = match sanitized.rfind('.') {
        Some(dot) if dot > 0 => (&sanitized[..dot], &sanitized[dot..]),
        _ => (sanitized.as_str(), ""),
    };

    let numbered = if ext.is_empty() {
        format!("{stem}.{n}")
    } else {
        format!("{stem}.{n}{ext}")
    };
    dir.join(numbered)
}

pub(crate) fn reserve_unique_output_path(dir: &Path, filename: &str) -> Result<PathBuf, String> {
    for n in 0u32.. {
        let path = final_path_candidate(dir, filename, n);
        match std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&path)
        {
            Ok(_) => return Ok(path),
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(format!("Failed to reserve output file: {e}")),
        }
    }
    Err("Failed to reserve output filename".to_string())
}

pub(crate) fn concatenate_segments(
    segment_paths: &[PathBuf],
    output_path: &Path,
) -> Result<(), String> {
    #[cfg(not(target_os = "linux"))]
    use std::io::Read;
    use std::io::Write;
    let mut output = std::fs::OpenOptions::new()
        .write(true)
        .truncate(true)
        .open(output_path)
        .map_err(|e| format!("Failed to create output file: {e}"))?;
    #[cfg(not(target_os = "linux"))]
    let mut buf = vec![0u8; 2 * 1024 * 1024];
    for path in segment_paths {
        let mut seg_file = std::fs::File::open(path)
            .map_err(|e| format!("Failed to open segment {}: {e}", path.display()))?;
        #[cfg(target_os = "linux")]
        {
            std::io::copy(&mut seg_file, &mut output)
                .map_err(|e| format!("Failed to write to output: {e}"))?;
        }
        #[cfg(not(target_os = "linux"))]
        {
            loop {
                let n = seg_file
                    .read(&mut buf)
                    .map_err(|e| format!("Failed to read segment {}: {e}", path.display()))?;
                if n == 0 {
                    break;
                }
                output
                    .write_all(&buf[..n])
                    .map_err(|e| format!("Failed to write to output: {e}"))?;
            }
        }
    }
    output
        .flush()
        .map_err(|e| format!("Failed to flush output: {e}"))
}

pub(crate) fn concatenate_segments_unique(
    segment_paths: &[PathBuf],
    output_dir: &Path,
    filename: &str,
) -> Result<PathBuf, String> {
    let output_path = reserve_unique_output_path(output_dir, filename)?;
    if let Err(e) = concatenate_segments(segment_paths, &output_path) {
        let _ = std::fs::remove_file(&output_path);
        return Err(e);
    }
    Ok(output_path)
}

pub(crate) fn remux_to_mp4(
    ts_path: &Path,
    cancel_token: &crate::engines::risuko::mirror::CancelToken,
) -> Result<PathBuf, String> {
    let ffmpeg = crate::engines::risuko::media::find_ffmpeg()
        .ok_or_else(|| "ffmpeg is not available in PATH".to_string())?;
    let parent = ts_path
        .parent()
        .ok_or_else(|| "M3U8 output path has no parent directory".to_string())?;
    let mp4_name = ts_path
        .file_name()
        .and_then(|name| name.to_str())
        .map(|name| {
            let mut name = name.to_string();
            if let Some(dot) = name.rfind('.') {
                name.replace_range(dot.., ".mp4");
                name
            } else {
                format!("{name}.mp4")
            }
        })
        .ok_or_else(|| "M3U8 output filename is not valid UTF-8".to_string())?;
    let mp4_path = reserve_unique_output_path(parent, &mp4_name)?;

    let mut command = std::process::Command::new(ffmpeg);
    command
        .arg("-i")
        .arg(ts_path)
        .arg("-c")
        .arg("copy")
        .arg("-movflags")
        .arg("+faststart")
        .arg("-y")
        .arg(&mp4_path)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::piped());
    let mut child = match command.spawn() {
        Ok(child) => child,
        Err(e) => {
            let _ = std::fs::remove_file(&mp4_path);
            return Err(format!("ffmpeg execution failed: {e}"));
        }
    };
    loop {
        if cancel_token.is_cancelled() {
            let _ = child.kill();
            let _ = child.wait();
            let _ = std::fs::remove_file(&mp4_path);
            return Err("cancelled".to_string());
        }
        match child.try_wait() {
            Ok(Some(_)) => break,
            Ok(None) => std::thread::sleep(std::time::Duration::from_millis(50)),
            Err(e) => {
                let _ = std::fs::remove_file(&mp4_path);
                return Err(format!("ffmpeg execution failed: {e}"));
            }
        }
    }
    let output = child
        .wait_with_output()
        .map_err(|e| format!("ffmpeg execution failed: {e}"))?;
    if !output.status.success() {
        let _ = std::fs::remove_file(&mp4_path);
        let stderr = String::from_utf8_lossy(&output.stderr);
        return Err(format!("ffmpeg remux failed: {stderr}"));
    }
    Ok(mp4_path)
}

#[cfg(test)]
mod output_tests {
    use super::*;

    #[test]
    fn final_path_candidate_deduplicates_stem_and_extension() {
        let dir = Path::new("/tmp/out");
        assert_eq!(
            final_path_candidate(dir, "video.ts", 0),
            dir.join("video.ts")
        );
        assert_eq!(
            final_path_candidate(dir, "video.ts", 1),
            dir.join("video.1.ts")
        );
        assert_eq!(
            final_path_candidate(dir, "video.ts", 12),
            dir.join("video.12.ts")
        );
        assert_eq!(final_path_candidate(dir, "video", 2), dir.join("video.2"));
    }

    #[test]
    fn end_to_end_m3u8_download_writes_merged_ts() {
        use std::io::{Read, Write};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let server = std::thread::spawn(move || {
            for stream in listener.incoming().take(2) {
                let Ok(mut stream) = stream else { return };
                let mut head = Vec::new();
                let mut buf = [0u8; 1024];
                while !head.windows(4).any(|w| w == b"\r\n\r\n") {
                    let n = stream.read(&mut buf).unwrap_or(0);
                    if n == 0 {
                        break;
                    }
                    head.extend_from_slice(&buf[..n]);
                }
                let line = String::from_utf8_lossy(&head);
                let path = line.split_whitespace().nth(1).unwrap_or("/").to_string();
                let body: &[u8] = if path.contains("seg.ts") {
                    b"SEGMENT-BYTES"
                } else {
                    b"#EXTM3U\n#EXT-X-TARGETDURATION:1\n#EXTINF:1,\nseg.ts\n#EXT-X-ENDLIST\n"
                };
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    body.len()
                );
                let _ = stream.write_all(resp.as_bytes());
                let _ = stream.write_all(body);
            }
        });
        let dir = std::env::temp_dir().join(format!(
            "risuko-e2e-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let uri = format!("http://127.0.0.1:{port}/index.m3u8");
        let out = run_m3u8_download_with_resume(
            "gid1",
            &uri,
            dir.to_str().unwrap(),
            "video.ts",
            &Map::new(),
            Arc::new(AtomicU64::new(0)),
            Arc::new(AtomicU64::new(0)),
            Arc::new(AtomicU64::new(0)),
            Arc::new(AtomicU32::new(0)),
            crate::engines::risuko::mirror::CancelToken::new(),
            Arc::new(RateLimiter::new(0)),
            Arc::new(RateLimiter::new(0)),
            None,
        )
        .unwrap();
        let _ = server.join();
        assert_eq!(out, dir.join("video.ts"));
        assert_eq!(std::fs::read(&out).unwrap(), b"SEGMENT-BYTES");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn concatenate_segments_joins_in_order() {
        let dir = std::env::temp_dir().join(format!(
            "risuko-concat-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let a = dir.join("a.ts");
        let b = dir.join("b.ts");
        let out = reserve_unique_output_path(&dir, "out.ts").unwrap();
        std::fs::write(&a, b"AAA").unwrap();
        std::fs::write(&b, b"BBBB").unwrap();
        concatenate_segments(&[a, b], &out).unwrap();
        assert_eq!(std::fs::read(&out).unwrap(), b"AAABBBB");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
