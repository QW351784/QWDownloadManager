//! Gopeed BitTorrent 协议纯逻辑（逐行对应上游，保留 Gopeed 版权）。
//!
//! 上游：`internal/protocol/bt/{config.go,trackers.go,fetcher.go}` 与
//! `pkg/base/piece_map.go`（GPL-3.0）。当前批次先落配置归一化、Tracker
//! 订阅解析、`.torrent` 元信息 / magnet 解析、文件布局与 PieceMap；
//! 网络下载执行层由共享 vendored `risuko-bt` 会话执行（见 `run_bt_download_task`），
//! 订阅 Tracker 抓取/状态更新见 `bt_trackers.rs`。

use std::collections::{BTreeMap, HashMap};
use std::ops::Range;

use base64::Engine as _;
use serde::{Deserialize, Deserializer, Serialize, Serializer};
use sha1::{Digest, Sha1};

/// 上游 `defaultTrackerSubscribeURLs`。
pub const DEFAULT_TRACKER_SUBSCRIBE_URLS: &[&str] = &[
    "https://raw.githubusercontent.com/ngosang/trackerslist/master/trackers_all.txt",
    "https://raw.githubusercontent.com/ngosang/trackerslist/master/trackers_all_http.txt",
    "https://raw.githubusercontent.com/ngosang/trackerslist/master/trackers_all_https.txt",
    "https://raw.githubusercontent.com/ngosang/trackerslist/master/trackers_all_ip.txt",
    "https://raw.githubusercontent.com/ngosang/trackerslist/master/trackers_all_udp.txt",
    "https://raw.githubusercontent.com/ngosang/trackerslist/master/trackers_all_ws.txt",
    "https://raw.githubusercontent.com/ngosang/trackerslist/master/trackers_best.txt",
    "https://raw.githubusercontent.com/ngosang/trackerslist/master/trackers_best_ip.txt",
    "https://raw.githubusercontent.com/XIU2/TrackersListCollection/master/all.txt",
    "https://raw.githubusercontent.com/XIU2/TrackersListCollection/master/best.txt",
    "https://raw.githubusercontent.com/XIU2/TrackersListCollection/master/http.txt",
];

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TrackerSubscriptionStatus {
    pub success: bool,
    pub tracker_count: usize,
    pub last_fetch_time: String,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct BtState {
    pub tracker_subscription_statuses: HashMap<String, TrackerSubscriptionStatus>,
    pub tracker_sources: HashMap<String, Vec<String>>,
    pub last_tracker_update_time: String,
}

fn default_true() -> bool {
    true
}

fn default_seed_ratio() -> f64 {
    1.0
}

fn default_seed_time() -> i64 {
    120 * 60
}

fn default_subscribe_urls() -> Vec<String> {
    DEFAULT_TRACKER_SUBSCRIBE_URLS
        .iter()
        .map(|s| s.to_string())
        .collect()
}

/// 上游 `internal/protocol/bt/config.go` 的 `config`。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct BtConfig {
    pub state: BtState,
    pub tracker_subscribe_urls: Vec<String>,
    #[serde(default = "default_true")]
    pub auto_update_trackers: bool,
    pub custom_trackers: Vec<String>,
    pub listen_port: i32,
    pub seed_keep: bool,
    #[serde(default = "default_seed_ratio")]
    pub seed_ratio: f64,
    #[serde(default = "default_seed_time")]
    pub seed_time: i64,
    pub disable_dht: bool,
    pub disable_pex: bool,
}

impl Default for BtConfig {
    fn default() -> Self {
        Self {
            state: BtState::default(),
            tracker_subscribe_urls: default_subscribe_urls(),
            auto_update_trackers: true,
            custom_trackers: Vec::new(),
            listen_port: 0,
            seed_keep: false,
            seed_ratio: 1.0,
            seed_time: 120 * 60,
            disable_dht: false,
            disable_pex: false,
        }
    }
}

/// 上游 `validTracker`：无 userinfo、非空 host，仅 udp/http/https/ws/wss。
pub fn valid_tracker(raw: &str) -> bool {
    let Ok(url) = url::Url::parse(raw) else {
        return false;
    };
    if url.host_str().map(str::is_empty).unwrap_or(true) {
        return false;
    }
    if !url.username().is_empty() || url.password().is_some() {
        return false;
    }
    matches!(url.scheme(), "udp" | "http" | "https" | "ws" | "wss")
}

/// 上游 `uniqueTrackers`：按首次出现顺序去重并去除首尾空白。
pub fn unique_trackers(groups: &[&[String]]) -> Vec<String> {
    let mut result = Vec::new();
    let mut seen = std::collections::HashSet::new();
    for group in groups {
        for raw in *group {
            let value = raw.trim();
            if !value.is_empty() && seen.insert(value.to_string()) {
                result.push(value.to_string());
            }
        }
    }
    result
}

impl BtConfig {
    /// 上游 `effectiveTrackers`。
    pub fn effective_trackers(&self) -> Vec<String> {
        let mut groups: Vec<&[String]> = vec![self.custom_trackers.as_slice()];
        for source in &self.tracker_subscribe_urls {
            if let Some(trackers) = self.state.tracker_sources.get(source) {
                groups.push(trackers.as_slice());
            }
        }
        unique_trackers(&groups)
    }
}

