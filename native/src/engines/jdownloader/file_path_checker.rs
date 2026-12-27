//! 逐行移植自 JDownloader 2
//! `src/jd/controlling/downloadcontroller/FilePathChecker.java` 与
//! `src/jd/controlling/downloadcontroller/BadFilePathException.java`。
//!
//! 上游 Copyright (C) JD-Team support@jdownloader.org（GPL-3.0，按 AGPL-3.0-or-later 兼容移植）。
//!
//! 说明：
//! - 保留上游 `CheckFlag` 五标记、默认文件/目录创建旗标、路径预检（Linux/macOS 挂载点根、
//!   Windows 259 字符上限与盘符/UNC 根检查）、逐级创建目录、文件写入测试及“短文件名写入
//!   探测”区分权限/文件名过长分支。
//! - `DebugMode.TRUE_IN_IDE_ELSE_FALSE` 为编译期常量 false，Windows IDE 专用预检分支不生效。
//! - Java `File` 的 null 入参在 Rust 中由类型系统排除；空路径按无父目录映射为
//!   `INVALID_DESTINATION`。

use std::fmt;
use std::fs::{self, OpenOptions};
use std::io;
use std::path::{Component, Path, PathBuf};

use super::unique_alltime_id::UniqueAlltimeID;

/// 对应 `BadFilePathException.PathFailureReason` 及 `getLabel()`。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PathFailureReason {
    PathSegmentTooLong,
    PathTooLong,
    PermissionProblem,
    FileAlreadyExists,
    FileAlreadyExistsAsFolder,
    InvalidDestination,
}

impl PathFailureReason {
    pub fn label(self) -> &'static str {
        match self {
            PathFailureReason::PathSegmentTooLong => {
                "A segment of path is too long to be used [in the current OS]"
            }
            PathFailureReason::PathTooLong => "Total length of path is too long",
            PathFailureReason::PermissionProblem => "Permission to write to path is not given",
            PathFailureReason::FileAlreadyExists => "File already exists",
            PathFailureReason::FileAlreadyExistsAsFolder => {
                "File can't be created because a directory with the same name already exists"
            }
            PathFailureReason::InvalidDestination => "This path cannot be used for unknown reasons",
        }
    }
}

/// 对应 `BadFilePathException`（继承 `IOException`）。
#[derive(Clone, Debug)]
pub struct BadFilePathException {
    file: PathBuf,
    reason: PathFailureReason,
    index: i32,
}

impl BadFilePathException {
    pub fn new(file: impl Into<PathBuf>) -> Self {
        Self::with_reason(file, PathFailureReason::InvalidDestination)
    }

    pub fn with_reason(file: impl Into<PathBuf>, reason: PathFailureReason) -> Self {
        Self::with_reason_and_index(file, reason, -1)
    }

    pub fn with_reason_and_index(
        file: impl Into<PathBuf>,
        reason: PathFailureReason,
        index: i32,
    ) -> Self {
        Self {
            file: file.into(),
            reason,
            index,
        }
    }

    pub fn get_file(&self) -> &Path {
        &self.file
    }

    pub fn get_reason(&self) -> PathFailureReason {
        self.reason
    }

    pub fn get_index(&self) -> i32 {
        self.index
    }

    /// 对应 `getProblematicPathSegment()`：index == -1 返回原文件，否则把文件到根的路径
    /// 自顶向下展开后按 index 取段；越界时按上游 `List.get` 语义不静默回退（Rust 用原文件
    /// 兜底并保留 index，避免 panic）。
    pub fn get_problematic_path_segment(&self) -> PathBuf {
        if self.index == -1 {
            return self.file.clone();
        }
        let mut path_list: Vec<PathBuf> = Vec::new();
        let mut next = Some(self.file.as_path());
        while let Some(current) = next {
            path_list.insert(0, current.to_path_buf());
            next = current.parent();
        }
        path_list
            .get(self.index as usize)
            .cloned()
            .unwrap_or_else(|| self.file.clone())
    }
}

