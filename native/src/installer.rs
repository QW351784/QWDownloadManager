//! 安装 / 卸载底层：推荐目录、复制、快捷方式、注册表、卸载清理。
//!
//! 和管家 1.1 同一套结构：Inno 只负责把 Flutter Release 目录释放到临时目录，
//! 真正选目录、复制、写注册表、建快捷方式都由这里做；
//! Flutter 的 SetupApp 只负责画界面和轮询进度。

use serde_json::json;
use std::ffi::CString;
use std::fs;
use std::os::raw::{c_char, c_int};
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};

use crate::security;
use crate::update;

const APP_NAME: &str = "QW 多线程下载管理器";
const EXE_NAME: &str = "QWDownloadManager.exe";
const UNINST_EXE: &str = "QWDownloadManager-Uninstall.exe";
const VERSION: &str = "1.1.0";
const REG_UNINST: &str =
    r"HKCU\Software\Microsoft\Windows\CurrentVersion\Uninstall\QWDownloadManager";

fn to_c(v: serde_json::Value) -> *mut c_char {
    CString::new(v.to_string())
        .map(|c| c.into_raw())
        .unwrap_or(std::ptr::null_mut())
}

fn fail(msg: impl Into<String>) -> *mut c_char {
    to_c(json!({"success": false, "message": msg.into()}))
}

fn ok(msg: impl Into<String>, data: serde_json::Value) -> *mut c_char {
    to_c(json!({"success": true, "message": msg.into(), "data": data}))
}

struct Progress {
    copied: u64,
    total: u64,
    phase: String,
    file: String,
}

fn progress_cell() -> &'static Mutex<Progress> {
    static P: OnceLock<Mutex<Progress>> = OnceLock::new();
    P.get_or_init(|| {
        Mutex::new(Progress {
            copied: 0,
            total: 0,
            phase: String::new(),
            file: String::new(),
        })
    })
}

fn set_progress(copied: u64, total: u64, phase: &str, file: &str) {
    if let Ok(mut g) = progress_cell().lock() {
        g.copied = copied;
        g.total = total;
        g.phase = phase.to_string();
        g.file = file.to_string();
    }
}

fn count_files(dir: &Path) -> u64 {
    let mut n = 0u64;
    if let Ok(rd) = fs::read_dir(dir) {
        for e in rd.flatten() {
            let p = e.path();
            let Ok(meta) = fs::symlink_metadata(&p) else {
                continue;
            };
            if meta.file_type().is_symlink() {
                continue;
            }
            if meta.is_dir() {
                n += count_files(&p);
            } else if meta.is_file() {
                n += 1;
            }
        }
    }
    n
}

fn collect_files(
    src: &Path,
    dst: &Path,
    out: &mut Vec<(PathBuf, PathBuf, u64)>,
) -> Result<(), String> {
    fs::create_dir_all(dst).map_err(|e| format!("创建目录失败 {}: {e}", dst.display()))?;
    let rd = fs::read_dir(src).map_err(|e| format!("读取失败 {}: {e}", src.display()))?;
    for e in rd.flatten() {
        let p = e.path();
        let Some(name) = p.file_name().map(|n| n.to_owned()) else {
            continue;
        };
        let target = dst.join(&name);
        let Ok(meta) = fs::symlink_metadata(&p) else {
            continue;
        };
        if meta.file_type().is_symlink() {
            continue;
        }
        if meta.is_dir() {
            collect_files(&p, &target, out)?;
        } else if meta.is_file() {
            out.push((p, target, meta.len()));
        }
    }
    Ok(())
}

fn copy_tree(src: &Path, dst: &Path, copied: &mut u64, bytes: &mut u64) -> Result<(), String> {
    let mut files = Vec::new();
    collect_files(src, dst, &mut files)?;
    let total = files.len() as u64;
    for (i, (p, target, size)) in files.iter().enumerate() {
        if let Some(parent) = target.parent() {
            fs::create_dir_all(parent)
                .map_err(|e| format!("创建目录失败 {}: {e}", parent.display()))?;
        }
        fs::copy(p, target).map_err(|e| format!("复制失败 {}: {e}", p.display()))?;
        *copied += 1;
        *bytes += *size;
        let name = p
            .file_name()
            .map(|n| n.to_string_lossy().to_string())
            .unwrap_or_default();
        set_progress(i as u64 + 1, total, "正在写入文件", &name);
    }
    Ok(())
}

