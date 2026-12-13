//! 上游 `db/PartListFileStorage.kt` 的逐行移植。
//!
//! 每个下载 ID 对应 `<folder>/<id>.json`，内容为 `Parts` 的 kotlinx
//! serialization JSON（`{"type":"ranges","list":[...]}`）。写入走临时文件 +
//! 原子替换，避免进程中断留下半个 JSON。

use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use super::part::Parts;

#[derive(Clone, Debug)]
pub struct PartListFileStorage {
    pub folder: PathBuf,
}

impl PartListFileStorage {
    pub fn new(folder: impl Into<PathBuf>) -> Self {
        Self {
            folder: folder.into(),
        }
    }

    pub fn file_for_id(&self, id: i64) -> PathBuf {
        self.folder.join(format!("{id}.json"))
    }

    pub fn get_parts(&self, id: i64) -> Option<Parts> {
        let data = fs::read(self.file_for_id(id)).ok()?;
        serde_json::from_slice(&data).ok()
    }

    pub fn set_parts(&self, id: i64, parts: &Parts) -> io::Result<()> {
        fs::create_dir_all(&self.folder)?;
        let data = serde_json::to_vec(parts)
            .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))?;
        let target = self.file_for_id(id);
        let temp = self.folder.join(format!("{id}.json.tmp"));
        fs::write(&temp, data)?;
        replace_file(&temp, &target)
    }

    pub fn remove_parts(&self, id: i64) -> io::Result<()> {
        match fs::remove_file(self.file_for_id(id)) {
            Ok(()) => Ok(()),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
            Err(error) => Err(error),
        }
    }

    pub fn clear(&self) -> io::Result<()> {
        let entries = match fs::read_dir(&self.folder) {
            Ok(entries) => entries,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
            Err(error) => return Err(error),
        };
        for entry in entries {
            let path = entry?.path();
            if path.is_file() {
                let _ = fs::remove_file(path);
            }
        }
        Ok(())
    }
}

fn replace_file(temp: &Path, target: &Path) -> io::Result<()> {
    match fs::rename(temp, target) {
        Ok(()) => Ok(()),
        Err(error) => {
            // Windows 不允许 rename 覆盖已存在文件；先删目标再重试一次。
            if target.exists() {
                fs::remove_file(target)?;
                fs::rename(temp, target)
            } else {
                Err(error)
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engines::ab::part::{MediaSegment, Parts, RangedPart};
    use std::time::{SystemTime, UNIX_EPOCH};

    fn temp_dir(name: &str) -> PathBuf {
        let unique = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        std::env::temp_dir().join(format!("qw-ab-parts-{name}-{unique}"))
    }

    #[test]
    fn round_trips_ranges_json() {
        let dir = temp_dir("ranges");
        let store = PartListFileStorage::new(&dir);
        let parts = Parts::Ranges {
            list: vec![RangedPart::new(0, Some(49)), RangedPart::new(50, Some(99))],
        };
        store.set_parts(7, &parts).unwrap();
        assert_eq!(store.get_parts(7), Some(parts));
        let raw = fs::read_to_string(store.file_for_id(7)).unwrap();
        assert!(raw.contains("\"type\":\"ranges\""));
        assert!(raw.contains("\"list\""));
        store.remove_parts(7).unwrap();
        assert!(store.get_parts(7).is_none());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn round_trips_media_segments_json() {
        let dir = temp_dir("segments");
        let store = PartListFileStorage::new(&dir);
        let mut segment = MediaSegment::new(1, "https://example.com/a.ts", 4.5);
        segment.length = Some(1024);
        let parts = Parts::MediaSegments {
            list: vec![segment],
        };
        store.set_parts(9, &parts).unwrap();
        assert_eq!(store.get_parts(9), Some(parts));
        let raw = fs::read_to_string(store.file_for_id(9)).unwrap();
        assert!(raw.contains("\"type\":\"mediaSegments\""));
        assert!(raw.contains("\"segmentIndex\":1"));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn missing_or_invalid_files_return_none() {
        let dir = temp_dir("invalid");
        let store = PartListFileStorage::new(&dir);
        assert!(store.get_parts(1).is_none());
        fs::create_dir_all(&dir).unwrap();
        fs::write(store.file_for_id(1), b"not json").unwrap();
        assert!(store.get_parts(1).is_none());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn clear_removes_all_json_files() {
        let dir = temp_dir("clear");
        let store = PartListFileStorage::new(&dir);
        store
            .set_parts(
                1,
                &Parts::Ranges {
                    list: vec![RangedPart::new(0, Some(9))],
                },
            )
            .unwrap();
        store.clear().unwrap();
        assert!(store.get_parts(1).is_none());
        let _ = fs::remove_dir_all(&dir);
    }
}
