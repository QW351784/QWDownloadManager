//! 逐行移植自 XDM `util/BinaryIO.kt` 与 `util/AtomicIO.kt`：下载持久化文件使用的字符串/布尔
//! 编码与事务写读（`.bak1` 临时文件、`.bak2` 备份、`XDM-END!` 尾部标记）。
//!
//! 上游：XDM https://github.com/subhra74/xdm
//! Copyright 2026 Subhra Das Gupta
//! SPDX-License-Identifier: GPL-3.0-or-later WITH AdditionRef-XDM-Android-Official-Store-Builds
//! 本项目按 AGPL-3.0-or-later 兼容方式并入，保留上游版权与许可声明。

use std::fs::{self, File, OpenOptions};
use std::io::{self, Cursor, Read, Write};
use std::path::{Path, PathBuf};

const MAX_STRING_BYTES: usize = 64 * 1024 * 1024;
const FOOTER: &[u8] = b"XDM-END!";

/// 上游 `DataOutput.writeLongString`：`Int` 字节长度 + UTF-8 字节（不是 `writeUTF`）。
pub fn write_long_string<W: Write>(w: &mut W, value: &str) -> io::Result<()> {
    let bytes = value.as_bytes();
    if bytes.len() > i32::MAX as usize {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "string too long",
        ));
    }
    w.write_all(&(bytes.len() as i32).to_be_bytes())?;
    w.write_all(bytes)
}

/// 上游 `DataInput.readLongString`：限制 64 MB 防止损坏长度导致巨量分配。
pub fn read_long_string<R: Read>(r: &mut R) -> io::Result<String> {
    let mut len_bytes = [0u8; 4];
    r.read_exact(&mut len_bytes)?;
    let size = i32::from_be_bytes(len_bytes);
    if size < 0 || size as usize > MAX_STRING_BYTES {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("Invalid string length: {size}"),
        ));
    }
    let mut bytes = vec![0u8; size as usize];
    r.read_exact(&mut bytes)?;
    String::from_utf8(bytes)
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "invalid UTF-8 string"))
}

/// 上游 `DataOutput.writeNullableLongString`。
pub fn write_nullable_long_string<W: Write>(w: &mut W, value: Option<&str>) -> io::Result<()> {
    write_bool(w, value.is_some())?;
    if let Some(value) = value {
        write_long_string(w, value)?;
    }
    Ok(())
}

/// 上游 `DataInput.readNullableLongString`。
pub fn read_nullable_long_string<R: Read>(r: &mut R) -> io::Result<Option<String>> {
    if read_bool(r)? {
        read_long_string(r).map(Some)
    } else {
        Ok(None)
    }
}

pub fn write_bool<W: Write>(w: &mut W, value: bool) -> io::Result<()> {
    w.write_all(&[value as u8])
}

pub fn read_bool<R: Read>(r: &mut R) -> io::Result<bool> {
    let mut byte = [0u8; 1];
    r.read_exact(&mut byte)?;
    Ok(byte[0] != 0)
}

fn backup_path(final_file: &Path, suffix: &str) -> PathBuf {
    PathBuf::from(format!("{}.{suffix}", final_file.to_string_lossy()))
}