fn desktop_dirs() -> Vec<PathBuf> {
    let mut v = Vec::new();
    // 注意：%PUBLIC% 是 C:\Users\Public，不是桌面。以前直接把 .lnk 写进
    // Public 根目录，第一个存在的目录就 break，真正的 Desktop 根本没轮到，
    // 结果就是「安装成功但没有桌面快捷方式」。这里全部指向 Public\Desktop。
    if let Ok(p) = std::env::var("PUBLIC") {
        if !p.trim().is_empty() {
            v.push(PathBuf::from(p).join("Desktop"));
        }
    }
    if let Ok(sd) = std::env::var("SystemDrive") {
        if !sd.trim().is_empty() {
            v.push(PathBuf::from(format!("{sd}\\Users\\Public\\Desktop")));
        }
    }
    v.push(PathBuf::from(r"C:\Users\Public\Desktop"));
    if let Ok(up) = std::env::var("USERPROFILE") {
        if !up.trim().is_empty() {
            v.push(PathBuf::from(format!("{up}\\Desktop")));
        }
    }
    for script in [
        "[Environment]::GetFolderPath('Desktop')",
        "[Environment]::ExpandEnvironmentVariables((Get-ItemProperty 'HKCU:\\Software\\Microsoft\\Windows\\CurrentVersion\\Explorer\\User Shell Folders').Desktop)",
    ] {
        if let Ok(o) = std::process::Command::new("powershell")
            .args(["-NoProfile", "-NonInteractive", "-Command", script])
            .output()
        {
            let p = String::from_utf8_lossy(&o.stdout).trim().to_string();
            if !p.is_empty() {
                let pb = PathBuf::from(&p);
                if !v.contains(&pb) {
                    v.push(pb);
                }
            }
        }
    }
    v
}

fn make_shortcut(lnk: &Path, target: &Path, workdir: &Path, desc: &str) -> Result<(), String> {
    let lnk_s = lnk.to_string_lossy().replace('\'', "''");
    let tgt_s = target.to_string_lossy().replace('\'', "''");
    let wd_s = workdir.to_string_lossy().replace('\'', "''");
    let desc_s = desc.replace('\'', "''");
    let script = format!(
        "$ws=New-Object -ComObject WScript.Shell;\
         $s=$ws.CreateShortcut('{lnk_s}');\
         $s.TargetPath='{tgt_s}';\
         $s.WorkingDirectory='{wd_s}';\
         $s.IconLocation='{tgt_s},0';\
         $s.Description='{desc_s}';\
         $s.Save()"
    );
    let out = std::process::Command::new("powershell")
        .args(["-NoProfile", "-NonInteractive", "-Command", &script])
        .output()
        .map_err(|e| format!("启动 PowerShell 失败：{e}"))?;
    if out.status.success() {
        Ok(())
    } else {
        Err(String::from_utf8_lossy(&out.stderr).trim().to_string())
    }
}

fn reg_set(key: &str, name: &str, value: &str) {
    let _ = std::process::Command::new("reg")
        .args(["add", key, "/v", name, "/t", "REG_SZ", "/d", value, "/f"])
        .output();
}

fn reg_del(key: &str, name: &str) {
    let _ = std::process::Command::new("reg")
        .args(["delete", key, "/v", name, "/f"])
        .output();
}

