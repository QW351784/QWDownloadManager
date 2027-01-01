//! 云析（YunX）本机持久化：账号 / 解析历史 / 收藏。
//!
//! 逐行移植自 YunX-Unified（AGPL-3.0-or-later，Copyright (C) 2026 CYQawa and YunX contributors）：
//! - `core/.../account/{AccountStore,FileAccountStore,JsonFileSupport}.kt`
//! - `core/.../history/{HistoryRepository,FileHistoryStore}.kt`
//!
//! JSON 文件名、字段名、排序、去重、200 条上限、损坏文件改名为 `.corrupt` 后从空开始等行为与
//! 上游一致；写入采用 `<file>.tmp` 后原子改名。

use std::fs;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

fn now_millis() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

// ---------------------------------------------------------------------------
// 账号（AccountStore / AccountRecord）
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AccountRecord {
    pub id: String,
    pub platform: String,
    #[serde(default)]
    pub nickname: String,
    #[serde(default)]
    pub is_primary: bool,
    #[serde(default)]
    pub remark: String,
    #[serde(default)]
    pub updated_at: i64,
    #[serde(default)]
    pub credentials: std::collections::BTreeMap<String, String>,
    #[serde(default)]
    pub extra: std::collections::BTreeMap<String, String>,
}

impl AccountRecord {
    pub fn new(id: &str, platform: &str, nickname: &str) -> Self {
        Self {
            id: id.to_string(),
            platform: platform.to_string(),
            nickname: nickname.to_string(),
            is_primary: false,
            remark: String::new(),
            updated_at: 0,
            credentials: Default::default(),
            extra: Default::default(),
        }
    }

    fn cred(&self, key: &str) -> &str {
        self.credentials.get(key).map(String::as_str).unwrap_or("")
    }

    pub fn cookie(&self) -> &str {
        self.cred("cookie")
    }
    pub fn access_token(&self) -> &str {
        self.cred("accessToken")
    }
    pub fn app_token(&self) -> &str {
        self.cred("appToken")
    }

    /// 是否持有可用凭证（决定备份时是否按 onlyLoggedIn 导出）。
    pub fn has_credential(&self) -> bool {
        if self.platform.starts_with(VIDEO_PREFIX) {
            !self.cookie().trim().is_empty()
        } else if matches!(self.platform.as_str(), "xunlei" | "pan123" | "guangya") {
            !self.access_token().trim().is_empty()
        } else if self.platform == "ilanzou" {
            !self.app_token().trim().is_empty()
        } else {
            !self.cookie().trim().is_empty()
        }
    }

    /// 视频平台账号按旧备份格式存为 `video:<SITE>`（如 video:BILIBILI）。
    pub fn video_platform(site_key: &str) -> String {
        format!("{VIDEO_PREFIX}{}", site_key.to_uppercase())
    }

    pub fn is_video_platform(platform: &str) -> bool {
        platform.starts_with(VIDEO_PREFIX)
    }
}

pub const VIDEO_PREFIX: &str = "video:";

/// 按平台取凭证字段（ShareResolutionService.credentialOf 1:1）。
pub fn credential_of(platform_key: &str, account: &AccountRecord) -> String {
    match platform_key.to_ascii_lowercase().as_str() {
        "xunlei" | "pan123" | "guangya" => account.access_token().to_string(),
        "ilanzou" => account.app_token().to_string(),
        _ => account.cookie().to_string(),
    }
}

/// 账号表（InMemoryAccountStore 1:1）。
#[derive(Debug, Clone, Default)]
pub struct AccountStore {
    records: Vec<AccountRecord>,
}

impl AccountStore {
    pub fn new(initial: Vec<AccountRecord>) -> Self {
        let mut store = AccountStore::default();
        for record in initial {
            store.upsert(record);
        }
        store
    }

    pub fn all(&self, platform: Option<&str>) -> Vec<AccountRecord> {
        let mut list: Vec<AccountRecord> = self
            .records
            .iter()
            .filter(|r| platform.map(|p| r.platform == p).unwrap_or(true))
            .cloned()
            .collect();
        // sortedWith(compareByDescending(isPrimary).thenByDescending(updatedAt)) — 稳定排序
        list.sort_by(|a, b| {
            b.is_primary
                .cmp(&a.is_primary)
                .then(b.updated_at.cmp(&a.updated_at))
        });
        list
    }

