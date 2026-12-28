//! 逐行移植自 Motrix `src/core/engine/aria2/aria2-session-identity-recovery.ts`
//! （MIT License，Copyright (c) 2018-present Dr_rOot）。

use rusqlite::{Connection, OpenFlags, TransactionBehavior};
use serde_json::Value;
use sha1::{Digest, Sha1};
use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

const MAX_TORRENT_BASE64_SIZE: u64 = 50 * 1024 * 1024;
const MAX_TORRENT_FILE_SIZE: usize = (MAX_TORRENT_BASE64_SIZE as usize / 4) * 3;

pub fn is_valid_gid(value: &str) -> bool {
    value.len() == 16 && value.bytes().all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionEntry {
    pub source: String,
    pub gid: String,
    pub directory: String,
    pub options: Vec<String>,
    pub paused: bool,
}

/// Parse only the single-entry format emitted by aria2's session writer.
pub fn parse_entry(text: &str) -> Option<SessionEntry> {
    let lines: Vec<&str> = text
        .split('\n')
        .map(|line| line.strip_suffix('\r').unwrap_or(line))
        .filter(|line| !line.trim().is_empty())
        .collect();
    if lines.is_empty() {
        return None;
    }
    let source = lines[0].to_string();
    if !source.starts_with("magnet:") || source.contains('\t') {
        return None;
    }
    let rest = &lines[1..];
    let mut options: HashMap<String, String> = HashMap::new();
    for line in rest {
        let trimmed = line.trim_start_matches([' ', '\t']);
        let Some((key, value)) = trimmed.split_once('=') else {
            return None;
        };
        if key.is_empty() || key.chars().any(char::is_whitespace) {
            return None;
        }
        if matches!(key, "gid" | "dir" | "pause") && options.contains_key(key) {
            return None;
        }
        options.insert(key.to_string(), value.to_string());
    }
    let gid = options.get("gid")?;
    if !is_valid_gid(gid) {
        return None;
    }
    let directory = options.get("dir")?;
    if directory.is_empty() || !Path::new(directory).is_absolute() {
        return None;
    }
    Some(SessionEntry {
        source,
        gid: gid.clone(),
        directory: directory.clone(),
        options: rest.iter().map(|line| line.to_string()).collect(),
        paused: options.get("pause").map(String::as_str) == Some("true"),
    })
}

fn failure(gid: &str, reason: &str) -> String {
    // Do not include serialized options, which may contain cookies or tokens.
    format!("aria2 session recovery for GID {gid}: {reason}")
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionIdentityRecovery {
    pub backup_path: String,
    pub repaired_gids: Vec<String>,
    pub retired_metadata_gids: Vec<String>,
    pub quarantined_gids: Vec<String>,
}

pub fn parse_startup_entries(
    conn: &Connection,
    schema_version: i64,
    task_count: usize,
) -> usize {
    const MAX_ENTRIES: usize = 100_000;
    if schema_version < 3 || task_count >= MAX_ENTRIES {
        return task_count;
    }
    let remaining = (MAX_ENTRIES - task_count) as i64;
    let result: Result<i64, _> = conn.query_row(
        "SELECT count(*) FROM (\
         SELECT 1 FROM task_progress p \
         WHERE out_path IS NOT NULL \
         AND NOT EXISTS (SELECT 1 FROM task t WHERE t.gid = p.gid) \
         LIMIT ?1)",
        [remaining],
        |row| row.get(0),
    );
    match result {
        Ok(count) => task_count + count.max(0) as usize,
        Err(_) => task_count,
    }
}

// ---------------------------------------------------------------------------
// 最小 bencode / magnet 解析：仅用于校验已保存 `.torrent` 的 v1 info hash 与文件表。
// ---------------------------------------------------------------------------

#[derive(Debug, Clone)]
enum BValue {
    Int(i64),
    Bytes(Vec<u8>),
    List(Vec<BValue>),
    Dict(Vec<(Vec<u8>, BValue)>),
}

impl BValue {
    fn as_bytes(&self) -> Option<&[u8]> {
        match self {
            BValue::Bytes(b) => Some(b),
            _ => None,
        }
    }
    fn as_dict(&self) -> Option<&[(Vec<u8>, BValue)]> {
        match self {
            BValue::Dict(d) => Some(d),
            _ => None,
        }
    }
    fn get(&self, key: &[u8]) -> Option<&BValue> {
        self.as_dict()?
            .iter()
            .find(|(k, _)| k.as_slice() == key)
            .map(|(_, v)| v)
    }
}

struct BDecoder<'a> {
    input: &'a [u8],
    pos: usize,
}

impl<'a> BDecoder<'a> {
    fn new(input: &'a [u8]) -> Self {
        Self { input, pos: 0 }
    }
    fn parse(&mut self, depth: usize) -> Result<BValue, ()> {
        if depth > 64 || self.pos >= self.input.len() {
            return Err(());
        }
        match self.input[self.pos] {
            b'i' => {
                self.pos += 1;
                let start = self.pos;
                while self.pos < self.input.len() && self.input[self.pos] != b'e' {
                    self.pos += 1;
                }
                if self.pos >= self.input.len() || self.pos == start {
                    return Err(());
                }
                let text = std::str::from_utf8(&self.input[start..self.pos]).map_err(|_| ())?;
                if (text.len() > 1 && text.starts_with('0')) || text.starts_with("-0") {
                    return Err(());
                }
                let value = text.parse::<i64>().map_err(|_| ())?;
                self.pos += 1;
                Ok(BValue::Int(value))
            }
            b'l' => {
                self.pos += 1;
                let mut items = Vec::new();
                while self.pos < self.input.len() && self.input[self.pos] != b'e' {
                    items.push(self.parse(depth + 1)?);
                }
                if self.pos >= self.input.len() {
                    return Err(());
                }
                self.pos += 1;
                Ok(BValue::List(items))
            }
            b'd' => {
                self.pos += 1;
                let mut items: Vec<(Vec<u8>, BValue)> = Vec::new();
                while self.pos < self.input.len() && self.input[self.pos] != b'e' {
                    let key = match self.parse(depth + 1)? {
                        BValue::Bytes(b) => b,
                        _ => return Err(()),
                    };
                    if let Some((last, _)) = items.last() {
                        if last >= &key {
                            // Non-canonical dictionary key order.
                            return Err(());
                        }
                    }
                    let value = self.parse(depth + 1)?;
                    items.push((key, value));
                }
                if self.pos >= self.input.len() {
                    return Err(());
                }
                self.pos += 1;
                Ok(BValue::Dict(items))
            }
            b'0'..=b'9' => {
                let start = self.pos;
                while self.pos < self.input.len() && self.input[self.pos].is_ascii_digit() {
                    self.pos += 1;
                }
                if self.pos >= self.input.len() || self.input[self.pos] != b':' {
                    return Err(());
                }
                let len_text =
                    std::str::from_utf8(&self.input[start..self.pos]).map_err(|_| ())?;
                if len_text.len() > 1 && len_text.starts_with('0') {
                    return Err(());
                }
                let len = len_text.parse::<usize>().map_err(|_| ())?;
                self.pos += 1;
                let end = self.pos.checked_add(len).ok_or(())?;
                if end > self.input.len() {
                    return Err(());
                }
                let bytes = self.input[self.pos..end].to_vec();
                self.pos = end;
                Ok(BValue::Bytes(bytes))
            }
            _ => Err(()),
        }
    }
}

/// 与上游 `parseTorrent` 的 v1 投影一致：info hash（SHA-1 of bencoded info）、
/// piece length 上限与文件列表非空。
fn parse_torrent_identity(bytes: &[u8]) -> Result<(String, bool), ()> {
    if bytes.len() > MAX_TORRENT_FILE_SIZE {
        return Err(());
    }
    let mut decoder = BDecoder::new(bytes);
    let root = decoder.parse(0)?;
    if decoder.pos != bytes.len() {
        return Err(());
    }
    let info = root.get(b"info").ok_or(())?;
    if info.as_dict().is_none() {
        return Err(());
    }
    // 找到顶层字典 info 值在输入中的原始字节范围（info hash 必须对原始编码计算）。
    let info_range = find_top_level_value_range(bytes, b"info").ok_or(())?;
    let info_bytes = &bytes[info_range.0..info_range.1];
    let digest = Sha1::digest(info_bytes);
    let info_hash = hex_lower(&digest);
    let piece_length = info
        .get(b"piece length")
        .and_then(|v| match v {
            BValue::Int(n) => Some(*n),
            _ => None,
        })
        .ok_or(())?;
    if piece_length <= 0 || piece_length > 0x7fff_ffff {
        return Err(());
    }
    if info.get(b"pieces").and_then(BValue::as_bytes).is_none() {
        return Err(());
    }
    let has_files = match info.get(b"files") {
        Some(BValue::List(items)) => !items.is_empty(),
        _ => match info.get(b"length") {
            Some(BValue::Int(n)) if *n >= 0 => true,
            _ => false,
        },
    };
    if !has_files {
        return Err(());
    }
    Ok((info_hash, true))
}

fn find_top_level_value_range(input: &[u8], wanted_key: &[u8]) -> Option<(usize, usize)> {
    if input.first() != Some(&b'd') {
        return None;
    }
    let mut pos = 1;
    while pos < input.len() && input[pos] != b'e' {
        let key_end = skip_bencode_value(input, pos)?;
        let key = match &input[pos..key_end] {
            _ => parse_bstr(input, pos)?,
        };
        let (key_bytes, after_key) = key;
        if after_key != key_end {
            return None;
        }
        let value_start = after_key;
        let value_end = skip_bencode_value(input, value_start)?;
        if key_bytes == wanted_key {
            return Some((value_start, value_end));
        }
        pos = value_end;
    }
    None
}

fn parse_bstr(input: &[u8], pos: usize) -> Option<(Vec<u8>, usize)> {
    let mut p = pos;
    if p >= input.len() || !input[p].is_ascii_digit() {
        return None;
    }
    let start = p;
    while p < input.len() && input[p].is_ascii_digit() {
        p += 1;
    }
    if p >= input.len() || input[p] != b':' {
        return None;
    }
    let len: usize = std::str::from_utf8(&input[start..p]).ok()?.parse().ok()?;
    p += 1;
    let end = p.checked_add(len)?;
    if end > input.len() {
        return None;
    }
    Some((input[p..end].to_vec(), end))
}

fn skip_bencode_value(input: &[u8], pos: usize) -> Option<usize> {
    if pos >= input.len() {
        return None;
    }
    match input[pos] {
        b'i' => {
            let end = input[pos + 1..].iter().position(|b| *b == b'e')?;
            Some(pos + 1 + end + 1)
        }
        b'l' | b'd' => {
            let mut p = pos + 1;
            while p < input.len() && input[p] != b'e' {
                p = skip_bencode_value(input, p)?;
            }
            if p >= input.len() {
                None
            } else {
                Some(p + 1)
            }
        }
        b'0'..=b'9' => parse_bstr(input, pos).map(|(_, end)| end),
        _ => None,
    }
}

fn base32_decode(input: &str) -> Option<Vec<u8>> {
    let mut out = Vec::new();
    let mut buffer: u32 = 0;
    let mut bits = 0;
    for ch in input.bytes() {
        let value = match ch {
            b'A'..=b'Z' => ch - b'A',
            b'a'..=b'z' => ch - b'a',
            b'2'..=b'7' => ch - b'2' + 26,
            _ => return None,
        } as u32;
        buffer = (buffer << 5) | value;
        bits += 5;
        if bits >= 8 {
            bits -= 8;
            out.push(((buffer >> bits) & 0xff) as u8);
        }
    }
    if bits > 0 && (buffer & ((1 << bits) - 1)) != 0 {
        return None;
    }
    Some(out)
}

fn hex_lower(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        use std::fmt::Write as _;
        let _ = write!(out, "{byte:02x}");
    }
    out
}

