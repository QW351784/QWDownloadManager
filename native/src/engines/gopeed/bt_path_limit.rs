//! Gopeed BT 文件名长度校验：逐行移植上游
//! `internal/protocol/bt/path_limit.go` 与 `pkg/util/filename_limit.go`
//! 及其平台检测（Linux `statfs.f_namelen`、macOS `pathconf`、Windows
//! `GetVolumeInformation`），保留 Gopeed 版权（GPL-3.0）。

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};

use crate::engines::gopeed::bt::TorrentMeta;

/// 上游 `util.MaxFilenameLength`。
pub const MAX_FILENAME_LENGTH: i64 = 255;
pub const PART_FILE_SUFFIX: &str = ".part";

/// 上游 `util.FilenameLimit`：目录项单个分量的长度限制。
/// `utf16=false` 按 UTF-8 字节计，`utf16=true` 按 UTF-16 code unit 计。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FilenameLimit {
    pub max: i64,
    pub utf16: bool,
}

impl FilenameLimit {
    pub fn unit(&self) -> &'static str {
        if self.utf16 {
            "UTF-16 code units"
        } else {
            "bytes"
        }
    }

    pub fn len(&self, name: &str) -> i64 {
        if self.utf16 {
            name.encode_utf16().count() as i64
        } else {
            name.len() as i64
        }
    }
}

/// 上游 `existingAncestorDir`：目标目录尚未创建（例如新分类）时向上找到
/// 第一个已存在目录，保证查询的是目标卷而不是不存在的路径。
pub fn existing_ancestor_dir(dir: &Path) -> PathBuf {
    let mut cur = if dir.is_absolute() {
        dir.to_path_buf()
    } else {
        std::env::current_dir()
            .map(|cwd| cwd.join(dir))
            .unwrap_or_else(|_| dir.to_path_buf())
    };
    cur = clean_path(&cur);
    loop {
        if std::fs::metadata(&cur).map(|m| m.is_dir()).unwrap_or(false) {
            return cur;
        }
        let Some(parent) = cur.parent() else {
            return cur;
        };
        if parent == cur.as_path() {
            return cur;
        }
        cur = parent.to_path_buf();
    }
}

fn clean_path(path: &Path) -> PathBuf {
    use std::path::Component;
    let mut out = PathBuf::new();
    for component in path.components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => {
                if !out.pop() {
                    out.push(component.as_os_str());
                }
            }
            other => out.push(other.as_os_str()),
        }
    }
    out
}

pub fn filename_limit_for_dir(dir: &Path) -> FilenameLimit {
    volume_filename_limit(&existing_ancestor_dir(dir))
}

#[cfg(target_os = "linux")]
fn volume_filename_limit(target: &Path) -> FilenameLimit {
    use std::ffi::CString;
    use std::os::unix::ffi::OsStrExt;
    let fallback = FilenameLimit {
        max: MAX_FILENAME_LENGTH,
        utf16: false,
    };
    let Ok(path) = CString::new(target.as_os_str().as_bytes()) else {
        return fallback;
    };
    // SAFETY: statfs 是普通 C 结构，零初始化合法；路径指针在本调用期间有效。
    let mut stat: libc::statfs = unsafe { std::mem::zeroed() };
    if unsafe { libc::statfs(path.as_ptr(), &mut stat) } == 0 && stat.f_namelen > 0 {
        return FilenameLimit {
            max: stat.f_namelen as i64,
            utf16: false,
        };
    }
    fallback
}