    pub fn get(&self, id: &str) -> Option<&AccountRecord> {
        self.records.iter().find(|r| r.id == id)
    }

    /// 按平台取主账号；无主账号时回退最近更新的可用账号。
    pub fn primary(&self, platform: &str) -> Option<AccountRecord> {
        let list: Vec<&AccountRecord> = self.records.iter().filter(|r| r.platform == platform).collect();
        if let Some(p) = list.iter().find(|r| r.is_primary) {
            return Some((*p).clone());
        }
        let usable = list
            .iter()
            .filter(|r| r.has_credential())
            .max_by_key(|r| r.updated_at);
        if let Some(u) = usable {
            return Some((*u).clone());
        }
        list.into_iter().max_by_key(|r| r.updated_at).cloned()
    }

    pub fn upsert(&mut self, record: AccountRecord) {
        let previous = self.records.iter().find(|r| r.id == record.id).cloned();
        let mut normalized = record.clone();
        if record.is_primary {
            for old in self.records.iter_mut() {
                if old.platform == record.platform && old.id != record.id {
                    old.is_primary = false;
                }
            }
        } else if previous.as_ref().map(|p| p.is_primary).unwrap_or(false) {
            // 更新主账号记录时不会把主账号标志丢掉
            normalized.is_primary = true;
        } else if !self
            .records
            .iter()
            .any(|r| r.platform == record.platform && r.is_primary && r.id != record.id)
        {
            // 平台首个账号自动设为主账号，避免多账号界面出现“无主账号”空态
            normalized.is_primary = true;
        }
        match self.records.iter_mut().find(|r| r.id == normalized.id) {
            Some(slot) => *slot = normalized,
            None => self.records.push(normalized),
        }
    }

    pub fn remove(&mut self, id: &str) -> bool {
        let Some(pos) = self.records.iter().position(|r| r.id == id) else {
            return false;
        };
        let removed = self.records.remove(pos);
        if removed.is_primary {
            let platform = removed.platform.clone();
            let candidates: Vec<AccountRecord> = self
                .records
                .iter()
                .filter(|r| r.platform == platform)
                .cloned()
                .collect();
            let next = candidates
                .iter()
                .filter(|r| r.has_credential())
                .max_by_key(|r| r.updated_at)
                .or_else(|| candidates.iter().max_by_key(|r| r.updated_at))
                .cloned();
            if let Some(mut next) = next {
                next.is_primary = true;
                if let Some(slot) = self.records.iter_mut().find(|r| r.id == next.id) {
                    *slot = next;
                }
            }
        }
        true
    }

    pub fn set_primary(&mut self, id: &str) {
        let Some(target) = self.records.iter().find(|r| r.id == id).cloned() else {
            return;
        };
        for old in self.records.iter_mut() {
            if old.id == id {
                old.is_primary = true;
            } else if old.platform == target.platform {
                old.is_primary = false;
            }
        }
    }

    pub fn clear(&mut self) {
        self.records.clear();
    }
}

// ---------------------------------------------------------------------------
// 解析历史（HistoryRepository / HistoryEntry）
// ---------------------------------------------------------------------------

pub const SOURCE_DRIVE: &str = "DRIVE";
pub const SOURCE_VIDEO: &str = "VIDEO";
pub const SOURCE_GITHUB: &str = "GITHUB";
pub const MAX_HISTORY_ENTRIES: usize = 200;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct HistoryEntry {
    #[serde(default)]
    pub id: String,
    #[serde(default)]
    pub source_type: String,
    #[serde(default)]
    pub platform: String,
    #[serde(default)]
    pub link: String,
    #[serde(default)]
    pub pwd: String,
    #[serde(default)]
    pub title: String,
    #[serde(default)]
    pub author: String,
    #[serde(default)]
    pub cover: String,
    #[serde(default)]
    pub detail: String,
    #[serde(default)]
    pub last_resolved_at: i64,
}

impl HistoryEntry {
    /// 稳定主键：同一平台 + 同一链接（去空白）重复解析只更新原记录。
    pub fn stable_id(source_type: &str, platform: &str, link: &str) -> String {
        format!(
            "{}|{}|{}",
            source_type.to_lowercase(),
            platform.to_lowercase(),
            link.trim()
        )
    }

    pub fn new(source_type: &str, platform: &str, link: &str, title: &str) -> Self {
        Self {
            id: String::new(),
            source_type: source_type.to_string(),
            platform: platform.to_string(),
            link: link.to_string(),
            pwd: String::new(),
            title: title.to_string(),
            author: String::new(),
            cover: String::new(),
            detail: String::new(),
            last_resolved_at: 0,
        }
    }
}