/// 等价上游 `parseEngineTorrent(string)`：从 magnet 提取 v1 btih；v2-only 拒绝。
fn parse_magnet_info_hash(source: &str) -> Result<String, ()> {
    let url = url::Url::parse(source).map_err(|_| ())?;
    if url.scheme() != "magnet" {
        return Err(());
    }
    let mut btih: Option<String> = None;
    let mut has_v2 = false;
    for (key, value) in url.query_pairs() {
        if key != "xt" {
            continue;
        }
        if let Some(rest) = value.strip_prefix("urn:btih:") {
            if is_btih_hex(rest) {
                btih = Some(rest.to_ascii_lowercase());
            } else if rest.len() == 32 {
                if let Some(bytes) = base32_decode(rest) {
                    if bytes.len() == 20 {
                        btih = Some(hex_lower(&bytes));
                    }
                }
            }
        } else if value.starts_with("urn:btmh:") {
            has_v2 = true;
        }
    }
    match btih {
        Some(hash) => Ok(hash),
        None if has_v2 => Err(()),
        None => Err(()),
    }
}

fn is_btih_hex(value: &str) -> bool {
    value.len() == 40 && value.bytes().all(|b| b.is_ascii_hexdigit())
}

fn read_matching_metadata(metadata_path: &Path, info_hash: &str) -> Result<Option<Vec<u8>>, String> {
    let metadata = match fs::metadata(metadata_path) {
        Ok(m) => m,
        Err(error) => {
            if matches!(
                error.kind(),
                std::io::ErrorKind::NotFound | std::io::ErrorKind::NotADirectory
            ) {
                return Ok(None);
            }
            // Permission and storage failures are not evidence that a task was deleted.
            return Err(error.to_string());
        }
    };
    if !metadata.is_file() || metadata.len() > (MAX_TORRENT_BASE64_SIZE * 3) / 4 {
        return Ok(None);
    }
    let bytes = match fs::read(metadata_path) {
        Ok(bytes) => bytes,
        Err(error) => {
            if matches!(
                error.kind(),
                std::io::ErrorKind::NotFound | std::io::ErrorKind::NotADirectory
            ) {
                return Ok(None);
            }
            return Err(error.to_string());
        }
    };
    // 非 torrent 内容或不匹配一律视为不可用。
    match parse_torrent_identity(&bytes) {
        Ok((hash, files_ok)) if hash == info_hash && files_ok => Ok(Some(bytes)),
        _ => Ok(None),
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EngineSessionTask {
    pub engine_task_id: String,
    pub metadata_task_id: String,
    pub source_uri: String,
    pub save_dir: String,
    pub info_hash: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EngineSessionRecoveryReason {
    MetadataUnavailable,
    FilesMissing,
}

impl EngineSessionRecoveryReason {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::MetadataUnavailable => "metadata-unavailable",
            Self::FilesMissing => "files-missing",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EngineSessionTaskFailure {
    pub task: EngineSessionTask,
    pub reason: EngineSessionRecoveryReason,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RecoveryContext {
    pub metadata_paths: Vec<String>,
    pub retired: bool,
}

pub trait EngineSessionRecoveryStore {
    fn get_context(&self, task: &EngineSessionTask) -> Option<RecoveryContext>;
    /// Must durably retain user-visible failures before engine rows are removed.
    fn quarantine(&mut self, tasks: &[EngineSessionTaskFailure]) -> Result<(), String>;
}

#[derive(Debug, Clone)]
struct Row {
    gid: String,
    state: String,
    serialized: String,
}

fn absolute_lexical(path: &Path) -> PathBuf {
    if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir()
            .unwrap_or_else(|_| PathBuf::from("."))
            .join(path)
    }
}

fn unique_recovery_dir(database_path: &Path) -> Result<PathBuf, String> {
    let base = absolute_lexical(database_path);
    let base_text = base.to_string_lossy().to_string();
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    for attempt in 0..100u32 {
        let candidate = PathBuf::from(format!(
            "{base_text}.identity-recovery-{}-{nanos:x}-{attempt}",
            std::process::id()
        ));
        match fs::create_dir(&candidate) {
            Ok(()) => {
                #[cfg(unix)]
                {
                    use std::os::unix::fs::PermissionsExt;
                    let _ = fs::set_permissions(&candidate, fs::Permissions::from_mode(0o700));
                }
                return Ok(candidate);
            }
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(error) => return Err(error.to_string()),
        }
    }
    Err("could not create aria2 identity-recovery directory".into())
}

fn write_atomic_0600(path: &Path, bytes: &[u8]) -> Result<(), String> {
    let tmp = path.with_extension(format!(
        "tmp-{}-{}",
        std::process::id(),
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0)
    ));
    {
        use std::io::Write;
        let mut options = fs::OpenOptions::new();
        options.create_new(true).write(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        let mut file = options.open(&tmp).map_err(|e| e.to_string())?;
        file.write_all(bytes).map_err(|e| e.to_string())?;
        file.sync_all().map_err(|e| e.to_string())?;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = fs::set_permissions(&tmp, fs::Permissions::from_mode(0o600));
    }
    if let Err(error) = fs::rename(&tmp, path) {
        let _ = fs::remove_file(&tmp);
        return Err(error.to_string());
    }
    Ok(())
}

fn pragma_i64(conn: &Connection, name: &str) -> Result<i64, String> {
    conn.query_row(&format!("PRAGMA {name}"), [], |row| row.get(0))
        .map_err(|e| e.to_string())
}

fn parse_followed_by(raw: Option<&str>, row_gid: &str) -> bool {
    let Some(raw) = raw else {
        return false;
    };
    let Ok(value) = serde_json::from_str::<Value>(raw) else {
        return false;
    };
    match value {
        Value::Array(items) => items.iter().any(|item| match item.as_str() {
            Some(gid) if is_valid_gid(gid) => gid == row_gid,
            _ => false,
        }),
        _ => false,
    }
}

/// Repair the fork's metadata-ancestor GID serialization (schema v1–v6) before spawn.
/// The actual row key remains the owner of progress, cookies and app identity.
/// A verified local torrent replaces the magnet so aria2 recreates that exact
/// payload task directly. Unrecoverable tasks are backed up and retained in the
/// application before their engine rows are retired. Download data is untouched.
pub fn recover_aria2_session_identity(
    database_path: &Path,
    can_repair: &dyn Fn() -> bool,
    mut recovery_store: Option<&mut dyn EngineSessionRecoveryStore>,
    report_startup_entries: Option<&dyn Fn(usize)>,
) -> Result<Option<SessionIdentityRecovery>, String> {
    match fs::metadata(database_path) {
        Ok(_) => {}
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error.to_string()),
    }
    let mut db = Connection::open_with_flags(
        database_path,
        OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )
    .map_err(|e| e.to_string())?;
    let _ = db.busy_timeout(std::time::Duration::from_millis(0));
    let schema_version = pragma_i64(&db, "user_version")?;
    if !(1..=6).contains(&schema_version) {
        return Ok(None);
    }
    let data_version = pragma_i64(&db, "data_version")?;
    let rows: Vec<Row> = {
        let mut stmt = db
            .prepare("SELECT gid, state, serialized FROM task")
            .map_err(|e| e.to_string())?;
        let mapped = stmt
            .query_map([], |row| {
                Ok(Row {
                    gid: row.get::<_, String>(0)?,
                    state: row.get::<_, String>(1)?,
                    serialized: row.get::<_, String>(2)?,
                })
            })
            .map_err(|e| e.to_string())?;
        let mut rows = Vec::new();
        for row in mapped {
            let row = row.map_err(|e| e.to_string())?;
            if !is_valid_gid(&row.gid) {
                return Err("invalid aria2 session row gid".into());
            }
            rows.push(row);
        }
        rows
    };
    if let Some(report) = report_startup_entries {
        report(parse_startup_entries(&db, schema_version, rows.len()));
    }
    let candidates: Vec<(Row, SessionEntry)> = rows
        .iter()
        .filter_map(|row| {
            parse_entry(&row.serialized)
                .filter(|entry| entry.gid != row.gid)
                .map(|entry| (row.clone(), entry))
        })
        .collect();
    if candidates.is_empty() {
        return Ok(None);
    }
    let legacy_gids: HashSet<String> = if schema_version >= 4 {
        let query = if schema_version >= 5 {
            "SELECT gid FROM legacy_checkpoint_import UNION SELECT gid FROM legacy_torrent_metadata"
        } else {
            "SELECT gid FROM legacy_checkpoint_import"
        };
        let mut stmt = db.prepare(query).map_err(|e| e.to_string())?;
        let mapped = stmt
            .query_map([], |row| row.get::<_, String>(0))
            .map_err(|e| e.to_string())?;
        let mut set = HashSet::new();
        for gid in mapped {
            set.insert(gid.map_err(|e| e.to_string())?);
        }
        set
    } else {
        HashSet::new()
    };
    for (row, entry) in &candidates {
        if legacy_gids.contains(&row.gid) || legacy_gids.contains(&entry.gid) {
            return Err(failure(&row.gid, "legacy checkpoint identity is immutable"));
        }
    }
    if !can_repair() {
        return Err("aria2 session recovery requires a stopped engine".into());
    }

    let mut retired_metadata_gids: HashSet<String> = HashSet::new();
    let mut retired_history_ids: HashSet<i64> = HashSet::new();
    let mut plans: Vec<(Row, SessionEntry, Vec<u8>)> = Vec::new();
    let mut quarantined: Vec<EngineSessionTaskFailure> = Vec::new();
    for (row, entry) in &candidates {
        if !matches!(row.state.as_str(), "waiting" | "paused") {
            return Err(failure(&row.gid, "unsupported task state"));
        }
        let parent = rows.iter().find(|candidate| candidate.gid == entry.gid);
        let history: Vec<(i64, String, Option<String>)> = {
            let mut stmt = db
                .prepare(
                    "SELECT id, status, followed_by FROM download_history WHERE gid = ? ORDER BY id DESC",
                )
                .map_err(|e| e.to_string())?;
            let mapped = stmt
                .query_map([&entry.gid], |row| {
                    Ok((
                        row.get::<_, i64>(0)?,
                        row.get::<_, String>(1)?,
                        row.get::<_, Option<String>>(2)?,
                    ))
                })
                .map_err(|e| e.to_string())?;
            let mut out = Vec::new();
            for record in mapped {
                out.push(record.map_err(|e| e.to_string())?);
            }
            out
        };
        let confirms_child = |record: &(i64, String, Option<String>)| -> bool {
            if record.1 != "complete" {
                return false;
            }
            parse_followed_by(record.2.as_deref(), &row.gid)
        };
        let verified_ancestor = history.first().map(confirms_child).unwrap_or(false);
        if let Some(parent) = parent {
            let parent_entry = parse_entry(&parent.serialized);
            let matches = match &parent_entry {
                Some(parent_entry) => {
                    parent_entry.source == entry.source
                        && parent_entry.gid == parent.gid
                        && verified_ancestor
                }
                None => false,
            };
            if !matches {
                return Err(failure(&row.gid, "metadata ancestry could not be verified"));
            }
        }
        if verified_ancestor {
            retired_metadata_gids.insert(entry.gid.clone());
            // Stopped history can otherwise be adopted as a separate download even
            // after its task row is gone. Retire only individually proven ancestors;
            // a reused GID does not authorize deleting unrelated history.
            for record in &history {
                if confirms_child(record) {
                    retired_history_ids.insert(record.0);
                }
            }
        }

        let info_hash = parse_magnet_info_hash(&entry.source)
            .map_err(|_| failure(&row.gid, "invalid magnet identity"))?;
        let task = EngineSessionTask {
            engine_task_id: row.gid.clone(),
            metadata_task_id: entry.gid.clone(),
            source_uri: entry.source.clone(),
            save_dir: entry.directory.clone(),
            info_hash: info_hash.clone(),
        };
        let context = recovery_store
            .as_deref()
            .and_then(|store| store.get_context(&task));
        let mut directory_missing = false;
        if !context.as_ref().map(|c| c.retired).unwrap_or(false) {
            match fs::metadata(&entry.directory) {
                Ok(meta) => directory_missing = !meta.is_dir(),
                Err(error) => {
                    if matches!(
                        error.kind(),
                        std::io::ErrorKind::NotFound | std::io::ErrorKind::NotADirectory
                    ) {
                        directory_missing = true;
                    } else {
                        return Err(error.to_string());
                    }
                }
            }
        }
        let mut bytes: Option<Vec<u8>> = None;
        if !context.as_ref().map(|c| c.retired).unwrap_or(false) && !directory_missing {
            let mut metadata_paths: Vec<PathBuf> = Vec::new();
            let default_path = Path::new(&entry.directory).join(format!("{info_hash}.torrent"));
            metadata_paths.push(default_path);
            if let Some(context) = &context {
                for path in &context.metadata_paths {
                    let path = PathBuf::from(path);
                    if !metadata_paths.contains(&path) {
                        metadata_paths.push(path);
                    }
                }
            }
            for metadata_path in metadata_paths {
                if let Some(found) = read_matching_metadata(&metadata_path, &info_hash)? {
                    bytes = Some(found);
                    break;
                }
            }
        }
        if let Some(bytes) = bytes {
            plans.push((row.clone(), entry.clone(), bytes));
        } else if recovery_store.is_some() {
            quarantined.push(EngineSessionTaskFailure {
                task,
                reason: if directory_missing {
                    EngineSessionRecoveryReason::FilesMissing
                } else {
                    EngineSessionRecoveryReason::MetadataUnavailable
                },
            });
        } else {
            // Standalone callers cannot discard a task without a durable UI owner.
            return Err(failure(
                &row.gid,
                "matching saved torrent metadata is unavailable; session was not changed",
            ));
        }
    }

    if !can_repair() {
        return Err("aria2 session recovery requires a stopped engine".into());
    }
    let recovery_dir = unique_recovery_dir(database_path)?;
    let backup_path = recovery_dir.join("aria2.db");
    // SQLite 的备份语义（包含已提交 WAL 页）由 `VACUUM INTO` 提供，等价上游 backup API。
    {
        let backup_text = backup_path.to_string_lossy().to_string();
        db.execute("VACUUM INTO ?1", [&backup_text])
            .map_err(|e| e.to_string())?;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = fs::set_permissions(&backup_path, fs::Permissions::from_mode(0o600));
    }
    let mut changes: Vec<(Row, String, String)> = Vec::new();
    for (row, entry, bytes) in &plans {
        let metadata_path = recovery_dir.join(format!("{}.torrent", row.gid));
        let metadata_text = metadata_path.to_string_lossy().to_string();
        if metadata_text.contains(['\r', '\n', '\t']) {
            return Err(failure(
                &row.gid,
                "metadata path cannot be represented in an aria2 session",
            ));
        }
        // Keep recovery independent of cleanup of the original metadata file.
        write_atomic_0600(&metadata_path, bytes)?;
        let options: Vec<&String> = entry
            .options
            .iter()
            .filter(|line| {
                let trimmed = line.trim_start_matches([' ', '\t']);
                !(trimmed.starts_with("gid=")
                    || trimmed.starts_with("pause=")
                    || trimmed.starts_with("torrent-file="))
            })
            .collect();
        let mut serialized = format!("{metadata_text}\n gid={}\n", row.gid);
        if row.state == "paused" || entry.paused {
            serialized.push_str(" pause=true\n");
        }
        for option in &options {
            serialized.push_str(option);
            serialized.push('\n');
        }
        // Upstream: `${options.join('\n')}\n`; 当 options 为空时仍保留换行语义一致。
        if options.is_empty() {
            // format 已写入 gid/pause 尾部换行，对应 join('') + '\n' 的空串多一换行。
            serialized.push('\n');
        }
        changes.push((row.clone(), serialized, metadata_text));
    }

    // Commit application errors first. A crash or engine transaction failure
    // leaves those identities retired in getContext(), so a subsequent boot
    // cannot revive them even if their metadata has since reappeared.
    if !quarantined.is_empty() {
        if let Some(store) = recovery_store.as_deref_mut() {
            store.quarantine(&quarantined)?;
        }
    }

    let tx = db
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(|e| e.to_string())?;
    {
        let _ = tx.execute_batch("PRAGMA foreign_keys = ON");
        if !can_repair() || pragma_i64(&tx, "data_version")? != data_version {
            return Err(
                "aria2 session changed during recovery; retry with the engine stopped".into(),
            );
        }
        {
            let mut update = tx
                .prepare(
                    "UPDATE task SET serialized = ?, digest = ?, bt_local_path = ?, updated_at = ? \
                     WHERE gid = ? AND serialized = ? AND state = ?",
                )
                .map_err(|e| e.to_string())?;
            for (row, serialized, metadata_path) in &changes {
                let mut hasher = Sha1::new();
                hasher.update(serialized.as_bytes());
                hasher.update(row.state.as_bytes());
                let digest = hex_lower(&hasher.finalize());
                let now_ms = SystemTime::now()
                    .duration_since(UNIX_EPOCH)
                    .map(|d| d.as_millis() as i64)
                    .unwrap_or(0);
                let changed = update
                    .execute(rusqlite::params![
                        serialized,
                        digest,
                        metadata_path,
                        now_ms,
                        row.gid,
                        row.serialized,
                        row.state
                    ])
                    .map_err(|e| e.to_string())?;
                if changed != 1 {
                    return Err(failure(&row.gid, "task changed during recovery"));
                }
            }
        }
        // Schema v3 and later do not cascade task → task_progress (checkpoints are
        // addressed by output path), so a retired ancestor's checkpoint is
        // dropped explicitly, exactly as v1/v2 did through the cascade.
        let mut remove = tx
            .prepare("DELETE FROM task WHERE gid = ?")
            .map_err(|e| e.to_string())?;
        let mut remove_progress = if schema_version >= 3 {
            Some(
                tx.prepare("DELETE FROM task_progress WHERE gid = ?")
                    .map_err(|e| e.to_string())?,
            )
        } else {
            None
        };
        let mut removed: HashSet<String> = retired_metadata_gids.clone();
        for task in &quarantined {
            removed.insert(task.task.engine_task_id.clone());
        }
        for gid in removed {
            remove.execute([&gid]).map_err(|e| e.to_string())?;
            if let Some(stmt) = remove_progress.as_mut() {
                stmt.execute([&gid]).map_err(|e| e.to_string())?;
            }
        }
        let mut remove_history = tx
            .prepare("DELETE FROM download_history WHERE id = ?")
            .map_err(|e| e.to_string())?;
        for id in retired_history_ids {
            remove_history.execute([id]).map_err(|e| e.to_string())?;
        }
    }
    tx.commit().map_err(|e| e.to_string())?;

    Ok(Some(SessionIdentityRecovery {
        backup_path: backup_path.to_string_lossy().to_string(),
        repaired_gids: plans.iter().map(|(row, _, _)| row.gid.clone()).collect(),
        retired_metadata_gids: {
            let mut list: Vec<String> = retired_metadata_gids.into_iter().collect();
            list.sort();
            list
        },
        quarantined_gids: quarantined
            .iter()
            .map(|task| task.task.engine_task_id.clone())
            .collect(),
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    fn bencode_str(s: &str) -> String {
        format!("{}:{}", s.len(), s)
    }

    fn torrent_bytes(name: &str) -> Vec<u8> {
        let info = format!(
            "d6:lengthi5e4:name{}12:piece lengthi16384e6:pieces20:{}e",
            bencode_str(name),
            "a".repeat(20)
        );
        let data = format!("d4:info{}e", info);
        data.into_bytes()
    }

    fn gid(n: u8) -> String {
        format!("{:016x}", n)
    }

    fn session_entry(magnet: &str, entry_gid: &str, dir: &str, paused: bool) -> String {
        format!(
            "{magnet}\n gid={entry_gid}\n dir={dir}\n{}{}",
            if paused { " pause=true\n" } else { "" },
            " follow-torrent=mem\n"
        )
    }

    fn create_db(path: &Path, version: i64, rows: &[(String, String, String)]) {
        let conn = Connection::open(path).unwrap();
        conn.execute_batch(
            "CREATE TABLE task (gid TEXT PRIMARY KEY, state TEXT, serialized TEXT, digest TEXT, bt_local_path TEXT, updated_at INTEGER);
             CREATE TABLE task_progress (gid TEXT, out_path TEXT);
             CREATE TABLE download_history (id INTEGER PRIMARY KEY, gid TEXT, status TEXT, followed_by TEXT);
             CREATE TABLE legacy_checkpoint_import (gid TEXT);
             CREATE TABLE legacy_torrent_metadata (gid TEXT);",
        )
        .unwrap();
        for (gid, state, serialized) in rows {
            conn.execute(
                "INSERT INTO task (gid, state, serialized) VALUES (?1, ?2, ?3)",
                rusqlite::params![gid, state, serialized],
            )
            .unwrap();
        }
        conn.pragma_update(None, "user_version", version).unwrap();
    }

    #[test]
    fn parse_entry_matches_upstream_shape() {
        let magnet = "magnet:?xt=urn:btih:0123456789abcdef0123456789abcdef01234567";
        let absolute = std::env::temp_dir().join("mdm-recovery-data");
        let absolute = absolute.to_string_lossy();
        let text = session_entry(magnet, &gid(1), &absolute, true);
        let entry = parse_entry(&text).unwrap();
        assert_eq!(entry.source, magnet);
        assert_eq!(entry.gid, gid(1));
        assert!(entry.paused);
        assert_eq!(entry.options.len(), 4);
        assert!(parse_entry(&format!("http://example.com\n gid=0000000000000001\ndir={absolute}")).is_none());
        assert!(parse_entry(&text.replace(&*absolute, "relative")).is_none());
        let dup = format!("{magnet}\n gid={}\n gid={}\n dir=/tmp\n", gid(1), gid(2));
        assert!(parse_entry(&dup).is_none());
    }

    #[test]
    fn magnet_and_torrent_identity() {
        let hash = "0123456789abcdef0123456789abcdef01234567";
        assert_eq!(
            parse_magnet_info_hash(&format!("magnet:?xt=urn:btih:{hash}")).unwrap(),
            hash
        );
        assert!(parse_magnet_info_hash("magnet:?xt=urn:btmh:1220abc").is_err());
        let bytes = torrent_bytes("file.bin");
        let (parsed, ok) = parse_torrent_identity(&bytes).unwrap();
        assert_eq!(parsed.len(), 40);
        assert!(ok);
        assert!(parse_torrent_identity(b"not bencode").is_err());
    }

    fn store_context(store: &mut TestStore, task: &EngineSessionTask, ctx: RecoveryContext) {
        store.contexts.insert(task.engine_task_id.clone(), ctx);
    }

    struct TestStore {
        contexts: HashMap<String, RecoveryContext>,
        quarantined: Vec<EngineSessionTaskFailure>,
    }

    impl EngineSessionRecoveryStore for TestStore {
        fn get_context(&self, task: &EngineSessionTask) -> Option<RecoveryContext> {
            self.contexts.get(&task.engine_task_id).cloned()
        }
        fn quarantine(&mut self, tasks: &[EngineSessionTaskFailure]) -> Result<(), String> {
            self.quarantined.extend_from_slice(tasks);
            Ok(())
        }
    }

    #[test]
    fn recovers_metadata_ancestor_by_replacing_magnet_with_verified_torrent() {
        let base = std::env::temp_dir().join(format!(
            "motrix-recovery-test-{}-{}",
            std::process::id(),
            SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_nanos()
        ));
        fs::create_dir_all(&base).unwrap();
        let data_dir = base.join("data");
        fs::create_dir_all(&data_dir).unwrap();
        let torrent = torrent_bytes("file.bin");
        let info_hash = parse_torrent_identity(&torrent).unwrap().0;
        fs::write(data_dir.join(format!("{info_hash}.torrent")), &torrent).unwrap();
        let db_path = base.join("aria2.db");
        let parent_gid = gid(1);
        let child_gid = gid(2);
        let magnet = format!("magnet:?xt=urn:btih:{info_hash}&dn=file");
        let parent_serialized = session_entry(&magnet, &parent_gid, data_dir.to_str().unwrap(), false);
        let child_serialized = session_entry(&magnet, &parent_gid, data_dir.to_str().unwrap(), false);
        create_db(
            &db_path,
            5,
            &[
                (parent_gid.clone(), "waiting".into(), parent_serialized),
                (child_gid.clone(), "waiting".into(), child_serialized),
            ],
        );
        {
            let conn = Connection::open(&db_path).unwrap();
            conn.execute(
                "INSERT INTO download_history (id, gid, status, followed_by) VALUES (7, ?1, 'complete', ?2)",
                rusqlite::params![parent_gid, format!("[\"{child_gid}\"]")],
            )
            .unwrap();
        }
        let mut store = TestStore {
            contexts: HashMap::new(),
            quarantined: Vec::new(),
        };
        let task = EngineSessionTask {
            engine_task_id: child_gid.clone(),
            metadata_task_id: parent_gid.clone(),
            source_uri: magnet.clone(),
            save_dir: data_dir.to_string_lossy().to_string(),
            info_hash: info_hash.clone(),
        };
        store_context(
            &mut store,
            &task,
            RecoveryContext {
                metadata_paths: vec![],
                retired: false,
            },
        );
        let reported = AtomicUsize::new(0);
        let report = |count: usize| reported.store(count, Ordering::SeqCst);
        let result = recover_aria2_session_identity(
            &db_path,
            &|| true,
            Some(&mut store),
            Some(&report),
        )
        .unwrap()
        .unwrap();
        assert_eq!(result.repaired_gids, vec![child_gid.clone()]);
        assert_eq!(result.retired_metadata_gids, vec![parent_gid.clone()]);
        assert!(Path::new(&result.backup_path).exists());
        let conn = Connection::open(&db_path).unwrap();
        let count: i64 = conn
            .query_row("SELECT count(*) FROM task", [], |r| r.get(0))
            .unwrap();
        assert_eq!(count, 1);
        let serialized: String = conn
            .query_row("SELECT serialized FROM task WHERE gid = ?1", [&child_gid], |r| r.get(0))
            .unwrap();
        assert!(serialized.contains(&format!("gid={child_gid}")));
        assert!(serialized.contains("follow-torrent=mem"));
        assert!(!serialized.contains(&parent_gid));
        let history_count: i64 = conn
            .query_row("SELECT count(*) FROM download_history", [], |r| r.get(0))
            .unwrap();
        assert_eq!(history_count, 0);
        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn quarantines_when_metadata_missing_and_reports_startup_entries() {
        let base = std::env::temp_dir().join(format!(
            "motrix-recovery-quarantine-{}-{}",
            std::process::id(),
            SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_nanos()
        ));
        fs::create_dir_all(&base).unwrap();
        let data_dir = base.join("missing-dir");
        let db_path = base.join("aria2.db");
        let child_gid = gid(3);
        let magnet = "magnet:?xt=urn:btih:0123456789abcdef0123456789abcdef01234567";
        let serialized = session_entry(magnet, &gid(4), data_dir.to_str().unwrap(), true);
        create_db(&db_path, 3, &[(child_gid.clone(), "paused".into(), serialized)]);
        {
            let conn = Connection::open(&db_path).unwrap();
            conn.execute(
                "INSERT INTO task_progress (gid, out_path) VALUES ('ffffffffffffffff', '/x')",
                [],
            )
            .unwrap();
        }
        let mut store = TestStore {
            contexts: HashMap::new(),
            quarantined: Vec::new(),
        };
        let task = EngineSessionTask {
            engine_task_id: child_gid.clone(),
            metadata_task_id: gid(4),
            source_uri: magnet.into(),
            save_dir: data_dir.to_string_lossy().to_string(),
            info_hash: "0123456789abcdef0123456789abcdef01234567".into(),
        };
        store_context(
            &mut store,
            &task,
            RecoveryContext {
                metadata_paths: vec![],
                retired: false,
            },
        );
        let reported = AtomicUsize::new(0);
        let result = recover_aria2_session_identity(
            &db_path,
            &|| true,
            Some(&mut store),
            Some(&|n| reported.store(n, Ordering::SeqCst)),
        )
        .unwrap()
        .unwrap();
        assert_eq!(result.quarantined_gids, vec![child_gid]);
        assert_eq!(store.quarantined.len(), 1);
        assert_eq!(
            store.quarantined[0].reason,
            EngineSessionRecoveryReason::FilesMissing
        );
        assert_eq!(reported.load(Ordering::SeqCst), 2);
        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn standalone_without_store_refuses_to_drop_task() {
        let base = std::env::temp_dir().join(format!(
            "motrix-recovery-standalone-{}-{}",
            std::process::id(),
            SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_nanos()
        ));
        fs::create_dir_all(&base).unwrap();
        let data_dir = base.join("missing");
        let db_path = base.join("aria2.db");
        let child_gid = gid(5);
        let magnet = "magnet:?xt=urn:btih:0123456789abcdef0123456789abcdef01234567";
        let serialized = session_entry(magnet, &gid(6), data_dir.to_str().unwrap(), false);
        create_db(&db_path, 5, &[(child_gid, "waiting".into(), serialized)]);
        {
            let conn = Connection::open(&db_path).unwrap();
            conn.execute(
                "INSERT INTO download_history (id, gid, status, followed_by) VALUES (1, ?1, 'complete', '[]')",
                [gid(6)],
            )
            .unwrap();
        }
        let error = recover_aria2_session_identity(&db_path, &|| true, None, None).unwrap_err();
        assert!(error.contains("matching saved torrent metadata is unavailable"));
        // 数据库未被修改。
        let conn = Connection::open(&db_path).unwrap();
        let count: i64 = conn
            .query_row("SELECT count(*) FROM task", [], |r| r.get(0))
            .unwrap();
        assert_eq!(count, 1);
        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn refuses_repair_when_engine_running() {
        let base = std::env::temp_dir().join(format!(
            "motrix-recovery-running-{}-{}",
            std::process::id(),
            SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_nanos()
        ));
        fs::create_dir_all(&base).unwrap();
        let db_path = base.join("aria2.db");
        let magnet = "magnet:?xt=urn:btih:0123456789abcdef0123456789abcdef01234567";
        let serialized = session_entry(
            magnet,
            &gid(7),
            &std::env::temp_dir().to_string_lossy(),
            false,
        );
        create_db(&db_path, 5, &[(gid(8), "waiting".into(), serialized)]);
        let error = recover_aria2_session_identity(&db_path, &|| false, None, None).unwrap_err();
        assert!(error.contains("stopped engine"));
        let _ = fs::remove_dir_all(&base);
    }
}