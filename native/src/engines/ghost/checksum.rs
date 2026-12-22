//! 逐行移植自 Ghost Downloader 3 `app/checksum.py`：
//! `toChecksum`（4 MiB 分块、百分比进度回调）、`parseChecksum`、`matchChecksum`、
//! `COMMON_ALGORITHMS` 与 `ALGORITHMS`（Rust 侧支持 md5/sha1/sha224/256/384/512、
//! sha3_224/256/384/512、shake_128/256（分别 32/64 字节）、blake2b/blake2s）。
//!
//! 上游：https://github.com/XiaoYouChR/Ghost-Downloader-3 （GPL-3.0）
//! 与本体一致按 AGPL-3.0-or-later 兼容方式移植，保留上游版权。

use std::collections::BTreeMap;
use std::fs::File;
use std::io::Read;
use std::path::Path;

use blake2::{Blake2b512, Blake2s256};
use md5::Md5;
use sha1::Sha1;
use sha2::{Digest as Sha2Digest, Sha224, Sha256, Sha384, Sha512};
use sha3::{Digest as Sha3Digest, Sha3_224, Sha3_256, Sha3_384, Sha3_512};
use shake::{ExtendableOutput, Shake128, Shake256, Update as ShakeUpdate, XofReader};

pub const COMMON_ALGORITHMS: &[&str] = &["md5", "sha1", "sha256", "sha512"];
/// 与上游 `sorted(hashlib.algorithms_available)` 在 OpenSSL 3 下的可用集合对齐。
pub const ALGORITHMS: &[&str] = &[
    "blake2b",
    "blake2s",
    "md5",
    "sha1",
    "sha224",
    "sha256",
    "sha384",
    "sha512",
    "sha3_224",
    "sha3_256",
    "sha3_384",
    "sha3_512",
    "shake_128",
    "shake_256",
];
pub const CHUNK_SIZE: usize = 4 * 1024 * 1024;