pub fn history_sort(entries: &mut [HistoryEntry]) {
    // sortedWith(compareByDescending(lastResolvedAt).thenByDescending(id))
    entries.sort_by(|a, b| {
        b.last_resolved_at
            .cmp(&a.last_resolved_at)
            .then(b.id.cmp(&a.id))
    });
}

/// 历史仓库：去重、按最近成功时间倒序、最多保留 MAX_HISTORY_ENTRIES 条。
pub fn history_record(entries: &mut Vec<HistoryEntry>, mut entry: HistoryEntry) -> HistoryEntry {
    if entry.id.trim().is_empty() {
        entry.id = HistoryEntry::stable_id(&entry.source_type, &entry.platform, &entry.link);
    }
    entry.link = entry.link.trim().to_string();
    if entry.last_resolved_at <= 0 {
        entry.last_resolved_at = now_millis();
    }
    match entries.iter_mut().find(|e| e.id == entry.id) {
        Some(slot) => *slot = entry.clone(),
        None => entries.push(entry.clone()),
    }
    history_sort(entries);
    entries.truncate(MAX_HISTORY_ENTRIES);
    entry
}

pub fn history_all(entries: &[HistoryEntry]) -> Vec<HistoryEntry> {
    let mut list = entries.to_vec();
    history_sort(&mut list);
    list.truncate(MAX_HISTORY_ENTRIES);
    list
}

/// 搜索筛选：query 对 title/author/platform/link 忽略大小写包含匹配；空串不过滤。
pub fn history_search(
    entries: &[HistoryEntry],
    query: &str,
    source_type: Option<&str>,
    platform: Option<&str>,
) -> Vec<HistoryEntry> {
    let q = query.trim().to_lowercase();
    let filter_source = source_type.map(str::trim).filter(|s| !s.is_empty());
    let filter_platform = platform.map(str::trim).filter(|s| !s.is_empty());
    history_all(entries)
        .into_iter()
        .filter(|e| {
            let source_ok = filter_source
                .map(|s| e.source_type.eq_ignore_ascii_case(s))
                .unwrap_or(true);
            let platform_ok = filter_platform
                .map(|p| e.platform.eq_ignore_ascii_case(p))
                .unwrap_or(true);
            let query_ok = q.is_empty()
                || e.title.to_lowercase().contains(&q)
                || e.author.to_lowercase().contains(&q)
                || e.platform.to_lowercase().contains(&q)
                || e.link.to_lowercase().contains(&q);
            source_ok && platform_ok && query_ok
        })
        .collect()
}

pub fn history_delete(entries: &mut Vec<HistoryEntry>, ids: &[String]) -> usize {
    let before = entries.len();
    entries.retain(|e| !ids.contains(&e.id));
    before - entries.len()
}

// ---------------------------------------------------------------------------
// 网盘收藏（BookmarkStore / BookmarkRepository）
// ---------------------------------------------------------------------------

pub const BOOKMARK_DEFAULT_CATEGORY: &str = "未分类";
pub const BOOKMARK_PRESET_CATEGORIES: [&str; 8] = [
    "未分类", "视频", "文档", "软件", "音乐", "图片", "压缩包", "其他",
];

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Bookmark {
    #[serde(default)]
    pub id: i64,
    #[serde(default)]
    pub link: String,
    #[serde(default)]
    pub title: String,
    #[serde(default)]
    pub platform: String,
    #[serde(default)]
    pub pwd: String,
    #[serde(default = "default_bookmark_category")]
    pub category: String,
    #[serde(default)]
    pub home_pinned: bool,
    #[serde(default)]
    pub home_label: String,
    #[serde(default)]
    pub create_time: i64,
}

fn default_bookmark_category() -> String {
    BOOKMARK_DEFAULT_CATEGORY.to_string()
}

impl Bookmark {
    pub fn new(link: &str, title: &str, platform: &str) -> Self {
        Self {
            id: 0,
            link: link.to_string(),
            title: title.to_string(),
            platform: platform.to_string(),
            pwd: String::new(),
            category: BOOKMARK_DEFAULT_CATEGORY.to_string(),
            home_pinned: false,
            home_label: String::new(),
            create_time: now_millis(),
        }
    }
}

