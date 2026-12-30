//! 逐行移植自 AB Download Manager `shared/app/.../util/category/DefaultCategories.kt`
//! （提交 7d7c9362，v1.12.0 后补充程序类扩展名）。
//!
//! 上游：https://github.com/amir1376/ab-download-manager （Apache-2.0）。
//! 保留上游版权并按 AGPL-3.0-or-later 兼容方式并入本项目。

use std::path::{Path, PathBuf};

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Category {
    pub id: i32,
    pub name: String,
    pub path: PathBuf,
    pub accepted_file_types: Vec<String>,
}

impl Category {
    /// 上游 `Category.acceptFileName`：按扩展名（大小写不敏感）判断归类。
    pub fn accept_file_name(&self, name: &str) -> bool {
        let path = Path::new(name);
        let Some(extension) = path.extension().and_then(|value| value.to_str()) else {
            return false;
        };
        let lowered = extension.to_lowercase();
        self.accepted_file_types
            .iter()
            .any(|accepted| accepted == &lowered)
    }
}

fn category(id: i32, name: &str, base: &str, folder: &str, extensions: &[&str]) -> Category {
    Category {
        id,
        name: name.to_string(),
        path: Path::new(base).join(folder),
        accepted_file_types: extensions.iter().map(|value| value.to_string()).collect(),
    }
}

/// 对应 `getDefaultCategories()`，顺序与上游一致；`dmg` 同时出现在压缩包与
/// 程序列表，但按列表顺序优先归入 Compressed。
pub fn default_categories(base_dir: &Path) -> Vec<Category> {
    let base = base_dir.to_string_lossy();
    vec![
        category(
            0,
            "Compressed",
            &base,
            "Compressed",
            &[
                "zip", "rar", "7z", "tar", "gz", "bz2", "xz", "iso", "dmg", "tgz",
            ],
        ),
        category(
            1,
            "Programs",
            &base,
            "Programs",
            &[
                "apk", "exe", "msi", "msix", "bat", "sh", "jar", "app", "deb", "rpm",
                "appimage", "dmg", "pkg", "bin",
            ],
        ),
        category(
            2,
            "Videos",
            &base,
            "Videos",
            &[
                "mp4", "avi", "mkv", "mov", "wmv", "flv", "webm", "m4v", "3gp", "mpeg", "ts",
            ],
        ),
        category(
            3,
            "Music",
            &base,
            "Music",
            &[
                "mp3", "wav", "aac", "flac", "ogg", "aiff", "wma", "m4a",
            ],
        ),
        category(
            4,
            "Pictures",
            &base,
            "Pictures",
            &[
                "jpg", "jpeg", "png", "gif", "bmp", "tiff", "tif", "svg", "webp", "heic",
                "ico", "raw", "psd",
            ],
        ),
        category(
            5,
            "Documents",
            &base,
            "Documents",
            &[
                "doc", "docx", "pdf", "txt", "rtf", "odt", "xls", "xlsx", "ppt", "pptx", "csv",
                "epub", "pages",
            ],
        ),
    ]
}

/// 对应 `getCategoryOfFileName(name)`：取首个 accept 的类别。
pub fn category_of_file_name(base_dir: &Path, name: &str) -> Option<Category> {
    default_categories(base_dir)
        .into_iter()
        .find(|category| category.accept_file_name(name))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn extends_programs_with_new_package_formats() {
        let base = Path::new("/downloads");
        for name in [
            "Setup.msix",
            "Tool.AppImage",
            "installer.pkg",
            "android.apk",
            "linux.deb",
            "linux.rpm",
        ] {
            let category = category_of_file_name(base, name).unwrap();
            assert_eq!(category.id, 1, "{name}");
            assert_eq!(category.name, "Programs");
            assert_eq!(category.path, base.join("Programs"));
        }
        // 上游列表顺序：dmg 先命中 Compressed。
        assert_eq!(category_of_file_name(base, "disk.dmg").unwrap().id, 0);
        assert_eq!(
            category_of_file_name(base, "movie.MKV").unwrap().name,
            "Videos"
        );
        assert!(category_of_file_name(base, "no-extension").is_none());
    }
}
