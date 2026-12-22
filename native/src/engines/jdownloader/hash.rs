//! 逐行移植自 JDownloader 2 `src/jd/plugins/download/HashInfo.java` 与 `HashResult.java`：
//! 哈希类型强弱顺序、`parse`/`importFromString`/`exportAsString`、Base64→Hex 规范化与
//! 大小写不敏感匹配，供 DirectHTTP 的 `newDownloadable` / 响应头 HashInfo 校验使用。
//! 上游 Copyright (C) JD-Team support@jdownloader.org（GPL-3.0，按 AGPL-3.0-or-later 兼容移植）。

use base64::Engine as _;
use std::fmt;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum HashType {
    // 顺序与上游 TYPE 枚举一致：ordinal 越小越强。
    Sha512,
    Whirlpool,
    Sha384,
    Sha256,
    Sha224,
    Sha1,
    Md5,
    Crc32c,
    Crc32,
    None,
}

impl HashType {
    pub const ALL: [HashType; 10] = [
        HashType::Sha512,
        HashType::Whirlpool,
        HashType::Sha384,
        HashType::Sha256,
        HashType::Sha224,
        HashType::Sha1,
        HashType::Md5,
        HashType::Crc32c,
        HashType::Crc32,
        HashType::None,
    ];

    pub fn digest(self) -> &'static str {
        match self {
            HashType::Sha512 => "SHA-512",
            HashType::Whirlpool => "WHIRLPOOL",
            HashType::Sha384 => "SHA-384",
            HashType::Sha256 => "SHA-256",
            HashType::Sha224 => "SHA-224",
            HashType::Sha1 => "SHA1",
            HashType::Md5 => "MD5",
            HashType::Crc32c => "CRC32C",
            HashType::Crc32 => "CRC32",
            HashType::None => "NONE",
        }
    }

    pub fn size(self) -> usize {
        match self {
            HashType::Sha512 => 128,
            HashType::Whirlpool => 128,
            HashType::Sha384 => 96,
            HashType::Sha256 => 64,
            HashType::Sha224 => 56,
            HashType::Sha1 => 40,
            HashType::Md5 => 32,
            HashType::Crc32c => 8,
            HashType::Crc32 => 8,
            HashType::None => 0,
        }
    }

    pub fn is_auto_mode(self) -> bool {
        !matches!(
            self,
            HashType::Whirlpool | HashType::Crc32c | HashType::None
        )
    }

    /// 对应 `TYPE.valueOf(name.replace("-", ""))`；禁止额外空白/大小写漂移。
    pub fn from_java_name(name: &str) -> Option<HashType> {
        let normalized = name.replace('-', "");
        match normalized.as_str() {
            "SHA512" => Some(HashType::Sha512),
            "WHIRLPOOL" => Some(HashType::Whirlpool),
            "SHA384" => Some(HashType::Sha384),
            "SHA256" => Some(HashType::Sha256),
            "SHA224" => Some(HashType::Sha224),
            "SHA1" => Some(HashType::Sha1),
            "MD5" => Some(HashType::Md5),
            "CRC32C" => Some(HashType::Crc32c),
            "CRC32" => Some(HashType::Crc32),
            "NONE" => Some(HashType::None),
            _ => None,
        }
    }
}

impl fmt::Display for HashType {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            HashType::Sha512 => "SHA512",
            HashType::Whirlpool => "WHIRLPOOL",
            HashType::Sha384 => "SHA384",
            HashType::Sha256 => "SHA256",
            HashType::Sha224 => "SHA224",
            HashType::Sha1 => "SHA1",
            HashType::Md5 => "MD5",
            HashType::Crc32c => "CRC32C",
            HashType::Crc32 => "CRC32",
            HashType::None => "NONE",
        })
    }
}

#[derive(Clone, Debug)]
pub struct HashInfo {
    hash: String,
    hash_type: HashType,
    trustworthy: bool,
    forced: bool,
    connection: bool,
}

impl PartialEq for HashInfo {
    fn eq(&self, other: &Self) -> bool {
        self.hash_type == other.hash_type && self.hash == other.hash
    }
}

impl Eq for HashInfo {}

impl std::hash::Hash for HashInfo {
    fn hash<H: std::hash::Hasher>(&self, state: &mut H) {
        // 对应 Java hashCode(): getHash().hashCode()
        self.hash.hash(state);
    }
}

