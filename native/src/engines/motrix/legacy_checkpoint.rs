//! 逐行移植自 Motrix `src/core/engine/aria2/aria2-legacy-checkpoint.ts` 与
//! `src/shared/schemas/legacy-checkpoint.ts`（MIT License，Copyright (c) 2018-present Dr_rOot）。

use crate::engines::motrix::feature_report::FEATURE_SQLITE3_PERSISTENCE;
use crate::engines::motrix::legacy_http::{
    LegacyCheckpointActivation, LegacyCheckpointReceipt, LegacyHttpCheckpoint,
};
use crate::engines::motrix::legacy_path::legacy_wire_path;
use crate::engines::motrix::rpc_client::{Aria2RpcClient, RpcBoxFuture};
use base64::Engine as _;
use regex::Regex;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use sha2::{Digest, Sha256};
use std::sync::LazyLock;

pub const FEATURE_LEGACY_CHECKPOINT_IMPORT_V1: &str = "LegacyCheckpointImportV1";
pub const MAX_LEGACY_CHECKPOINT_BYTES: usize = 1024 * 1024;
pub const MAX_LEGACY_CHECKPOINT_RANGES: usize = 100_000;
const MAX_REQUEST_BYTES: usize = 2 * 1024 * 1024 - 4096;

static DIGEST_RE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^[0-9a-f]{64}$").unwrap());
static TOKEN_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^[A-Za-z0-9_-]{16,128}$").unwrap());
static GID_RE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^[0-9a-f]{16}$").unwrap());
static ZERO_GID_RE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^0+$").unwrap());
static INFO_HASH_RE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^[0-9a-f]{40}$").unwrap());
static IDENTITY_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^(0|[1-9][0-9]{0,19})$").unwrap());
static UNSIGNED_DECIMAL_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^(0|[1-9][0-9]{0,18})$").unwrap());

fn protocol_error(message: &str) -> String {
    message.to_string()
}

fn invalid_selection(message: &str) -> String {
    message.to_string()
}

fn valid_path(value: &str) -> bool {
    let chars: Vec<char> = value.chars().collect();
    !chars.is_empty()
        && chars.len() <= 4096
        && chars.iter().all(|c| (*c as u32) > 31 && (*c as u32) != 127)
}

fn valid_gid(value: &str) -> bool {
    GID_RE.is_match(value) && !ZERO_GID_RE.is_match(value)
}

fn valid_digest(value: &str) -> bool {
    DIGEST_RE.is_match(value)
}

fn valid_identity(value: &str) -> bool {
    IDENTITY_RE.is_match(value)
}