/// 收藏表（InMemoryBookmarkStore + BookmarkRepository 1:1）。
#[derive(Debug, Clone, Default)]
pub struct BookmarkStore {
    bookmarks: Vec<Bookmark>,
    next_id: i64,
}

impl BookmarkStore {
    pub fn new() -> Self {
        Self {
            bookmarks: Vec::new(),
            next_id: 1,
        }
    }

    pub fn from_list(initial: Vec<Bookmark>) -> Self {
        let mut store = Self::new();
        for b in initial {
            let id = if b.id > 0 {
                b.id
            } else {
                let id = store.next_id;
                store.next_id += 1;
                id
            };
            if id >= store.next_id {
                store.next_id = id + 1;
            }
            let mut saved = b;
            saved.id = id;
            saved.link = saved.link.trim().to_string();
            store.bookmarks.push(saved);
        }
        store
    }

    /// 按 createTime 倒序、id 倒序。
    pub fn all(&self) -> Vec<Bookmark> {
        let mut list = self.bookmarks.clone();
        list.sort_by(|a, b| {
            b.create_time
                .cmp(&a.create_time)
                .then(b.id.cmp(&a.id))
        });
        list
    }

    pub fn upsert(&mut self, bookmark: Bookmark) -> Bookmark {
        let id = if bookmark.id > 0 {
            bookmark.id
        } else {
            let id = self.next_id;
            self.next_id += 1;
            id
        };
        if id >= self.next_id {
            self.next_id = id + 1;
        }
        let mut saved = bookmark;
        saved.id = id;
        saved.link = saved.link.trim().to_string();
        match self.bookmarks.iter_mut().find(|b| b.id == id) {
            Some(slot) => *slot = saved.clone(),
            None => self.bookmarks.push(saved.clone()),
        }
        saved
    }

    pub fn delete(&mut self, id: i64) -> bool {
        let before = self.bookmarks.len();
        self.bookmarks.retain(|b| b.id != id);
        self.bookmarks.len() != before
    }

    pub fn clear(&mut self) {
        self.bookmarks.clear();
    }

    /// BookmarkRepository.save：分类空 → 未分类；首页标签裁到 2 个字符。
    pub fn save(&mut self, bookmark: Bookmark) -> Bookmark {
        let category = if bookmark.category.trim().is_empty() {
            BOOKMARK_DEFAULT_CATEGORY.to_string()
        } else {
            bookmark.category.clone()
        };
        let home_label: String = bookmark.home_label.trim().chars().take(2).collect();
        let mut next = bookmark;
        next.category = category;
        next.home_label = home_label;
        self.upsert(next)
    }

    pub fn by_category(&self, category: Option<&str>) -> Vec<Bookmark> {
        self.all()
            .into_iter()
            .filter(|b| {
                category
                    .map(str::trim)
                    .filter(|c| !c.is_empty())
                    .map(|c| b.category == c)
                    .unwrap_or(true)
            })
            .collect()
    }

    pub fn home_pinned(&self) -> Vec<Bookmark> {
        self.all().into_iter().filter(|b| b.home_pinned).collect()
    }

    pub fn categories(&self) -> Vec<String> {
        let mut out: Vec<String> = BOOKMARK_PRESET_CATEGORIES
            .iter()
            .map(|s| s.to_string())
            .collect();
        for b in self.all() {
            if !out.contains(&b.category) {
                out.push(b.category);
            }
        }
        out
    }

    pub fn toggle_home_pin(&mut self, id: i64, label: Option<&str>) -> Option<Bookmark> {
        let current = self.all().into_iter().find(|b| b.id == id)?;
        let mut next = current.clone();
        next.home_pinned = !current.home_pinned;
        if let Some(label) = label {
            next.home_label = label.trim().chars().take(2).collect();
        }
        Some(self.upsert(next))
    }
}

// ---------------------------------------------------------------------------
// JSON 文件读写（JsonFileSupport 1:1）
// ---------------------------------------------------------------------------

fn quarantine(file: &Path) {
    let Some(parent) = file.parent() else {
        return;
    };
    let name = file
        .file_name()
        .map(|n| n.to_string_lossy().to_string())
        .unwrap_or_default();
    let backup: PathBuf = parent.join(format!("{name}.corrupt"));
    if backup.exists() {
        let _ = fs::remove_file(&backup);
    }
    let _ = fs::rename(file, &backup);
}