impl HashInfo {
    /// 对应 `new HashInfo(hash, type, trustworthy, forced)`；错误文本与上游一致。
    pub fn new(
        hash: &str,
        hash_type: HashType,
        trustworthy: bool,
        forced: bool,
    ) -> Result<Self, String> {
        if hash_type == HashType::None {
            return Ok(Self {
                hash: String::new(),
                hash_type,
                trustworthy,
                forced,
                connection: false,
            });
        }
        if hash.is_empty() {
            return Err(format!("hash is empty:{hash_type}-{hash}"));
        }
        let hex_hash = if hash.len() >= 2 && hash.chars().all(|ch| ch.is_ascii_hexdigit()) {
            hash.to_string()
        } else if !hash.is_empty()
            && hash
                .chars()
                .all(|ch| ch.is_ascii_alphanumeric() || ch == '+' || ch == '/' || ch == '=')
            && hash.matches('=').count() <= 2
            && hash
                .find('=')
                .is_none_or(|index| hash[index..].chars().all(|ch| ch == '='))
        {
            let raw = base64::engine::general_purpose::STANDARD
                .decode(hash)
                .map_err(|_| format!("unsupported encoding:{hash_type}-{hash}"))?;
            let hex: String = raw.iter().map(|byte| format!("{byte:02x}")).collect();
            if hex.len() != hash_type.size() {
                return Err(format!("invalid hash size:{hash_type}-{hash}"));
            }
            hex
        } else {
            return Err(format!("unsupported encoding:{hash_type}-{hash}"));
        };
        if hex_hash.is_empty() {
            return Err(format!("hash is empty:{hash_type}-{hash}"));
        }
        let lower = hex_hash.to_ascii_lowercase();
        let normalized = if lower.len() < hash_type.size() {
            format!("{}{}", "0".repeat(hash_type.size() - lower.len()), lower)
        } else if lower.len() > hash_type.size() {
            return Err(format!("invalid hash size:{hash_type}-{hash}"));
        } else {
            lower
        };
        Ok(Self {
            hash: normalized,
            hash_type,
            trustworthy,
            forced,
            connection: false,
        })
    }

    /// 对应 `HTTPDownloader.ConnectionHashInfo(hash, type)`：
    /// trustworthy=true、forced=false，且 `isStrongerThan` 对任何普通 HashInfo 恒为 true。
    pub fn new_connection(hash: &str, hash_type: HashType) -> Result<Self, String> {
        let mut info = Self::new(hash, hash_type, true, false)?;
        info.connection = true;
        Ok(info)
    }

    pub fn is_connection_hash(&self) -> bool {
        self.connection
    }

    pub fn with_defaults(hash: &str, hash_type: HashType) -> Result<Self, String> {
        Self::new(hash, hash_type, true, false)
    }

    pub fn new_instance_safe(
        hash: &str,
        hash_type: HashType,
        trustworthy: bool,
        forced: bool,
    ) -> Option<Self> {
        Self::new(hash, hash_type, trustworthy, forced).ok()
    }

    pub fn hash(&self) -> &str {
        &self.hash
    }

    pub fn hash_type(&self) -> HashType {
        self.hash_type
    }

    pub fn is_none(&self) -> bool {
        self.hash_type == HashType::None
    }

    pub fn is_trustworthy(&self) -> bool {
        self.trustworthy
    }

    pub fn is_forced(&self) -> bool {
        self.forced
    }

    /// 对应 `isStrongerThan`：ConnectionHashInfo 对任何非 ConnectionHashInfo 恒为 true；
    /// 其余情况按 TYPE ordinal 更小更强；任何 HashInfo 强于 null。
    pub fn is_stronger_than(&self, other: Option<&HashInfo>) -> bool {
        match other {
            Some(other) => {
                if self.connection && !other.connection {
                    true
                } else {
                    self.hash_type < other.hash_type
                }
            }
            None => true,
        }
    }

    pub fn export_as_string(&self) -> String {
        format!(
            "{}|{}|{}|{}",
            self.hash_type,
            if self.trustworthy { 1 } else { 0 },
            if self.forced { 1 } else { 0 },
            self.hash
        )
    }

    /// 对应 `HashInfo.importFromString`。
    pub fn import_from_string(value: Option<&str>) -> Option<Self> {
        let value = value?;
        let parts: Vec<&str> = value.split('|').collect();
        match parts.len() {
            3 => {
                let hash_type = HashType::from_java_name(parts[0])?;
                let trustworthy = parts[1] == "1";
                Self::new_instance_safe(parts[2], hash_type, trustworthy, false)
            }
            4 => {
                let hash_type = HashType::from_java_name(parts[0])?;
                let trustworthy = parts[1] == "1";
                let forced = parts[2] == "1";
                Self::new_instance_safe(parts[3], hash_type, trustworthy, forced)
            }
            _ => None,
        }
    }