/// 上游 `NormalizeConfig(raw json.RawMessage)`。
pub fn normalize_config(raw: &[u8]) -> Result<BtConfig, String> {
    let mut config: BtConfig =
        serde_json::from_slice(raw).map_err(|e| format!("invalid BT configuration: {e}"))?;
    if config.listen_port < 0
        || config.listen_port > 65535
        || !config.seed_ratio.is_finite()
        || config.seed_ratio < 0.0
        || config.seed_time < 0
    {
        return Err("invalid BT configuration".to_string());
    }
    if config.tracker_subscribe_urls.len() > 64 {
        return Err("too many tracker subscriptions".to_string());
    }
    config.tracker_subscribe_urls = unique_trackers(&[config.tracker_subscribe_urls.as_slice()]);
    for source in &config.tracker_subscribe_urls {
        let Ok(url) = url::Url::parse(source) else {
            return Err("invalid tracker subscription URL".to_string());
        };
        if !matches!(url.scheme(), "http" | "https")
            || url.host_str().map(str::is_empty).unwrap_or(true)
            || !url.username().is_empty()
            || url.password().is_some()
        {
            return Err("invalid tracker subscription URL".to_string());
        }
    }
    config.custom_trackers = unique_trackers(&[config.custom_trackers.as_slice()]);
    for tracker in &config.custom_trackers {
        if !valid_tracker(tracker) {
            return Err(format!("invalid tracker URL: {tracker}"));
        }
    }
    config
        .state
        .tracker_sources
        .retain(|source, _| config.tracker_subscribe_urls.contains(source));
    config
        .state
        .tracker_subscription_statuses
        .retain(|source, _| config.tracker_subscribe_urls.contains(source));
    Ok(config)
}

/// 上游 `parseTrackers`：逐行去 BOM/空白，保留合法 tracker，>20000 报错。
pub fn parse_trackers(data: &[u8]) -> Result<Vec<String>, String> {
    if data.len() > 64 * 1024 * 1024 {
        return Err("subscription too large".to_string());
    }
    let mut result = Vec::new();
    for line in data.split(|b| *b == b'\n') {
        let line = String::from_utf8_lossy(line);
        let line = line.trim_start_matches('\u{feff}').trim();
        if valid_tracker(line) {
            result.push(line.to_string());
        }
        if result.len() > 20000 {
            return Err("too many trackers".to_string());
        }
    }
    if result.is_empty() {
        return Err("subscription contains no valid trackers".to_string());
    }
    Ok(unique_trackers(&[result.as_slice()]))
}

/// 上游 `PieceMap`（`pkg/base/piece_map.go`）。
pub const PIECE_MAP_ENCODING: &str = "bitset-v1";
const PIECES_PER_BYTE: usize = 8;

fn base64_ser<S>(data: &Vec<u8>, serializer: S) -> Result<S::Ok, S::Error>
where
    S: Serializer,
{
    serializer.serialize_str(&base64::engine::general_purpose::STANDARD.encode(data))
}

