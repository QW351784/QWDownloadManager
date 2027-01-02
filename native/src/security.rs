//! 密码保护：与管家 1.1 同一套 PBKDF2-HMAC-SHA256 逻辑。
//!
//! 默认关闭；开启后卸载、关闭密码保护都要先验证。
//! 凭据写在 `%APPDATA%\QWDownloadManager\pwd.json`，配置开关写 config.json。

use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::ffi::{CStr, CString};
use std::fs;
use std::io::Write;
use std::os::raw::c_char;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU32, AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

const PBKDF2_ITER: u32 = 120_000;
const AUTH_TTL_SECS: u64 = 5;
static AUTH_UNTIL: AtomicU64 = AtomicU64::new(0);
static PWD_FAILS: AtomicU32 = AtomicU32::new(0);
static PWD_LOCK_UNTIL: AtomicU64 = AtomicU64::new(0);

fn now_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

pub fn cfg_dir() -> PathBuf {
    if let Ok(appdata) = std::env::var("APPDATA") {
        if !appdata.trim().is_empty() {
            return PathBuf::from(appdata).join("QWDownloadManager");
        }
    }
    std::env::temp_dir().join("QWDownloadManager")
}

fn pwd_path() -> PathBuf {
    cfg_dir().join("pwd.json")
}

fn config_path() -> PathBuf {
    cfg_dir().join("config.json")
}

fn load_config() -> Value {
    fs::read_to_string(config_path())
        .ok()
        .and_then(|s| serde_json::from_str(&s).ok())
        .unwrap_or_else(|| json!({}))
}

/// 原子写：临时文件写完并 sync_all 后再替换目标，避免崩溃/断电留下半截 JSON。
pub(crate) fn write_atomic(path: &std::path::Path, data: &[u8]) -> std::io::Result<()> {
    let parent = path.parent().map(std::path::Path::to_path_buf).unwrap_or_else(std::env::temp_dir);
    fs::create_dir_all(&parent)?;
    let name = path.file_name().and_then(|n| n.to_str()).unwrap_or("config");
    let tmp = parent.join(format!(".{name}.{}.tmp", std::process::id()));
    let mut file = fs::File::create(&tmp)?;
    file.write_all(data)?;
    file.sync_all()?;
    drop(file);
    if fs::rename(&tmp, path).is_err() {
        let _ = fs::remove_file(path);
        if let Err(e) = fs::rename(&tmp, path) {
            let _ = fs::remove_file(&tmp);
            return Err(e);
        }
    }
    Ok(())
}

fn save_config(v: &Value) {
    let _ = write_atomic(&config_path(), v.to_string().as_bytes());
}

fn pwd_enabled_flag() -> bool {
    load_config()
        .get("pwd_enabled")
        .and_then(|v| v.as_bool())
        .unwrap_or(false)
}

enum Pwd {
    V1 { salt: String, hash: String },
    V2 { salt: Vec<u8>, iter: u32, hash: Vec<u8> },
}

fn hex_of(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

fn unhex(s: &str) -> Option<Vec<u8>> {
    if s.len() % 2 != 0 || !s.chars().all(|c| c.is_ascii_hexdigit()) {
        return None;
    }
    (0..s.len() / 2)
        .map(|i| u8::from_str_radix(&s[i * 2..i * 2 + 2], 16).ok())
        .collect()
}

fn rand_bytes(n: usize) -> Vec<u8> {
    let mut v = vec![0u8; n];
    if getrandom::getrandom(&mut v).is_err() {
        let d = SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default();
        let seed = format!("{}:{}:{}", d.as_secs(), d.subsec_nanos(), std::process::id());
        let mut h = Sha256::new();
        h.update(seed.as_bytes());
        let out = h.finalize();
        for (i, b) in v.iter_mut().enumerate() {
            *b = out[i % out.len()];
        }
    }
    v
}

fn derive(salt: &[u8], pwd: &str, iter: u32) -> Vec<u8> {
    use hmac::Hmac;
    type HmacSha256 = Hmac<Sha256>;
    let mut out = [0u8; 32];
    pbkdf2::pbkdf2::<HmacSha256>(pwd.as_bytes(), salt, iter, &mut out).expect("32 字节输出长度合法");
    out.to_vec()
}

fn ct_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for i in 0..a.len() {
        diff |= a[i] ^ b[i];
    }
    diff == 0
}

