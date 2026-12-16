//! 1:1 移植自 Risuko `crates/risuko-engine/src/engine/part_claim.rs`（v1.6，commit 5e2c66c，MIT）。
//!
//! 差异：`CancellationToken` → 本地 `CancelToken`；异步 `claim_part`/`claim_or_rename` 改为阻塞版
//! （轮询间隔 `cancellable_sleep`）；`tracing::info!` → `eprintln!`；测试用 std 临时目录。

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::{LazyLock, Mutex};
use std::time::Duration;

use super::mirror::CancelToken;
use serde_json::{Map, Value};

const PART_SUFFIX: &str = ".part";
const PART_CLAIM_WAIT: Duration = Duration::from_secs(5);
const PART_CLAIM_POLL: Duration = Duration::from_millis(50);
const MAX_NUMBERED_NAMES: u32 = 1000;
pub(crate) const RESERVED_PARTS_OPTION: &str = "risuko-reserved-parts";

pub(crate) struct PartClaim(PathBuf);

static ACTIVE_PARTS: LazyLock<Mutex<HashSet<PathBuf>>> = LazyLock::new(Default::default);

pub fn is_part_claimed(path: &Path) -> bool {
    let key = claim_key(path);
    ACTIVE_PARTS
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .contains(&key)
}

fn fold_component(name: &std::ffi::OsStr) -> std::ffi::OsString {
    #[cfg(any(target_os = "macos", windows))]
    {
        std::ffi::OsString::from(name.to_string_lossy().to_lowercase())
    }
    #[cfg(not(any(target_os = "macos", windows)))]
    {
        name.to_os_string()
    }
}

fn lexically_normalize(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for comp in path.components() {
        match comp {
            std::path::Component::Prefix(p) => out.push(p.as_os_str()),
            std::path::Component::RootDir => out.push(comp.as_os_str()),
            std::path::Component::CurDir => {}
            std::path::Component::ParentDir => match out.components().next_back() {
                Some(std::path::Component::Normal(_)) => {
                    out.pop();
                }
                Some(std::path::Component::RootDir | std::path::Component::Prefix(_)) => {}
                _ => out.push(comp.as_os_str()),
            },
            std::path::Component::Normal(name) => out.push(fold_component(name)),
        }
    }
    out
}

pub(crate) fn normalized_path_key(path: &Path) -> PathBuf {
    let mut missing = Vec::new();
    let mut existing = path;
    while !existing.exists() {
        let Some(name) = existing.file_name() else {
            return lexically_normalize(path);
        };
        missing.push(name);
        let Some(parent) = existing.parent().filter(|p| !p.as_os_str().is_empty()) else {
            return lexically_normalize(path);
        };
        existing = parent;
    }
    let mut full = existing
        .canonicalize()
        .unwrap_or_else(|_| existing.to_path_buf());
    for part in missing.into_iter().rev() {
        full.push(part);
    }
    lexically_normalize(&full)
}

fn claim_key(path: &Path) -> PathBuf {
    normalized_path_key(path)
}

impl PartClaim {
    pub(crate) fn acquire(path: &Path) -> Result<Self, String> {
        let key = claim_key(path);
        let mut active = ACTIVE_PARTS
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if !active.insert(key.clone()) {
            return Err(format!(
                "Another active download is already writing {}",
                path.display()
            ));
        }
        Ok(Self(key))
    }
}

impl Drop for PartClaim {
    fn drop(&mut self) {
        ACTIVE_PARTS
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .remove(&self.0);
    }
}

pub(crate) struct RenamedPart {
    pub filename: String,
    pub part_path: PathBuf,
}

fn part_reserved_elsewhere(options: &Map<String, Value>, part_path: &Path) -> bool {
    let target = normalized_path_key(part_path);
    part_path.exists()
        && options
            .get(RESERVED_PARTS_OPTION)
            .and_then(Value::as_array)
            .is_some_and(|parts| {
                parts
                    .iter()
                    .filter_map(Value::as_str)
                    .any(|reserved| normalized_path_key(Path::new(reserved)) == target)
            })
}

fn claim_part(part_path: &Path, cancel_token: &CancelToken) -> Result<PartClaim, String> {
    let deadline = std::time::Instant::now() + PART_CLAIM_WAIT;
    loop {
        match PartClaim::acquire(part_path) {
            Ok(claim) => return Ok(claim),
            Err(e) => {
                if std::time::Instant::now() >= deadline {
                    return Err(e);
                }
                if cancel_token.is_cancelled()
                    || !super::http::cancellable_sleep(cancel_token, PART_CLAIM_POLL)
                {
                    return Err(e);
                }
            }
        }
    }
}

fn claim_numbered_part(dir_path: &Path, filename: &str) -> Option<(RenamedPart, PartClaim)> {
    let name = filename.strip_suffix(PART_SUFFIX).unwrap_or(filename);
    let (stem, ext) = match name.rfind('.') {
        Some(dot) if dot > 0 => (&name[..dot], &name[dot..]),
        _ => (name, ""),
    };
    (1..=MAX_NUMBERED_NAMES).find_map(|n| {
        let numbered = format!("{stem}.{n}{ext}");
        let part_path = dir_path.join(format!("{numbered}{PART_SUFFIX}"));
        if part_path.exists() || dir_path.join(&numbered).exists() {
            return None;
        }
        let claim = PartClaim::acquire(&part_path).ok()?;
        Some((
            RenamedPart {
                filename: numbered,
                part_path,
            },
            claim,
        ))
    })
}

