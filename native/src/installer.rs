//! 安装 / 卸载底层：推荐目录、清单校验、并行复制、快捷方式、注册表、卸载清理。
//!
//! 与管家 1.4 同一套结构：安装包外壳只负责把 Flutter Release 目录释放到临时目录，
//! 真正选目录、校验完整性、复制、写注册表、建快捷方式、清理残留都由这里做；
//! Flutter 的 SetupApp 只负责画界面和轮询进度。

use rayon::prelude::*;
use serde_json::json;
use sha2::{Digest, Sha256};
use std::ffi::CString;
use std::fs;
use std::io::Read;
use std::os::raw::{c_char, c_int};
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

use crate::security;
use crate::update;

const APP_NAME: &str = "QW 多线程下载管理器";
const EXE_NAME: &str = "QWDownloadManager.exe";
const SETUP_EXE: &str = "QWDownloadManager-Setup.exe";
const UNINST_EXE: &str = "QWDownloadManager-Uninstall.exe";
const VERSION: &str = "1.1.0";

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

fn cstr(p: *const c_char) -> String {
    if p.is_null() {
        return String::new();
    }
    unsafe { std::ffi::CStr::from_ptr(p).to_string_lossy().to_string() }
}

fn cmd(program: &str) -> Command {
    let mut c = Command::new(program);
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        c.creation_flags(0x0800_0000); // CREATE_NO_WINDOW
    }
    c
}

fn is_reparse(meta: &fs::Metadata) -> bool {
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        (meta.file_attributes() & 0x400) != 0
    }
    #[cfg(not(windows))]
    {
        meta.file_type().is_symlink()
    }
}

fn sha256_file(path: &Path) -> Result<String, String> {
    let mut f = fs::File::open(path).map_err(|e| format!("读取失败：{e}"))?;
    let mut h = Sha256::new();
    let mut buf = vec![0u8; 256 * 1024];
    loop {
        let n = f.read(&mut buf).map_err(|e| format!("读取失败：{e}"))?;
        if n == 0 {
            break;
        }
        h.update(&buf[..n]);
    }
    Ok(h.finalize().iter().map(|b| format!("{b:02x}")).collect())
}

#[derive(Clone, Default)]
struct Progress {
    overall: f64,
    copied: u64,
    total: u64,
    phase: String,
    file: String,
}

fn progress_cell() -> &'static Mutex<Progress> {
    static P: OnceLock<Mutex<Progress>> = OnceLock::new();
    P.get_or_init(|| Mutex::new(Progress::default()))
}