fn is_blocked_dir(path: &Path) -> bool {
    if !path.is_absolute() {
        return true;
    }
    if path
        .components()
        .any(|c| matches!(c, std::path::Component::ParentDir))
    {
        return true;
    }
    let first = path
        .components()
        .find_map(|c| {
            if let std::path::Component::Normal(s) = c {
                Some(s.to_string_lossy().to_uppercase())
            } else {
                None
            }
        })
        .unwrap_or_default();
    matches!(
        first.as_str(),
        "WINDOWS"
            | "PROGRAMDATA"
            | "$RECYCLE.BIN"
            | "SYSTEM VOLUME INFORMATION"
            | "BOOT"
            | "EFI"
            | "RECOVERY"
    )
}

fn run_cmd(program: &str, args: &[&str]) -> Option<String> {
    let out = std::process::Command::new(program)
        .args(args)
        .output()
        .ok()?;
    Some(String::from_utf8_lossy(&out.stdout).to_string())
}

/// 推荐安装位置：优先 NVMe，再 SSD，再 HDD；同档非系统盘、剩余空间大的优先。
/// 返回盘符根目录（例如 `D:\`），由 Flutter 再拼 `QWDownloadManager`。
#[no_mangle]
pub extern "C" fn qw_recommend_install_dir() -> *mut c_char {
    if !cfg!(windows) {
        return fail("推荐目录仅支持 Windows");
    }
    let script = r#"Get-Volume | Where-Object {$_.DriveLetter} | ForEach-Object { $v=$_; try { $p=Get-Partition -DriveLetter $v.DriveLetter; $d=Get-PhysicalDisk -DeviceNumber $p.DiskNumber; [pscustomobject]@{Letter=$v.DriveLetter;Free=[double]$v.SizeRemaining;Media=[string]$d.MediaType;Bus=[string]$d.BusType;Model=[string]$d.FriendlyName} } catch {} } | ConvertTo-Json -Compress"#;
    let raw = run_cmd(
        "powershell",
        &["-NoProfile", "-NonInteractive", "-Command", script],
    )
    .unwrap_or_default();
    let v: serde_json::Value = serde_json::from_str(raw.trim()).unwrap_or(serde_json::Value::Null);
    let list = match v {
        serde_json::Value::Array(a) => a,
        serde_json::Value::Object(_) => vec![v],
        _ => Vec::new(),
    };
    let system = std::env::var("SystemDrive")
        .unwrap_or_else(|_| "C:".into())
        .to_uppercase();
    let mut cands: Vec<(String, f64, String, String)> = Vec::new();
    for item in list {
        let letter = item.get("Letter").and_then(|x| x.as_str()).unwrap_or("");
        if letter.is_empty() {
            continue;
        }
        let free = item.get("Free").and_then(|x| x.as_f64()).unwrap_or(0.0) / 1073741824.0;
        let media = item
            .get("Media")
            .and_then(|x| x.as_str())
            .unwrap_or("")
            .to_string();
        let bus = item.get("Bus").and_then(|x| x.as_str()).unwrap_or("");
        let media = if bus.to_uppercase().contains("NVME") && !media.to_uppercase().contains("NVME")
        {
            format!("{media}/NVMe")
        } else {
            media
        };
        let model = item
            .get("Model")
            .and_then(|x| x.as_str())
            .unwrap_or("")
            .to_string();
        cands.push((format!("{letter}:\\"), free, media, model));
    }
    if cands.is_empty() {
        return ok(
            "推荐安装位置",
            json!({"path": "C:\\", "reason": "没有读到磁盘信息，回退系统盘", "candidates": []}),
        );
    }
    let rank = |c: &(String, f64, String, String)| -> (u8, u8, f64) {
        let m = c.2.to_uppercase();
        let tier = if m.contains("NVME") {
            0u8
        } else if m.contains("SSD") {
            1
        } else {
            2
        };
        let is_sys =
            c.0.to_uppercase().starts_with(&system) || c.0.to_uppercase().starts_with("C:");
        (tier, if is_sys { 1 } else { 0 }, -(c.1))
    };
    cands.sort_by(|a, b| {
        let ra = rank(a);
        let rb = rank(b);
        ra.0.cmp(&rb.0)
            .then(ra.1.cmp(&rb.1))
            .then(rb.2.partial_cmp(&ra.2).unwrap_or(std::cmp::Ordering::Equal))
    });
    let best = cands.first().unwrap();
    let reason = format!(
        "{}（{} {}，剩余 {:.1} GB{}）",
        best.0,
        if best.2.is_empty() {
            "磁盘"
        } else {
            best.2.as_str()
        },
        best.3,
        best.1,
        if best.0.to_uppercase().starts_with("C:") {
            "，系统盘"
        } else {
            ""
        }
    );
    ok(
        "推荐安装位置",
        json!({"path": best.0, "reason": reason, "candidates": cands.iter().map(|c| json!({"path": c.0, "free_gb": c.1, "media": c.2, "model": c.3})).collect::<Vec<_>>() }),
    )
}