fn base64_de<'de, D>(deserializer: D) -> Result<Vec<u8>, D::Error>
where
    D: Deserializer<'de>,
{
    let value = String::deserialize(deserializer)?;
    base64::engine::general_purpose::STANDARD
        .decode(value)
        .map_err(serde::de::Error::custom)
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PieceMap {
    #[serde(default = "piece_map_encoding")]
    pub encoding: String,
    piece_count: usize,
    piece_size: i64,
    completed_pieces: usize,
    #[serde(serialize_with = "base64_ser", deserialize_with = "base64_de")]
    data: Vec<u8>,
}

fn piece_map_encoding() -> String {
    PIECE_MAP_ENCODING.to_string()
}

fn packed_piece_byte_count(piece_count: usize) -> usize {
    piece_count.div_ceil(PIECES_PER_BYTE)
}

impl PieceMap {
    pub fn new(piece_count: usize, piece_size: i64) -> Self {
        let count = piece_count.min(i32::MAX as usize);
        Self {
            encoding: PIECE_MAP_ENCODING.to_string(),
            piece_count: count,
            piece_size,
            completed_pieces: 0,
            data: vec![0; packed_piece_byte_count(count)],
        }
    }

    pub fn from_bytes(piece_count: usize, piece_size: i64, data: &[u8]) -> Result<Self, String> {
        let expected = packed_piece_byte_count(piece_count);
        if data.len() != expected {
            return Err(format!(
                "invalid piece data length: got {}, want {expected}",
                data.len()
            ));
        }
        let mut map = Self {
            encoding: PIECE_MAP_ENCODING.to_string(),
            piece_count,
            piece_size,
            completed_pieces: 0,
            data: data.to_vec(),
        };
        map.clear_unused_bits();
        map.completed_pieces = map.data.iter().map(|b| b.count_ones() as usize).sum();
        Ok(map)
    }

    pub fn add(&mut self, completed: bool) {
        if self.piece_count % PIECES_PER_BYTE == 0 {
            self.data.push(0);
        }
        self.piece_count += 1;
        if completed {
            self.set_completed(self.piece_count - 1, true);
            self.completed_pieces += 1;
        }
    }

    pub fn delete(&mut self, index: usize) -> Result<(), String> {
        if index >= self.piece_count {
            return Err("piece index out of range".to_string());
        }
        if self.completed_at(index) {
            self.completed_pieces -= 1;
        }
        for current in index..self.piece_count.saturating_sub(1) {
            let next = self.completed_at(current + 1);
            self.set_completed(current, next);
        }
        self.piece_count -= 1;
        self.data
            .truncate(packed_piece_byte_count(self.piece_count));
        self.clear_unused_bits();
        Ok(())
    }

    pub fn update(&mut self, index: usize, completed: bool) -> Result<(), String> {
        if index >= self.piece_count {
            return Err("piece index out of range".to_string());
        }
        let previous = self.completed_at(index);
        if previous == completed {
            return Ok(());
        }
        if completed {
            self.completed_pieces += 1;
        } else {
            self.completed_pieces -= 1;
        }
        self.set_completed(index, completed);
        Ok(())
    }

    pub fn get(&self, index: usize) -> Result<bool, String> {
        if index >= self.piece_count {
            return Err("piece index out of range".to_string());
        }
        Ok(self.completed_at(index))
    }

    pub fn bytes(&self) -> Vec<u8> {
        self.data.clone()
    }

    pub fn piece_count(&self) -> usize {
        self.piece_count
    }

    pub fn piece_size(&self) -> i64 {
        self.piece_size
    }

    pub fn completed_pieces(&self) -> usize {
        self.completed_pieces
    }

    fn completed_at(&self, index: usize) -> bool {
        let byte_index = index / PIECES_PER_BYTE;
        let mask = 1u8 << (index % PIECES_PER_BYTE);
        self.data.get(byte_index).is_some_and(|b| b & mask != 0)
    }

    fn set_completed(&mut self, index: usize, completed: bool) {
        let byte_index = index / PIECES_PER_BYTE;
        let mask = 1u8 << (index % PIECES_PER_BYTE);
        if completed {
            self.data[byte_index] |= mask;
        } else {
            self.data[byte_index] &= !mask;
        }
    }

    fn clear_unused_bits(&mut self) {
        if self.piece_count == 0 || self.piece_count % PIECES_PER_BYTE == 0 {
            return;
        }
        let used = self.piece_count % PIECES_PER_BYTE;
        if let Some(last) = self.data.last_mut() {
            *last &= (1u8 << used) - 1;
        }
    }
}

/// 最小 bencode 解码器（`.torrent`/magnet 元信息所需）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Bencode {
    Int(i64),
    Bytes(Vec<u8>),
    List(Vec<Bencode>),
    Dict(BTreeMap<Vec<u8>, Bencode>),
}

impl Bencode {
    pub fn as_dict(&self) -> Option<&BTreeMap<Vec<u8>, Bencode>> {
        match self {
            Self::Dict(v) => Some(v),
            _ => None,
        }
    }

    pub fn as_bytes(&self) -> Option<&[u8]> {
        match self {
            Self::Bytes(v) => Some(v),
            _ => None,
        }
    }

    pub fn as_int(&self) -> Option<i64> {
        match self {
            Self::Int(v) => Some(*v),
            _ => None,
        }
    }

    pub fn as_list(&self) -> Option<&[Bencode]> {
        match self {
            Self::List(v) => Some(v),
            _ => None,
        }
    }
}

struct BencodeParser<'a> {
    input: &'a [u8],
    pos: usize,
}

impl<'a> BencodeParser<'a> {
    fn new(input: &'a [u8]) -> Self {
        Self { input, pos: 0 }
    }

    fn parse(&mut self, depth: usize) -> Result<Bencode, String> {
        Ok(self.parse_with_span(depth)?.0)
    }

    fn parse_with_span(&mut self, depth: usize) -> Result<(Bencode, Range<usize>), String> {
        if depth > 128 {
            return Err("bencode nesting too deep".to_string());
        }
        let start = self.pos;
        let Some(&first) = self.input.get(self.pos) else {
            return Err("unexpected end of bencode".to_string());
        };
        let value = match first {
            b'i' => {
                self.pos += 1;
                let end = self.input[self.pos..]
                    .iter()
                    .position(|b| *b == b'e')
                    .map(|n| self.pos + n)
                    .ok_or_else(|| "unterminated bencode integer".to_string())?;
                let text = std::str::from_utf8(&self.input[self.pos..end])
                    .map_err(|_| "invalid bencode integer".to_string())?;
                self.pos = end + 1;
                Bencode::Int(text.parse::<i64>().map_err(|_| "invalid bencode integer")?)
            }
            b'l' => {
                self.pos += 1;
                let mut items = Vec::new();
                while self.input.get(self.pos) != Some(&b'e') {
                    if self.pos >= self.input.len() {
                        return Err("unterminated bencode list".to_string());
                    }
                    items.push(self.parse(depth + 1)?);
                }
                self.pos += 1;
                Bencode::List(items)
            }
            b'd' => {
                self.pos += 1;
                let mut map = BTreeMap::new();
                while self.input.get(self.pos) != Some(&b'e') {
                    if self.pos >= self.input.len() {
                        return Err("unterminated bencode dict".to_string());
                    }
                    let key = match self.parse(depth + 1)? {
                        Bencode::Bytes(bytes) => bytes,
                        _ => return Err("bencode dict key must be bytes".to_string()),
                    };
                    let value = self.parse(depth + 1)?;
                    map.insert(key, value);
                }
                self.pos += 1;
                Bencode::Dict(map)
            }
            b'0'..=b'9' => {
                let colon = self.input[self.pos..]
                    .iter()
                    .position(|b| *b == b':')
                    .map(|n| self.pos + n)
                    .ok_or_else(|| "invalid bencode bytes".to_string())?;
                let len_text = std::str::from_utf8(&self.input[self.pos..colon])
                    .map_err(|_| "invalid bencode bytes length".to_string())?;
                let len = len_text
                    .parse::<usize>()
                    .map_err(|_| "invalid bencode bytes length")?;
                let data_start = colon + 1;
                let data_end = data_start
                    .checked_add(len)
                    .filter(|end| *end <= self.input.len())
                    .ok_or_else(|| "truncated bencode bytes".to_string())?;
                self.pos = data_end;
                Bencode::Bytes(self.input[data_start..data_end].to_vec())
            }
            _ => return Err(format!("invalid bencode token at {}", self.pos)),
        };
        Ok((value, start..self.pos))
    }

