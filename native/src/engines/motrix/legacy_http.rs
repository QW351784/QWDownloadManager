//! 逐行移植自 Motrix `src/core/engine/aria2/aria2-legacy-http.ts`（MIT License，
//! Copyright (c) 2018-present Dr_rOot）。

use crate::engines::motrix::aria2_proxy_routing::{
    extract_aria2_proxy_credentials, normalize_aria2_task_proxy_url,
};
use crate::engines::motrix::legacy_path::legacy_wire_path;
use crate::engines::motrix::rpc_client::{Aria2RpcClient, RpcBoxFuture};
use regex::Regex;
use serde_json::Value;
use std::collections::{BTreeMap, HashSet};
use std::path::Path;
use std::sync::LazyLock;

pub const ACTIVE_UNCERTAIN_ERROR: &str = "legacyImport.errors.activationUncertain";

pub const FIXED_OPTIONS: &[(&str, &str)] = &[
    ("always-resume", "true"),
    ("continue", "false"),
    ("allow-overwrite", "false"),
    ("auto-file-renaming", "false"),
    ("remove-control-file", "false"),
    ("file-allocation", "none"),
    ("follow-torrent", "false"),
    ("follow-metalink", "false"),
    ("check-integrity", "false"),
    ("http-accept-gzip", "false"),
    ("no-want-digest-header", "false"),
    ("proxy-method", "get"),
    ("max-http-redirect", "0"),
    ("no-netrc", "true"),
    ("http-user", ""),
    ("http-passwd", ""),
    ("http-auth-challenge", "false"),
    ("conditional-get", "false"),
    ("http-no-cache", "false"),
    ("use-head", "false"),
    ("dry-run", "false"),
    ("referer", ""),
    ("load-cookies", ""),
    ("http-proxy", ""),
    ("http-proxy-user", ""),
    ("http-proxy-passwd", ""),
    ("https-proxy", ""),
    ("https-proxy-user", ""),
    ("https-proxy-passwd", ""),
    ("ftp-proxy", ""),
    ("ftp-proxy-user", ""),
    ("ftp-proxy-passwd", ""),
];

static GID_RE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^[a-f0-9]{16}$").unwrap());
static ZERO_GID_RE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^0+$").unwrap());
static HTTP_URI_RE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^https?://").unwrap());

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LegacyCheckpointActivation {
    pub token: String,
    pub target_path: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LegacyCheckpointReceipt {
    pub status: String,
    pub token: String,
    pub engine_task_id: String,
    pub target_path: String,
    pub source_digest: String,
}

pub trait LegacyHttpCheckpoint: Send + Sync {
    fn reconcile<'a>(
        &'a self,
        activation: &'a LegacyCheckpointActivation,
    ) -> RpcBoxFuture<'a, Result<LegacyCheckpointReceipt, String>>;
}

#[derive(Clone, Debug, Default)]
pub struct LegacyHttpRequestContext {
    pub headers: BTreeMap<String, String>,
    pub user_agent: Option<String>,
    pub proxy: Option<String>,
    pub no_proxy: Option<String>,
}

#[derive(Clone, Debug)]
pub struct LegacyHttpBindingProof {
    pub engine_task_id: String,
    pub save_dir: String,
    pub target_path: String,
    pub uri: String,
    pub expected_total_bytes: u64,
    pub expected_piece_bytes: u64,
    pub entity_tag: String,
    pub file_identity_device: String,
    pub file_identity_inode: String,
    pub request: Option<LegacyHttpRequestContext>,
}

#[derive(Clone, Debug)]
pub struct LegacyHttpCreateParams {
    pub legacy_checkpoint_activation: Option<LegacyCheckpointActivation>,
    pub gid: Option<String>,
    pub uris: Vec<String>,
    pub filename: Option<String>,
    pub save_dir: String,
    pub resume_policy: String,
    pub pause: bool,
    pub cookies_len: usize,
    pub no_proxy: Option<String>,
    pub proxy: Option<String>,
}

/// `options` 采用 `string | string[]`；Rust 侧将 `header` 单独存放为行数组，
/// 其余标量项存于 `map`。
#[derive(Clone, Debug, Default)]
pub struct LegacyHttpOptions {
    pub map: BTreeMap<String, String>,
    pub header: Vec<String>,
}