impl fmt::Display for BadFilePathException {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}: {}", self.reason.label(), self.file.display())
    }
}

impl std::error::Error for BadFilePathException {}

/// 对应 `FilePathChecker.CheckFlag`。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CheckFlag {
    CheckFolderCreate,
    CheckFileWrite,
    CheckFileForTooLongFilename,
    IsFile,
    ErrorOnAlreadyExist,
}

/// 对应 `FilePathChecker.createFilePath(File)` 的默认旗标。
pub const DEFAULT_FILE_CHECK_FLAGS: [CheckFlag; 3] = [
    CheckFlag::IsFile,
    CheckFlag::CheckFileWrite,
    CheckFlag::CheckFileForTooLongFilename,
];

/// 对应 `createFilePath(File)`。
pub fn create_file_path(file: &Path) -> Result<(), BadFilePathException> {
    create_file_path_with_flags(file, &DEFAULT_FILE_CHECK_FLAGS)
}

/// 对应 `createFolderPath(File)`。
pub fn create_folder_path(file: &Path) -> Result<(), BadFilePathException> {
    create_file_path_with_flags(file, &[CheckFlag::CheckFolderCreate])
}

/// 对应 `createFilePath(File, CheckFlag...)`。
pub fn create_file_path_with_flags(
    file: &Path,
    flags: &[CheckFlag],
) -> Result<(), BadFilePathException> {
    let mut is_file = false;
    let mut check_file_write = false;
    let mut check_folder_create = false;
    let mut allow_check_for_too_long_filename = false;
    let mut error_on_file_already_exist = false;
    for flag in flags {
        match flag {
            CheckFlag::IsFile => is_file = true,
            CheckFlag::CheckFileWrite => check_file_write = true,
            CheckFlag::CheckFolderCreate => check_folder_create = true,
            CheckFlag::CheckFileForTooLongFilename => allow_check_for_too_long_filename = true,
            CheckFlag::ErrorOnAlreadyExist => error_on_file_already_exist = true,
        }
    }

    if file.as_os_str().is_empty() {
        return Err(BadFilePathException::with_reason(
            file,
            PathFailureReason::InvalidDestination,
        ));
    }
    if is_file && file.is_dir() {
        return Err(BadFilePathException::with_reason(
            file,
            PathFailureReason::FileAlreadyExistsAsFolder,
        ));
    } else if file.exists() {
        if file.is_file() && error_on_file_already_exist {
            return Err(BadFilePathException::with_reason(
                file,
                PathFailureReason::FileAlreadyExists,
            ));
        }
        return Ok(());
    }
    match file.parent() {
        Some(parent) if !parent.as_os_str().is_empty() => {}
        _ => {
            return Err(BadFilePathException::with_reason(
                file,
                PathFailureReason::InvalidDestination,
            ));
        }
    }

    validate_path(file)?;

    if !check_folder_create && !check_file_write {
        return Ok(());
    }

    // 构造从根到文件的路径列表，并找到最上层不存在段。
    let mut path_list: Vec<PathBuf> = Vec::new();
    let mut folder_create_start_segment_index: i32 = -1;
    let mut next = file.to_path_buf();
    let mut loop_index: i32 = 0;
    loop {
        path_list.insert(0, next.clone());
        // 上游条件：一旦遇到首个不存在段，之后每轮都会更新（最终取最高层循环下标）。
        if folder_create_start_segment_index != -1 || !next.exists() {
            folder_create_start_segment_index = loop_index;
        }
        match next.parent() {
            Some(parent) if !parent.as_os_str().is_empty() => {
                next = parent.to_path_buf();
                loop_index += 1;
            }
            _ => break,
        }
    }
    if folder_create_start_segment_index != -1 {
        let start = path_list.len() as i32 - folder_create_start_segment_index - 1;
        for index in start..path_list.len() as i32 {
            let index_usize = index as usize;
            let is_last_item = index_usize == path_list.len() - 1;
            if is_file && is_last_item {
                break;
            }
            let this_folder = &path_list[index_usize];
            if !this_folder.exists()
                && fs::create_dir(this_folder).is_err()
                && !this_folder.is_dir()
            {
                if cfg!(windows) && looks_like_too_long_windows_path_or_filename(this_folder) {
                    return Err(BadFilePathException::with_reason_and_index(
                        this_folder,
                        if is_file {
                            PathFailureReason::PathSegmentTooLong
                        } else {
                            PathFailureReason::PathTooLong
                        },
                        index,
                    ));
                } else {
                    return Err(BadFilePathException::with_reason_and_index(
                        this_folder,
                        PathFailureReason::PermissionProblem,
                        index,
                    ));
                }
            }
        }
    }

    if is_file && check_file_write {
        if file_write_check(file).is_err() {
            if !allow_check_for_too_long_filename {
                return Err(BadFilePathException::with_reason_and_index(
                    file,
                    PathFailureReason::PermissionProblem,
                    path_list.len() as i32 - 1,
                ));
            }
            let write_test2 = file.parent().unwrap_or_else(|| Path::new("")).join(format!(
                "jd_accessCheck_{}",
                UniqueAlltimeID::new().get_id()
            ));
            if write_test2.exists() {
                return Err(BadFilePathException::with_reason_and_index(
                    file,
                    PathFailureReason::PermissionProblem,
                    path_list.len() as i32 - 1,
                ));
            }
            if file_write_check(&write_test2).is_err() {
                return Err(BadFilePathException::with_reason_and_index(
                    file,
                    PathFailureReason::PermissionProblem,
                    path_list.len() as i32 - 1,
                ));
            }
            return Err(BadFilePathException::with_reason_and_index(
                file,
                PathFailureReason::PathSegmentTooLong,
                path_list.len() as i32 - 1,
            ));
        }
    }
    Ok(())
}

