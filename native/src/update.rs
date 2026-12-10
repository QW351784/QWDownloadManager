//! 自动更新：GitHub Release 检查、安装包下载、更新开关与本地基线。

use serde_json::{json, Value};
use std::ffi::{CStr, CString};
use std::fs;
use std::os::raw::{c_char, c_int};
use std::path::PathBuf;
use std::time::{SystemTime, UNIX_EPOCH};

const REPO_DEFAULT: &str = "QW351784/QWDownloadManager";
const REG_KEY: &str = r"HKCU\Software\QWDownloadManager";
const VALUE: &str = "AutoUpdate";

fn to_c(v: Value) -> *mut c_char {
    CString::new(v.to_string())
        .map(|c| c.into_raw())
        .unwrap_or(std::ptr::null_mut())
}
fn cstr(p: *const c_char) -> String {
    if p.is_null() {
        return String::new();
    }
    unsafe { CStr::from_ptr(p).to_string_lossy().to_string() }
}
fn ok(msg: &str, data: Value) -> *mut c_char {
    to_c(json!({"success": true, "message": msg, "data": data}))
}
fn fail(msg: &str) -> *mut c_char {
    to_c(json!({"success": false, "message": msg}))
}

pub fn cfg_dir() -> PathBuf {
    crate::security::cfg_dir()
}

pub fn baseline_path() -> PathBuf {
    cfg_dir().join("update_baseline.txt")
}

pub fn write_baseline(stamp: &str) {
    let _ = fs::create_dir_all(cfg_dir());
    let s = if stamp.trim().is_empty() {
        now_secs().to_string()
    } else {
        stamp.trim().to_string()
    };
    let _ = fs::write(baseline_path(), s);
}

fn now_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

fn vtuple(s: &str) -> Vec<u64> {
    s.trim()
        .trim_start_matches('v')
        .split('.')
        .map(|p| {
            p.chars()
                .take_while(|c| c.is_ascii_digit())
                .collect::<String>()
        })
        .map(|p| p.parse::<u64>().unwrap_or(0))
        .collect()
}

fn newer(latest: &str, current: &str) -> bool {
    let (a, b) = (vtuple(latest), vtuple(current));
    for i in 0..a.len().max(b.len()) {
        let x = a.get(i).copied().unwrap_or(0);
        let y = b.get(i).copied().unwrap_or(0);
        if x != y {
            return x > y;
        }
    }
    false
}

#[no_mangle]
pub extern "C" fn qw_check_update(repo: *const c_char, current: *const c_char) -> *mut c_char {
    let repo = {
        let r = cstr(repo);
        if r.trim().is_empty() {
            REPO_DEFAULT.to_string()
        } else {
            r
        }
    };
    let current = cstr(current);
    let url = format!("https://api.github.com/repos/{repo}/releases/latest");
    let client = match reqwest::blocking::Client::builder()
        .user_agent("QWDownloadManager")
        .timeout(std::time::Duration::from_secs(12))
        .build()
    {
        Ok(c) => c,
        Err(e) => return fail(&format!("创建 HTTP 客户端失败：{e}")),
    };
    let resp = match client
        .get(&url)
        .header("Accept", "application/vnd.github+json")
        .send()
    {
        Ok(r) => r,
        Err(e) => return fail(&format!("检查更新失败：{e}")),
    };
    if !resp.status().is_success() {
        return fail(&format!("GitHub 返回 HTTP {}（可能限流）", resp.status()));
    }
    let v: Value = match resp.json() {
        Ok(v) => v,
        Err(e) => return fail(&format!("解析 Release 失败：{e}")),
    };
    let tag = v.get("tag_name").and_then(|x| x.as_str()).unwrap_or("");
    let html = v.get("html_url").and_then(|x| x.as_str()).unwrap_or("");
    let notes = v.get("body").and_then(|x| x.as_str()).unwrap_or("");
    let published = v.get("published_at").and_then(|x| x.as_str()).unwrap_or("");
    let assets = v.get("assets").and_then(|x| x.as_array());
    let mut setup_asset: Option<(&str, &str)> = None;
    let mut any_exe: Option<(&str, &str)> = None;
    if let Some(list) = assets {
        for a in list {
            let name = a.get("name").and_then(|x| x.as_str()).unwrap_or("");
            let dl = a
                .get("browser_download_url")
                .and_then(|x| x.as_str())
                .unwrap_or("");
            let at = a
                .get("updated_at")
                .or_else(|| a.get("created_at"))
                .and_then(|x| x.as_str())
                .unwrap_or("");
            if !name.to_ascii_lowercase().ends_with(".exe") || dl.is_empty() {
                continue;
            }
            if name.to_ascii_lowercase().contains("setup") && setup_asset.is_none() {
                setup_asset = Some((dl, at));
            } else if any_exe.is_none() {
                any_exe = Some((dl, at));
            }
        }
    }
    let (download_url, download_updated_at) = setup_asset.or(any_exe).unwrap_or(("", ""));
    ok(
        "检查完成",
        json!({
            "latest": tag,
            "current": current,
            "has_update": newer(tag, &current),
            "url": html,
            "download_url": download_url,
            "download_updated_at": download_updated_at,
            "notes": notes.chars().take(500).collect::<String>(),
            "published_at": published
        }),
    )
}