    /// 对应 `HashInfo.parse(hash, requestedType, isTrustWorthy, isForced)`。
    pub fn parse(
        hash: &str,
        requested_type: Option<HashType>,
        is_trustworthy: bool,
        is_forced: bool,
    ) -> Option<Self> {
        let mut hash_text = hash.to_string();
        let mut requested = requested_type;
        if requested.is_none() && (hash.contains(':') || hash.contains(']')) {
            let regex =
                regex::Regex::new(r"^\s*(?:\[\s*(.*?)\s*]|(.*?)\s*:)\s*([a-fA-F0-9]+)").ok()?;
            let captures = regex.captures(&hash_text)?;
            let type_name = captures.get(1).or_else(|| captures.get(2))?.as_str().trim();
            requested = Some(HashType::from_java_name(type_name)?);
            hash_text = captures.get(3)?.as_str().to_string();
        }
        if requested.is_none() {
            let normalized = hash_text.trim().to_ascii_lowercase();
            for hash_type in HashType::ALL {
                if hash_type.is_auto_mode() && hash_type.size() == normalized.len() {
                    return Self::new(&normalized, hash_type, is_trustworthy, is_forced).ok();
                }
            }
            return None;
        }
        let hash_type = requested?;
        if hash_type.size() != hash_text.len() {
            return None;
        }
        Self::new(&hash_text, hash_type, is_trustworthy, is_forced).ok()
    }

    pub fn parse_simple(hash: &str) -> Option<Self> {
        Self::parse(hash, None, true, false)
    }
}

impl fmt::Display for HashInfo {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "HashInfo:TYPE:{}|Hash:{}|Trustworthy:{}|Forced:{}",
            self.hash_type, self.hash, self.trustworthy, self.forced
        )
    }
}

/// 对应 `jd.plugins.download.HashResult`；`FinalLinkState` 以简化的结果枚举表达。
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum HashFinalState {
    Finished(String),
    Failed(String),
}

#[derive(Clone, Debug)]
pub struct HashResult {
    hash_info: HashInfo,
    file_hash: String,
}

impl HashResult {
    pub fn new(hash_info: HashInfo, file_hash: impl Into<String>) -> Self {
        Self {
            hash_info,
            file_hash: file_hash.into(),
        }
    }

    pub fn file_hash(&self) -> &str {
        &self.file_hash
    }

    pub fn hash_info(&self) -> &HashInfo {
        &self.hash_info
    }

    pub fn matches(&self) -> bool {
        self.hash_info.hash.eq_ignore_ascii_case(&self.file_hash)
    }

    pub fn final_link_state(&self) -> HashFinalState {
        let prefix = if self.matches() { "FINISHED" } else { "FAILED" };
        let suffix = match self.hash_info.hash_type {
            HashType::Whirlpool => "_WHIRLPOOL",
            HashType::Sha512 => "_SHA512",
            HashType::Sha384 => "_SHA384",
            HashType::Sha256 => "_SHA256",
            HashType::Sha224 => "_SHA224",
            HashType::Sha1 => "_SHA1",
            HashType::Md5 => "_MD5",
            HashType::Crc32 => "_CRC32",
            HashType::Crc32c | HashType::None => "",
        };
        let label = format!("{prefix}{suffix}");
        if self.matches() {
            HashFinalState::Finished(label)
        } else {
            HashFinalState::Failed(label)
        }
    }
}

impl fmt::Display for HashResult {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "HashInfo: {}|HashResult:{}={}",
            self.hash_info,
            self.file_hash,
            self.matches()
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hash_type_sizes_and_strength_order_match_upstream() {
        assert_eq!(HashType::Sha512.size(), 128);
        assert_eq!(HashType::Md5.size(), 32);
        assert_eq!(HashType::None.size(), 0);
        assert!(HashType::Sha512.is_auto_mode());
        assert!(!HashType::Whirlpool.is_auto_mode());
        assert!(!HashType::Crc32c.is_auto_mode());
        assert!(HashType::Sha256 < HashType::Md5);
        let sha = HashInfo::with_defaults(&"a".repeat(64), HashType::Sha256).unwrap();
        let md5 = HashInfo::with_defaults(&"b".repeat(32), HashType::Md5).unwrap();
        assert!(sha.is_stronger_than(Some(&md5)));
        assert!(!md5.is_stronger_than(Some(&sha)));
        assert!(md5.is_stronger_than(None));
    }

