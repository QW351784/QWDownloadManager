//! 上游 `Fetcher.verifyChecksum` 的逐行移植。
//!
//! 对应 Gopeed `internal/protocol/http/fetcher.go`；只在整份文件写完后校验，
//! 算法白名单、错误文案、64KiB 读缓冲与大小写折叠的比较方式与上游一致。
//! 许可证：GPL-3.0，本模块按 AGPL-3.0 兼容方式移植并保留上游版权。

use md5::Md5;
use sha1::Sha1;
use sha2::{Digest, Sha256};
use std::fs::File;
use std::io::Read;
use std::path::Path;

use crate::engines::gopeed::http::ChecksumOption;

const CHECKSUM_BUFFER_SIZE: usize = 64 * 1024;

/// 上游 `verifyChecksum`：未配置校验和时直接通过。
pub fn verify_checksum(path: &Path, option: Option<&ChecksumOption>) -> Result<(), String> {
    let Some(option) = option else {
        return Ok(());
    };
    if option.algorithm.trim().is_empty() && option.expected.trim().is_empty() {
        return Ok(());
    }
    let algorithm = option.algorithm.trim().to_ascii_lowercase();
    let actual = match algorithm.as_str() {
        "md5" => digest_file::<Md5>(path)?,
        "sha1" | "sha-1" => digest_file::<Sha1>(path)?,
        "sha256" | "sha-256" => digest_file::<Sha256>(path)?,
        _ => {
            return Err(format!(
                "unsupported checksum algorithm: {}",
                option.algorithm
            ))
        }
    };
    let expected = option.expected.trim().to_ascii_lowercase();
    if !actual.eq_ignore_ascii_case(&expected) {
        return Err(format!(
            "checksum mismatch: expected {expected}, got {actual}"
        ));
    }
    Ok(())
}

fn digest_file<D: Digest + Default>(path: &Path) -> Result<String, String> {
    let mut file = File::open(path)
        .map_err(|error| format!("open file for checksum verification failed: {error}"))?;
    let mut hasher = D::default();
    let mut buffer = vec![0u8; CHECKSUM_BUFFER_SIZE];
    loop {
        let read = file
            .read(&mut buffer)
            .map_err(|error| format!("calculate checksum failed: {error}"))?;
        if read == 0 {
            break;
        }
        hasher.update(&buffer[..read]);
    }
    let digest = hasher.finalize();
    let mut hex = String::with_capacity(digest.len() * 2);
    for byte in digest {
        hex.push_str(&format!("{byte:02x}"));
    }
    Ok(hex)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    fn temp_file(name: &str, data: &[u8]) -> std::path::PathBuf {
        // Windows 不允许文件名里出现引号，目录名只用进程号 + ASCII 标签。
        let dir =
            std::env::temp_dir().join(format!("qwget-checksum-{}-{}", std::process::id(), name));
        let _ = std::fs::create_dir_all(&dir);
        let path = dir.join("payload.bin");
        let mut file = File::create(&path).unwrap();
        file.write_all(data).unwrap();
        path
    }

    fn option(algorithm: &str, expected: &str) -> ChecksumOption {
        ChecksumOption {
            algorithm: algorithm.to_string(),
            expected: expected.to_string(),
        }
    }

    #[test]
    fn verifies_md5_sha1_sha256() {
        let path = temp_file("algos", b"abc");
        assert!(verify_checksum(
            &path,
            Some(&option("md5", "900150983CD24FB0D6963F7D28E17F72"))
        )
        .is_ok());
        assert!(verify_checksum(
            &path,
            Some(&option("sha1", "a9993e364706816aba3e25717850c26c9cd0d89d"))
        )
        .is_ok());
        assert!(verify_checksum(
            &path,
            Some(&option(
                "sha-256",
                "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
            ))
        )
        .is_ok());
        let _ = std::fs::remove_dir_all(path.parent().unwrap());
    }

    #[test]
    fn mismatch_reports_expected_and_actual() {
        let path = temp_file("mismatch", b"abc");
        let error = verify_checksum(&path, Some(&option("md5", "deadbeef"))).unwrap_err();
        assert_eq!(
            error,
            "checksum mismatch: expected deadbeef, got 900150983cd24fb0d6963f7d28e17f72"
        );
        let _ = std::fs::remove_dir_all(path.parent().unwrap());
    }

    #[test]
    fn unsupported_algorithm_matches_upstream_message() {
        let path = temp_file("unsupported", b"abc");
        let error = verify_checksum(&path, Some(&option("crc32", "1234"))).unwrap_err();
        assert_eq!(error, "unsupported checksum algorithm: crc32");
        let _ = std::fs::remove_dir_all(path.parent().unwrap());
    }

    #[test]
    fn empty_option_skips_file_access() {
        let missing = std::env::temp_dir().join("qwget-checksum-missing/payload.bin");
        assert!(verify_checksum(&missing, Some(&ChecksumOption::default())).is_ok());
        assert!(verify_checksum(&missing, None).is_ok());
        let error = verify_checksum(&missing, Some(&option("md5", "00"))).unwrap_err();
        assert!(
            error.starts_with("open file for checksum verification failed:"),
            "{error}"
        );
    }
}