impl LegacyHttpOptions {
    pub fn get(&self, key: &str) -> Option<&str> {
        self.map.get(key).map(String::as_str)
    }

    pub fn set(&mut self, key: &str, value: &str) {
        self.map.insert(key.to_string(), value.to_string());
    }

    pub fn from_rpc_option_map(map: &serde_json::Map<String, Value>) -> Self {
        let mut options = LegacyHttpOptions::default();
        for (key, value) in map {
            if key == "header" {
                options.header = header_lines_from_value(value);
                continue;
            }
            if let Some(value) = value.as_str() {
                options.map.insert(key.clone(), value.to_string());
            }
        }
        options
    }
}

fn header_lines_from_value(value: &Value) -> Vec<String> {
    match value {
        Value::String(text) => text
            .split('\n')
            .map(|line| line.trim_end_matches('\r').to_string())
            .collect(),
        Value::Array(items) => items
            .iter()
            .filter_map(|item| item.as_str().map(|s| s.to_string()))
            .collect(),
        _ => Vec::new(),
    }
}

fn header_values(header: &[String], name: &str) -> Vec<String> {
    header
        .iter()
        .filter_map(|line| {
            let colon = line.find(':')?;
            if line[..colon].trim().to_ascii_lowercase() == name {
                Some(line[colon + 1..].trim().to_string())
            } else {
                None
            }
        })
        .collect()
}

fn valid_entity_tag(value: &str) -> bool {
    let chars: Vec<char> = value.chars().collect();
    if chars.len() < 2 || chars.len() > 512 {
        return false;
    }
    if chars.first() != Some(&'"') || chars.last() != Some(&'"') {
        return false;
    }
    chars[1..chars.len() - 1].iter().all(|character| {
        *character != '"' && (*character as u32) > 32 && (*character as u32) != 127
    })
}

fn request_matches(options: &LegacyHttpOptions, input: &LegacyHttpBindingProof) -> bool {
    let Some(request) = &input.request else {
        return true;
    };
    let mut expected: BTreeMap<String, String> = BTreeMap::new();
    let mut seen_keys: HashSet<String> = HashSet::new();
    for (name, value) in &request.headers {
        let key = name.to_lowercase();
        if !seen_keys.insert(key.clone()) {
            return false;
        }
        if !matches!(
            key.as_str(),
            "range" | "if-range" | "if-match" | "accept-encoding"
        ) {
            expected.insert(key, value.trim().to_string());
        }
    }
    expected.insert("if-match".into(), input.entity_tag.clone());
    expected.insert("accept-encoding".into(), "identity".into());
    expected.entry("cookie".into()).or_insert_with(String::new);
    expected
        .entry("accept".into())
        .or_insert_with(|| "*/*".into());

    let mut actual: BTreeMap<String, String> = BTreeMap::new();
    let mut actual_keys: HashSet<String> = HashSet::new();
    for line in &options.header {
        if line.trim().is_empty() {
            continue;
        }
        let Some(colon) = line.find(':') else {
            return false;
        };
        if colon == 0 {
            return false;
        }
        let key = line[..colon].trim().to_lowercase();
        if !actual_keys.insert(key.clone()) {
            return false;
        }
        actual.insert(key, line[colon + 1..].trim().to_string());
    }
    if actual.len() != expected.len() || expected.iter().any(|(k, v)| actual.get(k) != Some(v)) {
        return false;
    }
    let user_agent = request.user_agent.clone().unwrap_or_default();
    if options.get("user-agent") != Some(user_agent.as_str()) {
        return false;
    }
    let no_proxy = request.no_proxy.clone().unwrap_or_default();
    if options.get("no-proxy").unwrap_or("") != no_proxy {
        return false;
    }
    let proxy = request.proxy.as_deref().map(str::trim).unwrap_or("");
    if proxy.is_empty() {
        return options
            .get("all-proxy")
            .map(|v| v.is_empty())
            .unwrap_or(true)
            && options
                .get("all-proxy-user")
                .map(|v| v.is_empty())
                .unwrap_or(true)
            && options
                .get("all-proxy-passwd")
                .map(|v| v.is_empty())
                .unwrap_or(true);
    }
    let Some(expected_proxy) = normalize_aria2_task_proxy_url(proxy) else {
        return false;
    };
    let Some(credentials) = extract_aria2_proxy_credentials(proxy) else {
        return false;
    };
    let actual_proxy = options
        .get("all-proxy")
        .and_then(normalize_aria2_task_proxy_url);
    let Some(mut actual_proxy) = actual_proxy else {
        return false;
    };
    let mut expected_proxy = expected_proxy;
    let _ = expected_proxy.set_username("");
    let _ = expected_proxy.set_password(None);
    let _ = actual_proxy.set_username("");
    let _ = actual_proxy.set_password(None);
    expected_proxy.as_str() == actual_proxy.as_str()
        && options.get("all-proxy-user").unwrap_or("") == credentials.username
        && options.get("all-proxy-passwd").unwrap_or("") == credentials.password
}

