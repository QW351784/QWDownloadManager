//! 逐行移植自 Ghost Downloader 3 `app/checksum.py`：
//! `toChecksum`（4 MiB 分块、百分比进度回调）、`parseChecksum`、`matchChecksum`、
//! `COMMON_ALGORITHMS` 与 `ALGORITHMS`（Rust 侧支持 md5/sha1/sha224/sha256/sha384/sha512）。
//!
//! 上游：https://github.com/XiaoYouChR/Ghost-Downloader-3 （GPL-3.0）
//! 与本体一致按 AGPL-3.0-or-later 兼容方式移植，保留上游版权。

use std::collections::BTreeMap;
use std::fs::File;
use std::io::Read;
use std::path::Path;

use md5::Md5;
use sha1::Sha1;
use sha2::{Digest, Sha224, Sha256, Sha384, Sha512};

pub const COMMON_ALGORITHMS: &[&str] = &["md5", "sha1", "sha256", "sha512"];
pub const ALGORITHMS: &[&str] = &["md5", "sha1", "sha224", "sha256", "sha384", "sha512"];
pub const CHUNK_SIZE: usize = 4 * 1024 * 1024;

enum Hasher {
    Md5(Md5),
    Sha1(Sha1),
    Sha224(Sha224),
    Sha256(Sha256),
    Sha384(Sha384),
    Sha512(Sha512),
}

impl Hasher {
    fn new(algorithm: &str) -> Option<Self> {
        match algorithm {
            "md5" => Some(Self::Md5(Md5::new())),
            "sha1" => Some(Self::Sha1(Sha1::new())),
            "sha224" => Some(Self::Sha224(Sha224::new())),
            "sha256" => Some(Self::Sha256(Sha256::new())),
            "sha384" => Some(Self::Sha384(Sha384::new())),
            "sha512" => Some(Self::Sha512(Sha512::new())),
            _ => None,
        }
    }

    fn update(&mut self, chunk: &[u8]) {
        match self {
            Self::Md5(hasher) => hasher.update(chunk),
            Self::Sha1(hasher) => hasher.update(chunk),
            Self::Sha224(hasher) => hasher.update(chunk),
            Self::Sha256(hasher) => hasher.update(chunk),
            Self::Sha384(hasher) => hasher.update(chunk),
            Self::Sha512(hasher) => hasher.update(chunk),
        }
    }

    fn hex(mut self) -> String {
        fn encode(bytes: &[u8]) -> String {
            bytes.iter().map(|byte| format!("{byte:02x}")).collect()
        }
        match &mut self {
            Self::Md5(hasher) => encode(&hasher.finalize_reset()),
            Self::Sha1(hasher) => encode(&hasher.finalize_reset()),
            Self::Sha224(hasher) => encode(&hasher.finalize_reset()),
            Self::Sha256(hasher) => encode(&hasher.finalize_reset()),
            Self::Sha384(hasher) => encode(&hasher.finalize_reset()),
            Self::Sha512(hasher) => encode(&hasher.finalize_reset()),
        }
    }
}

fn is_available(algorithm: &str) -> bool {
    ALGORITHMS.contains(&algorithm)
}

/// 对应上游 `toChecksum`：按 4 MiB 读取文件，每次读取回调 `done * 100 / size`。
pub fn to_checksum<F>(path: &Path, algorithm: &str, mut on_progress: F) -> Result<String, String>
where
    F: FnMut(u64),
{
    let algorithm = algorithm.trim().to_ascii_lowercase();
    if !is_available(&algorithm) {
        return Err(format!("不支持的校验算法：{algorithm}"));
    }
    let mut hasher =
        Hasher::new(&algorithm).ok_or_else(|| format!("不支持的校验算法：{algorithm}"))?;
    let mut file = File::open(path).map_err(|error| error.to_string())?;
    let size = file.metadata().map(|meta| meta.len()).unwrap_or(0);
    let mut buffer = vec![0u8; CHUNK_SIZE];
    let mut done: u64 = 0;
    loop {
        let read = file.read(&mut buffer).map_err(|error| error.to_string())?;
        if read == 0 {
            break;
        }
        hasher.update(&buffer[..read]);
        done += read as u64;
        if size > 0 {
            on_progress(done * 100 / size);
        }
    }
    Ok(hasher.hex())
}

/// 对应上游 `parseChecksum`：取首段空白前文本并转小写。
pub fn parse_checksum(text: &str) -> String {
    text.split_whitespace().next().unwrap_or("").to_lowercase()
}

/// 对应上游 `matchChecksum`：忽略大小写与 `sha256sum` 文件名后缀，返回命中的算法名。
pub fn match_checksum(checksums: &BTreeMap<String, String>, expected: &str) -> Option<String> {
    let expected = parse_checksum(expected);
    checksums
        .iter()
        .find(|(_, value)| value.as_str() == expected)
        .map(|(algorithm, _)| algorithm.clone())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_file(name: &str, bytes: &[u8]) -> std::path::PathBuf {
        let path =
            std::env::temp_dir().join(format!("qwget-checksum-{}-{name}", std::process::id()));
        std::fs::write(&path, bytes).unwrap();
        path
    }

    #[test]
    fn computes_common_digests_and_reports_percent() {
        let path = temp_file("a.bin", b"downloaded");
        let mut progress = Vec::new();
        let sha256 = to_checksum(&path, "sha256", |value| progress.push(value)).unwrap();
        assert_eq!(
            sha256,
            "b7a8a844a613be796bc1892dc480f9d92c50d32a5713a87758e5c5addc4ec814"
        );
        assert_eq!(progress, vec![100]);
        let md5 = to_checksum(&path, "MD5", |_| {}).unwrap();
        assert_eq!(md5, format!("{:x}", Md5::digest(b"downloaded")));
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn handles_empty_file_zero_progress_and_missing_file() {
        let path = temp_file("empty.bin", b"");
        let mut calls = 0;
        let digest = to_checksum(&path, "sha1", |_| calls += 1).unwrap();
        assert_eq!(digest, format!("{:x}", Sha1::digest(b"")));
        assert_eq!(calls, 0);
        let _ = std::fs::remove_file(&path);
        let missing = std::env::temp_dir().join("qwget-checksum-missing-file.bin");
        let _ = std::fs::remove_file(&missing);
        assert!(to_checksum(&missing, "sha256", |_| {}).is_err());
        assert!(to_checksum(&path, "shake_128", |_| {}).is_err());
    }

    #[test]
    fn parses_and_matches_checksum_text() {
        let mut checksums = BTreeMap::new();
        checksums.insert("md5".to_string(), "aa11".to_string());
        checksums.insert("sha256".to_string(), "bb22".to_string());
        assert_eq!(
            match_checksum(&checksums, "  BB22\n"),
            Some("sha256".into())
        );
        assert_eq!(
            match_checksum(&checksums, "BB22  ubuntu.iso\n"),
            Some("sha256".into())
        );
        assert_eq!(match_checksum(&checksums, "cc33"), None);
        assert_eq!(parse_checksum("AB12  ffmpeg.tar.gz\n"), "ab12");
    }
}