#[no_mangle]
pub extern "C" fn qw_install_progress() -> *mut c_char {
    let (c, t, ph, f) = progress_cell()
        .lock()
        .map(|g| (g.copied, g.total, g.phase.clone(), g.file.clone()))
        .unwrap_or((0, 0, String::new(), String::new()));
    ok(
        "进度",
        json!({"copied": c, "total": t, "phase": ph, "file": f}),
    )
}

#[no_mangle]
pub extern "C" fn qw_install_precheck(src: *const c_char) -> *mut c_char {
    if src.is_null() {
        return fail("参数为空");
    }
    let root =
        PathBuf::from(unsafe { std::ffi::CStr::from_ptr(src).to_string_lossy().to_string() });
    let mut missing = Vec::new();
    for need in [EXE_NAME, "flutter_windows.dll", "qwget_core.dll", "data"] {
        if !root.join(need).exists() {
            missing.push(need.to_string());
        }
    }
    ok(
        if missing.is_empty() {
            "环境完整"
        } else {
            "环境不完整"
        },
        json!({"ok": missing.is_empty(), "missing": missing, "src": root}),
    )
}

#[no_mangle]
pub extern "C" fn qw_install_run(
    src: *const c_char,
    dst: *const c_char,
    desktop_icon: c_int,
    autostart: c_int,
    auto_update: c_int,
    asset_time: *const c_char,
) -> *mut c_char {
    if src.is_null() || dst.is_null() {
        return fail("参数为空");
    }
    if !cfg!(windows) {
        return fail("安装流程仅支持 Windows");
    }
    let from =
        PathBuf::from(unsafe { std::ffi::CStr::from_ptr(src).to_string_lossy().to_string() });
    let to = PathBuf::from(unsafe { std::ffi::CStr::from_ptr(dst).to_string_lossy().to_string() });
    if !from.is_dir() {
        return fail("安装源目录不存在");
    }
    if is_blocked_dir(&to) {
        return fail("安装路径不合法：必须是绝对路径，且不能装到系统目录或盘符根目录");
    }
    if to.exists() && !to.is_dir() {
        return fail("安装目标已存在但不是目录");
    }
    let total = count_files(&from);
    set_progress(0, total, "正在校验安装文件", "");
    let mut warnings: Vec<String> = Vec::new();

    if to.join(EXE_NAME).exists() {
        // 安装向导自己也叫 QWDownloadManager.exe（从临时目录启动），
        // 不能无差别 /IM，否则会把自己杀掉。按 PID 排除当前进程。
        let pid = std::process::id().to_string();
        let _ = std::process::Command::new("taskkill")
            .args(["/F", "/IM", EXE_NAME, "/FI", &format!("PID ne {pid}")])
            .output();
        std::thread::sleep(std::time::Duration::from_millis(500));
        warnings.push("检测到已有安装，已按覆盖升级处理（用户数据保留）".into());
    }

    let mut copied = 0u64;
    let mut bytes = 0u64;
    set_progress(0, total, "正在写入文件", "");
    if let Err(e) = copy_tree(&from, &to, &mut copied, &mut bytes) {
        return fail(e);
    }

    set_progress(total, total, "正在创建快捷方式", "");
    let exe = to.join(EXE_NAME);
    if let Ok(appdata) = std::env::var("APPDATA") {
        let start = Path::new(&appdata)
            .join("Microsoft\\Windows\\Start Menu\\Programs")
            .join(APP_NAME);
        let _ = fs::create_dir_all(&start);
        if let Err(e) = make_shortcut(&start.join(format!("{APP_NAME}.lnk")), &exe, &to, APP_NAME) {
            warnings.push(format!("开始菜单快捷方式失败：{e}"));
        }
    }

    if desktop_icon != 0 {
        let mut made = false;
        for dir in desktop_dirs() {
            if !dir.exists() {
                continue;
            }
            if make_shortcut(&dir.join(format!("{APP_NAME}.lnk")), &exe, &to, APP_NAME).is_ok() {
                made = true;
                break;
            }
        }
        if !made {
            warnings.push("桌面快捷方式没建成（没有可写桌面目录）".into());
        }
    }

    if autostart != 0 {
        reg_set(
            r"HKCU\Software\Microsoft\Windows\CurrentVersion\Run",
            "QWDownloadManager",
            &format!("\"{}\"", exe.display()),
        );
    }

    let uninst = to.join(UNINST_EXE);
    let uninst_cmd = if uninst.exists() {
        format!("\"{}\"", uninst.display())
    } else {
        format!("\"{}\" --uninstall", exe.display())
    };
    for (name, value) in [
        ("DisplayName", APP_NAME.to_string()),
        ("DisplayVersion", VERSION.to_string()),
        ("DisplayIcon", exe.to_string_lossy().to_string()),
        ("InstallLocation", to.to_string_lossy().to_string()),
        ("UninstallString", uninst_cmd),
        ("Publisher", "QW".to_string()),
    ] {
        reg_set(REG_UNINST, name, &value);
    }
    let _ = std::process::Command::new("reg")
        .args([
            "add",
            REG_UNINST,
            "/v",
            "NoModify",
            "/t",
            "REG_DWORD",
            "/d",
            "1",
            "/f",
        ])
        .output();

    // 安装界面上的自动更新开关落到 HKCU；同版本重发靠发布时间基线判断，
    // 所以这次安装包的发布时间也要记下来（没传就写当前时间）。
    update::set_autoupdate(auto_update != 0);
    let stamp = if asset_time.is_null() {
        String::new()
    } else {
        unsafe {
            std::ffi::CStr::from_ptr(asset_time)
                .to_string_lossy()
                .to_string()
        }
    };
    update::write_baseline(&stamp);

    ok(
        "安装完成",
        json!({"path": to.to_string_lossy(), "copied": copied, "bytes": bytes, "warnings": warnings, "auto_update": auto_update != 0}),
    )
}

