// 1:1 移植自 Risuko 上游 `crates/risuko-engine/src/engine/falloc.rs`
// （commit 5e2c66c，MIT，Copyright © YueMiyuki and Risuko contributors）。
// 差异：tracing 日志换 eprintln!，测试用 std 临时目录替代 tempfile。

use std::fs::File;
use std::io;

use serde_json::Value;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Mode {
    None,
    Trunc,
    Falloc,
}

impl Mode {
    pub fn from_option(v: Option<&Value>) -> Self {
        match v.and_then(Value::as_str) {
            Some("none") => Mode::None,
            Some("trunc") => Mode::Trunc,
            Some("falloc") | Some("prealloc") => Mode::Falloc,
            _ => Mode::Falloc,
        }
    }
}

pub fn allocate(file: &File, len: u64, mode: Mode) -> io::Result<()> {
    match mode {
        Mode::None => Ok(()),
        Mode::Trunc => file.set_len(len),
        Mode::Falloc => match platform_fallocate(file, len) {
            Ok(()) => Ok(()),
            Err(e) if is_unsupported(&e) => {
                eprintln!(
                    "fallocate not supported on this filesystem ({e}), falling back to set_len"
                );
                file.set_len(len)
            }
            Err(e) => Err(e),
        },
    }
}

#[cfg(target_os = "linux")]
fn platform_fallocate(file: &File, len: u64) -> io::Result<()> {
    use std::os::unix::io::AsRawFd;
    let signed_len = libc::off_t::try_from(len).map_err(|_| {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            "fallocate length exceeds off_t range",
        )
    })?;
    let current_len = file.metadata()?.len();
    if len == 0 {
        return if current_len == 0 {
            Ok(())
        } else {
            file.set_len(0)
        };
    }
    // SAFETY: file descriptor is valid and open for the duration of fallocate
    let rc = unsafe { libc::fallocate(file.as_raw_fd(), 0, 0, signed_len) };
    if rc != 0 {
        return Err(io::Error::last_os_error());
    }
    if current_len > len {
        file.set_len(len)
    } else {
        Ok(())
    }
}

#[cfg(target_os = "macos")]
fn platform_fallocate(file: &File, len: u64) -> io::Result<()> {
    use std::os::unix::fs::MetadataExt;
    use std::os::unix::io::AsRawFd;
    #[repr(C)]
    struct Fstore {
        fst_flags: libc::c_uint,
        fst_posmode: libc::c_int,
        fst_offset: libc::off_t,
        fst_length: libc::off_t,
        fst_bytesalloc: libc::off_t,
    }
    const F_PREALLOCATE: libc::c_int = 42;
    const F_ALLOCATECONTIG: libc::c_uint = 0x2;
    const F_ALLOCATEALL: libc::c_uint = 0x4;
    const F_PEOFPOSMODE: libc::c_int = 3;

    let fd = file.as_raw_fd();
    if file.metadata()?.len() > len {
        file.set_len(len)?;
    }
    let allocated_len = file.metadata()?.blocks().saturating_mul(512);
    if allocated_len >= len {
        return file.set_len(len);
    }
    let needed = len - allocated_len;
    let signed_len = libc::off_t::try_from(needed).map_err(|_| {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            "fallocate length exceeds off_t range",
        )
    })?;
    let mut store = Fstore {
        fst_flags: F_ALLOCATECONTIG | F_ALLOCATEALL,
        fst_posmode: F_PEOFPOSMODE,
        fst_offset: 0,
        fst_length: signed_len,
        fst_bytesalloc: 0,
    };
    let rc = unsafe { libc::fcntl(fd, F_PREALLOCATE, &mut store as *mut Fstore) };
    if rc == -1 {
        let first_err = io::Error::last_os_error();
        store.fst_flags = F_ALLOCATEALL;
        let rc2 = unsafe { libc::fcntl(fd, F_PREALLOCATE, &mut store as *mut Fstore) };
        if rc2 == -1 {
            let second_err = io::Error::last_os_error();
            eprintln!(
                "F_PREALLOCATE failed (fd={fd}, first_err={first_err}, second_err={second_err}): contiguous and non-contiguous attempts both failed"
            );
            return Err(second_err);
        }
    }
    file.set_len(len)
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
fn platform_fallocate(file: &File, len: u64) -> io::Result<()> {
    file.set_len(len)
}

#[cfg(unix)]
fn is_unsupported(e: &io::Error) -> bool {
    // EINVAL means unsupported on Linux FUSE and old kernels, but is a real error elsewhere
    let Some(code) = e.raw_os_error() else {
        return false;
    };
    code == libc::ENOTSUP
        || code == libc::EOPNOTSUPP
        || code == libc::ENOSYS
        || (cfg!(target_os = "linux") && code == libc::EINVAL)
}

#[cfg(not(unix))]
fn is_unsupported(_: &io::Error) -> bool {
    false
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn temp_file(tag: &str) -> (std::path::PathBuf, std::path::PathBuf) {
        let dir = std::env::temp_dir().join(format!(
            "qwget-falloc-{tag}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("blob");
        (dir, path)
    }

    #[test]
    fn mode_parses() {
        assert_eq!(Mode::from_option(None), Mode::Falloc);
        assert_eq!(Mode::from_option(Some(&json!("none"))), Mode::None);
        assert_eq!(Mode::from_option(Some(&json!("trunc"))), Mode::Trunc);
        assert_eq!(Mode::from_option(Some(&json!("falloc"))), Mode::Falloc);
        assert_eq!(Mode::from_option(Some(&json!("prealloc"))), Mode::Falloc);
        assert_eq!(Mode::from_option(Some(&json!("garbage"))), Mode::Falloc);
    }

    #[test]
    fn allocate_grows_file() {
        let (dir, path) = temp_file("grow");
        let f = std::fs::File::create(&path).unwrap();
        allocate(&f, 4096, Mode::Falloc).unwrap();
        assert_eq!(std::fs::metadata(&path).unwrap().len(), 4096);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn allocate_none_leaves_file_untouched() {
        let (dir, path) = temp_file("none");
        let f = std::fs::File::create(&path).unwrap();
        allocate(&f, 4096, Mode::None).unwrap();
        assert_eq!(std::fs::metadata(&path).unwrap().len(), 0);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn allocate_on_resumed_file_reaches_target_len() {
        use std::io::Write;
        let (dir, path) = temp_file("resume");
        let mut f = std::fs::File::create(&path).unwrap();
        f.write_all(&[0u8; 2048]).unwrap();
        allocate(&f, 8192, Mode::Falloc).unwrap();
        assert_eq!(std::fs::metadata(&path).unwrap().len(), 8192);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn allocate_below_current_len_truncates_to_target() {
        use std::io::Write;
        let (dir, path) = temp_file("shrink");
        let mut f = std::fs::File::create(&path).unwrap();
        f.write_all(&[0u8; 8192]).unwrap();
        allocate(&f, 4096, Mode::Falloc).unwrap();
        assert_eq!(std::fs::metadata(&path).unwrap().len(), 4096);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