/// 只接受 GitHub 域名，避免任意 URL 变成“下载并执行”。
#[no_mangle]
pub extern "C" fn qw_download_update(url: *const c_char, dst: *const c_char) -> *mut c_char {
    let url = cstr(url);
    let dst = cstr(dst);
    if !(url.starts_with("https://github.com/")
        || url.starts_with("https://objects.githubusercontent.com/"))
    {
        return fail("更新地址不在允许的 GitHub 域名内");
    }
    if dst.is_empty() {
        return fail("保存路径为空");
    }
    let parent = PathBuf::from(&dst)
        .parent()
        .map(|p| p.to_path_buf())
        .unwrap_or_else(std::env::temp_dir);
    let _ = fs::create_dir_all(&parent);
    let client = match reqwest::blocking::Client::builder()
        .user_agent("QWDownloadManager")
        .timeout(std::time::Duration::from_secs(300))
        .build()
    {
        Ok(c) => c,
        Err(e) => return fail(&format!("创建下载客户端失败：{e}")),
    };
    let resp = match client.get(&url).send() {
        Ok(r) => r,
        Err(e) => return fail(&format!("下载失败：{e}")),
    };
    if !resp.status().is_success() {
        return fail(&format!("下载失败：HTTP {}", resp.status()));
    }
    let data = match resp.bytes() {
        Ok(b) => b,
        Err(e) => return fail(&format!("读取安装包失败：{e}")),
    };
    if data.len() < 1024 * 1024 {
        return fail("下载的安装包不完整");
    }
    if let Err(e) = fs::write(&dst, &data) {
        return fail(&format!("写入安装包失败：{e}"));
    }
    ok("下载完成", json!({"path": dst, "size": data.len()}))
}

fn reg_query() -> bool {
    if !cfg!(windows) {
        return true;
    }
    let out = std::process::Command::new("reg")
        .args(["query", REG_KEY, "/v", VALUE])
        .output();
    match out {
        Ok(o) if o.status.success() => {
            let t = String::from_utf8_lossy(&o.stdout);
            !t.to_ascii_lowercase().contains("0x0")
        }
        _ => true,
    }
}

pub fn set_autoupdate(on: bool) {
    if cfg!(windows) {
        let d = if on { "1" } else { "0" };
        let _ = std::process::Command::new("reg")
            .args([
                "add",
                REG_KEY,
                "/v",
                VALUE,
                "/t",
                "REG_DWORD",
                "/d",
                d,
                "/f",
            ])
            .output();
    }
}

#[no_mangle]
pub extern "C" fn qw_autoupdate_get() -> *mut c_char {
    ok("自动更新状态", json!({"enabled": reg_query()}))
}

#[no_mangle]
pub extern "C" fn qw_autoupdate_set(on: c_int) -> *mut c_char {
    if cfg!(windows) {
        let d = if on != 0 { "1" } else { "0" };
        let out = std::process::Command::new("reg")
            .args([
                "add",
                REG_KEY,
                "/v",
                VALUE,
                "/t",
                "REG_DWORD",
                "/d",
                d,
                "/f",
            ])
            .output();
        if let Ok(o) = out {
            if !o.status.success() {
                return fail(&String::from_utf8_lossy(&o.stderr).trim().to_string());
            }
        }
    }
    ok("自动更新状态", json!({"enabled": on != 0}))
}
