//! 云析（YunX）合入 QW 下载器的 Rust 核心。
//!
//! 来源工程：YunX-Unified（三端融合版，AGPL-3.0-or-later）
//! 版权：Copyright (C) 2026 CYQawa, tidain, YunX contributors
//! 本模块按 AGPL-3.0-or-later 发布，逐文件移植清单见 `docs/YUNX_MERGE.md`。
//!
//! 当前批次（v1）已合入的云析核心：
//! - 输入识别：`detect`（LinkInputDetector / ShareLinkParser / VideoLinkParser / 口令判定 / LinkTextParser）
//! - 命名与嗅探：`naming`（FileNameService / DownloadPathPolicy / MediaNaming / MediaTypeSniffer）
//! - 下载策略：`download`（ShareResolutionService 请求头与默认目录 / HttpRangePolicy / DigestUtil）
//! - 本机存储：`store`（账号 / 解析历史 / 收藏，JSON 文件落盘与损坏隔离）
//!
//! 对外通过 `lib.rs` 的 `qw_yunx_*` FFI 暴露给 Flutter「云析」页。

pub mod detect;
pub mod download;
pub mod naming;
pub mod store;

use std::path::PathBuf;
use std::sync::Mutex;

use once_cell::sync::Lazy;
use serde_json::{json, Value};

use detect::DetectedInput;
use store::{
    AccountRecord, AccountStore, Bookmark, BookmarkStore, HistoryEntry, BOOKMARK_PRESET_CATEGORIES, SOURCE_DRIVE,
    SOURCE_GITHUB, SOURCE_VIDEO,
};

static STORE_DIR: Lazy<Mutex<Option<PathBuf>>> = Lazy::new(|| Mutex::new(None));

/// 初始化云析本机数据目录（<数据库目录>/yunx/，内含 accounts.json / history.json / bookmarks.json）。
pub fn set_store_dir(dir: PathBuf) {
    let _ = std::fs::create_dir_all(&dir);
    if let Ok(mut guard) = STORE_DIR.lock() {
        *guard = Some(dir);
    }
}

pub fn store_dir() -> Option<PathBuf> {
    STORE_DIR.lock().ok().and_then(|g| g.clone())
}

fn store_file(name: &str) -> Option<PathBuf> {
    store_dir().map(|d| d.join(name))
}

fn ok_data(data: Value) -> Value {
    json!({"ok": true, "data": data})
}

fn fail(msg: impl Into<String>) -> Value {
    json!({"ok": false, "error": msg.into()})
}

/// 平台目录（供 Flutter 云析页展示与账号表单下拉使用）。
pub fn catalog_json() -> Value {
    let cloud: Vec<Value> = detect::CloudPlatform::ALL
        .iter()
        .filter(|p| p.is_yunx_cloud())
        .map(|p| {
            json!({
                "key": p.key(),
                "name": p.display_name(),
                "defaultDirFid": download::default_dir_fid(*p),
                "needsLogin": !matches!(p, detect::CloudPlatform::Quark | detect::CloudPlatform::Uc),
            })
        })
        .collect();
    let videos: Vec<Value> = detect::VideoSite::ALL
        .iter()
        .map(|s| json!({"key": s.key(), "name": s.display_name()}))
        .collect();
    json!({
        "ok": true,
        "cloudPlatforms": cloud,
        "videoSites": videos,
        "presetCategories": BOOKMARK_PRESET_CATEGORIES,
        "sourceTypes": [SOURCE_DRIVE, SOURCE_VIDEO, SOURCE_GITHUB],
        "accountPlatforms": detect::CloudPlatform::ALL.iter()
            .filter(|p| p.is_yunx_cloud())
            .map(|p| json!({"key": p.key(), "name": p.display_name()}))
            .chain(detect::VideoSite::ALL.iter().map(|s| json!({
                "key": AccountRecord::video_platform(s.key()),
                "name": s.display_name(),
            })))
            .collect::<Vec<_>>(),
    })
}

/// 识别输入（不联网、不写历史）。
pub fn detect_input_json(text: &str) -> Value {
    let input = detect::detect(text);
    json!({"ok": true, "input": input.to_json()})
}

