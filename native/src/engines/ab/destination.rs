//! 上游 `destination/SimpleDownloadDestination.kt` 的 Rust 落地。
//!
//! Kotlin 版用随机访问文件句柄让多个分片同时写同一个文件；这里用
//! `Arc<Mutex<File>>` + `seek(offset)` 达到同样的效果，写入位置由分片自己
//! 维护，互不覆盖。原子改名/`.part` 后缀在上层由文件路径决定，本模块只负责
//! 打开目标文件、按偏移写入和 flush。

use std::fs::{File, OpenOptions};
use std::io::{self, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use super::connection::DestWriter;

#[derive(Clone, Debug)]
pub struct FileDestination {
    path: PathBuf,
    file: Arc<Mutex<File>>,
}

impl FileDestination {
    pub fn open(path: impl Into<PathBuf>) -> io::Result<Self> {
        let path = path.into();
        if let Some(parent) = path.parent() {
            if !parent.as_os_str().is_empty() {
                std::fs::create_dir_all(parent)?;
            }
        }
        let file = OpenOptions::new()
            .create(true)
            .read(true)
            .write(true)
            .truncate(false)
            .open(&path)?;
        Ok(Self {
            path,
            file: Arc::new(Mutex::new(file)),
        })
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    /// 上游 `getWriterFor(part)`：按分片当前偏移创建顺序写入器。
    pub fn writer(&self, offset: i64) -> FilePartWriter {
        FilePartWriter {
            file: self.file.clone(),
            offset,
        }
    }

    pub fn flush(&self) -> io::Result<()> {
        self.file.lock().unwrap().flush()
    }

    pub fn set_len(&self, len: u64) -> io::Result<()> {
        self.file.lock().unwrap().set_len(len)
    }
}

pub struct FilePartWriter {
    file: Arc<Mutex<File>>,
    offset: i64,
}

impl DestWriter for FilePartWriter {
    fn write(&mut self, data: &[u8]) -> io::Result<()> {
        let mut file = self.file.lock().unwrap();
        file.seek(SeekFrom::Start(self.offset as u64))?;
        file.write_all(data)?;
        self.offset += data.len() as i64;
        Ok(())
    }

    fn flush(&mut self) -> io::Result<()> {
        self.file.lock().unwrap().flush()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{SystemTime, UNIX_EPOCH};

    fn temp_file(name: &str) -> PathBuf {
        let unique = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        std::env::temp_dir().join(format!("qw-ab-dest-{name}-{unique}.bin"))
    }

    #[test]
    fn writes_at_part_offsets_without_overlap() {
        let path = temp_file("offset");
        let destination = FileDestination::open(&path).unwrap();
        let mut left = destination.writer(0);
        let mut right = destination.writer(4);
        left.write(b"abcd").unwrap();
        right.write(b"efgh").unwrap();
        destination.flush().unwrap();
        assert_eq!(std::fs::read(&path).unwrap(), b"abcdefgh");
        let _ = std::fs::remove_file(path);
    }

    #[test]
    fn writer_continues_from_its_own_offset() {
        let path = temp_file("continue");
        let destination = FileDestination::open(&path).unwrap();
        let mut writer = destination.writer(2);
        writer.write(b"xy").unwrap();
        writer.write(b"z").unwrap();
        destination.flush().unwrap();
        let data = std::fs::read(&path).unwrap();
        assert_eq!(&data[2..5], b"xyz");
        let _ = std::fs::remove_file(path);
    }
}