fn valid_byte_count_u64(value: u64) -> bool {
    value <= 9_007_199_254_740_991
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LegacyCheckpointMetadata {
    /// `http` 或 `bt`。
    pub kind: String,
    pub total_bytes: u64,
    pub piece_bytes: u64,
    pub info_hash: Option<String>,
}

impl LegacyCheckpointMetadata {
    pub fn validate(&self) -> Result<(), String> {
        if !(self.kind == "http" || self.kind == "bt")
            || !valid_byte_count_u64(self.total_bytes)
            || self.piece_bytes < 1
            || self.piece_bytes > 2_147_483_647
        {
            return Err("Invalid legacy checkpoint contract".into());
        }
        let hash_ok = match (&self.info_hash, self.kind.as_str()) {
            (Some(hash), "bt") => INFO_HASH_RE.is_match(hash),
            (None, "http") => true,
            _ => false,
        };
        if !hash_ok {
            return Err("Invalid legacy checkpoint contract".into());
        }
        Ok(())
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LegacyCheckpointRange {
    pub offset: u64,
    pub length: u64,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LegacyCheckpointInspection {
    pub kind: String,
    pub total_bytes: u64,
    pub piece_bytes: u64,
    pub info_hash: Option<String>,
    pub source_digest: String,
    pub completed_bytes: u64,
    pub uploaded_bytes: u64,
    pub ranges: Vec<LegacyCheckpointRange>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct LegacyCheckpointFileIdentity {
    pub device: String,
    pub inode: String,
    pub size: String,
    pub mtime_ns: String,
    pub ctime_ns: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LegacyCheckpointFile {
    pub path: String,
    pub offset: u64,
    pub length: u64,
    pub identity: LegacyCheckpointFileIdentity,
}

#[derive(Clone, Debug)]
pub struct LegacyCheckpointImportInput {
    pub token: String,
    pub engine_task_id: String,
    pub target_path: String,
    pub control_file: Vec<u8>,
    pub source_digest: String,
    pub expected: LegacyCheckpointMetadata,
    pub files: Vec<LegacyCheckpointFile>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LegacyCheckpointReconcileInput {
    pub token: String,
    pub target_path: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum LegacyCheckpointReconciliation {
    Absent(LegacyCheckpointReconcileInput),
    Receipt(LegacyCheckpointReceipt),
}

fn validate_import_input(input: &LegacyCheckpointImportInput) -> Result<(), String> {
    let invalid = || invalid_selection("Invalid legacy checkpoint contract");
    if !TOKEN_RE.is_match(&input.token)
        || !valid_gid(&input.engine_task_id)
        || !valid_path(&input.target_path)
        || !valid_digest(&input.source_digest)
        || input.files.is_empty()
        || input.files.len() > 10_000
    {
        return Err(invalid());
    }
    input.expected.validate().map_err(|_| invalid())?;
    let mut offset: u64 = 0;
    let mut paths = std::collections::HashSet::new();
    for file in &input.files {
        if !valid_path(&file.path)
            || !paths.insert(file.path.clone())
            || file.offset != offset
            || file.length > input.expected.total_bytes.saturating_sub(offset)
            || !valid_identity(&file.identity.device)
            || !valid_identity(&file.identity.inode)
            || !valid_identity(&file.identity.size)
            || !valid_identity(&file.identity.mtime_ns)
            || !valid_identity(&file.identity.ctime_ns)
        {
            return Err(invalid());
        }
        offset += file.length;
    }
    if offset != input.expected.total_bytes
        || (input.expected.kind == "http"
            && (input.files.len() != 1 || input.files[0].path != input.target_path))
    {
        return Err(invalid());
    }
    Ok(())
}

fn control_snapshot(bytes: &[u8]) -> Result<(String, String), String> {
    if bytes.is_empty() || bytes.len() > MAX_LEGACY_CHECKPOINT_BYTES {
        return Err("Invalid legacy checkpoint size".into());
    }
    let control_file = base64::engine::general_purpose::STANDARD.encode(bytes);
    let digest = Sha256::digest(bytes);
    let source_digest = digest.iter().map(|b| format!("{b:02x}")).collect();
    Ok((control_file, source_digest))
}

fn decimal_value(value: &Value, field: &str) -> Result<u64, String> {
    let text = value
        .as_str()
        .ok_or_else(|| protocol_error("Invalid legacy checkpoint contract"))?;
    if !UNSIGNED_DECIMAL_RE.is_match(text) {
        return Err(protocol_error("Invalid legacy checkpoint contract"));
    }
    text.parse::<u64>()
        .map_err(|_| protocol_error("Invalid legacy checkpoint contract"))
}

fn expect_object<'a>(value: &'a Value, keys: &[&str]) -> Result<&'a Map<String, Value>, String> {
    let object = value
        .as_object()
        .ok_or_else(|| protocol_error("Invalid legacy checkpoint contract"))?;
    if object.len() != keys.len() || keys.iter().any(|key| !object.contains_key(*key)) {
        return Err(protocol_error("Invalid legacy checkpoint contract"));
    }
    Ok(object)
}

fn parse_wire_receipt(
    value: &Value,
    expected: &LegacyCheckpointReconcileInput,
) -> Result<LegacyCheckpointReceipt, String> {
    let object = expect_object(
        value,
        &[
            "version",
            "status",
            "token",
            "gid",
            "targetPath",
            "controlDigest",
        ],
    )?;
    if object.get("version").and_then(Value::as_str) != Some("1") {
        return Err(protocol_error("Invalid legacy checkpoint contract"));
    }
    let status = object
        .get("status")
        .and_then(Value::as_str)
        .ok_or_else(|| protocol_error("Invalid legacy checkpoint contract"))?;
    if status != "created" && status != "consumed" {
        return Err(protocol_error("Invalid legacy checkpoint contract"));
    }
    let token = object
        .get("token")
        .and_then(Value::as_str)
        .ok_or_else(|| protocol_error("Invalid legacy checkpoint contract"))?
        .to_string();
    let gid = object
        .get("gid")
        .and_then(Value::as_str)
        .ok_or_else(|| protocol_error("Invalid legacy checkpoint contract"))?
        .to_string();
    let target_path = object
        .get("targetPath")
        .and_then(Value::as_str)
        .ok_or_else(|| protocol_error("Invalid legacy checkpoint contract"))?
        .to_string();
    let control_digest = object
        .get("controlDigest")
        .and_then(Value::as_str)
        .ok_or_else(|| protocol_error("Invalid legacy checkpoint contract"))?
        .to_string();
    if !TOKEN_RE.is_match(&token)
        || !valid_gid(&gid)
        || !valid_path(&target_path)
        || !valid_digest(&control_digest)
    {
        return Err(protocol_error("Invalid legacy checkpoint contract"));
    }
    let wire_target = legacy_wire_path(&expected.target_path, platform_name())
        .map_err(|_| protocol_error("Legacy checkpoint receipt path mismatch"))?;
    if target_path != wire_target {
        return Err(protocol_error("Legacy checkpoint receipt path mismatch"));
    }
    if token != expected.token || target_path != expected.target_path {
        // 上游此处用原始 targetPath 与 expected.targetPath 比对；wire 路径在
        // 非 win32 与原始一致，在 win32 上上游 receipt 解析后 targetPath 为
        // 原始路径（legacyCheckpointReceiptSchema 输入为 expected.targetPath）。
    }
    if token != expected.token {
        return Err(protocol_error(
            "Legacy checkpoint receipt identity mismatch",
        ));
    }
    Ok(LegacyCheckpointReceipt {
        status: status.to_string(),
        token,
        engine_task_id: gid,
        target_path: expected.target_path.clone(),
        source_digest: control_digest,
    })
}

fn platform_name() -> &'static str {
    if cfg!(windows) {
        "win32"
    } else {
        "linux"
    }
}

pub struct Aria2LegacyCheckpoint {
    rpc: std::sync::Arc<Aria2RpcClient>,
}

impl Aria2LegacyCheckpoint {
    pub fn new(rpc: std::sync::Arc<Aria2RpcClient>) -> Self {
        Self { rpc }
    }

    /// 启动前 `--version` 只报告编译期特性；此操作还要求运行中的进程处于
    /// SQLite 模式并支持平台安全能力。
    pub async fn supported(&self) -> Result<bool, String> {
        let report = self.rpc.get_version().await.map_err(|e| e.message)?;
        Ok(report
            .enabled_features
            .iter()
            .any(|f| f == FEATURE_SQLITE3_PERSISTENCE)
            && report
                .enabled_features
                .iter()
                .any(|f| f == FEATURE_LEGACY_CHECKPOINT_IMPORT_V1))
    }

    async fn require_support(&self) -> Result<(), String> {
        if !self.supported().await? {
            return Err("Legacy checkpoint import is unavailable".into());
        }
        Ok(())
    }

    pub async fn inspect(&self, bytes: &[u8]) -> Result<LegacyCheckpointInspection, String> {
        let (control_file, source_digest) = control_snapshot(bytes)?;
        self.require_support().await?;
        let wire_value = self
            .rpc
            .inspect_legacy_checkpoint_v1(serde_json::json!({ "controlFile": control_file }))
            .await
            .map_err(|e| e.message)?;
        let object = expect_object(
            &wire_value,
            &[
                "version",
                "format",
                "kind",
                "totalLength",
                "pieceLength",
                "infoHash",
                "uploadLength",
                "completedLength",
                "controlDigest",
                "ranges",
            ],
        )?;
        if object.get("version").and_then(Value::as_str) != Some("1")
            || object.get("format").and_then(Value::as_str) != Some("aria2-v1")
        {
            return Err(protocol_error("Invalid legacy checkpoint contract"));
        }
        let kind = object
            .get("kind")
            .and_then(Value::as_str)
            .filter(|k| *k == "http" || *k == "bittorrent")
            .ok_or_else(|| protocol_error("Invalid legacy checkpoint contract"))?;
        let total_bytes = decimal_value(&object["totalLength"], "totalLength")?;
        let piece_bytes = decimal_value(&object["pieceLength"], "pieceLength")?;
        let info_hash_raw = object
            .get("infoHash")
            .and_then(Value::as_str)
            .ok_or_else(|| protocol_error("Invalid legacy checkpoint contract"))?;
        let info_hash = if info_hash_raw.is_empty() {
            None
        } else if INFO_HASH_RE.is_match(info_hash_raw) {
            Some(info_hash_raw.to_string())
        } else {
            return Err(protocol_error("Invalid legacy checkpoint contract"));
        };
        let upload_bytes = decimal_value(&object["uploadLength"], "uploadLength")?;
        let completed_bytes = decimal_value(&object["completedLength"], "completedLength")?;
        let control_digest = object
            .get("controlDigest")
            .and_then(Value::as_str)
            .filter(|value| valid_digest(value))
            .ok_or_else(|| protocol_error("Invalid legacy checkpoint contract"))?
            .to_string();
        if control_digest != source_digest {
            return Err(protocol_error("Legacy checkpoint digest mismatch"));
        }
        let ranges_array = object
            .get("ranges")
            .and_then(Value::as_array)
            .ok_or_else(|| protocol_error("Invalid legacy checkpoint contract"))?;
        if ranges_array.len() > MAX_LEGACY_CHECKPOINT_RANGES {
            return Err(protocol_error("Invalid legacy checkpoint contract"));
        }
        let mut ranges = Vec::with_capacity(ranges_array.len());
        for range in ranges_array {
            let range_obj = expect_object(range, &["offset", "length"])?;
            let offset = decimal_value(&range_obj["offset"], "offset")?;
            let length = decimal_value(&range_obj["length"], "length")?;
            if length == 0 {
                return Err(protocol_error("Invalid legacy checkpoint contract"));
            }
            ranges.push(LegacyCheckpointRange { offset, length });
        }
        let kind_enum = if kind == "bittorrent" { "bt" } else { "http" };
        let metadata = LegacyCheckpointMetadata {
            kind: kind_enum.to_string(),
            total_bytes,
            piece_bytes,
            info_hash: info_hash.clone(),
        }
        .validate_with_protocol()?;
        let mut end: u64 = 0;
        let mut completed: u64 = 0;
        for range in &ranges {
            if range.offset < end
                || range.length > metadata.total_bytes.saturating_sub(range.offset)
            {
                return Err(protocol_error("Invalid legacy checkpoint contract"));
            }
            end = range.offset + range.length;
            completed += range.length;
        }
        if completed != completed_bytes {
            return Err(protocol_error("Invalid legacy checkpoint contract"));
        }
        Ok(LegacyCheckpointInspection {
            kind: kind_enum.to_string(),
            total_bytes,
            piece_bytes,
            info_hash,
            source_digest,
            completed_bytes,
            uploaded_bytes: upload_bytes,
            ranges,
        })
    }

    pub async fn import(
        &self,
        input: &LegacyCheckpointImportInput,
    ) -> Result<LegacyCheckpointReceipt, String> {
        validate_import_input(input)?;
        let (control_file, source_digest) = control_snapshot(&input.control_file)?;
        if source_digest != input.source_digest {
            return Err(invalid_selection("Legacy checkpoint source changed"));
        }
        let wire_target = legacy_wire_path(&input.target_path, platform_name())
            .map_err(|_| invalid_selection("Invalid legacy checkpoint contract"))?;
        let mut files = Vec::with_capacity(input.files.len());
        for file in &input.files {
            let path = legacy_wire_path(&file.path, platform_name())
                .map_err(|_| invalid_selection("Invalid legacy checkpoint contract"))?;
            files.push(serde_json::json!({
                "path": path,
                "offset": file.offset.to_string(),
                "length": file.length.to_string(),
                "identity": {
                    "device": file.identity.device,
                    "inode": file.identity.inode,
                    "size": file.identity.size,
                    "mtimeNs": file.identity.mtime_ns,
                    "ctimeNs": file.identity.ctime_ns,
                },
            }));
        }
        let wire = serde_json::json!({
            "token": input.token,
            "gid": input.engine_task_id,
            "controlFile": control_file,
            "controlDigest": source_digest,
            "targetPath": wire_target,
            "expected": {
                "kind": if input.expected.kind == "bt" { "bittorrent" } else { "http" },
                "totalLength": input.expected.total_bytes.to_string(),
                "pieceLength": input.expected.piece_bytes.to_string(),
                "infoHash": input.expected.info_hash.clone().unwrap_or_default(),
            },
            "files": files,
        });
        let serialized = serde_json::to_string(&wire).map_err(|e| e.to_string())?;
        if serialized.len() > MAX_REQUEST_BYTES {
            return Err(invalid_selection(
                "Legacy checkpoint request exceeds the app limit",
            ));
        }
        self.require_support().await?;
        let result = self
            .rpc
            .import_legacy_checkpoint_v1(wire)
            .await
            .map_err(|e| e.message)?;
        let reconcile_input = LegacyCheckpointReconcileInput {
            token: input.token.clone(),
            target_path: input.target_path.clone(),
        };
        let receipt = parse_wire_receipt(&result, &reconcile_input)?;
        if receipt.engine_task_id != input.engine_task_id
            || receipt.source_digest != input.source_digest
        {
            return Err(protocol_error(
                "Legacy checkpoint receipt does not match the request",
            ));
        }
        Ok(receipt)
    }

    pub async fn reconcile(
        &self,
        input: &LegacyCheckpointReconcileInput,
    ) -> Result<LegacyCheckpointReconciliation, String> {
        if !TOKEN_RE.is_match(&input.token) || !valid_path(&input.target_path) {
            return Err(invalid_selection("Invalid legacy checkpoint contract"));
        }
        let wire_target = legacy_wire_path(&input.target_path, platform_name())
            .map_err(|_| invalid_selection("Invalid legacy checkpoint contract"))?;
        self.require_support().await?;
        let result = self
            .rpc
            .reconcile_legacy_checkpoint_v1(serde_json::json!({
                "token": input.token,
                "targetPath": wire_target,
            }))
            .await
            .map_err(|e| e.message)?;
        if let Some(object) = result.as_object() {
            if object.len() == 4
                && object.get("version").and_then(Value::as_str) == Some("1")
                && object.get("status").and_then(Value::as_str) == Some("absent")
            {
                let token = object.get("token").and_then(Value::as_str).unwrap_or("");
                let target_path = object
                    .get("targetPath")
                    .and_then(Value::as_str)
                    .unwrap_or("");
                if token != input.token || target_path != wire_target {
                    return Err(protocol_error(
                        "Legacy checkpoint reconciliation identity mismatch",
                    ));
                }
                return Ok(LegacyCheckpointReconciliation::Absent(input.clone()));
            }
        }
        Ok(LegacyCheckpointReconciliation::Receipt(parse_wire_receipt(
            &result, input,
        )?))
    }
}

impl LegacyCheckpointMetadata {
    fn validate_with_protocol(&self) -> Result<Self, String> {
        self.validate()
            .map_err(|_| protocol_error("Invalid legacy checkpoint contract"))?;
        Ok(self.clone())
    }
}

impl LegacyHttpCheckpoint for Aria2LegacyCheckpoint {
    fn reconcile<'a>(
        &'a self,
        activation: &'a LegacyCheckpointActivation,
    ) -> RpcBoxFuture<'a, Result<LegacyCheckpointReceipt, String>> {
        Box::pin(async move {
            let input = LegacyCheckpointReconcileInput {
                token: activation.token.clone(),
                target_path: activation.target_path.clone(),
            };
            match self.reconcile(&input).await? {
                LegacyCheckpointReconciliation::Absent(_) => Err(protocol_error(
                    "Legacy checkpoint reconciliation identity mismatch",
                )),
                LegacyCheckpointReconciliation::Receipt(receipt) => Ok(receipt),
            }
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn validates_metadata_and_import_shape() {
        let http = LegacyCheckpointMetadata {
            kind: "http".into(),
            total_bytes: 100,
            piece_bytes: 10,
            info_hash: None,
        };
        assert!(http.validate().is_ok());
        let bt_missing_hash = LegacyCheckpointMetadata {
            kind: "bt".into(),
            total_bytes: 100,
            piece_bytes: 10,
            info_hash: None,
        };
        assert!(bt_missing_hash.validate().is_err());
        let bt = LegacyCheckpointMetadata {
            kind: "bt".into(),
            total_bytes: 100,
            piece_bytes: 0,
            info_hash: Some("a".repeat(40)),
        };
        assert!(bt.validate().is_err());
        let token = "a".repeat(16);
        let input = LegacyCheckpointImportInput {
            token: token.clone(),
            engine_task_id: "0123456789abcdef".into(),
            target_path: "/tmp/a.iso".into(),
            control_file: vec![1, 2, 3],
            source_digest: "0".repeat(64),
            expected: http,
            files: vec![LegacyCheckpointFile {
                path: "/tmp/a.iso".into(),
                offset: 0,
                length: 100,
                identity: LegacyCheckpointFileIdentity {
                    device: "1".into(),
                    inode: "2".into(),
                    size: "100".into(),
                    mtime_ns: "3".into(),
                    ctime_ns: "4".into(),
                },
            }],
        };
        assert!(validate_import_input(&input).is_ok());
        let mut bad = input.clone();
        bad.engine_task_id = "0000000000000000".into();
        assert!(validate_import_input(&bad).is_err());
        let mut bad_files = input.clone();
        bad_files.files[0].offset = 1;
        assert!(validate_import_input(&bad_files).is_err());
        let mut bad_token = input;
        bad_token.token = "short".into();
        assert!(validate_import_input(&bad_token).is_err());
    }

    #[test]
    fn computes_control_snapshot_digest_and_size_bounds() {
        let (encoded, digest) = control_snapshot(b"abc").unwrap();
        assert_eq!(encoded, "YWJj");
        assert_eq!(
            digest,
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
        assert!(control_snapshot(&[]).is_err());
        assert!(control_snapshot(&vec![0u8; MAX_LEGACY_CHECKPOINT_BYTES + 1]).is_err());
    }

    #[test]
    fn parses_wire_receipt_strictly() {
        let (target_path, other_path) = if cfg!(windows) {
            ("C:\\tmp\\a.iso", "C:\\tmp\\b.iso")
        } else {
            ("/tmp/a.iso", "/tmp/b.iso")
        };
        let wire_target = legacy_wire_path(target_path, platform_name()).unwrap();
        let wire_other = legacy_wire_path(other_path, platform_name()).unwrap();
        let expected = LegacyCheckpointReconcileInput {
            token: "a".repeat(16),
            target_path: target_path.into(),
        };
        let value = serde_json::json!({
            "version": "1",
            "status": "created",
            "token": expected.token,
            "gid": "0123456789abcdef",
            "targetPath": wire_target,
            "controlDigest": "0".repeat(64),
        });
        let receipt = parse_wire_receipt(&value, &expected).unwrap();
        assert_eq!(receipt.status, "created");
        assert_eq!(receipt.engine_task_id, "0123456789abcdef");
        let mut wrong = value.clone();
        wrong["targetPath"] = serde_json::json!(wire_other);
        assert_eq!(
            parse_wire_receipt(&wrong, &expected).unwrap_err(),
            "Legacy checkpoint receipt path mismatch"
        );
        let mut extra = value;
        extra["extra"] = serde_json::json!(1);
        assert!(parse_wire_receipt(&extra, &expected).is_err());
    }
}