/// 解析输入并把网盘分享 / 视频链接写入解析历史（对应 YunXCoreClient.resolve 的纯逻辑部分）。
pub fn parse_input_json(text: &str) -> Value {
    let input = detect::detect(text);
    let mut history_saved: Option<Value> = None;
    let (downloadable, engine, message) = match &input {
        DetectedInput::DirectUrl { .. } => (true, "builtin", "直链可直接添加到 QW 下载"),
        DetectedInput::Video { site, url, .. } => {
            let entry = {
                let mut e = HistoryEntry::new(SOURCE_VIDEO, site.key(), url, "");
                e.detail = text.trim().chars().take(300).collect();
                e
            };
            if let Some(saved) = record_history(entry) {
                history_saved = Some(saved);
            }
            if *site == detect::VideoSite::Bilibili {
                (
                    true,
                    "ghost",
                    "哔哩哔哩链接交给 QW Ghost 解析器链（bili_pack + FFmpeg 合轨）下载",
                )
            } else {
                (
                    false,
                    "",
                    "该视频平台解析器（YunX VideoParseService 8 平台）尚未合入 Rust 层；已合入链接识别与历史记录",
                )
            }
        }
        DetectedInput::CloudShare {
            platform,
            share_id,
            pwd,
            url,
            ..
        } => {
            let entry = {
                let mut e = HistoryEntry::new(SOURCE_DRIVE, platform.key(), url, "");
                e.pwd = pwd.clone().unwrap_or_default();
                e.detail = format!("shareId={share_id}");
                e
            };
            if let Some(saved) = record_history(entry) {
                history_saved = Some(saved);
            }
            (
                false,
                "",
                "网盘直链解析 Provider 尚未接入（YunX 原版 CloudProviderRegistry 亦为空注册表）；已解析分享 ID / 提取码并记录历史",
            )
        }
        DetectedInput::C139Kouling { .. }
        | DetectedInput::XunleiKouling { .. }
        | DetectedInput::StarSeaCommand { .. } => (
            false,
            "",
            "口令解析需要联网换取分享链接，尚未合入 Rust 层；已识别口令类型",
        ),
        DetectedInput::Unrecognized { .. } => (false, "", "未识别到可解析的链接或口令"),
    };
    json!({
        "ok": true,
        "input": input.to_json(),
        "history": history_saved.unwrap_or(Value::Null),
        "support": {
            "downloadable": downloadable,
            "engine": engine,
            "message": message,
        }
    })
}

/// 用解析结果生成一个命名建议（详细命名预览，供 UI「命名工具」调用）。
pub fn naming_preview_json(platform_key: &str, title: &str, author: &str, author_id: &str) -> Value {
    let platform = detect::VideoSite::from_key(platform_key).unwrap_or(detect::VideoSite::Bilibili);
    let mut result = naming::VideoParseResult::new(platform, title);
    result.author = author.to_string();
    result.author_id = author_id.to_string();
    result.medias = vec![naming::VideoMedia::new(
        "https://example.invalid/video.mp4",
        naming::VideoMediaKind::Video,
        "video.mp4",
    )];
    let detailed = naming::detailed(&result);
    json!({
        "ok": true,
        "folderName": naming::folder_name(&result),
        "fileName": detailed.medias.first().map(|m| m.file_name.clone()).unwrap_or_default(),
    })
}

// ---------------------------------------------------------------------------
// 历史
// ---------------------------------------------------------------------------

fn record_history(entry: HistoryEntry) -> Option<Value> {
    let file = store_file("history.json");
    let mut entries = file.as_deref().map(store::load_history_store).unwrap_or_default();
    let saved = store::history_record(&mut entries, entry);
    if let Some(file) = file.as_deref() {
        if let Err(err) = store::save_history_store(file, &entries) {
            return Some(json!({"saved": false, "error": err, "entry": saved}));
        }
    }
    Some(json!({"saved": true, "entry": saved}))
}

pub fn history_list_json(query: &str, source_type: &str, platform: &str) -> Value {
    let entries = store_file("history.json")
        .as_deref()
        .map(store::load_history_store)
        .unwrap_or_default();
    let list = store::history_search(
        &entries,
        query,
        if source_type.trim().is_empty() {
            None
        } else {
            Some(source_type)
        },
        if platform.trim().is_empty() {
            None
        } else {
            Some(platform)
        },
    );
    ok_data(json!(list))
}

pub fn history_delete_json(ids: &[String]) -> Value {
    let Some(file) = store_file("history.json") else {
        return ok_data(json!({"deleted": 0}));
    };
    let mut entries = store::load_history_store(&file);
    let deleted = store::history_delete(&mut entries, ids);
    if let Err(err) = store::save_history_store(&file, &entries) {
        return fail(err);
    }
    ok_data(json!({"deleted": deleted}))
}

pub fn history_clear_json() -> Value {
    let Some(file) = store_file("history.json") else {
        return ok_data(json!({"cleared": true}));
    };
    if let Err(err) = store::save_history_store(&file, &[]) {
        return fail(err);
    }
    ok_data(json!({"cleared": true}))
}

// ---------------------------------------------------------------------------
// 收藏
// ---------------------------------------------------------------------------

pub fn bookmarks_list_json() -> Value {
    let store = store_file("bookmarks.json")
        .as_deref()
        .map(store::load_bookmark_store)
        .unwrap_or_else(BookmarkStore::new);
    ok_data(json!({
        "bookmarks": store.all(),
        "categories": store.categories(),
        "homePinned": store.home_pinned(),
    }))
}

pub fn bookmark_save_json(bookmark: Bookmark) -> Value {
    let file = store_file("bookmarks.json");
    let mut store = file
        .as_deref()
        .map(store::load_bookmark_store)
        .unwrap_or_else(BookmarkStore::new);
    let mut bookmark = bookmark;
    if bookmark.platform.trim().is_empty() {
        // 未给平台时按链接自动识别
        if let Some(platform) = detect::platform_of(&bookmark.link) {
            bookmark.platform = platform.key().to_string();
        }
    }
    let saved = store.save(bookmark);
    if let Some(file) = file.as_deref() {
        if let Err(err) = store::save_bookmark_store(file, &store) {
            return fail(err);
        }
    }
    ok_data(json!(saved))
}