/// 路径预检（上游 `pathValidation:` 块）。
fn validate_path(file: &Path) -> Result<(), BadFilePathException> {
    if cfg!(target_os = "linux") || cfg!(target_os = "macos") {
        let components = path_components_for_validation(file);
        if components.len() >= 3 {
            let checking: Option<PathBuf> = if cfg!(target_os = "linux") {
                let user_name = std::env::var("USER")
                    .or_else(|_| std::env::var("LOGNAME"))
                    .unwrap_or_default();
                if components.len() >= 4
                    && components[1] == "run"
                    && components[2] == "media"
                    && !user_name.is_empty()
                    && components[3] == user_name
                {
                    if components.len() > 4 {
                        Some(
                            Path::new("/run/media")
                                .join(&user_name)
                                .join(&components[4]),
                        )
                    } else {
                        None
                    }
                } else if components[1] == "media" {
                    Some(Path::new("/media").join(&components[2]))
                } else if components[1] == "mnt" {
                    Some(Path::new("/mnt").join(&components[2]))
                } else {
                    None
                }
            } else if components[1] == "media" {
                Some(Path::new("/media").join(&components[2]))
            } else if components[1] == "mnt" {
                Some(Path::new("/mnt").join(&components[2]))
            } else if components[1] == "Volumes" {
                Some(Path::new("/Volumes").join(&components[2]))
            } else {
                None
            };
            if let Some(checking) = checking {
                if !(checking.exists() && checking.is_dir()) {
                    return Err(BadFilePathException::with_reason(
                        file,
                        PathFailureReason::InvalidDestination,
                    ));
                }
            }
        }
    }
    if cfg!(windows) {
        let absolute = file.to_string_lossy();
        if absolute.length_utf16() > 259 {
            return Err(BadFilePathException::with_reason(
                file,
                PathFailureReason::PathTooLong,
            ));
        }
        let components = path_components_for_validation(file);
        let checking: Option<PathBuf> = if let Some(root) = components.first() {
            let drive_like = root.len() == 3
                && root.as_bytes()[0].is_ascii_alphabetic()
                && (root.ends_with(":\\") || root.ends_with(":/"));
            if drive_like {
                Some(PathBuf::from(root))
            } else if root == "\\\\" && components.len() >= 3 {
                Some(PathBuf::from(format!(
                    "{}{}\\{}",
                    root, components[1], components[2]
                )))
            } else {
                None
            }
        } else {
            None
        };
        if let Some(checking) = checking {
            if !(checking.exists() && checking.is_dir()) {
                return Err(BadFilePathException::with_reason(
                    file,
                    PathFailureReason::InvalidDestination,
                ));
            }
        }
    }
    Ok(())
}