pub(crate) fn claim_or_rename(
    dir_path: &Path,
    filename: &str,
    part_path: &Path,
    options: &Map<String, Value>,
    auto_rename: bool,
    cancel_token: &CancelToken,
) -> Result<(PartClaim, Option<RenamedPart>), String> {
    let claimed = if part_reserved_elsewhere(options, part_path) {
        Err(format!(
            "{} belongs to another unfinished download",
            part_path.display()
        ))
    } else {
        claim_part(part_path, cancel_token)
    };
    match claimed {
        Ok(claim) => Ok((claim, None)),
        Err(e) if !auto_rename || cancel_token.is_cancelled() => Err(e),
        Err(e) => {
            let (renamed, claim) = claim_numbered_part(dir_path, filename).ok_or(e)?;
            eprintln!(
                "{filename:?} is being written by another download, saving as {:?}",
                renamed.filename
            );
            Ok((claim, Some(renamed)))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tmp_dir(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "qwget-partclaim-{tag}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn part_claim_refuses_a_second_writer_until_released() {
        let path = PathBuf::from("/claim-test/file.bin.part");
        let first = PartClaim::acquire(&path).unwrap();
        assert!(PartClaim::acquire(&path).is_err());
        assert!(PartClaim::acquire(&PathBuf::from("/claim-test/other.part")).is_ok());
        drop(first);
        assert!(PartClaim::acquire(&path).is_ok());
    }

    #[test]
    fn part_claim_treats_equivalent_paths_as_one() {
        let dir = tmp_dir("equiv");
        let sub = dir.join("downloads");
        std::fs::create_dir(&sub).unwrap();
        let direct = sub.join("file.bin.part");
        let dotted = sub.join("..").join("downloads").join("file.bin.part");
        let first = PartClaim::acquire(&direct).unwrap();
        assert!(PartClaim::acquire(&dotted).is_err());
        drop(first);
        let second = PartClaim::acquire(&dotted).unwrap();
        assert!(PartClaim::acquire(&direct).is_err());
        drop(second);
        assert!(PartClaim::acquire(&direct).is_ok());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn part_claim_folds_name_case_where_the_filesystem_does() {
        let dir = tmp_dir("case");
        let first = PartClaim::acquire(&dir.join("Setup.exe.part")).unwrap();
        let second = PartClaim::acquire(&dir.join("setup.exe.part"));
        assert_eq!(second.is_err(), cfg!(any(target_os = "macos", windows)));
        drop(first);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_claimed_part_is_waited_for_then_given_up_on() {
        let dir = tmp_dir("wait");
        let part = dir.join("file.bin.part");
        let cancel = CancelToken::new();

        let held = PartClaim::acquire(&part).unwrap();
        let (part2, cancel2) = (part.clone(), cancel.clone());
        let waiter = std::thread::spawn(move || claim_part(&part2, &cancel2).is_ok());
        std::thread::sleep(PART_CLAIM_WAIT / 4);
        drop(held);
        assert!(waiter.join().unwrap());

        let _held = PartClaim::acquire(&part).unwrap();
        assert!(claim_part(&part, &cancel).is_err());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_part_is_reserved_only_while_it_exists_and_is_listed() {
        let dir = tmp_dir("reserved");
        let part = dir.join("file.bin.part");
        let mut options = Map::new();
        options.insert(
            RESERVED_PARTS_OPTION.into(),
            serde_json::json!([part.to_string_lossy()]),
        );
        assert!(!part_reserved_elsewhere(&options, &part));
        std::fs::write(&part, b"theirs").unwrap();
        assert!(part_reserved_elsewhere(&options, &part));
        assert!(!part_reserved_elsewhere(&Map::new(), &part));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_numbered_name_skips_names_that_are_taken() {
        let dir = tmp_dir("numbered");
        let dir_path = &dir;
        std::fs::write(dir_path.join("file.1.bin"), b"done").unwrap();
        std::fs::write(dir_path.join("file.2.bin.part"), b"paused").unwrap();
        let _active = PartClaim::acquire(&dir_path.join("file.3.bin.part")).unwrap();

        let (renamed, _claim) = claim_numbered_part(dir_path, "file.bin").unwrap();
        assert_eq!(renamed.filename, "file.4.bin");
        assert_eq!(renamed.part_path, dir_path.join("file.4.bin.part"));
        assert!(PartClaim::acquire(&renamed.part_path).is_err());

        let (bare, _claim) = claim_numbered_part(dir_path, "download").unwrap();
        assert_eq!(bare.filename, "download.1");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_reserved_or_busy_part_is_renamed_or_refused() {
        let dir = tmp_dir("busy");
        let dir_path = &dir;
        let part = dir_path.join("file.bin.part");
        let cancel = CancelToken::new();
        let none = Map::new();

        let (claim, renamed) =
            claim_or_rename(dir_path, "file.bin", &part, &none, true, &cancel).unwrap();
        assert!(renamed.is_none());

        let (_second, renamed) =
            claim_or_rename(dir_path, "file.bin", &part, &none, true, &cancel).unwrap();
        assert_eq!(renamed.unwrap().filename, "file.1.bin");
        assert!(claim_or_rename(dir_path, "file.bin", &part, &none, false, &cancel).is_err());
        drop(claim);

        std::fs::write(&part, b"paused").unwrap();
        let mut reserved = Map::new();
        reserved.insert(
            RESERVED_PARTS_OPTION.into(),
            serde_json::json!([part.to_string_lossy()]),
        );
        let (_third, renamed) =
            claim_or_rename(dir_path, "file.bin", &part, &reserved, true, &cancel).unwrap();
        assert_eq!(renamed.unwrap().filename, "file.2.bin");
        assert!(claim_or_rename(dir_path, "file.bin", &part, &reserved, false, &cancel).is_err());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