fn kill_holders(dir: &Path) {
    if !cfg!(windows) {
        return;
    }
    let self_pid = std::process::id();
    let self_name = std::env::current_exe()
        .ok()
        .and_then(|p| p.file_name().map(|n| n.to_string_lossy().to_string()))
        .unwrap_or_default();
    for img in [EXE_NAME, "QWDownloadManager-Setup.exe", UNINST_EXE] {
        if img.eq_ignore_ascii_case(&self_name) {
            continue;
        }
        let _ = std::process::Command::new("taskkill")
            .args(["/F", "/IM", img])
            .output();
    }
    let d = dir.to_string_lossy().to_string();
    let script = format!(
        "$d='{d}'; Get-Process | ForEach-Object {{ $p=$_; try {{ if ($p.Modules | Where-Object {{ $_.FileName -like \"$d*\" }}) {{ $p.Id }} }} catch {{}} }}"
    );
    if let Ok(out) = std::process::Command::new("powershell")
        .args(["-NoProfile", "-WindowStyle", "Hidden", "-Command", &script])
        .output()
    {
        for line in String::from_utf8_lossy(&out.stdout).lines() {
            if let Ok(pid) = line.trim().parse::<u32>() {
                if pid != self_pid {
                    let _ = std::process::Command::new("taskkill")
                        .args(["/F", "/PID", &pid.to_string()])
                        .output();
                }
            }
        }
    }
}