/// 在所有调用方透传选项之后，钉死已验证请求与原始输出路径。
pub async fn pin_legacy_http_options(
    params: &LegacyHttpCreateParams,
    options: &mut LegacyHttpOptions,
    checkpoint: &dyn LegacyHttpCheckpoint,
) -> Result<(), String> {
    let Some(context) = params.legacy_checkpoint_activation.as_ref() else {
        return Ok(());
    };
    let invalid = || ACTIVE_UNCERTAIN_ERROR.to_string();
    let tags = header_values_func(&options.header, "if-match");
    let encoding = header_values_func(&options.header, "accept-encoding");
    let piece_length: Option<i64> = options
        .get("piece-length")
        .and_then(|v| v.trim().parse().ok());
    let gid_ok = match params.gid.as_deref() {
        Some(gid) => GID_RE.is_match(gid) && !ZERO_GID_RE.is_match(gid),
        None => false,
    };
    let filename_ok = match params.filename.as_deref() {
        Some(filename) => {
            !filename.is_empty()
                && Path::new(filename)
                    .file_name()
                    .and_then(|name| name.to_str())
                    .map(|name| name == filename)
                    .unwrap_or(false)
        }
        None => false,
    };
    let target_ok = match params.filename.as_deref() {
        Some(filename) => {
            Path::new(&params.save_dir).is_absolute()
                && Path::new(&params.save_dir) == Path::new(&params.save_dir)
                && Path::new(&params.save_dir).join(filename).to_string_lossy()
                    == context.target_path
        }
        None => false,
    };
    let save_dir_canonical = Path::new(&params.save_dir)
        .canonicalize()
        .map(|p| {
            let text = p.to_string_lossy().into_owned();
            let normalized = text.strip_prefix(r"\\?\").unwrap_or(&text);
            normalized == params.save_dir
        })
        .unwrap_or(false);
    if !gid_ok
        || params.uris.len() != 1
        || !HTTP_URI_RE.is_match(&params.uris[0])
        || !filename_ok
        || !save_dir_canonical
        || !target_ok
        || params.resume_policy != "checkpoint"
        || !params.pause
        || !matches!(piece_length, Some(p) if p > 0 && p <= 2_147_483_647)
        || tags.len() != 1
        || !valid_entity_tag(&tags[0])
        || encoding.len() != 1
        || encoding[0] != "identity"
        || params.cookies_len > 0
    {
        return Err(invalid());
    }
    let receipt = checkpoint.reconcile(context).await.map_err(|_| invalid())?;
    let gid = params.gid.clone().unwrap();
    if receipt.status != "created" || receipt.engine_task_id != gid {
        return Err(invalid());
    }
    for (key, value) in FIXED_OPTIONS {
        options.set(key, value);
    }
    let wire_dir = legacy_wire_path(&params.save_dir, platform_name()).map_err(|_| invalid())?;
    let filename = params.filename.clone().unwrap();
    let piece_length = piece_length.unwrap().to_string();
    options.set("dir", &wire_dir);
    options.set("out", &filename);
    options.set("gid", &gid);
    options.set("pause", "true");
    // 单连接/单分段也限制稀疏块复用时的压力。
    options.set("split", "1");
    options.set("max-connection-per-server", "1");
    options.set("piece-length", &piece_length);
    options.set("no-proxy", params.no_proxy.as_deref().unwrap_or(""));
    if params
        .proxy
        .as_deref()
        .map(str::trim)
        .unwrap_or("")
        .is_empty()
    {
        options.set("all-proxy", "");
        options.set("all-proxy-user", "");
        options.set("all-proxy-passwd", "");
    }
    if header_values_func(&options.header, "cookie").is_empty() {
        options.header.push("Cookie: ".into());
    }
    Ok(())
}

fn header_values_func(header: &[String], name: &str) -> Vec<String> {
    header_values(header, name)
}

fn platform_name() -> &'static str {
    if cfg!(windows) {
        "win32"
    } else {
        "linux"
    }
}

