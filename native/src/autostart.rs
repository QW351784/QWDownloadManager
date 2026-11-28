//! 开机自启动：写 HKCU 的 Run 项，不碰 HKLM，不需要管理员权限。
//!
//! 和管家同一套做法：注册值名固定，值内容指向当前 exe；
//! 关闭时删除这一条，不误删其它软件的自启动项。

use serde_json::json;
use std::ffi::CString;
use std::os::raw::{c_char, c_int};

#[cfg(windows)]
const RUN_KEY: &str = r"HKCU\Software\Microsoft\Windows\CurrentVersion\Run";
#[cfg(windows)]
const VALUE_NAME: &str = "QWDownloadManager";

fn to_c(v: serde_json::Value) -> *mut c_char {
    CString::new(v.to_string())
        .map(|c| c.into_raw())
        .unwrap_or(std::ptr::null_mut())
}

#[cfg(windows)]
fn query() -> bool {
    let Ok(out) = std::process::Command::new("reg")
        .args(["query", RUN_KEY, "/v", VALUE_NAME])
        .output()
    else {
        return false;
    };
    out.status.success() && String::from_utf8_lossy(&out.stdout).contains(VALUE_NAME)
}

#[cfg(not(windows))]
fn query() -> bool {
    false
}

#[cfg(windows)]
fn write(on: bool) -> Result<(), String> {
    if !on {
        let _ = std::process::Command::new("reg")
            .args(["delete", RUN_KEY, "/v", VALUE_NAME, "/f"])
            .output();
        return Ok(());
    }
    let exe = std::env::current_exe().map_err(|e| format!("拿不到当前程序路径：{e}"))?;
    let value = format!("\"{}\"", exe.display());
    let out = std::process::Command::new("reg")
        .args([
            "add",
            RUN_KEY,
            "/v",
            VALUE_NAME,
            "/t",
            "REG_SZ",
            "/d",
            &value,
            "/f",
        ])
        .output()
        .map_err(|e| format!("写注册表失败：{e}"))?;
    if out.status.success() {
        Ok(())
    } else {
        Err(String::from_utf8_lossy(&out.stderr).trim().to_string())
    }
}

#[cfg(not(windows))]
fn write(_on: bool) -> Result<(), String> {
    Ok(())
}

#[no_mangle]
pub extern "C" fn qw_autostart_get() -> *mut c_char {
    to_c(json!({"success": true, "enabled": query()}))
}

#[no_mangle]
pub extern "C" fn qw_autostart_set(on: c_int) -> *mut c_char {
    match write(on != 0) {
        Ok(()) => to_c(json!({"success": true, "enabled": on != 0})),
        Err(e) => to_c(json!({"success": false, "message": e, "enabled": query()})),
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn non_windows_autostart_is_safe_noop() {
        if !cfg!(windows) {
            assert!(!super::query());
            assert!(super::write(true).is_ok());
        }
    }
}