    /// 顶层 dict，保留每个 value 的原始字节区间（用于计算 info hash）。
    fn parse_top_dict_entries(&mut self) -> Result<Vec<(Vec<u8>, Bencode, Range<usize>)>, String> {
        if self.input.get(self.pos) != Some(&b'd') {
            return Err("torrent root must be a bencode dict".to_string());
        }
        self.pos += 1;
        let mut entries = Vec::new();
        while self.input.get(self.pos) != Some(&b'e') {
            if self.pos >= self.input.len() {
                return Err("unterminated bencode dict".to_string());
            }
            let key = match self.parse(1)? {
                Bencode::Bytes(bytes) => bytes,
                _ => return Err("bencode dict key must be bytes".to_string()),
            };
            let (value, span) = self.parse_with_span(1)?;
            entries.push((key, value, span));
        }
        self.pos += 1;
        if self.pos != self.input.len() {
            return Err("trailing data after bencode dict".to_string());
        }
        Ok(entries)
    }
}

pub fn decode_bencode(input: &[u8]) -> Result<Bencode, String> {
    let mut parser = BencodeParser::new(input);
    let value = parser.parse(0)?;
    if parser.pos != input.len() {
        return Err("trailing data after bencode value".to_string());
    }
    Ok(value)
}

/// `.torrent` 中的单个文件（path 相对 torrent 根，或单文件时仅文件名）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TorrentFile {
    pub path: Vec<String>,
    pub length: u64,
}

/// 上游 `base.Files` + `metainfo.Info` 的 Rust 模型。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TorrentMeta {
    pub info_hash: [u8; 20],
    pub name: String,
    pub piece_length: u64,
    pub piece_hashes: Vec<[u8; 20]>,
    pub total_length: u64,
    pub files: Vec<TorrentFile>,
    pub private: bool,
    pub trackers: Vec<String>,
    pub single_file: bool,
}

impl TorrentMeta {
    pub fn info_hash_hex(&self) -> String {
        self.info_hash.iter().map(|b| format!("{b:02x}")).collect()
    }

    pub fn piece_count(&self) -> usize {
        self.piece_hashes.len()
    }

    /// 对应上游 `torrentFileLayout`：返回 (torrent root, 相对下载目录路径)。
    pub fn file_layout(&self, index: usize) -> Result<(String, String), String> {
        let file = self
            .files
            .get(index)
            .ok_or_else(|| "torrent file index out of range".to_string())?;
        if self.single_file {
            Ok((String::new(), file.path.join("/")))
        } else {
            let root = self.name.clone();
            let mut parts = vec![root.clone()];
            parts.extend(file.path.iter().cloned());
            Ok((root, parts.join("/")))
        }
    }

    /// 只做长度累加的选中大小计算（对应上游 `Resource.CalcSize`）。
    pub fn selected_size(&self, select_files: &[usize]) -> u64 {
        select_files
            .iter()
            .filter_map(|i| self.files.get(*i))
            .map(|f| f.length)
            .sum()
    }
}

fn text_from_bytes(bytes: &[u8], field: &str) -> Result<String, String> {
    String::from_utf8(bytes.to_vec()).map_err(|_| format!("torrent {field} is not valid UTF-8"))
}

fn safe_component(raw: &[u8]) -> Result<String, String> {
    let text = text_from_bytes(raw, "path")?;
    if text.is_empty()
        || text == "."
        || text == ".."
        || text.contains('/')
        || text.contains('\\')
        || text.contains('\0')
    {
        return Err(format!("invalid torrent file path component: {text:?}"));
    }
    Ok(text)
}

fn dict_text(dict: &BTreeMap<Vec<u8>, Bencode>, key: &str) -> Option<String> {
    dict.get(key.as_bytes())
        .and_then(Bencode::as_bytes)
        .map(|b| String::from_utf8_lossy(b).into_owned())
}

