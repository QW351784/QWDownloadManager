#![windows_subsystem = "windows"]
//! 单文件安装器外壳（Rust SFX）：
//! CI 把 Flutter Release 目录打成 payload.zip 追加到本 exe 末尾，
//! 尾部 24 字节是 [offset u64][size u64]["QWPAY1!!"]。
//!
//! 运行后解压到临时目录，再拉起 `QWDownloadManager.exe --setup`
//! 走 Flutter 安装向导；如果当前不是管理员，先通过 UAC 提权。
//! 不再套 Inno Setup，安装器和主程序统一为 Rust + Flutter。

use std::env;
use std::fs::{self, File};
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::Path;
use std::process::Command;

const MAGIC: &[u8; 8] = b"QWPAY1!!";

fn main() {
    if let Err(e) = run() {
        let p = env::temp_dir().join("qwdownloadmanager_setup_error.txt");
        let _ = fs::write(p, format!("{e}"));
    }
}

fn is_elevated() -> bool {
    Command::new("whoami")
        .args(["/groups"])
        .output()
        .map(|o| {
            let t = String::from_utf8_lossy(&o.stdout);
            t.contains("S-1-16-12288") || t.contains("S-1-16-16384")
        })
        .unwrap_or(false)
}

fn ps_quote(s: &str) -> String {
    format!("'{}'", s.replace('\'', "''"))
}

fn run_as_admin(exe: &Path, args: &[String]) -> Result<(), Box<dyn std::error::Error>> {
    let arg_list = args
        .iter()
        .map(|a| ps_quote(a))
        .collect::<Vec<_>>()
        .join(",");
    let script = format!(
        "$p = Start-Process -FilePath {} -ArgumentList @({}) -Verb RunAs -Wait; exit $p.ExitCode",
        ps_quote(&exe.to_string_lossy()),
        arg_list
    );
    let status = Command::new("powershell")
        .args(["-NoProfile", "-WindowStyle", "Hidden", "-Command", &script])
        .status()?;
    if status.success() {
        Ok(())
    } else {
        Err(format!("UAC 提权未完成（退出码 {:?}）", status.code()).into())
    }
}

fn run() -> Result<(), Box<dyn std::error::Error>> {
    let exe = env::current_exe()?;
    let mut f = File::open(&exe)?;
    let len = f.metadata()?.len();
    if len < 1024 {
        return Err("setup 没有附带 payload".into());
    }
    f.seek(SeekFrom::End(-24))?;
    let mut tr = [0u8; 24];
    f.read_exact(&mut tr)?;
    if &tr[16..24] != MAGIC {
        return Err("找不到 payload 标记".into());
    }
    let off = u64::from_le_bytes(tr[0..8].try_into()?);
    let size = u64::from_le_bytes(tr[8..16].try_into()?);

    let tmp = env::temp_dir().join(format!("QWDownloadManagerSetup-{}", std::process::id()));
    let _ = fs::remove_dir_all(&tmp);
    fs::create_dir_all(&tmp)?;

    // 先把 payload 切出来存成独立 zip：不能直接对“exe+trailer”开 ZipArchive，
    // 尾部多出 24 字节会让中央目录偏移对不上。
    let zip_path = tmp.join("payload.zip");
    {
        let mut src = File::open(&exe)?;
        src.seek(SeekFrom::Start(off))?;
        let mut take = src.take(size);
        let mut out = File::create(&zip_path)?;
        std::io::copy(&mut take, &mut out)?;
        out.flush()?;
    }
    let mut za = zip::ZipArchive::new(File::open(&zip_path)?)?;
    za.extract(&tmp)?;
    let _ = fs::remove_file(&zip_path);

    let setup = tmp.join("QWDownloadManager.exe");
    if !setup.exists() {
        return Err("payload 里没有 QWDownloadManager.exe".into());
    }

    let mut args: Vec<String> = vec!["--setup".into()];
    if env::args().any(|a| a == "--silent") {
        args.push("--silent".into());
    }
    if let Some(d) = env::args().find(|a| a.starts_with("--dir=")) {
        args.push(d);
    }
    if let Some(a) = env::args().find(|a| a.starts_with("--asset-time=")) {
        args.push(a);
    }

    let status = if is_elevated() {
        Command::new(&setup)
            .args(&args)
            .current_dir(&tmp)
            .status()?
    } else {
        run_as_admin(&setup, &args)?;
        // UAC 子进程已经结束；没有直接拿到 ExitCode，按成功处理。
        return Ok(());
    };

    let _ = fs::remove_dir_all(&tmp);
    if status.success() {
        Ok(())
    } else {
        Err(format!("安装向导退出码 {:?}", status.code()).into())
    }
}