/// 读取 JSON 对象；文件不存在返回 None；损坏时改名为 `.corrupt` 并返回 None。
pub fn read_json_object(file: &Path) -> Option<Value> {
    if !file.is_file() {
        return None;
    }
    let text = fs::read_to_string(file).ok()?;
    match serde_json::from_str::<Value>(&text) {
        Ok(value) if value.is_object() => Some(value),
        _ => {
            quarantine(file);
            None
        }
    }
}

/// 原子写入 JSON 对象：先写 `<file>.tmp` 再改名。
pub fn write_json_object(file: &Path, value: &Value) -> Result<(), String> {
    if let Some(parent) = file.parent() {
        if !parent.exists() {
            fs::create_dir_all(parent).map_err(|e| e.to_string())?;
        }
    }
    let tmp = {
        let name = file
            .file_name()
            .map(|n| n.to_string_lossy().to_string())
            .unwrap_or_default();
        file.with_file_name(format!("{name}.tmp"))
    };
    let text = serde_json::to_string(value).map_err(|e| e.to_string())?;
    fs::write(&tmp, &text).map_err(|e| e.to_string())?;
    if fs::rename(&tmp, file).is_err() {
        fs::write(file, &text).map_err(|e| e.to_string())?;
        let _ = fs::remove_file(&tmp);
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// 文件化账号存储（FileAccountStore 1:1）
// ---------------------------------------------------------------------------

pub fn load_account_store(file: &Path) -> AccountStore {
    let mut store = AccountStore::default();
    let Some(root) = read_json_object(file) else {
        return store;
    };
    let Some(arr) = root.get("accounts").and_then(|v| v.as_array()) else {
        return store;
    };
    let mut records: Vec<AccountRecord> = Vec::new();
    for item in arr {
        let Ok(rec) = serde_json::from_value::<AccountRecord>(item.clone()) else {
            continue;
        };
        let id = rec.id.trim().to_string();
        let platform = rec.platform.trim().to_string();
        if id.is_empty() || platform.is_empty() {
            continue;
        }
        let mut rec = rec;
        rec.id = id;
        rec.platform = platform;
        records.push(rec);
    }
    // 先按 isPrimary=false 灌入，最后恢复原生主账号标志（避免平台首个账号自动主账号抢先）
    for rec in &records {
        let mut copy = rec.clone();
        copy.is_primary = false;
        store.upsert(copy);
    }
    for rec in records.iter().filter(|r| r.is_primary) {
        store.set_primary(&rec.id);
    }
    if !records.is_empty() && store.all(None).iter().all(|r| !r.is_primary) {
        // 文件里没有任何主账号标记（旧数据）：按平台为首个可用账号补主账号
        let mut platforms: Vec<String> = Vec::new();
        for rec in &records {
            if !platforms.contains(&rec.platform) {
                platforms.push(rec.platform.clone());
            }
        }
        for p in platforms {
            if let Some(primary) = store.primary(&p) {
                store.set_primary(&primary.id);
            }
        }
    }
    store
}

pub fn save_account_store(file: &Path, store: &AccountStore) -> Result<(), String> {
    let arr: Vec<Value> = store
        .all(None)
        .iter()
        .map(|r| serde_json::to_value(r).unwrap_or(Value::Null))
        .collect();
    write_json_object(file, &json!({"version": 1, "accounts": arr}))
}

// ---------------------------------------------------------------------------
// 文件化历史 / 收藏存储（FileHistoryStore / FileBookmarkStore 1:1）
// ---------------------------------------------------------------------------

pub fn load_history_store(file: &Path) -> Vec<HistoryEntry> {
    let Some(root) = read_json_object(file) else {
        return Vec::new();
    };
    let Some(arr) = root.get("entries").and_then(|v| v.as_array()) else {
        return Vec::new();
    };
    let mut entries: Vec<HistoryEntry> = Vec::new();
    for item in arr {
        let Ok(entry) = serde_json::from_value::<HistoryEntry>(item.clone()) else {
            continue;
        };
        if entry.id.trim().is_empty() {
            continue;
        }
        match entries.iter_mut().find(|e| e.id == entry.id) {
            Some(slot) => *slot = entry,
            None => entries.push(entry),
        }
    }
    entries
}

pub fn save_history_store(file: &Path, entries: &[HistoryEntry]) -> Result<(), String> {
    let list = history_all(entries);
    let arr: Vec<Value> = list
        .iter()
        .map(|e| serde_json::to_value(e).unwrap_or(Value::Null))
        .collect();
    write_json_object(file, &json!({"version": 1, "entries": arr}))
}

pub fn load_bookmark_store(file: &Path) -> BookmarkStore {
    let Some(root) = read_json_object(file) else {
        return BookmarkStore::new();
    };
    let Some(arr) = root.get("bookmarks").and_then(|v| v.as_array()) else {
        return BookmarkStore::new();
    };
    let mut list: Vec<Bookmark> = Vec::new();
    for item in arr {
        let Ok(b) = serde_json::from_value::<Bookmark>(item.clone()) else {
            continue;
        };
        if b.id <= 0 || b.link.trim().is_empty() {
            continue;
        }
        list.push(b);
    }
    BookmarkStore::from_list(list)
}

pub fn save_bookmark_store(file: &Path, store: &BookmarkStore) -> Result<(), String> {
    let arr: Vec<Value> = store
        .all()
        .iter()
        .map(|b| serde_json::to_value(b).unwrap_or(Value::Null))
        .collect();
    write_json_object(file, &json!({"version": 1, "bookmarks": arr}))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};

    static TEMP_SEQ: AtomicU64 = AtomicU64::new(0);

    fn temp_dir() -> PathBuf {
        let n = TEMP_SEQ.fetch_add(1, Ordering::SeqCst);
        let dir = std::env::temp_dir().join(format!(
            "qw-yunx-store-test-{}-{}-{}",
            std::process::id(),
            now_millis(),
            n
        ));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn first_account_becomes_primary_and_switching_works() {
        let mut store = AccountStore::default();
        let mut a = AccountRecord::new("quark", "quark", "主");
        a.updated_at = 1;
        store.upsert(a);
        assert!(store.primary("quark").unwrap().is_primary);

        let mut b = AccountRecord::new("quark:2", "quark", "次");
        b.updated_at = 2;
        b.credentials.insert("cookie".into(), "c=2".into());
        store.upsert(b);
        assert_eq!(store.primary("quark").unwrap().id, "quark");

        store.set_primary("quark:2");
        assert_eq!(store.primary("quark").unwrap().id, "quark:2");
        assert!(!store.get("quark").unwrap().is_primary);

        // 更新主账号记录时不会把主账号标志丢掉
        let mut updated = store.get("quark:2").unwrap().clone();
        updated.nickname = "次2".into();
        updated.is_primary = false;
        store.upsert(updated);
        assert!(store.get("quark:2").unwrap().is_primary);

        assert!(store.remove("quark:2"));
        assert_eq!(store.primary("quark").unwrap().id, "quark");
        assert!(store.remove("quark"));
        assert!(store.primary("quark").is_none());
    }

    #[test]
    fn primary_falls_back_to_latest_usable_account() {
        let mut store = AccountStore::default();

        let mut a = AccountRecord::new("uc:a", "uc", "");
        a.updated_at = 10;
        store.upsert(a);
        let mut b = AccountRecord::new("uc:b", "uc", "");
        b.updated_at = 20;
        b.credentials.insert("cookie".into(), "c=1".into());
        store.upsert(b);
        let mut c = AccountRecord::new("uc:c", "uc", "");
        c.updated_at = 30;
        store.upsert(c);
        store.remove("uc:a");
        assert_eq!(store.primary("uc").unwrap().id, "uc:b");
        assert_eq!(AccountRecord::video_platform("bilibili"), "video:BILIBILI");
        assert!(AccountRecord::is_video_platform("video:BILIBILI"));
        assert!(!AccountRecord::is_video_platform("quark"));
    }

    #[test]
    fn history_dedupes_sorts_searches_and_caps_at_200() {
        let mut entries: Vec<HistoryEntry> = Vec::new();
        let mut a = HistoryEntry::new(SOURCE_DRIVE, "quark", "https://pan.quark.cn/s/a", "电影A");
        a.last_resolved_at = 1;
        let a = history_record(&mut entries, a);
        assert!(a.id.starts_with("drive|quark|"));

        let mut b = HistoryEntry::new(SOURCE_VIDEO, "bilibili", "https://b.com/v", "视频B");
        b.author = "UP".into();
        b.last_resolved_at = 2;
        history_record(&mut entries, b);

        let mut updated = HistoryEntry::new(SOURCE_DRIVE, "quark", " https://pan.quark.cn/s/a ", "电影A新");
        updated.last_resolved_at = 3;
        let updated = history_record(&mut entries, updated);
        assert_eq!(entries.len(), 2);
        assert_eq!(history_all(&entries)[0].title, "电影A新");
        assert_eq!(a.id, updated.id);
        assert_eq!(history_search(&entries, "电影A", None, None).len(), 1);
        assert_eq!(history_search(&entries, "UP", None, None).len(), 1);
        assert_eq!(history_search(&entries, "", Some(SOURCE_VIDEO), None).len(), 1);
        assert!(history_delete(&mut entries, &[a.id.clone()]) == 1);
        assert_eq!(entries.len(), 1);

        for i in 1..=205 {
            let mut e = HistoryEntry::new(SOURCE_DRIVE, "uc", &format!("https://drive.uc.cn/s/{i}"), "");
            e.last_resolved_at = i;
            history_record(&mut entries, e);
        }
        let all = history_all(&entries);
        assert_eq!(all.len(), 200);
        assert_eq!(all[0].last_resolved_at, 205);
        let ids: Vec<String> = all.iter().take(2).map(|e| e.id.clone()).collect();
        assert_eq!(history_delete(&mut entries, &ids), 2);
        entries.clear();
        assert!(history_all(&entries).is_empty());
    }

    #[test]
    fn bookmarks_categories_pin_and_label() {
        let mut store = BookmarkStore::new();
        let mut b1 = Bookmark::new("  https://pan.quark.cn/s/a ", "A", "quark");
        b1.category = String::new();
        let saved = store.save(b1);
        assert!(saved.id > 0);
        assert_eq!(saved.link, "https://pan.quark.cn/s/a");
        assert_eq!(saved.category, "未分类");
        for cat in ["未分类", "视频", "文档", "软件", "音乐", "图片", "压缩包", "其他"] {
            assert!(BOOKMARK_PRESET_CATEGORIES.contains(&cat));
        }
        let mut b2 = Bookmark::new("https://pan.baidu.com/s/1x", "", "");
        b2.category = "视频".into();
        let saved2 = store.save(b2);
        assert_eq!(store.by_category(Some("视频")).len(), 1);
        let pinned = store.toggle_home_pin(saved.id, Some("首页超长标签")).unwrap();
        assert!(pinned.home_pinned);
        assert_eq!(pinned.home_label, "首页");
        assert_eq!(store.home_pinned().len(), 1);
        assert_eq!(store.by_category(None).len(), 2);
        for cat in BOOKMARK_PRESET_CATEGORIES {
            assert!(store.categories().contains(&cat.to_string()));
        }
        assert!(store.delete(saved2.id));
        let unpinned = store.toggle_home_pin(saved.id, None).unwrap();
        assert!(!unpinned.home_pinned);
        assert!(store.all().first().is_some());
        assert!(store.toggle_home_pin(99999, None).is_none());
    }

    #[test]
    fn account_store_persists_across_restart() {
        let dir = temp_dir();
        let file = dir.join("accounts.json");
        let mut store = load_account_store(&file);

        let mut a = AccountRecord::new("quark", "quark", "主号");
        a.credentials.insert("cookie".into(), "q=1".into());
        a.updated_at = 10;
        store.upsert(a);
        let mut b = AccountRecord::new("quark:2", "quark", "小号");
        b.credentials.insert("cookie".into(), "q=2".into());
        b.updated_at = 20;
        store.upsert(b);
        let mut c = AccountRecord::new("uc", "uc", "UC");
        c.credentials.insert("cookie".into(), "u=1".into());
        c.updated_at = 30;
        store.upsert(c);
        store.set_primary("quark:2");
        save_account_store(&file, &store).unwrap();

        let reloaded = load_account_store(&file);
        assert_eq!(reloaded.all(None).len(), 3);
        assert_eq!(reloaded.primary("quark").unwrap().id, "quark:2");
        assert_eq!(reloaded.get("quark:2").unwrap().cookie(), "q=2");
        assert_eq!(reloaded.primary("uc").unwrap().nickname, "UC");
        assert!(reloaded.get("quark:2").unwrap().is_primary);
        assert!(!reloaded.get("quark").unwrap().is_primary);

        let mut reloaded = reloaded;
        assert!(reloaded.remove("quark:2"));
        save_account_store(&file, &reloaded).unwrap();
        let third = load_account_store(&file);
        assert_eq!(third.primary("quark").unwrap().id, "quark");
        assert!(third.get("quark").unwrap().is_primary);

        let mut cleared = third;
        cleared.clear();
        save_account_store(&file, &cleared).unwrap();
        assert!(load_account_store(&file).all(None).is_empty());
    }

    #[test]
    fn history_store_persists_and_keeps_summary_only() {
        let dir = temp_dir();
        let file = dir.join("history.json");
        let mut entries = load_history_store(&file);
        let mut a = HistoryEntry::new(SOURCE_DRIVE, "quark", "https://pan.quark.cn/s/a", "电影A");
        a.pwd = "1234".into();
        a.last_resolved_at = 100;
        let a = history_record(&mut entries, a);
        let mut b = HistoryEntry::new(SOURCE_VIDEO, "bilibili", "https://b.com/v", "视频B");
        b.author = "UP".into();
        b.last_resolved_at = 200;
        history_record(&mut entries, b);
        save_history_store(&file, &entries).unwrap();

        let reloaded = load_history_store(&file);
        assert_eq!(history_all(&reloaded).len(), 2);
        assert_eq!(history_all(&reloaded)[0].title, "视频B");
        let persisted = reloaded.iter().find(|e| e.id == a.id).unwrap();
        assert_eq!(persisted.pwd, "1234");
        assert_eq!(persisted.last_resolved_at, 100);

        let mut reloaded = reloaded;
        assert_eq!(history_delete(&mut reloaded, &[a.id.clone()]), 1);
        save_history_store(&file, &reloaded).unwrap();
        assert_eq!(history_all(&load_history_store(&file)).len(), 1);
        let remaining: Vec<String> = reloaded.iter().map(|e| e.id.clone()).collect();
        history_delete(&mut reloaded, &remaining);
        save_history_store(&file, &reloaded).unwrap();
        assert!(history_all(&load_history_store(&file)).is_empty());
    }

    #[test]
    fn bookmark_store_persists_next_id_and_pin() {
        let dir = temp_dir();
        let file = dir.join("bookmarks.json");
        let mut store = load_bookmark_store(&file);
        let mut first = Bookmark::new("https://pan.quark.cn/s/a", "A", "quark");
        first.category = "视频".into();
        let first = store.save(first);
        let second = store.save(Bookmark::new("https://pan.baidu.com/s/1x", "B", "baidu"));
        store.toggle_home_pin(first.id, Some("首页标签"));
        save_bookmark_store(&file, &store).unwrap();

        let mut reloaded = load_bookmark_store(&file);
        assert_eq!(reloaded.all().len(), 2);
        assert_eq!(reloaded.home_pinned().len(), 1);
        assert_eq!(reloaded.home_pinned()[0].home_label, "首页");
        assert_eq!(
            reloaded.all().iter().find(|b| b.id == first.id).unwrap().category,
            "视频"
        );
        let third = reloaded.save(Bookmark::new("https://drive.uc.cn/s/c", "", ""));
        assert!(third.id > second.id);
        assert!(reloaded.delete(first.id));
        save_bookmark_store(&file, &reloaded).unwrap();
        assert_eq!(load_bookmark_store(&file).all().len(), 2);
    }

    #[test]
    fn corrupt_files_are_quarantined_and_start_empty() {
        let dir = temp_dir();
        let account_file = dir.join("accounts.json");
        let history_file = dir.join("history.json");
        let bookmark_file = dir.join("bookmarks.json");
        fs::write(&account_file, "{not-json").unwrap();
        fs::write(&history_file, "garbage").unwrap();
        fs::write(&bookmark_file, "{\"version\":1,\"bookmarks\":[]}").unwrap();

        assert!(load_account_store(&account_file).all(None).is_empty());
        assert!(dir.join("accounts.json.corrupt").exists());
        assert!(load_history_store(&history_file).is_empty());
        assert!(dir.join("history.json.corrupt").exists());
        assert!(load_bookmark_store(&bookmark_file).all().is_empty());
        assert!(!dir.join("bookmarks.json.corrupt").exists());

        // 损坏后仍可正常写入新数据并重新读取
        let mut store = load_account_store(&account_file);
        let mut uc = AccountRecord::new("uc", "uc", "");
        uc.credentials.insert("cookie".into(), "u=1".into());
        store.upsert(uc);
        save_account_store(&account_file, &store).unwrap();
        assert!(load_account_store(&account_file).get("uc").is_some());
        assert!(load_account_store(&account_file).get("quark").is_none());
    }
}