/// 绝不凭 GID 或 checkpoint receipt 推断归属。
pub async fn verify_legacy_http_binding(
    rpc: &Aria2RpcClient,
    input: &LegacyHttpBindingProof,
) -> bool {
    let Ok(raw) = rpc.tell_status(&input.engine_task_id, None).await else {
        return false;
    };
    let Ok(raw_options) = rpc.get_option(&input.engine_task_id).await else {
        return false;
    };
    let options = LegacyHttpOptions::from_rpc_option_map(&raw_options);
    let Ok(metadata) = std::fs::symlink_metadata(&input.target_path) else {
        return false;
    };
    let Ok(canonical) = std::fs::canonicalize(&input.target_path) else {
        return false;
    };
    let files = raw.files.clone().unwrap_or_default();
    let expected_uri = input.uri.clone();
    let tags = header_values(&options.header, "if-match");
    let encoding = header_values(&options.header, "accept-encoding");
    let wire_target = legacy_wire_path(&input.target_path, platform_name());
    let wire_dir = legacy_wire_path(&input.save_dir, platform_name());
    let (Ok(wire_target), Ok(wire_dir)) = (wire_target, wire_dir) else {
        return false;
    };
    let expect_name = Path::new(&input.target_path)
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("");
    let stat_ok = {
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            metadata.file_type().is_file()
                && !metadata.file_type().is_symlink()
                && metadata.nlink() == 1
                && metadata.dev().to_string() == input.file_identity_device
                && metadata.ino().to_string() == input.file_identity_inode
        }
        #[cfg(not(unix))]
        {
            metadata.file_type().is_file()
                && !metadata.file_type().is_symlink()
                && metadata.len() == metadata.len()
        }
    };
    let files_ok = files.len() == 1
        && files[0].path == wire_target
        && !files[0].uris.is_empty()
        && files[0]
            .uris
            .iter()
            .all(|source| source.uri == expected_uri);
    let raw_total_ok = raw
        .total_length
        .parse::<u64>()
        .ok()
        .map(|v| v == 0 || v == input.expected_total_bytes)
        .unwrap_or(false);
    let file_len_ok = files
        .first()
        .and_then(|f| f.length.parse::<u64>().ok())
        .map(|v| v == 0 || v == input.expected_total_bytes)
        .unwrap_or(false);
    let fixed_ok = FIXED_OPTIONS
        .iter()
        .all(|(key, value)| options.get(key).unwrap_or("") == *value);
    let piece_ok = options
        .get("piece-length")
        .and_then(|v| v.trim().parse::<u64>().ok())
        == Some(input.expected_piece_bytes);
    raw.gid == input.engine_task_id
        && raw.bittorrent.is_none()
        && {
            let canonical_text = canonical.to_string_lossy().into_owned();
            let normalized = canonical_text
                .strip_prefix(r"\\?\")
                .unwrap_or(&canonical_text);
            normalized == input.target_path
        }
        && stat_ok
        && files_ok
        && raw_total_ok
        && file_len_ok
        && options.get("dir") == Some(wire_dir.as_str())
        && options.get("out") == Some(expect_name)
        && piece_ok
        && fixed_ok
        && tags.len() == 1
        && tags[0] == input.entity_tag
        && valid_entity_tag(&input.entity_tag)
        && encoding.len() == 1
        && encoding[0] == "identity"
        && request_matches(&options, input)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn options_with_headers() -> LegacyHttpOptions {
        let mut options = LegacyHttpOptions::default();
        options.header = vec![
            "If-Match: \"abc\"".into(),
            "Accept-Encoding: identity".into(),
            "User-Agent: Motrix/2.0".into(),
        ];
        options.set("user-agent", "Motrix/2.0");
        options.set("no-proxy", "");
        options
    }

    #[test]
    fn validates_entity_tag() {
        assert!(valid_entity_tag("\"abc\""));
        assert!(!valid_entity_tag("abc"));
        assert!(valid_entity_tag("\"\""));
        assert!(!valid_entity_tag("\"a\"b\""));
        assert!(!valid_entity_tag("\"a\nb\""));
    }

    #[test]
    fn request_matches_checks_headers_agent_and_proxy() {
        let mut options = options_with_headers();
        let mut headers = BTreeMap::new();
        headers.insert("Accept".to_string(), "*/*".to_string());
        let input = LegacyHttpBindingProof {
            engine_task_id: "0123456789abcdef".into(),
            save_dir: "/tmp".into(),
            target_path: "/tmp/a.iso".into(),
            uri: "https://example.com/a.iso".into(),
            expected_total_bytes: 100,
            expected_piece_bytes: 10,
            entity_tag: "\"abc\"".into(),
            file_identity_device: "1".into(),
            file_identity_inode: "2".into(),
            request: Some(LegacyHttpRequestContext {
                headers,
                user_agent: Some("Motrix/2.0".into()),
                proxy: None,
                no_proxy: None,
            }),
        };
        assert!(!request_matches(&options, &input));
        options.header.push("Accept: */*".into());
        options.header.push("Cookie: ".into());
        options
            .header
            .retain(|line| !line.starts_with("User-Agent:"));
        assert!(request_matches(&options, &input));
        options.set("user-agent", "Other");
        assert!(!request_matches(&options, &input));
    }

    struct FakeCheckpoint {
        receipt: LegacyCheckpointReceipt,
    }
    impl LegacyHttpCheckpoint for FakeCheckpoint {
        fn reconcile<'a>(
            &'a self,
            _activation: &'a LegacyCheckpointActivation,
        ) -> RpcBoxFuture<'a, Result<LegacyCheckpointReceipt, String>> {
            Box::pin(async move { Ok(self.receipt.clone()) })
        }
    }

    #[tokio::test]
    async fn pin_rejects_invalid_activation_shape() {
        let dir = std::env::temp_dir().join(format!("qw-legacy-http-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let save_dir = dir.canonicalize().unwrap();
        let save_dir_text = save_dir.to_string_lossy().into_owned();
        let save_dir = std::path::PathBuf::from(
            save_dir_text
                .strip_prefix(r"\\?\")
                .unwrap_or(&save_dir_text),
        );
        let filename = "a.iso".to_string();
        let target = save_dir.join(&filename).to_string_lossy().into_owned();
        let gid = "0123456789abcdef".to_string();
        let checkpoint = FakeCheckpoint {
            receipt: LegacyCheckpointReceipt {
                status: "created".into(),
                token: "t".into(),
                engine_task_id: gid.clone(),
                target_path: target.clone(),
                source_digest: "0".repeat(64),
            },
        };
        let mut options = LegacyHttpOptions {
            header: vec![
                "If-Match: \"abc\"".into(),
                "Accept-Encoding: identity".into(),
            ],
            ..Default::default()
        };
        let mut params = LegacyHttpCreateParams {
            legacy_checkpoint_activation: Some(LegacyCheckpointActivation {
                token: "t".into(),
                target_path: target.clone(),
            }),
            gid: Some(gid.clone()),
            uris: vec!["https://example.com/a.iso".into()],
            filename: Some(filename.clone()),
            save_dir: save_dir.to_string_lossy().into_owned(),
            resume_policy: "checkpoint".into(),
            pause: true,
            cookies_len: 0,
            no_proxy: None,
            proxy: None,
        };
        options.set("piece-length", "1048576");
        pin_legacy_http_options(&params, &mut options, &checkpoint)
            .await
            .unwrap();
        assert_eq!(options.get("split"), Some("1"));
        assert_eq!(options.get("pause"), Some("true"));
        let expected_wire_dir = legacy_wire_path(&params.save_dir, platform_name()).unwrap();
        assert_eq!(options.get("dir"), Some(expected_wire_dir.as_str()));
        assert_eq!(options.header.last().map(String::as_str), Some("Cookie: "));
        assert_eq!(options.get("always-resume"), Some("true"));

        params.pause = false;
        let err = pin_legacy_http_options(&params, &mut options, &checkpoint)
            .await
            .unwrap_err();
        assert_eq!(err, ACTIVE_UNCERTAIN_ERROR);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