    #[test]
    fn parse_auto_detects_hex_and_normalizes_case_and_zero_padding() {
        let hash = "ABCDEF0123456789ABCDEF0123456789ABCDEF0123456789ABCDEF0123456789";
        let parsed = HashInfo::parse_simple(hash).unwrap();
        assert_eq!(parsed.hash_type(), HashType::Sha256);
        assert_eq!(parsed.hash(), hash.to_ascii_lowercase());
        assert!(parsed.is_trustworthy());
        assert!(!parsed.is_forced());

        let odd = "1".repeat(63);
        assert!(HashInfo::parse_simple(&odd).is_none());
        let padded = HashInfo::new(&odd, HashType::Sha256, true, false).unwrap();
        assert_eq!(padded.hash(), format!("0{odd}"));
        let oversized = "a".repeat(65);
        assert!(HashInfo::new(&oversized, HashType::Sha256, true, false).is_err());

        let colon = format!("SHA-256:{hash}");
        let parsed = HashInfo::parse(&colon, None, false, true).unwrap();
        assert_eq!(parsed.hash_type(), HashType::Sha256);
        assert_eq!(parsed.hash(), hash.to_ascii_lowercase());
        assert!(!parsed.is_trustworthy());
        assert!(parsed.is_forced());

        let bracket = format!("[MD5] {}", "A".repeat(32));
        let parsed = HashInfo::parse(&bracket, None, true, false).unwrap();
        assert_eq!(parsed.hash_type(), HashType::Md5);
        assert!(HashInfo::parse_simple("1234").is_none());
        assert!(HashInfo::parse_simple("xyz").is_none());
        assert!(HashInfo::parse_simple(&"a".repeat(33)).is_none());
    }

    #[test]
    fn parse_accepts_base64_and_rejects_bad_sizes_or_encodings() {
        let raw = [0xabu8; 32];
        let b64 = base64::engine::general_purpose::STANDARD.encode(raw);
        // 上游 parse 要求 length == type.size，Base64 由构造器解码。
        assert!(HashInfo::parse(&b64, Some(HashType::Sha256), true, false).is_none());
        let parsed = HashInfo::new(&b64, HashType::Sha256, true, false).unwrap();
        assert_eq!(parsed.hash(), "ab".repeat(32));
        // 上游 hex 正则 ^[a-fA-F0-9]{2,}$，短串按左补零处理。
        assert_eq!(
            HashInfo::new("abc", HashType::Md5, true, false)
                .unwrap()
                .hash(),
            format!("{}abc", "0".repeat(29))
        );
        assert!(HashInfo::new("xyz", HashType::Md5, true, false).is_err());
        let err = HashInfo::new("!", HashType::Md5, true, false).unwrap_err();
        assert!(err.contains("unsupported encoding"));
        let err = HashInfo::new("", HashType::Md5, true, false).unwrap_err();
        assert!(err.contains("hash is empty"));
        let none = HashInfo::new("ignored", HashType::None, true, false).unwrap();
        assert!(none.is_none());
        assert_eq!(none.hash(), "");
    }

    #[test]
    fn import_export_roundtrip_and_result_matching() {
        let info = HashInfo::new(&"a".repeat(32), HashType::Md5, false, true).unwrap();
        let exported = info.export_as_string();
        assert_eq!(exported, format!("MD5|0|1|{}", "a".repeat(32)));
        let imported = HashInfo::import_from_string(Some(&exported)).unwrap();
        assert_eq!(imported, info);
        assert!(imported.is_forced());
        assert!(!imported.is_trustworthy());
        let three =
            HashInfo::import_from_string(Some(&format!("SHA1|1|{}", "b".repeat(40)))).unwrap();
        assert_eq!(three.hash_type(), HashType::Sha1);
        assert!(!three.is_forced());
        assert!(HashInfo::import_from_string(Some("BAD|1|abc")).is_none());
        assert!(HashInfo::import_from_string(Some("MD5|1")).is_none());
        assert!(HashInfo::import_from_string(None).is_none());

        let result = HashResult::new(info.clone(), "A".repeat(32));
        assert!(result.matches());
        assert_eq!(
            result.final_link_state(),
            HashFinalState::Finished("FINISHED_MD5".to_string())
        );
        let mismatch = HashResult::new(info, "c".repeat(32));
        assert!(!mismatch.matches());
        assert_eq!(
            mismatch.final_link_state(),
            HashFinalState::Failed("FAILED_MD5".to_string())
        );
        assert!(mismatch.to_string().contains("=false"));
        let crc32c = HashInfo::new(&"a".repeat(8), HashType::Crc32c, true, false).unwrap();
        let crc_result = HashResult::new(crc32c, "a".repeat(8));
        assert_eq!(
            crc_result.final_link_state(),
            HashFinalState::Finished("FINISHED".to_string())
        );
        let none_result =
            HashResult::new(HashInfo::new("", HashType::None, true, false).unwrap(), "");
        assert_eq!(
            none_result.final_link_state(),
            HashFinalState::Finished("FINISHED".to_string())
        );
    }
}