#[cfg(target_os = "macos")]
fn volume_filename_limit(target: &Path) -> FilenameLimit {
    use std::ffi::CString;
    use std::os::unix::ffi::OsStrExt;
    let mut max = MAX_FILENAME_LENGTH;
    if let Ok(path) = CString::new(target.as_os_str().as_bytes()) {
        // SAFETY: path 是有效 NUL 结尾路径；pathconf 不写内存。
        let value = unsafe { libc::pathconf(path.as_ptr(), libc::_PC_NAME_MAX) };
        if value > 0 {
            max = value as i64;
        }
    }
    // APFS/HFS 等 macOS 主流文件系统按 UTF-16 code unit 限制；保守按 UTF-16
    // 校验不会高估容量（与上游 apfs/hfs 分支一致）。
    FilenameLimit { max, utf16: true }
}

#[cfg(windows)]
fn volume_filename_limit(target: &Path) -> FilenameLimit {
    use std::os::windows::ffi::OsStrExt;
    use windows::core::PCWSTR;
    use windows::Win32::Storage::FileSystem::{GetVolumeInformationW, GetVolumePathNameW};
    let fallback = FilenameLimit {
        max: MAX_FILENAME_LENGTH,
        utf16: true,
    };
    let wide: Vec<u16> = target
        .as_os_str()
        .encode_wide()
        .chain(std::iter::once(0))
        .collect();
    let mut root = [0u16; 260];
    if unsafe { GetVolumePathNameW(PCWSTR(wide.as_ptr()), &mut root) }.is_err() {
        return fallback;
    }
    let mut max_component: u32 = 0;
    if unsafe {
        GetVolumeInformationW(
            PCWSTR(root.as_ptr()),
            None,
            None,
            Some(&mut max_component as *mut u32),
            None,
            None,
        )
    }
    .is_ok()
        && max_component > 0
    {
        return FilenameLimit {
            max: max_component as i64,
            utf16: true,
        };
    }
    fallback
}

#[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
fn volume_filename_limit(_target: &Path) -> FilenameLimit {
    FilenameLimit {
        max: MAX_FILENAME_LENGTH,
        utf16: false,
    }
}

/// 上游 `validateTorrentPaths`：查询目标目录所在卷的分量长度限制并校验。
pub fn validate_torrent_paths(
    meta: &TorrentMeta,
    download_dir: &Path,
    selected: &[usize],
) -> Result<(), String> {
    if download_dir.as_os_str().is_empty() {
        return Ok(());
    }
    validate_torrent_paths_with_limit(meta, filename_limit_for_dir(download_dir), selected)
}

fn file_piece_bounds(offset: u64, length: u64, piece_length: u64) -> Option<(usize, usize)> {
    if length == 0 || piece_length == 0 {
        return None;
    }
    let first = offset / piece_length;
    let last = (offset + length - 1) / piece_length;
    Some((first as usize, last as usize))
}

/// 上游 `splitPathSegments`：按 `/`、`\` 拆段，忽略空段与 `.`。
fn split_path_segments(rel_path: &str) -> Vec<&str> {
    rel_path
        .split(|c| c == '/' || c == '\\')
        .filter(|segment| !segment.is_empty() && *segment != ".")
        .collect()
}