fn remove_tree(path: &Path, removed: &mut u64) {
    let Ok(rd) = fs::read_dir(path) else {
        let _ = fs::remove_file(path);
        return;
    };
    for e in rd.flatten() {
        let p = e.path();
        let Ok(meta) = fs::symlink_metadata(&p) else {
            continue;
        };
        if meta.file_type().is_symlink() {
            let _ = fs::remove_dir(&p);
        } else if meta.is_dir() {
            remove_tree(&p, removed);
        } else {
            if fs::remove_file(&p).is_ok() {
                *removed += 1;
            } else {
                let _ = std::process::Command::new("attrib")
                    .args(["-R", "-H", "-S", &p.to_string_lossy()])
                    .output();
                if fs::remove_file(&p).is_ok() {
                    *removed += 1;
                }
            }
        }
    }
    let _ = fs::remove_dir(path);
}

#[no_mangle]
pub extern "C" fn qw_uninstall_run(
    app_dir: *const c_char,
    keep_config: c_int,
    pwd: *const c_char,
) -> *mut c_char {
    if app_dir.is_null() {
        return fail("参数为空");
    }
    if !cfg!(windows) {
        return fail("卸载流程仅支持 Windows");
    }
    let pass = if pwd.is_null() {
        String::new()
    } else {
        unsafe { std::ffi::CStr::from_ptr(pwd).to_string_lossy().to_string() }
    };
    if let Err(msg) = security::check_uninstall_pwd(&pass) {
        return fail(msg);
    }
    let requested = PathBuf::from(unsafe {
        std::ffi::CStr::from_ptr(app_dir)
            .to_string_lossy()
            .to_string()
    });
    let app = std::env::current_exe()
        .ok()
        .and_then(|p| p.parent().map(|d| d.to_path_buf()))
        .filter(|d| d.join(EXE_NAME).exists())
        .unwrap_or(requested);
    if app.parent().is_none() || !app.join(EXE_NAME).exists() {
        return fail("目标不是本程序的安装目录，已拒绝卸载");
    }
    let app = app.canonicalize().unwrap_or(app);
    kill_holders(&app);
    std::thread::sleep(std::time::Duration::from_millis(900));

    let mut removed = 0u64;
    for _ in 0..3 {
        if !app.exists() {
            break;
        }
        remove_tree(&app, &mut removed);
        if app.exists() {
            std::thread::sleep(std::time::Duration::from_millis(350));
        }
    }

    if keep_config == 0 {
        if let Ok(appdata) = std::env::var("APPDATA") {
            let cfg = Path::new(&appdata).join("QWDownloadManager");
            if cfg.exists() {
                remove_tree(&cfg, &mut removed);
            }
        }
        if let Ok(local) = std::env::var("LOCALAPPDATA") {
            let cfg = Path::new(&local).join("QWDownloadManager");
            if cfg.exists() {
                remove_tree(&cfg, &mut removed);
            }
        }
    }

    if let Ok(appdata) = std::env::var("APPDATA") {
        let start = Path::new(&appdata)
            .join("Microsoft\\Windows\\Start Menu\\Programs")
            .join(APP_NAME);
        let _ = fs::remove_dir_all(&start);
    }
    for dir in desktop_dirs() {
        let _ = fs::remove_file(dir.join(format!("{APP_NAME}.lnk")));
    }

    reg_del(
        r"HKCU\Software\Microsoft\Windows\CurrentVersion\Run",
        "QWDownloadManager",
    );
    let _ = std::process::Command::new("reg")
        .args(["delete", REG_UNINST, "/f"])
        .output();
    let _ = std::process::Command::new("reg")
        .args([
            "delete",
            r"HKCU\Software\Microsoft\Windows\CurrentVersion\Uninstall\QWDownloadManager_is1",
            "/f",
        ])
        .output();

    if app.exists() {
        let self_exe = std::env::current_exe().unwrap_or_default();
        let pstr = app.to_string_lossy().to_string();
        let safe = !pstr
            .chars()
            .any(|c| matches!(c, '"' | '%' | '^' | '&' | '|' | '<' | '>'));
        if safe {
            let line = format!("cmd /c rmdir /s /q \"{pstr}\"");
            reg_set(
                r"HKCU\Software\Microsoft\Windows\CurrentVersion\RunOnce",
                "QWDownloadManagerCleanup",
                &line,
            );
        }
        let line = format!(
            r#"ping -n 3 127.0.0.1 >nul & del /f /q "{}" & rmdir /s /q "{}""#,
            self_exe.display(),
            app.display()
        );
        let _ = std::process::Command::new("cmd")
            .args(["/c", line.as_str()])
            .output();
    }

    ok(
        "卸载完成",
        json!({"removed_files": removed, "kept_config": keep_config != 0}),
    )
}