fn parse_info_dict(
    info: &BTreeMap<Vec<u8>, Bencode>,
    info_span: &[u8],
) -> Result<TorrentMeta, String> {
    let info_hash: [u8; 20] = Sha1::digest(info_span).into();
    let name = dict_text(info, "name.utf-8")
        .or_else(|| dict_text(info, "name"))
        .filter(|s| !s.is_empty())
        .ok_or_else(|| "torrent info missing name".to_string())?;
    let piece_length =
        info.get(b"piece length".as_slice())
            .and_then(Bencode::as_int)
            .filter(|v| *v > 0)
            .ok_or_else(|| "torrent info missing piece length".to_string())? as u64;
    let pieces_raw = info
        .get(b"pieces".as_slice())
        .and_then(Bencode::as_bytes)
        .ok_or_else(|| "torrent info missing pieces".to_string())?;
    if pieces_raw.len() % 20 != 0 {
        return Err("torrent pieces length is not a multiple of 20".to_string());
    }
    let piece_hashes: Vec<[u8; 20]> = pieces_raw
        .chunks_exact(20)
        .map(|chunk| {
            let mut hash = [0u8; 20];
            hash.copy_from_slice(chunk);
            hash
        })
        .collect();
    let private = info
        .get(b"private".as_slice())
        .and_then(Bencode::as_int)
        .is_some_and(|v| v != 0);
    let mut files = Vec::new();
    let single_file;
    if let Some(file_list) = info.get(b"files".as_slice()).and_then(Bencode::as_list) {
        single_file = false;
        for entry in file_list {
            let dict = entry
                .as_dict()
                .ok_or_else(|| "torrent file entry must be a dict".to_string())?;
            let length = dict
                .get(b"length".as_slice())
                .and_then(Bencode::as_int)
                .filter(|v| *v >= 0)
                .ok_or_else(|| "torrent file missing length".to_string())?
                as u64;
            let path_list = dict
                .get(b"path.utf-8".as_slice())
                .or_else(|| dict.get(b"path".as_slice()))
                .and_then(Bencode::as_list)
                .filter(|list| !list.is_empty())
                .ok_or_else(|| "torrent file missing path".to_string())?;
            let mut path = Vec::with_capacity(path_list.len());
            for part in path_list {
                path.push(safe_component(part.as_bytes().ok_or_else(|| {
                    "torrent path component must be bytes".to_string()
                })?)?);
            }
            files.push(TorrentFile { path, length });
        }
        if files.is_empty() {
            return Err("torrent files list is empty".to_string());
        }
    } else {
        single_file = true;
        let length = info
            .get(b"length".as_slice())
            .and_then(Bencode::as_int)
            .filter(|v| *v >= 0)
            .ok_or_else(|| "torrent info missing length".to_string())? as u64;
        files.push(TorrentFile {
            path: vec![safe_component(name.as_bytes())?],
            length,
        });
    }
    let total_length: u64 = files.iter().map(|f| f.length).sum();
    let expected_pieces = if total_length == 0 {
        0
    } else {
        total_length.div_ceil(piece_length) as usize
    };
    if piece_hashes.len() != expected_pieces {
        return Err(format!(
            "torrent pieces count mismatch: got {}, want {expected_pieces}",
            piece_hashes.len()
        ));
    }
    Ok(TorrentMeta {
        info_hash,
        name,
        piece_length,
        piece_hashes,
        total_length,
        files,
        private,
        trackers: Vec::new(),
        single_file,
    })
}

/// 解析 `.torrent` 字节（对应上游 `metainfo.Load` + `UnmarshalInfo` 的 v1 部分）。
pub fn parse_torrent(input: &[u8]) -> Result<TorrentMeta, String> {
    let mut parser = BencodeParser::new(input);
    let entries = parser.parse_top_dict_entries()?;
    let root: BTreeMap<Vec<u8>, Bencode> = entries
        .iter()
        .map(|(k, v, _)| (k.clone(), v.clone()))
        .collect();
    let (_, info_value, info_span) = entries
        .iter()
        .find(|(k, _, _)| k.as_slice() == b"info")
        .ok_or_else(|| "torrent missing info dict".to_string())?;
    let info = info_value
        .as_dict()
        .ok_or_else(|| "torrent info must be a dict".to_string())?;
    let mut meta = parse_info_dict(info, &input[info_span.clone()])?;
    let mut trackers = Vec::new();
    if let Some(announce) = root.get(b"announce".as_slice()).and_then(Bencode::as_bytes) {
        trackers.push(String::from_utf8_lossy(announce).into_owned());
    }
    if let Some(groups) = root
        .get(b"announce-list".as_slice())
        .and_then(Bencode::as_list)
    {
        for group in groups {
            if let Some(items) = group.as_list() {
                for item in items {
                    if let Some(url) = item.as_bytes() {
                        trackers.push(String::from_utf8_lossy(url).into_owned());
                    }
                }
            }
        }
    }
    let filtered: Vec<String> = trackers
        .into_iter()
        .map(|s| s.trim().to_string())
        .filter(|s| valid_tracker(s))
        .collect();
    meta.trackers = unique_trackers(&[filtered.as_slice()]);
    Ok(meta)
}

/// magnet 链接解析结果（对应上游 `torrent.TorrentSpecFromMagnetUri` 的纯解析部分）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MagnetLink {
    pub info_hash: [u8; 20],
    pub display_name: Option<String>,
    pub trackers: Vec<String>,
    pub exact_length: Option<u64>,
}

impl MagnetLink {
    pub fn info_hash_hex(&self) -> String {
        self.info_hash.iter().map(|b| format!("{b:02x}")).collect()
    }
}