pub fn bookmark_toggle_pin_json(id: i64, label: Option<&str>) -> Value {
    let file = store_file("bookmarks.json");
    let mut store = file
        .as_deref()
        .map(store::load_bookmark_store)
        .unwrap_or_else(BookmarkStore::new);
    let Some(saved) = store.toggle_home_pin(id, label) else {
        return fail("收藏不存在");
    };
    if let Some(file) = file.as_deref() {
        if let Err(err) = store::save_bookmark_store(file, &store) {
            return fail(err);
        }
    }
    ok_data(json!(saved))
}

pub fn bookmark_delete_json(id: i64) -> Value {
    let Some(file) = store_file("bookmarks.json") else {
        return ok_data(json!({"deleted": false}));
    };
    let mut store = store::load_bookmark_store(&file);
    let deleted = store.delete(id);
    if deleted {
        if let Err(err) = store::save_bookmark_store(&file, &store) {
            return fail(err);
        }
    }
    ok_data(json!({"deleted": deleted}))
}

// ---------------------------------------------------------------------------
// 账号
// ---------------------------------------------------------------------------

pub fn accounts_list_json(platform: Option<&str>) -> Value {
    let store = store_file("accounts.json")
        .as_deref()
        .map(store::load_account_store)
        .unwrap_or_else(AccountStore::default);
    let platform = platform.map(str::trim).filter(|p| !p.is_empty());
    ok_data(json!({"accounts": store.all(platform)}))
}

pub fn account_save_json(mut record: AccountRecord) -> Value {
    record.id = record.id.trim().to_string();
    record.platform = record.platform.trim().to_string();
    if record.id.is_empty() || record.platform.is_empty() {
        return fail("账号 id 与 platform 不能为空");
    }
    if record.updated_at <= 0 {
        record.updated_at = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_millis() as i64)
            .unwrap_or(0);
    }
    let file = store_file("accounts.json");
    let mut store = file
        .as_deref()
        .map(store::load_account_store)
        .unwrap_or_else(AccountStore::default);
    store.upsert(record);
    if let Some(file) = file.as_deref() {
        if let Err(err) = store::save_account_store(file, &store) {
            return fail(err);
        }
    }
    ok_data(json!({"saved": true}))
}

pub fn account_remove_json(id: &str) -> Value {
    let Some(file) = store_file("accounts.json") else {
        return ok_data(json!({"removed": false}));
    };
    let mut store = store::load_account_store(&file);
    let removed = store.remove(id);
    if removed {
        if let Err(err) = store::save_account_store(&file, &store) {
            return fail(err);
        }
    }
    ok_data(json!({"removed": removed}))
}

pub fn account_set_primary_json(id: &str) -> Value {
    let Some(file) = store_file("accounts.json") else {
        return ok_data(json!({"updated": false}));
    };
    let mut store = store::load_account_store(&file);
    if store.get(id).is_none() {
        return fail("账号不存在");
    }
    store.set_primary(id);
    if let Err(err) = store::save_account_store(&file, &store) {
        return fail(err);
    }
    ok_data(json!({"updated": true}))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn catalog_lists_ten_cloud_and_eight_video_platforms() {
        let cat = catalog_json();
        assert_eq!(cat["cloudPlatforms"].as_array().unwrap().len(), 10);
        assert_eq!(cat["videoSites"].as_array().unwrap().len(), 8);
        assert_eq!(cat["presetCategories"].as_array().unwrap().len(), 8);
    }

    #[test]
    fn detect_and_parse_json_envelope() {
        let out = detect_input_json("https://pan.quark.cn/s/abc123XYZ?pwd=qwer");
        assert_eq!(out["ok"], true);
        assert_eq!(out["input"]["kind"], "cloudShare");
        assert_eq!(out["input"]["platform"], "quark");
        assert_eq!(out["input"]["platformName"], "夸克网盘");
        assert_eq!(out["input"]["shareId"], "abc123XYZ");
        assert_eq!(out["input"]["pwd"], "qwer");

        let direct = parse_input_json("https://cdn.example.com/a/b%20c.zip");
        assert_eq!(direct["support"]["downloadable"], true);
        assert_eq!(direct["support"]["engine"], "builtin");
        assert_eq!(direct["input"]["fileName"], "b c.zip");

        let bili = parse_input_json("https://www.bilibili.com/video/BV1xx411c7mD");
        assert_eq!(bili["support"]["downloadable"], true);
        assert_eq!(bili["support"]["engine"], "ghost");
    }

    #[test]
    fn naming_preview_json_returns_detailed_name() {
        let out = naming_preview_json("bilibili", "标题", "UP 主", "42");
        assert_eq!(out["ok"], true);
        assert_eq!(out["folderName"].as_str().unwrap(), "bili_UP 主(@42)");
        assert!(out["fileName"].as_str().unwrap().ends_with("_video_1.mp4"));
    }
}