fn is_elevated() -> bool {
    if !cfg!(windows) {
        return true;
    }
    run_cmd("whoami", &["/groups"])
        .map(|t| t.contains("S-1-16-12288") || t.contains("S-1-16-16384"))
        .unwrap_or(false)
}

#[no_mangle]
pub extern "C" fn qw_ensure_elevated(mode: c_int) -> *mut c_char {
    if is_elevated() {
        return ok(
            "已是管理员权限",
            json!({"elevated": true, "relaunching": false}),
        );
    }
    if !cfg!(windows) {
        return ok(
            "非 Windows，无需提权",
            json!({"elevated": true, "relaunching": false}),
        );
    }
    let exe = std::env::current_exe().unwrap_or_default();
    let mode_arg = if mode != 0 { "--uninstall" } else { "--setup" };
    // 安装向导可能是从自动更新带 --dir=/--asset-time/--silent 起来的，
    // 提权重开时必须把这些参数原样带过去，否则会丢安装目录和更新基线。
    let mut args: Vec<String> = std::env::args()
        .skip(1)
        .filter(|a| a != "--elevated")
        .collect();
    if !args.iter().any(|a| a == "--setup" || a == "--uninstall") {
        args.insert(0, mode_arg.to_string());
    }
    args.push("--elevated".into());
    let arg_list = args
        .iter()
        .map(|a| format!("'{}'", a.replace('\'', "''")))
        .collect::<Vec<_>>()
        .join(",");
    let script = format!(
        "Start-Process -FilePath '{}' -ArgumentList @({arg_list}) -Verb RunAs",
        exe.display().to_string().replace('\'', "''")
    );
    let launched = std::process::Command::new("powershell")
        .args(["-NoProfile", "-WindowStyle", "Hidden", "-Command", &script])
        .output()
        .map(|o| o.status.success())
        .unwrap_or(false);
    ok(
        if launched {
            "正在请求管理员权限"
        } else {
            "用户取消了管理员授权"
        },
        json!({"elevated": false, "relaunching": launched}),
    )
}

#[no_mangle]
pub extern "C" fn qw_system_theme() -> *mut c_char {
    let mut dark = false;
    if cfg!(windows) {
        if let Some(t) = run_cmd(
            "reg",
            &[
                "query",
                r"HKCU\Software\Microsoft\Windows\CurrentVersion\Themes\Personalize",
                "/v",
                "AppsUseLightTheme",
            ],
        ) {
            if let Some(pos) = t.find("REG_DWORD") {
                let tail = t[pos..].trim();
                if let Some(v) = tail.split_whitespace().nth(1) {
                    dark = v.trim() == "0x0";
                }
            }
        }
    }
    ok("系统主题", json!({"dark": dark}))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn blocks_parent_and_system_paths() {
        assert!(is_blocked_dir(Path::new(r"C:\Users\Public\..\Windows")));
        assert!(is_blocked_dir(Path::new(r"C:\Windows\Temp\QW")));
        let normal = if cfg!(windows) {
            Path::new(r"D:\QWDownloadManager")
        } else {
            Path::new("/tmp/QWDownloadManager")
        };
        assert!(!is_blocked_dir(normal));
    }
}