fn read_pwd() -> Option<Pwd> {
    let text = fs::read_to_string(pwd_path()).ok()?;
    let v: Value = serde_json::from_str(&text).ok()?;
    let ver = v.get("v").and_then(|x| x.as_u64()).unwrap_or(1);
    if ver >= 2 {
        let salt = unhex(v.get("salt")?.as_str()?)?;
        let iter = v.get("iter").and_then(|x| x.as_u64()).unwrap_or(PBKDF2_ITER as u64) as u32;
        let hash = unhex(v.get("hash")?.as_str()?)?;
        if salt.is_empty() || hash.is_empty() || iter < 10_000 {
            return None;
        }
        Some(Pwd::V2 { salt, iter, hash })
    } else {
        let salt = v.get("salt")?.as_str()?.to_string();
        let hash = v.get("hash")?.as_str()?.to_string();
        if salt.is_empty() || hash.is_empty() {
            return None;
        }
        Some(Pwd::V1 { salt, hash })
    }
}

fn verify_pwd(rec: &Pwd, pwd: &str) -> bool {
    match rec {
        Pwd::V1 { salt, hash } => {
            let mut h = Sha256::new();
            h.update(salt.as_bytes());
            h.update(b"|qw|");
            h.update(pwd.as_bytes());
            let got = hex_of(&h.finalize());
            ct_eq(got.as_bytes(), hash.as_bytes())
        }
        Pwd::V2 { salt, iter, hash } => ct_eq(&derive(salt, pwd, *iter), hash),
    }
}

fn store_pwd(pwd: &str) -> Result<(), String> {
    let salt = rand_bytes(16);
    let hash = derive(&salt, pwd, PBKDF2_ITER);
    let body = json!({
        "v": 2, "algo": "pbkdf2-sha256", "iter": PBKDF2_ITER,
        "salt": hex_of(&salt), "hash": hex_of(&hash), "updated": now_secs(),
    });
    write_atomic(&pwd_path(), body.to_string().as_bytes()).map_err(|e| format!("写入失败: {e}"))
}

fn upgrade_if_legacy(rec: &Pwd, pwd: &str) {
    if matches!(rec, Pwd::V1 { .. }) && verify_pwd(rec, pwd) {
        let _ = store_pwd(pwd);
    }
}

fn set_enabled(on: bool) {
    let mut cfg = load_config();
    if let Some(m) = cfg.as_object_mut() {
        m.insert("pwd_enabled".into(), Value::Bool(on));
    }
    save_config(&cfg);
}

fn pwd_enabled() -> bool {
    pwd_enabled_flag() || read_pwd().is_some()
}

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

#[no_mangle]
pub extern "C" fn qw_password_state() -> *mut c_char {
    // 以前 enabled 和 has_password 各读一次 pwd.json；合并为一次磁盘读取。
    let has = read_pwd().is_some();
    let enabled = pwd_enabled_flag() || has;
    ok("密码状态", json!({"enabled": enabled, "has_password": has}))
}

#[no_mangle]
pub extern "C" fn qw_password_set(pwd: *const c_char) -> *mut c_char {
    let p = cstr(pwd);
    if p.trim().is_empty() {
        return fail("密码为空");
    }
    if p.chars().count() < 8 {
        return fail("密码至少 8 位（数字、字母都算一位）");
    }
    let had = read_pwd().is_some();
    if had && now_secs() > AUTH_UNTIL.load(Ordering::SeqCst) {
        return fail("修改密码前需要先验证旧密码");
    }
    match store_pwd(&p) {
        Ok(()) => {
            if had {
                AUTH_UNTIL.store(0, Ordering::SeqCst);
            }
            set_enabled(true);
            ok(if had { "密码已修改" } else { "密码已设置" }, json!({"enabled": true}))
        }
        Err(e) => fail(&e),
    }
}