/// 上游 `validateTorrentPathsWithLimit`：逐个文件检查目录段、文件名与
/// 非空文件的 `.part` 后缀长度；未全选时还需校验与被选文件共享 piece
/// 边界的邻居（原选择集合固定，不向外扩散）。
pub fn validate_torrent_paths_with_limit(
    meta: &TorrentMeta,
    limit: FilenameLimit,
    selected: &[usize],
) -> Result<(), String> {
    if limit.max <= 0 || meta.files.is_empty() {
        return Ok(());
    }
    let files = &meta.files;
    let selection_set: HashSet<usize> = selected
        .iter()
        .copied()
        .filter(|idx| *idx < files.len())
        .collect();
    let all_selected = selected.is_empty() || selection_set.len() == files.len();
    let mut checked = selection_set;
    if !all_selected {
        let mut offsets = Vec::with_capacity(files.len());
        let mut cursor = 0u64;
        for file in files {
            offsets.push(cursor);
            cursor = cursor.saturating_add(file.length);
        }
        let mut boundary: HashMap<usize, ()> = HashMap::new();
        for &idx in &checked {
            if let Some((first, last)) =
                file_piece_bounds(offsets[idx], files[idx].length, meta.piece_length)
            {
                boundary.insert(first, ());
                boundary.insert(last, ());
            }
        }
        for (idx, file) in files.iter().enumerate() {
            if checked.contains(&idx) {
                continue;
            }
            if let Some((first, last)) =
                file_piece_bounds(offsets[idx], file.length, meta.piece_length)
            {
                if boundary.contains_key(&first) || boundary.contains_key(&last) {
                    checked.insert(idx);
                }
            }
        }
    }
    for (file_index, file) in files.iter().enumerate() {
        // 零长度文件即使未选中也会被文件存储创建，始终检查其路径。
        if !all_selected && !checked.contains(&file_index) && file.length > 0 {
            continue;
        }
        let (_, rel_path) = meta.file_layout(file_index)?;
        let segments = split_path_segments(&rel_path);
        for (index, segment) in segments.iter().enumerate() {
            let is_file = index + 1 == segments.len();
            let seg_len = limit.len(segment);
            if !is_file {
                if seg_len > limit.max {
                    return Err(format!(
                        "torrent directory name {segment:?} exceeds filesystem limit ({} > {} {})",
                        seg_len,
                        limit.max,
                        limit.unit()
                    ));
                }
                continue;
            }
            if seg_len > limit.max {
                return Err(format!(
                    "torrent file name {segment:?} exceeds filesystem limit ({} > {} {})",
                    seg_len,
                    limit.max,
                    limit.unit()
                ));
            }
            if file.length > 0 {
                let part_len = seg_len + PART_FILE_SUFFIX.len() as i64;
                if part_len > limit.max {
                    return Err(format!(
                        "torrent file name {segment:?} exceeds filesystem limit with {PART_FILE_SUFFIX} suffix ({} > {} {})",
                        part_len,
                        limit.max,
                        limit.unit()
                    ));
                }
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engines::gopeed::bt::TorrentFile;

    fn meta(name: &str, files: Vec<(Vec<&str>, u64)>, piece_length: u64) -> TorrentMeta {
        let single_file = files.len() == 1 && files[0].0.len() == 1 && files[0].0[0] == name;
        TorrentMeta {
            info_hash: [0u8; 20],
            name: name.to_string(),
            piece_length,
            piece_hashes: vec![[0u8; 20]; 1],
            total_length: files.iter().map(|(_, length)| *length).sum(),
            files: files
                .into_iter()
                .map(|(path, length)| TorrentFile {
                    path: path.into_iter().map(str::to_string).collect(),
                    length,
                })
                .collect(),
            private: true,
            trackers: Vec::new(),
            single_file,
        }
    }

    fn single(name: &str, length: u64) -> TorrentMeta {
        meta(name, vec![(vec![name], length)], 16 * 1024)
    }

    #[test]
    fn directory_and_file_limits_match_upstream_boundaries() {
        let dir255 = "界".repeat(85); // 255 UTF-8 bytes
        let dir258 = "界".repeat(86); // 258 UTF-8 bytes
        let file250 = "a".repeat(250);
        let file252 = "a".repeat(252);
        let file256 = "a".repeat(256);
        let limit = FilenameLimit {
            max: 255,
            utf16: false,
        };
        let pass = meta(
            "bundle",
            vec![
                (vec![dir255.as_str(), "a.txt"], 10),
                (vec![dir255.as_str(), "b.txt"], 10),
            ],
            16,
        );
        assert!(validate_torrent_paths_with_limit(&pass, limit, &[]).is_ok());

        let fail = meta(
            "bundle",
            vec![
                (vec![dir258.as_str(), "a.txt"], 10),
                (vec![dir258.as_str(), "b.txt"], 10),
            ],
            16,
        );
        let error = validate_torrent_paths_with_limit(&fail, limit, &[]).unwrap_err();
        assert!(error.contains(&dir258), "{error}");
        assert!(error.contains("torrent directory name"), "{error}");

        let root_too_long = meta("bundle", vec![(vec![dir258.as_str(), "a.txt"], 10)], 16);
        let error = validate_torrent_paths_with_limit(&root_too_long, limit, &[]).unwrap_err();
        assert!(error.contains(&dir258), "{error}");

        let error =
            validate_torrent_paths_with_limit(&single(&file256, 10), limit, &[]).unwrap_err();
        assert!(error.contains(&file256), "{error}");
        let error =
            validate_torrent_paths_with_limit(&single(&file252, 10), limit, &[]).unwrap_err();
        assert!(error.contains(".part"), "{error}");
        assert!(validate_torrent_paths_with_limit(&single(&file250, 10), limit, &[]).is_ok());
        assert!(validate_torrent_paths_with_limit(&single(&file252, 0), limit, &[]).is_ok());

        let stricter = FilenameLimit {
            max: 143,
            utf16: false,
        };
        let ecryptfs = meta("bundle", vec![(vec![&"x".repeat(150), "a.txt"], 10)], 16);
        let error = validate_torrent_paths_with_limit(&ecryptfs, stricter, &[]).unwrap_err();
        assert!(error.contains("143"), "{error}");
    }

    #[test]
    fn piece_sharing_neighbors_use_original_selection() {
        const PIECE_LEN: u64 = 16 * 1024;
        let long = "x".repeat(20);
        let build = |b: &str, c: &str| {
            meta(
                "bundle",
                vec![
                    (vec!["a", "a.bin"], PIECE_LEN + 100),
                    (vec![b, "b.bin"], PIECE_LEN),
                    (vec![c, "c.bin"], 100),
                ],
                PIECE_LEN,
            )
        };
        let limit = FilenameLimit {
            max: 10,
            utf16: false,
        };
        let error = validate_torrent_paths_with_limit(&build(&long, "c"), limit, &[0]).unwrap_err();
        assert!(error.contains(&long), "{error}");
        assert!(validate_torrent_paths_with_limit(&build("b", &long), limit, &[0]).is_ok());
        let error = validate_torrent_paths_with_limit(&build("b", &long), limit, &[2]).unwrap_err();
        assert!(error.contains(&long), "{error}");
        let error = validate_torrent_paths_with_limit(&build("b", &long), limit, &[1]).unwrap_err();
        assert!(error.contains(&long), "{error}");
        let error =
            validate_torrent_paths_with_limit(&build("b", &long), limit, &[0, 1, 2]).unwrap_err();
        assert!(error.contains(&long), "{error}");
        let error = validate_torrent_paths_with_limit(&build("b", &long), limit, &[]).unwrap_err();
        assert!(error.contains(&long), "{error}");
    }

    #[test]
    fn utf16_limit_counts_code_units() {
        let limit = FilenameLimit {
            max: 8,
            utf16: true,
        };
        assert_eq!(limit.len("界🚧🚧🚧.图"), 9);
        assert_eq!(limit.len("🚧🚧"), 4);
        assert_eq!(limit.unit(), "UTF-16 code units");
    }

    #[test]
    fn existing_ancestor_and_volume_limit_are_available() {
        let root = std::env::temp_dir().join(format!(
            "qwget-gopeed-path-limit-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&root).unwrap();
        let nested = root.join("new").join("nested");
        assert_eq!(existing_ancestor_dir(&nested), root);
        let limit = filename_limit_for_dir(&nested);
        assert!(limit.max > 0);
        assert_eq!(limit, filename_limit_for_dir(&root));
        let error =
            validate_torrent_paths(&single(&"x".repeat(258), 10), &nested, &[]).unwrap_err();
        assert!(error.contains(&"x".repeat(258)), "{error}");
        let _ = std::fs::remove_dir_all(&root);
    }
}