/// 近似 `CrossSystem.getPathComponents`：保留根/盘符/UNC 前缀，并追加普通分量。
fn path_components_for_validation(file: &Path) -> Vec<String> {
    let mut ret = Vec::new();
    #[cfg(windows)]
    {
        let text = file.to_string_lossy().replace('/', "\\");
        if text.starts_with("\\\\") {
            ret.push("\\\\".to_string());
            for part in text.trim_start_matches('\\').split('\\') {
                if !part.is_empty() {
                    ret.push(part.to_string());
                }
            }
            return ret;
        }
        if text.len() >= 2 && text.as_bytes()[1] == b':' {
            let root = format!("{}:\\", text.chars().next().unwrap());
            ret.push(root);
            let rest = text[2..].trim_start_matches('\\');
            for part in rest.split('\\') {
                if !part.is_empty() {
                    ret.push(part.to_string());
                }
            }
            return ret;
        }
    }
    for component in file.components() {
        match component {
            Component::RootDir => ret.push("/".to_string()),
            Component::Prefix(prefix) => {
                ret.push(prefix.as_os_str().to_string_lossy().into_owned())
            }
            Component::CurDir => {}
            Component::ParentDir => ret.push("..".to_string()),
            Component::Normal(part) => ret.push(part.to_string_lossy().into_owned()),
        }
    }
    ret
}

trait Utf16Len {
    fn length_utf16(&self) -> usize;
}

impl Utf16Len for str {
    fn length_utf16(&self) -> usize {
        self.encode_utf16().count()
    }
}

/// 对应 `fileWriteCheck(File)`：以读写方式创建/打开文件并立即关闭，再删除；删除失败抛 IO 错。
pub fn file_write_check(file: &Path) -> io::Result<()> {
    let handle = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .open(file)?;
    drop(handle);
    if fs::remove_file(file).is_err() {
        return Err(io::Error::new(
            io::ErrorKind::Other,
            "Failed to delete written file",
        ));
    }
    Ok(())
}

/// 对应 `looksLikeTooLongWindowsPathOrFilename(File)`：任一路径分量 UTF-16 长度 > 255。
pub fn looks_like_too_long_windows_path_or_filename(file: &Path) -> bool {
    path_components_for_validation(file)
        .iter()
        .any(|segment| looks_like_too_long_windows_path_segment(segment))
}

