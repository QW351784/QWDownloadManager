//! 自动更新：GitHub Release 检查、安装包下载、更新开关与本地基线。

use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::ffi::{CStr, CString};
use std::fs;
use std::io::{Read, Write};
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
    let _ = crate::security::write_atomic(&baseline_path(), s.as_bytes());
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
        .map(|p| p.chars().take_while(|c| c.is_ascii_digit()).collect::<String>())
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
    let resp = match client.get(&url).header("Accept", "application/vnd.github+json").send() {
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
    let mut setup_asset: Option<(&str, &str, &str)> = None;
    let mut any_exe: Option<(&str, &str, &str)> = None;
    let mut sums_url: Option<&str> = None;
    if let Some(list) = assets {
        for a in list {
            let name = a.get("name").and_then(|x| x.as_str()).unwrap_or("");
            let dl = a.get("browser_download_url").and_then(|x| x.as_str()).unwrap_or("");
            let at = a
                .get("updated_at")
                .or_else(|| a.get("created_at"))
                .and_then(|x| x.as_str())
                .unwrap_or("");
            let lower = name.to_ascii_lowercase();
            if lower.starts_with("sha256sums") && dl.starts_with("https://github.com/") {
                sums_url = Some(dl);
                continue;
            }
            if !lower.ends_with(".exe") || dl.is_empty() {
                continue;
            }
            if lower.contains("setup") && setup_asset.is_none() {
                setup_asset = Some((dl, at, name));
            } else if any_exe.is_none() {
                any_exe = Some((dl, at, name));
            }
        }
    }
    let (download_url, download_updated_at, download_name) =
        setup_asset.or(any_exe).unwrap_or(("", "", ""));
    // Release 里同时上传 SHA256SUMS.txt 时，解析出安装包的期望哈希；
    // 没有则留空，下载完成后由调用方决定是否提示缺少校验值。
    let mut expected_sha = String::new();
    if let (Some(sums), false) = (sums_url, download_name.is_empty()) {
        if let Ok(r) = client
            .get(sums)
            .header("Accept", "application/octet-stream")
            .send()
        {
            if r.status().is_success() {
                if let Ok(t) = r.text() {
                    if let Some(h) = parse_sums(&t, download_name) {
                        expected_sha = h;
                    }
                }
            }
        }
    }
    ok(
        "检查完成",
        json!({
            "latest": tag,
            "current": current,
            "has_update": newer(tag, &current),
            "url": html,
            "download_url": download_url,
            "download_updated_at": download_updated_at,
            "sha256": expected_sha,
            "notes": notes.chars().take(500).collect::<String>(),
            "published_at": published
        }),
    )
}

/// 从 `SHA256SUMS*.txt` 里找指定文件的 64 位十六进制哈希。
/// 支持 `hash  name`、`hash *name`、`hash`（仅一个文件时）三种格式。
fn parse_sums(text: &str, file_name: &str) -> Option<String> {
    let want = file_name.trim().to_ascii_lowercase();
    let mut bare: Option<String> = None;
    for line in text.lines() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let mut parts = line.split_whitespace();
        let Some(hash) = parts.next() else { continue };
        if hash.len() != 64 || !hash.chars().all(|c| c.is_ascii_hexdigit()) {
            continue;
        }
        let name = match parts.next() {
            Some(n) => n.trim_start_matches('*').to_ascii_lowercase(),
            None => {
                if bare.is_none() {
                    bare = Some(hash.to_ascii_lowercase());
                }
                continue;
            }
        };
        if name == want || name.rsplit('/').next() == Some(want.as_str()) {
            return Some(hash.to_ascii_lowercase());
        }
    }
    bare
}

#[cfg(test)]
fn hex_sha256(data: &[u8]) -> String {
    let mut h = Sha256::new();
    h.update(data);
    h.finalize().iter().map(|b| format!("{b:02x}")).collect()
}