enum Hasher {
    Md5(Md5),
    Sha1(Sha1),
    Sha224(Sha224),
    Sha256(Sha256),
    Sha384(Sha384),
    Sha512(Sha512),
    Sha3_224(Sha3_224),
    Sha3_256(Sha3_256),
    Sha3_384(Sha3_384),
    Sha3_512(Sha3_512),
    Shake128(Shake128),
    Shake256(Shake256),
    Blake2b(Blake2b512),
    Blake2s(Blake2s256),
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
            "sha3_224" => Some(Self::Sha3_224(Sha3_224::new())),
            "sha3_256" => Some(Self::Sha3_256(Sha3_256::new())),
            "sha3_384" => Some(Self::Sha3_384(Sha3_384::new())),
            "sha3_512" => Some(Self::Sha3_512(Sha3_512::new())),
            "shake_128" => Some(Self::Shake128(Shake128::default())),
            "shake_256" => Some(Self::Shake256(Shake256::default())),
            "blake2b" => Some(Self::Blake2b(Blake2b512::new())),
            "blake2s" => Some(Self::Blake2s(Blake2s256::new())),
            _ => None,
        }
    }

    fn update(&mut self, chunk: &[u8]) {
        match self {
            Self::Md5(hasher) => Sha2Digest::update(hasher, chunk),
            Self::Sha1(hasher) => Sha2Digest::update(hasher, chunk),
            Self::Sha224(hasher) => Sha2Digest::update(hasher, chunk),
            Self::Sha256(hasher) => Sha2Digest::update(hasher, chunk),
            Self::Sha384(hasher) => Sha2Digest::update(hasher, chunk),
            Self::Sha512(hasher) => Sha2Digest::update(hasher, chunk),
            Self::Sha3_224(hasher) => Sha3Digest::update(hasher, chunk),
            Self::Sha3_256(hasher) => Sha3Digest::update(hasher, chunk),
            Self::Sha3_384(hasher) => Sha3Digest::update(hasher, chunk),
            Self::Sha3_512(hasher) => Sha3Digest::update(hasher, chunk),
            Self::Shake128(hasher) => ShakeUpdate::update(hasher, chunk),
            Self::Shake256(hasher) => ShakeUpdate::update(hasher, chunk),
            Self::Blake2b(hasher) => Sha3Digest::update(hasher, chunk),
            Self::Blake2s(hasher) => Sha3Digest::update(hasher, chunk),
        }
    }

    fn hex(self) -> String {
        fn encode(bytes: &[u8]) -> String {
            bytes.iter().map(|byte| format!("{byte:02x}")).collect()
        }
        match self {
            Self::Md5(hasher) => encode(&Sha2Digest::finalize(hasher)),
            Self::Sha1(hasher) => encode(&Sha2Digest::finalize(hasher)),
            Self::Sha224(hasher) => encode(&Sha2Digest::finalize(hasher)),
            Self::Sha256(hasher) => encode(&Sha2Digest::finalize(hasher)),
            Self::Sha384(hasher) => encode(&Sha2Digest::finalize(hasher)),
            Self::Sha512(hasher) => encode(&Sha2Digest::finalize(hasher)),
            Self::Sha3_224(hasher) => encode(&Sha3Digest::finalize(hasher)),
            Self::Sha3_256(hasher) => encode(&Sha3Digest::finalize(hasher)),
            Self::Sha3_384(hasher) => encode(&Sha3Digest::finalize(hasher)),
            Self::Sha3_512(hasher) => encode(&Sha3Digest::finalize(hasher)),
            Self::Blake2b(hasher) => encode(&Sha3Digest::finalize(hasher)),
            Self::Blake2s(hasher) => encode(&Sha3Digest::finalize(hasher)),
            Self::Shake128(hasher) => {
                let mut reader = ExtendableOutput::finalize_xof(hasher);
                let mut output = [0u8; 32];
                XofReader::read(&mut reader, &mut output);
                encode(&output)
            }
            Self::Shake256(hasher) => {
                let mut reader = ExtendableOutput::finalize_xof(hasher);
                let mut output = [0u8; 64];
                XofReader::read(&mut reader, &mut output);
                encode(&output)
            }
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
        assert!(to_checksum(&path, "not_a_hash", |_| {}).is_err());
    }

    #[test]
    fn computes_sha3_shake_and_blake2_like_hashlib() {
        let path = temp_file("extended.bin", b"downloaded");
        let expected = [
            (
                "blake2b",
                "8320e2f8823ef9fcf68874af39ed3a83c18d1e2c3ef96dfafca94f69efb7f0973830996435eafec4b4e4ed0a6256ae1ea4aea7210802b3acafca371286f1cfa2",
            ),
            (
                "blake2s",
                "1a241ac6853e3a033d37d7ea03fddbf1bee560b2e0df8744fa4767265b61be35",
            ),
            (
                "sha3_224",
                "80ff2e60d96439b76deaf97d972f87f22a1b647292f89421ebb71168",
            ),
            (
                "sha3_256",
                "031d47fe83f024cfc4cd704773c7d12e16834f8ee4d9a5ddd14a4c7390cc714c",
            ),
            (
                "sha3_384",
                "52a40e2e7e43ac5f32286cb46edf90f41936da472624899cf077cf56f7654fe503290e040cc8b5f504052475baf3ac17",
            ),
            (
                "sha3_512",
                "c3dfa1c717a3759b88c9fcb5745347dd28e6d9cb741a305e2e73ec2061049f51c11b0638f0e1ef188d96de5ed698f1b052b77b2bb7e84b082e462ab3b617282f",
            ),
            (
                "shake_128",
                "2799863b1523dec0e19081741867461df6edef10e88087fddf7e78eed6e925a3",
            ),
            (
                "shake_256",
                "d5e1b060c22433a7a7e61fde114fe37d7082ceb71321bb9456a8791e43a7040a098cc21727716dbbe1c6668721957121a2b1b65a200b92e473353aab80688a72",
            ),
        ];
        for (algorithm, digest) in expected {
            assert_eq!(
                to_checksum(&path, algorithm, |_| {}).unwrap(),
                digest,
                "{algorithm}"
            );
        }
        let _ = std::fs::remove_file(&path);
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