/// 对应 `looksLikeTooLongWindowsPathSegment(String)`。
pub fn looks_like_too_long_windows_path_segment(segment: &str) -> bool {
    segment.length_utf16() > 255
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engines::jdownloader::cleanup_test_dir;

    fn temp_dir(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "qwget_fpc_{}_{}_{}",
            name,
            std::process::id(),
            UniqueAlltimeID::new().get_id()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn creates_folder_and_file_paths_and_write_check_cleans_up() {
        let dir = temp_dir("create");
        let nested = dir.join("a").join("b");
        create_folder_path(&nested).unwrap();
        assert!(nested.is_dir());
        // 已存在目录再检查直接通过。
        create_folder_path(&nested).unwrap();

        let file = nested.join("download.bin");
        create_file_path(&file).unwrap();
        assert!(nested.is_dir());
        // 文件路径默认只做写测试并删除，不留下文件。
        assert!(!file.exists());
        // 仅校验不写入的旗标组合。
        let planned = dir.join("planned").join("x.bin");
        create_file_path_with_flags(&planned, &[CheckFlag::IsFile]).unwrap();
        assert!(!dir.join("planned").exists());

        cleanup_test_dir(&dir);
    }

    #[test]
    fn existing_paths_and_error_flags_match_upstream() {
        let dir = temp_dir("existing");
        let existing_dir = dir.join("folder");
        fs::create_dir(&existing_dir).unwrap();
        let err = create_file_path(&existing_dir).unwrap_err();
        assert_eq!(
            err.get_reason(),
            PathFailureReason::FileAlreadyExistsAsFolder
        );
        assert_eq!(err.get_index(), -1);
        assert!(format!("{err}").contains("directory with the same name"));

        let existing_file = dir.join("exists.bin");
        fs::write(&existing_file, b"x").unwrap();
        create_file_path(&existing_file).unwrap();
        let err = create_file_path_with_flags(
            &existing_file,
            &[CheckFlag::IsFile, CheckFlag::ErrorOnAlreadyExist],
        )
        .unwrap_err();
        assert_eq!(err.get_reason(), PathFailureReason::FileAlreadyExists);
        assert_eq!(err.get_file(), existing_file);

        // 目录默认校验允许已存在。
        create_folder_path(&existing_dir).unwrap();

        let empty = Path::new("");
        let err = create_file_path(empty).unwrap_err();
        assert_eq!(err.get_reason(), PathFailureReason::InvalidDestination);
        let bare = Path::new("barefile.txt");
        let err = create_file_path(bare).unwrap_err();
        assert_eq!(err.get_reason(), PathFailureReason::InvalidDestination);

        cleanup_test_dir(&dir);
    }

    #[test]
    fn permission_problem_and_problematic_segment_index() {
        let dir = temp_dir("permission");
        let blocking_file = dir.join("blocker");
        fs::write(&blocking_file, b"x").unwrap();
        let impossible = blocking_file.join("child.bin");
        let err = create_file_path(&impossible).unwrap_err();
        assert_eq!(err.get_reason(), PathFailureReason::PermissionProblem);
        assert_eq!(err.get_file(), impossible);
        // 写测试失败时上游使用 pathlist.size()-1（最后一个分量，即目标文件自身）。
        let path_list_len = impossible.ancestors().count();
        assert_eq!(err.get_index(), path_list_len as i32 - 1);
        let segment = err.get_problematic_path_segment();
        assert_eq!(segment, impossible);

        let plain = BadFilePathException::new(&blocking_file);
        assert_eq!(plain.get_reason(), PathFailureReason::InvalidDestination);
        assert_eq!(plain.get_problematic_path_segment(), blocking_file);
        assert_eq!(
            PathFailureReason::PathSegmentTooLong.label(),
            "A segment of path is too long to be used [in the current OS]"
        );

        cleanup_test_dir(&dir);
    }

    #[test]
    fn windows_length_helpers_use_utf16_units() {
        let ok = "a".repeat(255);
        let too_long = "a".repeat(256);
        assert!(!looks_like_too_long_windows_path_segment(&ok));
        assert!(looks_like_too_long_windows_path_segment(&too_long));
        // 中文每个字符 1 个 UTF-16 单元；emoji 占 2 个。
        assert!(!looks_like_too_long_windows_path_segment(&"中".repeat(255)));
        assert!(looks_like_too_long_windows_path_segment(&"中".repeat(256)));
        assert!(looks_like_too_long_windows_path_segment(&"😀".repeat(128)));
        let path = Path::new("/tmp").join(&too_long);
        assert!(looks_like_too_long_windows_path_or_filename(&path));
        assert!(!looks_like_too_long_windows_path_or_filename(
            &Path::new("/tmp").join(&ok)
        ));
    }
}