/// 只接受 GitHub 域名，避免任意 URL 变成“下载并执行”。
#[no_mangle]
pub extern "C" fn qw_download_update(url: *const c_char, dst: *const c_char) -> *mut c_char {
    let url = cstr(url);
    let dst = cstr(dst);
    if !(url.starts_with("https://github.com/") || url.starts_with("https://objects.githubusercontent.com/")) {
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
    let mut resp = match client.get(&url).send() {
        Ok(r) => r,
        Err(e) => return fail(&format!("下载失败：{e}")),
    };
    if !resp.status().is_success() {
        return fail(&format!("下载失败：HTTP {}", resp.status()));
    }
    let expected_len = resp.content_length();
    let dst_path = PathBuf::from(&dst);
    let name = dst_path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("update.exe");
    let tmp = parent.join(format!(".{name}.{}.part", std::process::id()));
    let mut file = match fs::File::create(&tmp) {
        Ok(f) => f,
        Err(e) => return fail(&format!("写入安装包失败：{e}")),
    };
    // 流式写入并同步计算 SHA-256：不再把整个安装包读进内存，也不做第二遍哈希。
    let mut hasher = Sha256::new();
    let mut buf = vec![0u8; 256 * 1024];
    let mut total: u64 = 0;
    loop {
        let n = match resp.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => n,
            Err(e) => {
                drop(file);
                let _ = fs::remove_file(&tmp);
                return fail(&format!("读取安装包失败：{e}"));
            }
        };
        if let Err(e) = file.write_all(&buf[..n]) {
            drop(file);
            let _ = fs::remove_file(&tmp);
            return fail(&format!("写入安装包失败：{e}"));
        }
        hasher.update(&buf[..n]);
        total += n as u64;
    }
    if total < 1024 * 1024 {
        drop(file);
        let _ = fs::remove_file(&tmp);
        return fail("下载的安装包不完整");
    }
    if let Some(len) = expected_len {
        if len != total {
            drop(file);
            let _ = fs::remove_file(&tmp);
            return fail("下载的安装包长度与服务器声明不一致");
        }
    }
    if let Err(e) = file.sync_all() {
        drop(file);
        let _ = fs::remove_file(&tmp);
        return fail(&format!("落盘安装包失败：{e}"));
    }
    drop(file);
    if fs::rename(&tmp, &dst_path).is_err() {
        // Windows 上 rename 不能直接覆盖已有文件；先移除旧包再原子替换。
        let _ = fs::remove_file(&dst_path);
        if let Err(e) = fs::rename(&tmp, &dst_path) {
            let _ = fs::remove_file(&tmp);
            return fail(&format!("替换安装包失败：{e}"));
        }
    }
    let digest: String = hasher.finalize().iter().map(|b| format!("{b:02x}")).collect();
    ok(
        "下载完成",
        json!({"path": dst, "size": total, "sha256": digest}),
    )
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

fn write_autoupdate(on: bool) -> Result<(), String> {
    if !cfg!(windows) {
        return Ok(());
    }
    let d = if on { "1" } else { "0" };
    match std::process::Command::new("reg")
        .args(["add", REG_KEY, "/v", VALUE, "/t", "REG_DWORD", "/d", d, "/f"])
        .output()
    {
        Ok(o) if o.status.success() => Ok(()),
        Ok(o) => Err(String::from_utf8_lossy(&o.stderr).trim().to_string()),
        Err(e) => Err(e.to_string()),
    }
}

pub fn set_autoupdate(on: bool) {
    let _ = write_autoupdate(on);
}

#[no_mangle]
pub extern "C" fn qw_autoupdate_get() -> *mut c_char {
    ok("自动更新状态", json!({"enabled": reg_query()}))
}

#[no_mangle]
pub extern "C" fn qw_autoupdate_set(on: c_int) -> *mut c_char {
    if let Err(e) = write_autoupdate(on != 0) {
        return fail(&e);
    }
    ok("自动更新状态", json!({"enabled": on != 0}))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_sums_matches_name_and_bare_hash() {
        let h = "a".repeat(64);
        let h2 = "b".repeat(64);
        let text = format!("{h2}  QWDownloadManager-Setup-1.1.0.exe\n{h} *SHA256SUMS.txt\n");
        assert_eq!(parse_sums(&text, "QWDownloadManager-Setup-1.1.0.exe").unwrap(), h2);
        assert_eq!(parse_sums(&format!("{h}  other.exe\n"), "other.exe").unwrap(), h);
        assert_eq!(parse_sums(&format!("{h}\n"), "anything.exe").unwrap(), h);
        assert_eq!(parse_sums("not a sums file\n", "x.exe"), None);
        assert_eq!(parse_sums(&text, "missing.exe"), None);
    }

    #[test]
    fn sha256_matches_known_vector() {
        assert_eq!(
            hex_sha256(b"abc"),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
    }
}