#[no_mangle]
pub extern "C" fn qw_password_verify(pwd: *const c_char) -> *mut c_char {
    let p = cstr(pwd);
    let now = now_secs();
    if now < PWD_LOCK_UNTIL.load(Ordering::SeqCst) {
        return fail("密码错误次数过多，请 60 秒后再试");
    }
    match read_pwd() {
        Some(rec) => {
            if verify_pwd(&rec, &p) {
                upgrade_if_legacy(&rec, &p);
                AUTH_UNTIL.store(now + AUTH_TTL_SECS, Ordering::SeqCst);
                PWD_FAILS.store(0, Ordering::SeqCst);
                ok("验证通过", json!({"ok": true}))
            } else {
                let n = PWD_FAILS.fetch_add(1, Ordering::SeqCst) + 1;
                if n >= 5 {
                    PWD_FAILS.store(0, Ordering::SeqCst);
                    PWD_LOCK_UNTIL.store(now + 60, Ordering::SeqCst);
                    return fail("密码错误次数过多，已锁定 60 秒");
                }
                fail("密码错误")
            }
        }
        None => fail("尚未设置密码"),
    }
}

#[no_mangle]
pub extern "C" fn qw_password_clear() -> *mut c_char {
    let has = read_pwd().is_some();
    if pwd_enabled_flag() && !has {
        return fail("密码凭据已丢失，不能直接关闭密码保护；请重新安装后重置密码");
    }
    if has {
        if now_secs() > AUTH_UNTIL.load(Ordering::SeqCst) {
            return fail("关闭密码保护前需要先验证密码");
        }
        AUTH_UNTIL.store(0, Ordering::SeqCst);
    }
    let _ = fs::remove_file(pwd_path());
    set_enabled(false);
    ok("密码保护已关闭", json!({"enabled": false}))
}

/// 卸载闸门：已开启密码保护时，必须带正确密码。
pub fn check_uninstall_pwd(pwd: &str) -> Result<(), String> {
    if !pwd_enabled() {
        return Ok(());
    }
    match read_pwd() {
        None => Err("密码凭据丢失（pwd.json 被删除或损坏），已拒绝卸载；请重新安装后重置密码".into()),
        Some(rec) => {
            if pwd.trim().is_empty() {
                return Err("已开启密码保护，卸载前必须输入密码".into());
            }
            if verify_pwd(&rec, pwd) {
                upgrade_if_legacy(&rec, pwd);
                AUTH_UNTIL.store(0, Ordering::SeqCst);
                Ok(())
            } else {
                Err("密码错误，无法卸载".into())
            }
        }
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn password_roundtrip_and_wrong_password() {
        let dir = std::env::temp_dir().join(format!("qw-pwd-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        std::env::set_var("APPDATA", &dir);
        let _ = super::store_pwd("abcd1234");
        let rec = super::read_pwd().unwrap();
        assert!(super::verify_pwd(&rec, "abcd1234"));
        assert!(!super::verify_pwd(&rec, "wrongpass"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn atomic_write_replaces_without_leaving_temp() {
        let dir = std::env::temp_dir().join(format!("qw-atomic-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("config.json");
        super::write_atomic(&path, b"first").unwrap();
        super::write_atomic(&path, b"second").unwrap();
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "second");
        let leftovers: Vec<_> = std::fs::read_dir(&dir)
            .unwrap()
            .filter_map(|e| e.ok())
            .filter(|e| e.file_name().to_string_lossy().ends_with(".tmp"))
            .collect();
        assert!(leftovers.is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