fn decode_base32_20(input: &str) -> Result<[u8; 20], String> {
    let bytes = input.as_bytes();
    if bytes.len() != 32 {
        return Err("magnet base32 info hash must be 32 characters".to_string());
    }
    let mut out = Vec::with_capacity(20);
    let mut buffer: u32 = 0;
    let mut bits = 0usize;
    for &b in bytes {
        let value = match b {
            b'A'..=b'Z' => b - b'A',
            b'a'..=b'z' => b - b'a',
            b'2'..=b'7' => b - b'2' + 26,
            _ => return Err("invalid base32 character in magnet info hash".to_string()),
        } as u32;
        buffer = (buffer << 5) | value;
        bits += 5;
        while bits >= 8 {
            bits -= 8;
            out.push(((buffer >> bits) & 0xff) as u8);
        }
    }
    let hash: [u8; 20] = out
        .try_into()
        .map_err(|_| "invalid magnet base32 hash length".to_string())?;
    Ok(hash)
}

fn decode_hex_20(input: &str) -> Result<[u8; 20], String> {
    if input.len() != 40 {
        return Err("magnet hex info hash must be 40 characters".to_string());
    }
    let mut hash = [0u8; 20];
    let bytes = input.as_bytes();
    for i in 0..20 {
        let hi = (bytes[i * 2] as char)
            .to_digit(16)
            .ok_or_else(|| "invalid hex digit in magnet info hash".to_string())?;
        let lo = (bytes[i * 2 + 1] as char)
            .to_digit(16)
            .ok_or_else(|| "invalid hex digit in magnet info hash".to_string())?;
        hash[i] = ((hi << 4) | lo) as u8;
    }
    Ok(hash)
}

/// 解析 `magnet:?xt=urn:btih:...&dn=...&tr=...`。
pub fn parse_magnet(uri: &str) -> Result<MagnetLink, String> {
    let url = url::Url::parse(uri.trim()).map_err(|e| format!("invalid magnet URI: {e}"))?;
    if url.scheme() != "magnet" {
        return Err("not a magnet URI".to_string());
    }
    let mut info_hash = None;
    let mut display_name = None;
    let mut trackers = Vec::new();
    let mut exact_length = None;
    for (key, value) in url.query_pairs() {
        match key.as_ref() {
            "xt" | "XT" => {
                let lower = value.to_ascii_lowercase();
                if let Some(rest) = lower.strip_prefix("urn:btih:") {
                    if rest.len() == 40 {
                        info_hash.get_or_insert(decode_hex_20(rest)?);
                    } else {
                        info_hash.get_or_insert(decode_base32_20(rest)?);
                    }
                }
            }
            "dn" | "DN" => {
                display_name.get_or_insert(value.into_owned());
            }
            "tr" | "TR" => {
                let raw = value.trim();
                if valid_tracker(raw) {
                    trackers.push(raw.to_string());
                }
            }
            "xl" | "XL" => {
                if let Ok(length) = value.parse::<u64>() {
                    exact_length.get_or_insert(length);
                }
            }
            _ => {}
        }
    }
    let info_hash = info_hash.ok_or_else(|| "magnet URI missing urn:btih info hash".to_string())?;
    Ok(MagnetLink {
        info_hash,
        display_name: display_name.filter(|s| !s.is_empty()),
        trackers: unique_trackers(&[trackers.as_slice()]),
        exact_length,
    })
}