fn create_owner_only(path: &Path) -> io::Result<File> {
    let mut options = OpenOptions::new();
    options.create(true).write(true).truncate(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    options.open(path)
}

fn sync_directory(folder: &Path) {
    #[cfg(unix)]
    {
        if let Ok(dir) = File::open(folder) {
            let _ = dir.sync_all();
        }
    }
    #[cfg(not(unix))]
    {
        let _ = folder;
    }
}

fn commit(tmp: &Path, final_file: &Path, backup: &Path) -> io::Result<()> {
    if final_file.is_file() {
        if backup.exists() {
            let _ = fs::remove_file(backup);
        }
        if let Err(error) = fs::rename(final_file, backup) {
            // 上游 `runCatching { rename }.onFailure { Logger.error(...) }`：备份失败不阻止发布。
            let _ = error;
        }
    }
    fs::rename(tmp, final_file)?;
    if let Some(parent) = final_file
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .map(Path::to_path_buf)
        .or_else(|| std::env::current_dir().ok())
    {
        sync_directory(&parent);
    }
    Ok(())
}

/// 上游 `AtomicIO.writeTransacted`：先写 `<name>.bak1` 并追加 `XDM-END!` 尾部标记、落盘，
/// 再把旧文件挪成 `<name>.bak2`（尽力而为）并把临时文件改名为目标文件。
pub fn write_transacted<F>(
    file_name: &str,
    folder: &str,
    owner_only: bool,
    writer: F,
) -> io::Result<()>
where
    F: FnOnce(&mut Vec<u8>) -> io::Result<()>,
{
    fs::create_dir_all(folder)?;
    let final_file = Path::new(folder).join(file_name);
    let tmp = backup_path(&final_file, "bak1");
    let backup = backup_path(&final_file, "bak2");
    let result = (|| -> io::Result<()> {
        let mut bytes = Vec::new();
        writer(&mut bytes)?;
        bytes.extend_from_slice(FOOTER);
        let mut file = if owner_only {
            create_owner_only(&tmp)?
        } else {
            OpenOptions::new()
                .create(true)
                .write(true)
                .truncate(true)
                .open(&tmp)?
        };
        if let Err(error) = file
            .write_all(&bytes)
            .and_then(|_| file.flush())
            .and_then(|_| file.sync_all())
        {
            drop(file);
            let _ = fs::remove_file(&tmp);
            return Err(error);
        }
        drop(file);
        commit(&tmp, &final_file, &backup)
    })();
    if result.is_err() {
        let _ = fs::remove_file(&tmp);
    }
    result
}

fn has_footer(bytes: &[u8]) -> bool {
    bytes.len() >= FOOTER.len() && &bytes[bytes.len() - FOOTER.len()..] == FOOTER
}

/// 上游 `AtomicIO.readComplete`：按 `<name>`、`<name>.bak1`、`<name>.bak2` 顺序取第一个
/// 带完整尾部标记的副本（去掉标记）；都没有标记时返回第一个存在的文件原样内容。
pub fn read_complete(folder: &str, file_name: &str) -> io::Result<Vec<u8>> {
    let final_file = Path::new(folder).join(file_name);
    let candidates: Vec<PathBuf> = [
        final_file.clone(),
        backup_path(&final_file, "bak1"),
        backup_path(&final_file, "bak2"),
    ]
    .into_iter()
    .filter(|path| path.is_file())
    .collect();
    if candidates.is_empty() {
        return Err(io::Error::new(
            io::ErrorKind::NotFound,
            final_file.to_string_lossy().into_owned(),
        ));
    }
    let mut first: Option<Vec<u8>> = None;
    for candidate in &candidates {
        let bytes = fs::read(candidate)?;
        if has_footer(&bytes) {
            return Ok(bytes[..bytes.len() - FOOTER.len()].to_vec());
        }
        if first.is_none() {
            first = Some(bytes);
        }
    }
    Ok(first.unwrap_or_default())
}

/// 上游 `AtomicIO.readTransacted`。
pub fn read_transacted<T, F>(file_name: &str, folder: &str, reader: F) -> io::Result<T>
where
    F: FnOnce(&mut Cursor<Vec<u8>>) -> io::Result<T>,
{
    let bytes = read_complete(folder, file_name)?;
    let mut cursor = Cursor::new(bytes);
    reader(&mut cursor)
}

/// 上游 `AtomicIO.exists`。
pub fn exists(file_name: &str, folder: &str) -> bool {
    let final_file = Path::new(folder).join(file_name);
    final_file.is_file()
        || backup_path(&final_file, "bak1").is_file()
        || backup_path(&final_file, "bak2").is_file()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};

    fn temp_dir(tag: &str) -> PathBuf {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let dir = std::env::temp_dir().join(format!(
            "qwget-xdm-binary-{}-{}-{}",
            tag,
            std::process::id(),
            NEXT.fetch_add(1, Ordering::SeqCst)
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn long_strings_use_int_length_and_utf8_bytes() {
        let mut bytes = Vec::new();
        write_long_string(&mut bytes, "文件").unwrap();
        assert_eq!(&bytes[..4], &(6i32).to_be_bytes());
        assert_eq!(bytes.len(), 4 + 6);
        let mut cursor = Cursor::new(bytes);
        assert_eq!(read_long_string(&mut cursor).unwrap(), "文件");

        let mut bad = Vec::new();
        bad.extend_from_slice(&(-1i32).to_be_bytes());
        let error = read_long_string(&mut Cursor::new(bad)).unwrap_err();
        assert!(error.to_string().contains("Invalid string length: -1"));
    }

    #[test]
    fn nullable_string_roundtrip_and_bool_prefix() {
        let mut bytes = Vec::new();
        write_nullable_long_string(&mut bytes, None).unwrap();
        write_nullable_long_string(&mut bytes, Some("abc")).unwrap();
        assert_eq!(bytes[0], 0);
        assert_eq!(bytes[1], 1);
        let mut cursor = Cursor::new(bytes);
        assert_eq!(read_nullable_long_string(&mut cursor).unwrap(), None);
        assert_eq!(
            read_nullable_long_string(&mut cursor).unwrap().as_deref(),
            Some("abc")
        );
    }

    #[test]
    fn transacted_writes_keep_backup_and_reject_incomplete_primary() {
        let dir = temp_dir("tx");
        let folder = dir.to_string_lossy().into_owned();
        write_transacted("7.state", &folder, true, |out| {
            out.extend_from_slice(b"v1");
            Ok(())
        })
        .unwrap();
        assert!(exists("7.state", &folder));
        assert_eq!(read_complete(&folder, "7.state").unwrap(), b"v1");

        // 第二次写入后旧版本留在 .bak2；主文件若被截断（无尾部标记）则回退到完整副本。
        write_transacted("7.state", &folder, true, |out| {
            out.extend_from_slice(b"v2");
            Ok(())
        })
        .unwrap();
        let backup = dir.join("7.state.bak2");
        assert!(backup.is_file());
        fs::write(dir.join("7.state"), b"partial").unwrap();
        assert_eq!(read_complete(&folder, "7.state").unwrap(), b"v1");
        let _ = fs::remove_dir_all(&dir);
    }
}