fn set_progress(overall: f64, phase: &str, file: &str, done: u64, total: u64) {
    if let Ok(mut g) = progress_cell().lock() {
        g.overall = overall.clamp(0.0, 1.0).max(g.overall);
        g.phase = phase.to_string();
        g.file = file.to_string();
        g.copied = done;
        g.total = total;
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
            if meta.file_type().is_symlink() || is_reparse(&meta) {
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

fn kill_image_except_current(image: &str) {
    if !cfg!(windows) {
        return;
    }
    let self_name = std::env::current_exe()
        .ok()
        .and_then(|p| p.file_name().map(|n| n.to_string_lossy().to_string()))
        .unwrap_or_default();
    let pid = std::process::id().to_string();
    if image.eq_ignore_ascii_case(&self_name) {
        let _ = cmd("taskkill")
            .args(["/F", "/FI", &format!("PID ne {pid}"), "/IM", image])
            .output();
    } else {
        let _ = cmd("taskkill").args(["/F", "/IM", image]).output();
    }
}

fn collect_copy_files(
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
        if p == dst {
            continue;
        }
        // 运行时探测文件不属于 payload，不复制进安装目录
        if name.to_string_lossy() == "render-backend.txt" {
            continue;
        }
        let target = dst.join(&name);
        let Ok(meta) = fs::symlink_metadata(&p) else {
            continue;
        };
        if meta.file_type().is_symlink() || is_reparse(&meta) {
            continue;
        }
        if meta.is_dir() {
            collect_copy_files(&p, &target, out)?;
        } else if meta.is_file() {
            out.push((p, target, meta.len()));
        }
    }
    Ok(())
}

/// 先把目录树收集成文件清单，再并行复制大文件；目录本身串行建。
fn copy_tree(
    src: &Path,
    dst: &Path,
    copied: &mut u64,
    bytes: &mut u64,
    total: u64,
) -> Result<(), String> {
    let mut files = Vec::new();
    collect_copy_files(src, dst, &mut files)?;
    let done = AtomicU64::new(0);
    let written = AtomicU64::new(0);
    files.par_iter().try_for_each(|(p, target, size)| {
        fs::copy(p, target).map_err(|e| format!("复制失败 {}: {e}", p.display()))?;
        written.fetch_add(*size, Ordering::Relaxed);
        let n = done.fetch_add(1, Ordering::Relaxed) + 1;
        let name = p
            .file_name()
            .map(|n| n.to_string_lossy().to_string())
            .unwrap_or_default();
        let frac = if total == 0 {
            1.0
        } else {
            n as f64 / total as f64
        };
        set_progress(0.45 + 0.50 * frac, "正在写入文件", &name, n, total);
        Ok::<(), String>(())
    })?;
    *copied += done.load(Ordering::Relaxed);
    *bytes += written.load(Ordering::Relaxed);
    Ok(())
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
        if is_reparse(&meta) {
            // junction 只删链接本身，绝不进去删目标
            let _ = fs::remove_dir(&p);
        } else if meta.is_dir() {
            remove_tree(&p, removed);
        } else if fs::remove_file(&p).is_ok() {
            *removed += 1;
        } else {
            let _ = cmd("attrib")
                .args(["-R", "-H", "-S", &p.to_string_lossy()])
                .output();
            if fs::remove_file(&p).is_ok() {
                *removed += 1;
            }
        }
    }
    let _ = fs::remove_dir(path);
}

fn desktop_dirs() -> Vec<PathBuf> {
    let mut v = Vec::new();
    if let Ok(p) = std::env::var("PUBLIC") {
        if !p.trim().is_empty() {
            push_unique_dir(&mut v, PathBuf::from(format!("{p}\\Desktop")));
        }
    }
    if let Ok(sd) = std::env::var("SystemDrive") {
        if !sd.trim().is_empty() {
            push_unique_dir(&mut v, PathBuf::from(format!("{sd}\\Users\\Public\\Desktop")));
        }
    }
    push_unique_dir(&mut v, PathBuf::from(r"C:\Users\Public\Desktop"));
    if let Ok(up) = std::env::var("USERPROFILE") {
        if !up.trim().is_empty() {
            push_unique_dir(&mut v, PathBuf::from(format!("{up}\\Desktop")));
        }
    }
    // 常见情况 Public/用户桌面已存在，直接复用，省掉两次 PowerShell 冷启动；
    // 只有上面候选全部不存在（Win11 桌面被重定向到 OneDrive/中文用户名）时才回退查询。
    if v.iter().any(|p| p.is_dir()) {
        return v;
    }
    for script in [
        "[Environment]::GetFolderPath('Desktop')",
        "[Environment]::ExpandEnvironmentVariables((Get-ItemProperty 'HKCU:\\Software\\Microsoft\\Windows\\CurrentVersion\\Explorer\\User Shell Folders').Desktop)",
    ] {
        if let Ok(o) = cmd("powershell")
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

fn powershell_timeout(script: &str, secs: u64) -> Result<Output, String> {
    let mut child = cmd("powershell")
        .args(["-NoProfile", "-NonInteractive", "-Command", script])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| format!("PowerShell 无法启动：{e}"))?;
    let deadline = Instant::now() + Duration::from_secs(secs);
    loop {
        match child.try_wait() {
            Ok(Some(_)) => {
                return child
                    .wait_with_output()
                    .map_err(|e| format!("PowerShell 输出读取失败：{e}"));
            }
            Ok(None) if Instant::now() >= deadline => {
                let _ = child.kill();
                let _ = child.wait();
                return Err("PowerShell 超时".into());
            }
            Ok(None) => std::thread::sleep(Duration::from_millis(100)),
            Err(e) => return Err(format!("PowerShell 等待失败：{e}")),
        }
    }
}

fn ps_quote(s: &str) -> String {
    format!("'{}'", s.replace('\'', "''"))
}

/// 一次 PowerShell 进程批量创建多个快捷方式（开始菜单 + 桌面），
/// 避免每建一个就冷启动一次 PowerShell。返回顺序与 `specs` 一致。
fn make_shortcuts(specs: &[(PathBuf, PathBuf, PathBuf, String)]) -> Vec<Result<(), String>> {
    if specs.is_empty() {
        return Vec::new();
    }
    let mut script = String::from("$ws=New-Object -ComObject WScript.Shell;");
    for (i, (lnk, target, workdir, desc)) in specs.iter().enumerate() {
        let lnk_s = ps_quote(&lnk.to_string_lossy());
        let tgt_s = ps_quote(&target.to_string_lossy());
        let icon_s = ps_quote(&format!("{},0", target.to_string_lossy()));
        let wd_s = ps_quote(&workdir.to_string_lossy());
        let desc_s = ps_quote(desc);
        script.push_str(&format!(
            "try {{$s=$ws.CreateShortcut({lnk_s});$s.TargetPath={tgt_s};\
             $s.WorkingDirectory={wd_s};$s.IconLocation={icon_s};\
             $s.Description={desc_s};$s.Save();Write-Output 'SH{i}|ok'}}\
             catch {{Write-Output ('SH{i}|' + $_.Exception.Message)}};"
        ));
    }
    match powershell_timeout(&script, 15) {
        Ok(o) if o.status.success() => {
            let out = String::from_utf8_lossy(&o.stdout).replace('\r', "");
            (0..specs.len())
                .map(|i| {
                    let tag = format!("SH{i}|");
                    match out.lines().find_map(|l| l.trim().strip_prefix(&tag)) {
                        Some("ok") => Ok(()),
                        Some(msg) => Err(msg.to_string()),
                        None => Err("快捷方式创建没有返回结果".to_string()),
                    }
                })
                .collect()
        }
        Ok(o) => {
            let msg = String::from_utf8_lossy(&o.stderr).trim().to_string();
            let msg = if msg.is_empty() {
                "PowerShell 执行失败".to_string()
            } else {
                msg
            };
            vec![Err(msg); specs.len()]
        }
        Err(e) => vec![Err(e); specs.len()],
    }
}

fn reg_del(key: &str, value: Option<&str>) {
    let mut c = cmd("reg");
    c.arg("delete").arg(key);
    if let Some(v) = value {
        c.args(["/v", v]);
    }
    c.arg("/f");
    let _ = c.output();
}

/// 把所有可能被写过的注册表位置清一遍，避免卸载后控制面板/启动页残留。
/// 一次 PowerShell 注册表提供程序调用完成全部清理（原先要串行启动 12 次 reg.exe，
/// 冷启动开销接近 1 秒）；PowerShell 不可用时再退回 reg.exe 逐条删除。
fn purge_registry() {
    if !cfg!(windows) {
        return;
    }
    const RUN: &str = r"HKCU\Software\Microsoft\Windows\CurrentVersion\Run";
    const RUN_APPROVED: &str =
        r"HKCU\Software\Microsoft\Windows\CurrentVersion\Explorer\StartupApproved\Run";
    const APP_PATH: &str = r"HKCU\Software\Microsoft\Windows\CurrentVersion\App Paths\QWDownloadManager.exe";
    const IS1_TAIL: &str =
        r"Microsoft\Windows\CurrentVersion\Uninstall\{8E1B7D2A-4C93-4F17-9A6E-2D5C8B0F3A71}_is1";

    let script = concat!(
        "$ErrorActionPreference='SilentlyContinue';",
        "Remove-ItemProperty -Path 'HKCU:\\Software\\Microsoft\\Windows\\CurrentVersion\\Run' -Name 'QWDownloadManager' -ErrorAction SilentlyContinue;",
        "Remove-ItemProperty -Path 'HKCU:\\Software\\Microsoft\\Windows\\CurrentVersion\\Explorer\\StartupApproved\\Run' -Name 'QWDownloadManager' -ErrorAction SilentlyContinue;",
        "Remove-Item -Path 'HKCU:\\Software\\Microsoft\\Windows\\CurrentVersion\\Uninstall\\QWDownloadManager' -Recurse -Force -ErrorAction SilentlyContinue;",
        "Remove-Item -Path 'HKLM:\\Software\\Microsoft\\Windows\\CurrentVersion\\Uninstall\\QWDownloadManager' -Recurse -Force -ErrorAction SilentlyContinue;",
        "Remove-Item -Path 'HKCU:\\Software\\Microsoft\\Windows\\CurrentVersion\\Uninstall\\{8E1B7D2A-4C93-4F17-9A6E-2D5C8B0F3A71}_is1' -Recurse -Force -ErrorAction SilentlyContinue;",
        "Remove-Item -Path 'HKLM:\\Software\\Microsoft\\Windows\\CurrentVersion\\Uninstall\\{8E1B7D2A-4C93-4F17-9A6E-2D5C8B0F3A71}_is1' -Recurse -Force -ErrorAction SilentlyContinue;",
        "Remove-Item -Path 'HKLM:\\Software\\WOW6432Node\\Microsoft\\Windows\\CurrentVersion\\Uninstall\\{8E1B7D2A-4C93-4F17-9A6E-2D5C8B0F3A71}_is1' -Recurse -Force -ErrorAction SilentlyContinue;",
        "Remove-Item -Path 'HKCU:\\Software\\Microsoft\\Windows\\CurrentVersion\\App Paths\\QWDownloadManager.exe' -Recurse -Force -ErrorAction SilentlyContinue;",
        "Remove-Item -Path 'HKCU:\\Software\\QWDownloadManager' -Recurse -Force -ErrorAction SilentlyContinue;",
        "Remove-Item -Path 'HKLM:\\Software\\QWDownloadManager' -Recurse -Force -ErrorAction SilentlyContinue;",
        "Remove-Item -Path 'HKLM:\\Software\\WOW6432Node\\QWDownloadManager' -Recurse -Force -ErrorAction SilentlyContinue;",
    );
    let done = matches!(powershell_timeout(script, 15), Ok(o) if o.status.success());
    if done {
        return;
    }
    // 回退：逐条 reg.exe 清理（覆盖 HKCU/HKLM/WOW6432Node 与旧 Inno AppId）。
    reg_del(RUN, Some("QWDownloadManager"));
    reg_del(RUN_APPROVED, Some("QWDownloadManager"));
    reg_del(r"HKCU\Software\Microsoft\Windows\CurrentVersion\Uninstall\QWDownloadManager", None);
    reg_del(r"HKLM\Software\Microsoft\Windows\CurrentVersion\Uninstall\QWDownloadManager", None);
    reg_del(&format!(r"HKCU\Software\{IS1_TAIL}"), None);
    reg_del(&format!(r"HKLM\Software\{IS1_TAIL}"), None);
    reg_del(&format!(r"HKLM\Software\WOW6432Node\{IS1_TAIL}"), None);
    reg_del(APP_PATH, None);
    reg_del(r"HKCU\Software\QWDownloadManager", None);
    reg_del(r"HKLM\Software\QWDownloadManager", None);
    reg_del(r"HKLM\Software\WOW6432Node\QWDownloadManager", None);
}

/// 覆盖安装时先清掉旧版（Inno 外壳）安装目录和旧卸载键，用户数据不动。
fn cleanup_legacy() -> Option<String> {
    let mut dir: Option<String> = None;
    for key in [
        r"HKCU\Software\Microsoft\Windows\CurrentVersion\Uninstall\{8E1B7D2A-4C93-4F17-9A6E-2D5C8B0F3A71}_is1",
        r"HKLM\Software\Microsoft\Windows\CurrentVersion\Uninstall\{8E1B7D2A-4C93-4F17-9A6E-2D5C8B0F3A71}_is1",
    ] {
        let Some(out) = cmd("reg")
            .args(["query", key, "/v", "InstallLocation"])
            .output()
            .ok()
        else {
            continue;
        };
        if !out.status.success() {
            continue;
        }
        let text = String::from_utf8_lossy(&out.stdout);
        if let Some(d) = text
            .lines()
            .find(|l| l.contains("InstallLocation"))
            .and_then(|l| l.split("REG_SZ").nth(1))
            .map(|s| s.trim().to_string())
        {
            if !d.is_empty() {
                dir = Some(d);
                break;
            }
        }
    }
    let dir = dir?;
    let old = PathBuf::from(&dir);
    let first = old
        .components()
        .find_map(|c| {
            if let std::path::Component::Normal(s) = c {
                Some(s.to_string_lossy().to_uppercase())
            } else {
                None
            }
        })
        .unwrap_or_default();
    let looks_like_install =
        old.join(EXE_NAME).exists() || old.join("unins000.exe").exists();
    if first.is_empty()
        || matches!(
            first.as_str(),
            "WINDOWS"
                | "PROGRAMDATA"
                | "$RECYCLE.BIN"
                | "SYSTEM VOLUME INFORMATION"
                | "BOOT"
                | "EFI"
                | "RECOVERY"
        )
        || !looks_like_install
    {
        return Some(format!(
            "跳过旧目录清理：{dir} 不像本程序安装目录（可能是注册表残留）"
        ));
    }
    kill_image_except_current(EXE_NAME);
    std::thread::sleep(Duration::from_millis(400));
    let mut removed = 0u64;
    if old.exists() {
        remove_tree(&old, &mut removed);
    }
    purge_registry();
    Some(format!("已替换旧版安装目录：{dir}（用户数据保留）"))
}

/// 递归收集目录下所有文件的相对路径（统一用 `/`）。
fn collect_files(root: &Path, dir: &Path, out: &mut Vec<String>) -> Result<(), String> {
    let rd = fs::read_dir(dir).map_err(|e| format!("读取目录失败：{e}"))?;
    for ent in rd {
        let ent = ent.map_err(|e| format!("读取目录项失败：{e}"))?;
        let path = ent.path();
        let meta = fs::symlink_metadata(&path).map_err(|e| format!("读取类型失败：{e}"))?;
        let ft = meta.file_type();
        if ft.is_symlink() || is_reparse(&meta) {
            return Err(format!(
                "安装包内发现符号链接/联接点，已拒绝：{}",
                path.display()
            ));
        }
        if ft.is_dir() {
            collect_files(root, &path, out)?;
        } else if ft.is_file() {
            let rel = path
                .strip_prefix(root)
                .map_err(|_| "路径不在安装目录内".to_string())?
                .to_string_lossy()
                .replace('\\', "/");
            out.push(rel);
        }
    }
    Ok(())
}

/// 校验目录完整性：清单内每个文件 SHA-256 必须匹配；`reject_extra` 为真时
/// 还拒绝清单外的未登记文件（防安装包夹带 DLL）。
fn verify_manifest(dir: &Path, reject_extra: bool) -> Result<usize, String> {
    let mf = dir.join("manifest.json");
    let text = fs::read_to_string(&mf)
        .map_err(|e| format!("本安装程序缺少校验清单 manifest.json（{e}）"))?;
    let v: serde_json::Value =
        serde_json::from_str(&text).map_err(|e| format!("校验清单格式损坏：{e}"))?;
    let files = v
        .get("files")
        .and_then(|f| f.as_array())
        .ok_or_else(|| "校验清单里没有 files 列表".to_string())?;
    if files.is_empty() {
        return Err("校验清单是空的".to_string());
    }
    let verify_total = files.len() as u64;
    let verify_done = AtomicU64::new(0);
    let checked: Vec<Result<String, String>> = files
        .par_iter()
        .map(|item| {
            let p = item
                .get("path")
                .and_then(|x| x.as_str())
                .ok_or_else(|| "校验清单里有缺少 path 的记录".to_string())?;
            let want = item
                .get("sha256")
                .and_then(|x| x.as_str())
                .ok_or_else(|| format!("校验清单里 {p} 缺少 sha256"))?;
            let norm = p.replace('\\', "/");
            if norm.starts_with('/')
                || norm.contains(':')
                || norm.split('/').any(|seg| seg == ".." || seg.is_empty())
            {
                return Err(format!("校验清单里的路径不合法：{p}"));
            }
            let full = dir.join(&norm);
            if !full.is_file() {
                return Err(format!("安装文件缺失：{p}"));
            }
            let got = sha256_file(&full).map_err(|e| format!("读取 {p} 失败：{e}"))?;
            if !got.eq_ignore_ascii_case(want) {
                return Err(format!("文件校验不通过：{p}\n期望 {want}\n实际 {got}"));
            }
            let n = verify_done.fetch_add(1, Ordering::Relaxed) + 1;
            let frac = if verify_total == 0 {
                1.0
            } else {
                n as f64 / verify_total as f64
            };
            set_progress(
                0.02 + 0.43 * frac,
                "正在校验安装文件",
                p,
                n,
                verify_total,
            );
            Ok(norm)
        })
        .collect();
    if checked.is_empty() {
        return Err("校验清单里没有一条可用记录".to_string());
    }
    let mut listed = std::collections::HashSet::new();
    for item in checked {
        listed.insert(item?);
    }
    if reject_extra {
        let mut actual = Vec::new();
        collect_files(dir, dir, &mut actual)?;
        for rel in actual {
            if rel == "manifest.json" || rel == "render-backend.txt" {
                continue;
            }
            if !listed.contains(&rel) {
                return Err(format!("安装包里有未登记文件，已拒绝安装：{rel}"));
            }
        }
    }
    Ok(listed.len())
}

#[cfg(windows)]
fn signature_status(path: &Path) -> Result<String, String> {
    let p = path.to_string_lossy().replace('\'', "''");
    let script = format!("(Get-AuthenticodeSignature -LiteralPath '{p}').Status");
    let o = powershell_timeout(&script, 15).map_err(|e| format!("签名检测无法执行：{e}"))?;
    let out = String::from_utf8_lossy(&o.stdout).trim().to_string();
    if out.is_empty() {
        return Ok("Unknown".into());
    }
    Ok(out)
}

#[cfg(not(windows))]
fn signature_status(_path: &Path) -> Result<String, String> {
    Ok("NotSigned".into())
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

/// 归一化真实路径用于包含关系判断；Windows 路径不区分大小写，统一小写与分隔符。
fn normalize_key(path: &Path) -> String {
    let mut s = path.to_string_lossy().replace('/', "\\");
    while s.len() > 1 && s.ends_with('\\') {
        s.pop();
    }
    s.to_ascii_lowercase()
}

fn path_key(path: &Path) -> Option<String> {
    path.canonicalize().ok().map(|real| normalize_key(&real))
}

fn same_or_within(child: &str, parent: &str) -> bool {
    child == parent
        || child
            .strip_prefix(parent)
            .map(|rest| rest.starts_with('\\'))
            .unwrap_or(false)
}

fn push_unique_dir(v: &mut Vec<PathBuf>, p: PathBuf) {
    if !v
        .iter()
        .any(|x| x.to_string_lossy().eq_ignore_ascii_case(&p.to_string_lossy()))
    {
        v.push(p);
    }
}

fn run_cmd(program: &str, args: &[&str]) -> Option<String> {
    let out = cmd(program).args(args).output().ok()?;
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
    let raw = run_cmd("powershell", &["-NoProfile", "-NonInteractive", "-Command", script])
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
        let media = if bus.to_uppercase().contains("NVME") && !media.to_uppercase().contains("NVME") {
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
    let g = progress_cell().lock().map(|g| g.clone()).unwrap_or_default();
    ok(
        "进度",
        json!({
            "progress": g.overall,
            "copied": g.copied,
            "total": g.total,
            "phase": g.phase,
            "file": g.file
        }),
    )
}

#[no_mangle]
pub extern "C" fn qw_install_precheck(src: *const c_char) -> *mut c_char {
    if src.is_null() {
        return fail("参数为空");
    }
    let root = PathBuf::from(cstr(src));
    let mut missing = Vec::new();
    for need in [
        EXE_NAME,
        "flutter_windows.dll",
        "qwget_core.dll",
        "data",
        "manifest.json",
    ] {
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
    let from = PathBuf::from(cstr(src));
    let to = PathBuf::from(cstr(dst));
    if !from.is_dir() {
        return fail("安装源目录不存在");
    }
    if to.exists() && !to.is_dir() {
        return fail("安装目标已存在但不是目录");
    }
    if is_blocked_dir(&to) {
        return fail("安装路径不合法：必须是绝对路径，且不能装到系统目录或盘符根目录");
    }
    let resolved = if to.exists() {
        to.canonicalize().ok()
    } else {
        to.parent()
            .and_then(|p| p.canonicalize().ok())
            .map(|p| p.join(to.file_name().unwrap_or_default()))
    };
    if let Some(real) = &resolved {
        if is_blocked_dir(real) {
            return fail("安装路径解析后落在系统目录，已拒绝");
        }
    }
    // 拒绝源/目标互相包含：否则 copy_tree 会边拷贝边写入源树（自递归），
    // 或覆盖安装时把正在读取的安装源删掉。
    if let Some(src_key) = path_key(&from) {
        let dst_key = resolved
            .as_ref()
            .map(|p| normalize_key(p))
            .or_else(|| path_key(&to));
        if let Some(dst_key) = dst_key {
            if same_or_within(&dst_key, &src_key) || same_or_within(&src_key, &dst_key) {
                return fail("安装目标不能与安装源相同，也不能互相包含");
            }
        }
    }

    let total_files = count_files(&from);
    set_progress(0.0, "正在校验安装文件", "", 0, total_files);
    // ① 安装包完整性校验：清单内哈希必须一致，且不允许清单外文件。
    let verified = match verify_manifest(&from, true) {
        Ok(n) => n,
        Err(e) => return fail(format!("安装文件完整性校验失败：{e}")),
    };
    let mut warnings: Vec<String> = Vec::new();

    // ② Authenticode 签名：有签名必须有效；未签名（自编译包）放行并提示。
    match signature_status(&from.join(EXE_NAME)) {
        Ok(s) if s.eq_ignore_ascii_case("Valid") => {}
        Ok(s) if s.eq_ignore_ascii_case("NotSigned") || s.eq_ignore_ascii_case("Unknown") => {
            warnings.push("本安装程序未做数字签名（自编译版本），已跳过签名验证".into());
        }
        Ok(s) => {
            return fail(format!(
                "数字签名校验失败（状态 {s}）：安装文件可能被篡改"
            ));
        }
        Err(e) => warnings.push(format!("签名检测未执行：{e}")),
    }

    // ③ 覆盖安装：只结束其他实例，不杀当前 --setup 进程。
    if to.join(EXE_NAME).exists() {
        kill_image_except_current(EXE_NAME);
        std::thread::sleep(Duration::from_millis(600));
        warnings.push("检测到已有安装，执行覆盖升级（用户数据保留）".into());
    }
    if let Some(l) = cleanup_legacy() {
        warnings.push(l);
    }

    let mut copied = 0u64;
    let mut bytes = 0u64;
    set_progress(0.45, "正在写入文件", "", 0, total_files);
    if let Err(e) = copy_tree(&from, &to, &mut copied, &mut bytes, total_files) {
        return fail(e);
    }

    set_progress(0.95, "正在创建快捷方式", "", total_files, total_files);
    let exe = to.join(EXE_NAME);
    // 开始菜单与桌面快捷方式合并到一次 PowerShell 调用，省掉一次冷启动。
    let mut specs: Vec<(PathBuf, PathBuf, PathBuf, String)> = Vec::new();
    let mut start_added = false;
    let mut start_err: Option<String> = None;
    if let Ok(appdata) = std::env::var("APPDATA") {
        let start = Path::new(&appdata)
            .join("Microsoft\\Windows\\Start Menu\\Programs")
            .join(APP_NAME);
        match fs::create_dir_all(&start) {
            Ok(_) => {
                specs.push((
                    start.join(format!("{APP_NAME}.lnk")),
                    exe.clone(),
                    to.clone(),
                    APP_NAME.to_string(),
                ));
                start_added = true;
            }
            Err(e) => start_err = Some(e.to_string()),
        }
    } else {
        start_err = Some("缺少 APPDATA 环境变量".to_string());
    }
    let mut desktop_added = false;
    if desktop_icon != 0 {
        if let Some(dir) = desktop_dirs().into_iter().find(|d| d.is_dir()) {
            specs.push((
                dir.join(format!("{APP_NAME}.lnk")),
                exe.clone(),
                to.clone(),
                APP_NAME.to_string(),
            ));
            desktop_added = true;
        }
    }
    let shortcut_results = make_shortcuts(&specs);
    let mut ri = 0usize;
    if start_added {
        if let Err(e) = &shortcut_results[ri] {
            warnings.push(format!("开始菜单快捷方式失败：{e}"));
        }
        ri += 1;
    } else if let Some(e) = start_err {
        warnings.push(format!("开始菜单快捷方式失败：{e}"));
    }
    if desktop_icon != 0 {
        if desktop_added {
            if let Err(e) = &shortcut_results[ri] {
                warnings.push(format!("桌面快捷方式没建成（{e}）"));
            }
        } else {
            warnings.push("桌面快捷方式没建成（没有可写的桌面目录）".to_string());
        }
    }

    // 自启动值名保持 QWDownloadManager，主程序 autostart 模块读写同名键。
    if autostart != 0 {
        let run_key = r"HKCU:\Software\Microsoft\Windows\CurrentVersion\Run";
        let exe_s = exe.to_string_lossy();
        let run_script = format!(
            "$k={}; New-Item -Path $k -Force | Out-Null; \
             New-ItemProperty -Path $k -Name 'QWDownloadManager' -Value {} -PropertyType String -Force | Out-Null; \
             (Get-ItemProperty -Path $k).'QWDownloadManager'",
            ps_quote(run_key),
            ps_quote(&exe_s),
        );
        match powershell_timeout(&run_script, 15) {
            Ok(o) if o.status.success() => {
                let got = String::from_utf8_lossy(&o.stdout).trim().to_string();
                if got != exe_s {
                    warnings.push(format!("自启动注册项回读不一致：{got}"));
                }
            }
            Ok(o) => warnings.push(format!(
                "自启动注册项写入失败：{}",
                String::from_utf8_lossy(&o.stderr).trim()
            )),
            Err(e) => warnings.push(format!("自启动注册项写入失败：{e}")),
        }
    }

    // 控制面板卸载入口：PowerShell 写入并回读校验。
    let uninst_key = r"HKCU:\Software\Microsoft\Windows\CurrentVersion\Uninstall\QWDownloadManager";
    let uninst_exe = to.join(UNINST_EXE);
    let uninst_cmd = if uninst_exe.exists() {
        format!("\"{}\"", uninst_exe.to_string_lossy())
    } else {
        format!("\"{}\" --uninstall", exe.to_string_lossy())
    };
    let uninst_script = format!(
        "$k={};\
         New-Item -Path $k -Force | Out-Null;\
         Set-ItemProperty -Path $k -Name DisplayName -Value {};\
         Set-ItemProperty -Path $k -Name DisplayVersion -Value {};\
         Set-ItemProperty -Path $k -Name DisplayIcon -Value {};\
         Set-ItemProperty -Path $k -Name InstallLocation -Value {};\
         Set-ItemProperty -Path $k -Name UninstallString -Value {};\
         Set-ItemProperty -Path $k -Name Publisher -Value 'QW';\
         New-ItemProperty -Path $k -Name NoModify -Value 1 -PropertyType DWord -Force | Out-Null;\
         (Get-ItemProperty -Path $k).DisplayName",
        ps_quote(uninst_key),
        ps_quote(APP_NAME),
        ps_quote(VERSION),
        ps_quote(&exe.to_string_lossy()),
        ps_quote(&to.to_string_lossy()),
        ps_quote(&uninst_cmd),
    );
    set_progress(0.98, "正在登记卸载信息", "", total_files, total_files);
    match powershell_timeout(&uninst_script, 15) {
        Ok(o) if o.status.success() => {
            let got = String::from_utf8_lossy(&o.stdout).trim().to_string();
            if got != APP_NAME {
                warnings.push(format!("卸载注册项回读不一致：{got}"));
            }
        }
        Ok(o) => warnings.push(format!(
            "卸载注册项写入失败：{}",
            String::from_utf8_lossy(&o.stderr).trim()
        )),
        Err(e) => warnings.push(format!("卸载注册项写入失败：{e}")),
    }

    // 自动更新开关与安装包发布时间基线。
    update::set_autoupdate(auto_update != 0);
    update::write_baseline(&cstr(asset_time));

    // ④ 安装后复核：确认落盘文件与清单一致；目标目录可能保留旧版本文件，不拒绝额外项。
    let installed_verified = match verify_manifest(&to, false) {
        Ok(n) => n,
        Err(e) => {
            return fail(format!(
                "安装后文件校验失败：{e}。文件可能已被其它程序改动，请重新安装"
            ))
        }
    };
    set_progress(1.0, "安装完成", "", total_files, total_files);
    ok(
        "安装完成",
        json!({
            "path": to.to_string_lossy(),
            "copied": copied,
            "bytes": bytes,
            "verified": verified,
            "installed_verified": installed_verified,
            "warnings": warnings,
            "auto_update": auto_update != 0
        }),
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
        return ok("已是管理员权限", json!({"elevated": true, "relaunching": false}));
    }
    if !cfg!(windows) {
        return ok("非 Windows，无需提权", json!({"elevated": true, "relaunching": false}));
    }
    let exe = std::env::current_exe().unwrap_or_default();
    let mode_arg = if mode != 0 { "--uninstall" } else { "--setup" };
    // 安装向导可能是从自动更新带 --dir=/--asset-time/--silent 起来的，
    // 提权重开时必须把这些参数原样带过去。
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
    let launched = cmd("powershell")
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

/// cmd.exe 不认 Rust canonicalize() 产生的 `\\?\` 前缀，直接拼进命令会失败。
fn cmd_path(p: &Path) -> String {
    let s = p.to_string_lossy();
    if let Some(rest) = s.strip_prefix(r"\\?\UNC\") {
        format!(r"\\{rest}")
    } else if let Some(rest) = s.strip_prefix(r"\\?\") {
        rest.to_string()
    } else {
        s.to_string()
    }
}

#[cfg(windows)]
fn spawn_self_cleanup(self_exe: &Path, app: &Path) {
    use std::os::windows::process::CommandExt;
    const CREATE_NEW_PROCESS_GROUP: u32 = 0x0000_0200;
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    let tmp = std::env::temp_dir();
    let script_path = tmp.join(format!(
        "qwdownloadmanager_cleanup_{}.ps1",
        std::process::id()
    ));
    let log_path = tmp.join("qwdownloadmanager_cleanup.log");
    let self_p = ps_quote(&cmd_path(self_exe));
    let app_p = ps_quote(&cmd_path(app));
    let log_p = ps_quote(&cmd_path(&log_path));
    let script = format!(
        concat!("\u{FEFF}", "$ErrorActionPreference='SilentlyContinue'; \
         $log={log_p}; 'start' | Out-File -LiteralPath $log -Append -Encoding utf8; \
         Start-Sleep -Seconds 2; \
         for ($i=0; $i -lt 15; $i++) {{ \
           Remove-Item -LiteralPath {self_p} -Force -ErrorAction SilentlyContinue; \
           Remove-Item -LiteralPath {app_p} -Recurse -Force -ErrorAction SilentlyContinue; \
           if (-not (Test-Path -LiteralPath {app_p})) {{ break }}; \
           Start-Sleep -Milliseconds 500 \
         }}; \
         \"exists=$(Test-Path -LiteralPath {app_p})\" | Out-File -LiteralPath $log -Append -Encoding utf8"),
        log_p = log_p,
        self_p = self_p,
        app_p = app_p
    );
    let _ = fs::write(&script_path, script);
    let _ = fs::write(
        &log_path,
        format!(
            "prepare self={} app={} script={}\n",
            cmd_path(self_exe),
            cmd_path(app),
            cmd_path(&script_path)
        ),
    );
    match cmd("powershell.exe")
        .args([
            "-NoProfile",
            "-NonInteractive",
            "-ExecutionPolicy",
            "Bypass",
            "-WindowStyle",
            "Hidden",
            "-File",
        ])
        .arg(&script_path)
        .current_dir(&tmp)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .creation_flags(CREATE_NO_WINDOW | CREATE_NEW_PROCESS_GROUP)
        .spawn()
    {
        Ok(_) => {}
        Err(e) => {
            let _ = fs::OpenOptions::new()
                .append(true)
                .open(&log_path)
                .and_then(|mut f| {
                    use std::io::Write;
                    writeln!(f, "spawn failed: {e}")
                });
        }
    }
}

#[cfg(not(windows))]
fn spawn_self_cleanup(_self_exe: &Path, _app: &Path) {}

fn kill_holders(dir: &Path) {
    if !cfg!(windows) {
        return;
    }
    let self_pid = std::process::id();
    let self_name = std::env::current_exe()
        .ok()
        .and_then(|p| p.file_name().map(|n| n.to_string_lossy().to_string()))
        .unwrap_or_default();
    for img in [EXE_NAME, SETUP_EXE, UNINST_EXE] {
        if img.eq_ignore_ascii_case(&self_name) {
            continue;
        }
        let _ = cmd("taskkill").args(["/F", "/IM", img]).output();
    }
    let d = dir.to_string_lossy().to_string();
    let script = format!(
        "$d='{d}'; Get-Process | ForEach-Object {{ $p=$_; try {{ if ($p.Modules | Where-Object {{ $_.FileName -like \"$d*\" }}) {{ $p.Id }} }} catch {{}} }}"
    );
    if let Ok(o) = cmd("powershell")
        .args(["-NoProfile", "-WindowStyle", "Hidden", "-Command", &script])
        .output()
    {
        for line in String::from_utf8_lossy(&o.stdout).lines() {
            if let Ok(pid) = line.trim().parse::<u32>() {
                if pid != self_pid {
                    let _ = cmd("taskkill")
                        .args(["/F", "/PID", &pid.to_string()])
                        .output();
                }
            }
        }
    }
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
    if let Err(msg) = security::check_uninstall_pwd(&cstr(pwd)) {
        return fail(msg);
    }
    let requested = PathBuf::from(cstr(app_dir));
    // 不信任调用方传入的目录：以正在运行的 exe 所在目录为准。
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
    std::thread::sleep(Duration::from_millis(300));

    let mut removed = 0u64;
    for _ in 0..3 {
        if !app.exists() {
            break;
        }
        remove_tree(&app, &mut removed);
        if app.exists() {
            std::thread::sleep(Duration::from_millis(350));
        }
    }

    if keep_config == 0 {
        let cfg = security::cfg_dir();
        if cfg.exists() {
            remove_tree(&cfg, &mut removed);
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

    purge_registry();

    if app.exists() {
        let pstr = cmd_path(&app);
        let cmd_safe = !pstr
            .chars()
            .any(|c| matches!(c, '"' | '%' | '^' | '&' | '|' | '<' | '>') || c.is_control());
        if cmd_safe {
            let line = format!("cmd /c rmdir /s /q \"{pstr}\"");
            let _ = cmd("reg")
                .args([
                    "add",
                    r"HKCU\Software\Microsoft\Windows\CurrentVersion\RunOnce",
                    "/v",
                    "QWDownloadManagerCleanup",
                    "/t",
                    "REG_SZ",
                    "/d",
                    &line,
                    "/f",
                ])
                .output();
        }
    }
    if app.exists() {
        let self_exe = std::env::current_exe().unwrap_or_default();
        spawn_self_cleanup(&self_exe, &app);
    }

    ok(
        "卸载完成",
        json!({"removed_files": removed, "kept_config": keep_config != 0}),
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

    fn tmpdir(tag: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("qw-installer-{}-{tag}", std::process::id()));
        let _ = fs::remove_dir_all(&d);
        fs::create_dir_all(&d).unwrap();
        d
    }

    fn hex_sha256(data: &[u8]) -> String {
        let mut h = Sha256::new();
        h.update(data);
        h.finalize().iter().map(|b| format!("{b:02x}")).collect()
    }

    fn write_manifest(dir: &Path, files: &[(&str, &str)]) {
        let list: Vec<serde_json::Value> = files
            .iter()
            .map(|(p, h)| json!({"path": p, "sha256": h}))
            .collect();
        fs::write(
            dir.join("manifest.json"),
            json!({"version": 1, "files": list}).to_string(),
        )
        .unwrap();
    }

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

    #[test]
    fn manifest_rejects_extra_and_tampered_files() {
        let d = tmpdir("basic");
        fs::write(d.join("a.dll"), b"aaa").unwrap();
        fs::create_dir_all(d.join("data")).unwrap();
        fs::write(d.join("data/b.bin"), b"bbb").unwrap();
        let ha = hex_sha256(b"aaa");
        let hb = hex_sha256(b"bbb");
        write_manifest(&d, &[("a.dll", &ha), ("data/b.bin", &hb)]);
        assert_eq!(verify_manifest(&d, true).unwrap(), 2);

        fs::write(d.join("evil.dll"), b"evil").unwrap();
        let err = verify_manifest(&d, true).unwrap_err();
        assert!(err.contains("未登记"), "{err}");
        // 目标目录允许保留旧版本文件
        assert_eq!(verify_manifest(&d, false).unwrap(), 2);
        fs::remove_file(d.join("evil.dll")).unwrap();

        fs::write(d.join("a.dll"), b"tampered").unwrap();
        assert!(verify_manifest(&d, true).is_err());

        let _ = fs::remove_dir_all(&d);
    }

    #[test]
    fn manifest_rejects_parent_paths() {
        let d = tmpdir("trav");
        fs::write(d.join("a.dll"), b"aaa").unwrap();
        let ha = hex_sha256(b"aaa");
        write_manifest(&d, &[("../a.dll", &ha)]);
        assert!(verify_manifest(&d, true).is_err());
        let _ = fs::remove_dir_all(&d);
    }

    #[test]
    fn rejects_same_or_nested_source_target() {
        let root = tmpdir("contain");
        let child = root.join("child");
        fs::create_dir_all(&child).unwrap();
        let rk = path_key(&root).unwrap();
        let ck = path_key(&child).unwrap();
        assert!(same_or_within(&rk, &rk));
        assert!(same_or_within(&ck, &rk));
        assert!(!same_or_within(&rk, &ck));
        assert!(!same_or_within(&rk, r"d:\other-root"));
        let _ = fs::remove_dir_all(&root);
    }
}