/// 对应上游 `Patch` 的 SelectFiles 过滤：静默丢弃越界索引，保留顺序与重复。
pub fn normalize_select_files(file_count: usize, select_files: &[i64]) -> Vec<usize> {
    select_files
        .iter()
        .filter(|idx| **idx >= 0 && (**idx as usize) < file_count)
        .map(|idx| *idx as usize)
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn bs(s: &str) -> Vec<u8> {
        let mut out = format!("{}:", s.len()).into_bytes();
        out.extend_from_slice(s.as_bytes());
        out
    }

    fn sample_torrent() -> Vec<u8> {
        // 单文件 "hello" (5 字节)，piece length 4 => 2 个 piece。
        let mut pieces = [0u8; 40];
        pieces[0] = 0xaa;
        pieces[20] = 0xbb;
        let mut raw = Vec::new();
        raw.push(b'd');
        raw.extend(bs("announce"));
        raw.extend(bs("http://tracker.example/announce"));
        raw.extend(bs("announce-list"));
        raw.extend_from_slice(b"ll");
        raw.extend(bs("http://tracker.example/announce"));
        raw.extend_from_slice(b"el");
        raw.extend(bs("udp://tracker.example:8000"));
        raw.extend_from_slice(b"ee");
        raw.extend(bs("info"));
        raw.push(b'd');
        raw.extend(bs("length"));
        raw.extend_from_slice(b"i5e");
        raw.extend(bs("name"));
        raw.extend(bs("hello"));
        raw.extend(bs("piece length"));
        raw.extend_from_slice(b"i4e");
        raw.extend(bs("pieces"));
        raw.extend(format!("{}:", pieces.len()).as_bytes());
        raw.extend_from_slice(&pieces);
        raw.extend(bs("private"));
        raw.extend_from_slice(b"i1e");
        raw.push(b'e');
        raw.push(b'e');
        raw
    }

    #[test]
    fn parses_single_file_torrent_and_info_hash() {
        let raw = sample_torrent();
        let meta = parse_torrent(&raw).unwrap();
        assert_eq!(meta.name, "hello");
        assert_eq!(meta.piece_length, 4);
        assert_eq!(meta.piece_count(), 2);
        assert_eq!(meta.total_length, 5);
        assert!(meta.private);
        assert!(meta.single_file);
        assert_eq!(
            meta.trackers,
            vec![
                "http://tracker.example/announce",
                "udp://tracker.example:8000"
            ]
        );
        let info_start = raw
            .windows(b"4:infod".len())
            .position(|w| w == b"4:infod")
            .unwrap()
            + 6;
        let info_end = raw.len() - 1;
        let digest: [u8; 20] = Sha1::digest(&raw[info_start..info_end]).into();
        assert_eq!(meta.info_hash, digest);
        assert_eq!(meta.info_hash_hex().len(), 40);
        let (root, path) = meta.file_layout(0).unwrap();
        assert_eq!(root, "");
        assert_eq!(path, "hello");
    }

    #[test]
    fn parses_multi_file_torrent_and_rejects_unsafe_path() {
        let mut raw = Vec::new();
        raw.extend_from_slice(b"d4:infod5:filesld6:lengthi3e4:pathl5:a.txteed6:lengthi2e4:pathl3:sub5:b.bineee4:name3:dir12:piece lengthi8e6:pieces20:");
        raw.extend_from_slice(&[1u8; 20]);
        raw.extend_from_slice(b"ee");
        let meta = parse_torrent(&raw).unwrap();
        assert!(!meta.single_file);
        assert_eq!(meta.total_length, 5);
        assert_eq!(meta.files[0].path, vec!["a.txt"]);
        assert_eq!(meta.files[1].path, vec!["sub", "b.bin"]);
        let (root, path) = meta.file_layout(1).unwrap();
        assert_eq!(root, "dir");
        assert_eq!(path, "dir/sub/b.bin");
        assert_eq!(meta.selected_size(&[0, 1, 99]), 5);
        assert_eq!(normalize_select_files(2, &[-1, 1, 1, 3]), vec![1, 1]);

        let bad = b"d4:infod5:filesld6:lengthi1e4:pathl2:..eee4:name1:x12:piece lengthi1e6:pieces20:aaaaaaaaaaaaaaaaaaaaee";
        assert!(parse_torrent(bad)
            .unwrap_err()
            .contains("invalid torrent file path"));
    }

    #[test]
    fn decodes_bencode_scalars_and_container() {
        let value = decode_bencode(b"d3:foo3:bar4:listl3:onei5eee").unwrap();
        let dict = value.as_dict().unwrap();
        assert_eq!(
            dict.get(b"foo".as_slice()).unwrap().as_bytes(),
            Some(&b"bar"[..])
        );
        let list = dict.get(b"list".as_slice()).unwrap().as_list().unwrap();
        assert_eq!(list[0].as_bytes(), Some(&b"one"[..]));
        assert_eq!(list[1].as_int(), Some(5));
        assert!(decode_bencode(b"i5e3:abcextra").is_err());
    }

    #[test]
    fn parses_magnet_hex_and_base32() {
        let hex = "0123456789abcdef0123456789abcdef01234567";
        let parsed = parse_magnet(&format!(
            "magnet:?xt=urn:btih:{hex}&dn=Hello%20World&tr=http%3A%2F%2Ftracker.example%2Fa&tr=udp%3A%2F%2Ft.example%3A80&xl=123"
        ))
        .unwrap();
        assert_eq!(parsed.info_hash_hex(), hex);
        assert_eq!(parsed.display_name.as_deref(), Some("Hello World"));
        assert_eq!(parsed.trackers.len(), 2);
        assert_eq!(parsed.exact_length, Some(123));

        let base32 = "AERUKZ4JVPG66AJDIVTYTK6N54ASGRLH";
        let expected: [u8; 20] = decode_hex_20(hex).unwrap();
        let parsed = parse_magnet(&format!("magnet:?xt=urn:btih:{base32}")).unwrap();
        assert_eq!(parsed.info_hash, expected);
        assert!(parse_magnet("magnet:?dn=missing-hash").is_err());
        assert!(parse_magnet("https://example.com/a.torrent").is_err());
    }

    #[test]
    fn tracker_validation_and_parse_trackers_match_upstream() {
        assert!(valid_tracker("https://tracker.example/announce"));
        assert!(valid_tracker("udp://tracker.example:6969"));
        assert!(valid_tracker("wss://tracker.example/ws"));
        assert!(!valid_tracker("ftp://tracker.example/a"));
        assert!(!valid_tracker("https://user:pass@tracker.example/a"));
        assert!(!valid_tracker("not a url"));
        let parsed = parse_trackers(
            b"\xef\xbb\xbf https://tracker.example/a \r\ninvalid\nudp://tracker.example:80\nhttps://tracker.example/a\n",
        )
        .unwrap();
        assert_eq!(
            parsed,
            vec!["https://tracker.example/a", "udp://tracker.example:80"]
        );
        assert_eq!(
            parse_trackers(b"garbage\n").unwrap_err(),
            "subscription contains no valid trackers"
        );
    }

    #[test]
    fn config_normalization_filters_state_and_validates_limits() {
        let raw = serde_json::json!({
            "listenPort": 6881,
            "trackerSubscribeUrls": ["https://a.example/list", "https://a.example/list", "ftp://bad"],
            "customTrackers": ["udp://t.example:80", "udp://t.example:80", "not-a-tracker"],
            "state": {"trackerSources": {"https://a.example/list": ["https://t.example/a"], "https://stale.example/x": []}},
            "seedRatio": -1
        });
        assert!(normalize_config(raw.to_string().as_bytes())
            .unwrap_err()
            .contains("invalid BT configuration"));
        let raw = serde_json::json!({
            "listenPort": 6881,
            "trackerSubscribeUrls": ["https://a.example/list", "https://a.example/list"],
            "customTrackers": ["udp://t.example:80", "udp://t.example:80"],
            "state": {"trackerSources": {"https://a.example/list": ["https://t.example/a"], "https://stale.example/x": []}}
        });
        let mut config = normalize_config(raw.to_string().as_bytes()).unwrap();
        assert_eq!(config.listen_port, 6881);
        assert_eq!(
            config.tracker_subscribe_urls,
            vec!["https://a.example/list"]
        );
        assert_eq!(config.custom_trackers, vec!["udp://t.example:80"]);
        assert!(!config
            .state
            .tracker_sources
            .contains_key("https://stale.example/x"));
        assert_eq!(
            config.effective_trackers(),
            vec!["udp://t.example:80", "https://t.example/a"]
        );
        config.auto_update_trackers = false;
        let default = BtConfig::default();
        assert!(default.auto_update_trackers);
        assert_eq!(default.seed_ratio, 1.0);
        assert_eq!(default.seed_time, 7200);
        assert_eq!(default.tracker_subscribe_urls.len(), 11);
    }

    #[test]
    fn piece_map_bitset_add_update_delete_and_json() {
        let mut map = PieceMap::new(0, 16384);
        map.add(true);
        map.add(true);
        map.add(false);
        map.update(1, true).unwrap();
        assert!(map.get(0).unwrap());
        assert!(map.get(1).unwrap());
        assert!(!map.get(2).unwrap());
        assert_eq!(map.completed_pieces(), 2);
        assert_eq!(map.bytes(), vec![0b11]);
        let json = serde_json::to_string(&map).unwrap();
        assert!(json.contains("\"encoding\":\"bitset-v1\""));
        assert!(json.contains("\"data\":\"Aw==\""));
        let restored: PieceMap = serde_json::from_str(&json).unwrap();
        assert_eq!(restored, map);

        let restored = PieceMap::from_bytes(3, 16384, &[0xff]).unwrap();
        assert_eq!(restored.bytes(), vec![0b111]);
        assert_eq!(restored.completed_pieces(), 3);
        assert!(PieceMap::from_bytes(9, 1, &[0, 0]).is_ok());
        assert!(PieceMap::from_bytes(9, 1, &[0]).is_err());
        map.delete(0).unwrap();
        assert_eq!(map.piece_count(), 2);
        assert!(map.get(0).unwrap());
        assert!(!map.get(1).unwrap());
        assert!(map.delete(2).is_err());
        assert!(map.get(2).is_err());
    }
    #[test]
    fn gopeed_parsers_match_vendored_risuko_bt_reference() {
        let mut pieces = Vec::new();
        pieces.extend_from_slice(&[0x11u8; 20]);
        pieces.extend_from_slice(&[0x22u8; 20]);
        let mut raw = Vec::new();
        raw.extend_from_slice(b"d8:announce31:http://tracker.example/announce4:infod");
        raw.extend_from_slice(b"6:lengthi5e4:name5:hello12:piece lengthi4e6:pieces40:");
        raw.extend_from_slice(&pieces);
        raw.extend_from_slice(b"ee");

        let gopeed = parse_torrent(&raw).unwrap();
        let reference = risuko_bt::parse_torrent(&raw).unwrap();
        assert_eq!(gopeed.info_hash_hex(), reference.info_hash.to_hex());
        assert_eq!(gopeed.name, reference.info.name);
        assert_eq!(gopeed.piece_length as u32, reference.info.piece_length);
        assert_eq!(gopeed.piece_count() as u32, reference.info.piece_count());
        assert_eq!(gopeed.total_length, reference.info.total_length());
        assert_eq!(gopeed.trackers, vec!["http://tracker.example/announce"]);

        let uri = "magnet:?xt=urn:btih:0123456789ABCDEF0123456789ABCDEF01234567&dn=hello&tr=http%3A%2F%2Ftracker.example%2Fa";
        let magnet = parse_magnet(uri).unwrap();
        let reference = risuko_bt::Magnet::parse(uri).unwrap();
        assert_eq!(magnet.info_hash_hex(), reference.info_hash().to_hex());
        assert_eq!(magnet.display_name, reference.display_name);
        assert_eq!(magnet.trackers, reference.trackers);

        let base32 = "magnet:?xt=urn:btih:AERUKZ4JVPG66AJDIVTYTK6N54ASGRLH";
        let magnet = parse_magnet(base32).unwrap();
        let reference = risuko_bt::Magnet::parse(base32).unwrap();
        assert_eq!(magnet.info_hash_hex(), reference.info_hash().to_hex());
    }
}
