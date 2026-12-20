//! 逐行移植自 Ghost Downloader 3 `features/zip_pack/{pack.py,task.py,sparse.py}`。
//!
//! 保留：尾部 Range 拉取 + EOCD/ZIP64 中央目录偏移解析、GBK 文件名优先与
//! UTF-8/CP437 回退、ZIP64 条目字段、条目安全路径/重复路径/加密/压缩算法校验、
//! `ZipEntry`/`ZipTask` 的选择与输出路径语义（全选下载原压缩包，部分选择只下载
//! 选中条目跨越的本地区间并解压到同名目录）、`ZipExtractStep` 按 span 并发 Range
//! 下载 + 解压 + 原子替换、mtime 回写、`.ghd` 临时目录清理。
//!
//! 差异：Python `zipfile`/`asyncio` 换成 `zip` crate 解压 + 阻塞线程/信号量；
//! 元数据编码解析按 Python `zipfile` 规则自行实现（UTF-8 flag → 严格 UTF-8，
//! 否则先尝试 GBK，整体失败后回退 CP437）；`SparseView` 用共享 `Arc<Mutex<...>>`
//! 提供与上游一致的随机读视图。

use std::collections::HashSet;
use std::fs::{self, File};
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread;
use std::time::Duration;

use reqwest::blocking::Client;
use reqwest::redirect::Policy;
use zip::{CompressionMethod, ZipArchive};

use super::filesystem::{delete_path, delete_placeholder, split_stem_ext, to_safe_filename};
use super::http::{match_range, HttpTaskStep};
use super::pack::{build_step, probe};
use super::runner::{RunHooks, RunOutcome};
use super::task::{
    to_task_error, ResourceTaskOptions, Task, TaskError, TaskFile, TaskOptions, TaskStatus,
    TaskStep,
};

pub const TAIL_SIZE: u64 = (64 << 10) + 98;
pub const MAX_CENTRAL_SIZE: u64 = 4 << 20;
pub const ZIP_CONTENT_TYPES: &[&str] = &["application/zip", "application/x-zip-compressed"];
/// 与 Python `zipfile` 标准构建一致：STORED/DEFLATED/BZIP2/LZMA，若支持 ZSTANDARD 再加 93。
pub const SUPPORTED_COMPRESSIONS: &[u16] = &[0, 8, 12, 14];

// ---------------------------------------------------------------------------
// SparseView（对应 sparse.py）
// ---------------------------------------------------------------------------

#[derive(Clone, Debug)]
pub enum SparseSource {
    Bytes(Vec<u8>),
    File(PathBuf),
}

impl SparseSource {
    fn length(&self) -> io::Result<u64> {
        match self {
            Self::Bytes(data) => Ok(data.len() as u64),
            Self::File(path) => Ok(fs::metadata(path)?.len()),
        }
    }

    fn key(&self) -> Option<PathBuf> {
        match self {
            Self::Bytes(_) => None,
            Self::File(path) => Some(path.clone()),
        }
    }
}

#[derive(Debug)]
struct SparseSegment {
    start: u64,
    end: u64,
    source: SparseSource,
}

#[derive(Debug)]
struct SparseInner {
    size: u64,
    segments: Vec<SparseSegment>,
    files: std::collections::HashMap<PathBuf, File>,
    position: i64,
}

/// 对应 `SparseView`：由若干段 `bytes | Path` 组成的只读稀疏文件视图。
#[derive(Clone, Debug)]
pub struct SparseView {
    inner: Arc<Mutex<SparseInner>>,
}

impl SparseView {
    pub fn new(size: u64) -> Self {
        Self {
            inner: Arc::new(Mutex::new(SparseInner {
                size,
                segments: Vec::new(),
                files: std::collections::HashMap::new(),
                position: 0,
            })),
        }
    }

    pub fn add_segment(&self, start: u64, source: SparseSource) {
        let Ok(length) = source.length() else {
            return;
        };
        let mut inner = self.inner.lock().unwrap();
        let end = start.saturating_add(length);
        if let Some(segment) = inner.segments.iter_mut().find(|item| item.start == start) {
            // 对应 Python dict 覆盖同 start 的段；保留原有插入顺序。
            segment.end = end;
            segment.source = source;
        } else {
            inner.segments.push(SparseSegment { start, end, source });
        }
    }

    pub fn add_bytes(&self, start: u64, data: Vec<u8>) {
        self.add_segment(start, SparseSource::Bytes(data));
    }

    pub fn add_file(&self, start: u64, path: impl Into<PathBuf>) {
        self.add_segment(start, SparseSource::File(path.into()));
    }

    pub fn remove_segment(&self, start: u64) {
        let mut inner = self.inner.lock().unwrap();
        if let Some(index) = inner.segments.iter().position(|item| item.start == start) {
            let segment = inner.segments.remove(index);
            if let Some(key) = segment.source.key() {
                inner.files.remove(&key);
            }
        }
    }

    pub fn tell(&self) -> i64 {
        self.inner.lock().unwrap().position
    }

    pub fn close(&self) {
        let mut inner = self.inner.lock().unwrap();
        inner.files.clear();
        inner.segments.clear();
    }
}

impl Read for SparseView {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        let mut inner = self.inner.lock().unwrap();
        let position = inner.position;
        if position >= inner.size as i64 {
            return Ok(0);
        }
        if position < 0 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "negative read position",
            ));
        }
        let position = position as u64;
        let Some(index) = inner
            .segments
            .iter()
            .position(|segment| segment.start <= position && position < segment.end)
        else {
            return Err(io::Error::new(
                io::ErrorKind::Other,
                format!("压缩包的这段数据还没有下载：{position}"),
            ));
        };
        let segment_start = inner.segments[index].start;
        let segment_end = inner.segments[index].end;
        let length = (buffer.len() as u64).min(segment_end - position) as usize;
        let offset = position - segment_start;
        let source = inner.segments[index].source.clone();
        let data = match source {
            SparseSource::Bytes(bytes) => {
                let available = bytes.len() as u64;
                let start = offset.min(available) as usize;
                let end = (offset + length as u64).min(available) as usize;
                bytes[start..end].to_vec()
            }
            SparseSource::File(path) => {
                if !inner.files.contains_key(&path) {
                    let file = File::open(&path)?;
                    inner.files.insert(path.clone(), file);
                }
                let file = inner.files.get_mut(&path).unwrap();
                file.seek(SeekFrom::Start(offset))?;
                let mut data = vec![0u8; length];
                let read = file.read(&mut data)?;
                data.truncate(read);
                data
            }
        };
        let copied = data.len();
        buffer[..copied].copy_from_slice(&data);
        inner.position += copied as i64;
        Ok(copied)
    }
}

impl Seek for SparseView {
    fn seek(&mut self, position: SeekFrom) -> io::Result<u64> {
        let mut inner = self.inner.lock().unwrap();
        let base: i64 = match position {
            SeekFrom::Start(value) => value as i64,
            SeekFrom::Current(delta) => inner.position + delta,
            SeekFrom::End(delta) => inner.size as i64 + delta,
        };
        if base < 0 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "invalid seek to a negative position",
            ));
        }
        inner.position = base;
        Ok(base as u64)
    }
}

// ---------------------------------------------------------------------------
// ZIP 中央目录解析
// ---------------------------------------------------------------------------

fn bad_zip(message: impl Into<String>) -> TaskError {
    TaskError::new(message)
}

fn zip_error(error: zip::result::ZipError) -> TaskError {
    let detail = match std::error::Error::source(&error) {
        Some(source) => format!("{error}: {source}"),
        None => error.to_string(),
    };
    TaskError::new("发生了意外错误：{detail}").with_param("detail", detail)
}

fn io_task_error(error: io::Error) -> TaskError {
    TaskError::new("发生了意外错误：{detail}").with_param("detail", error.to_string())
}

fn encoding_error(detail: impl ToString) -> TaskError {
    TaskError::new("发生了意外错误：{detail}").with_param("detail", detail.to_string())
}

fn read_u16_le(bytes: &[u8]) -> u16 {
    u16::from_le_bytes([bytes[0], bytes[1]])
}

fn read_u32_le(bytes: &[u8]) -> u32 {
    u32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]])
}

fn read_u64_le(bytes: &[u8]) -> u64 {
    u64::from_le_bytes([
        bytes[0], bytes[1], bytes[2], bytes[3], bytes[4], bytes[5], bytes[6], bytes[7],
    ])
}

fn rfind_subslice(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    if needle.is_empty() || haystack.len() < needle.len() {
        return None;
    }
    (0..=haystack.len() - needle.len())
        .rev()
        .find(|start| &haystack[*start..*start + needle.len()] == needle)
}

fn crc32(data: &[u8]) -> u32 {
    let mut crc = 0xffff_ffffu32;
    for &byte in data {
        crc ^= byte as u32;
        for _ in 0..8 {
            let mask = (crc & 1).wrapping_neg();
            crc = (crc >> 1) ^ (0xedb88320 & mask);
        }
    }
    !crc
}

const CP437_HIGH: [char; 128] = [
    '\u{00c7}', '\u{00fc}', '\u{00e9}', '\u{00e2}', '\u{00e4}', '\u{00e0}', '\u{00e5}', '\u{00e7}',
    '\u{00ea}', '\u{00eb}', '\u{00e8}', '\u{00ef}', '\u{00ee}', '\u{00ec}', '\u{00c4}', '\u{00c5}',
    '\u{00c9}', '\u{00e6}', '\u{00c6}', '\u{00f4}', '\u{00f6}', '\u{00f2}', '\u{00fb}', '\u{00f9}',
    '\u{00ff}', '\u{00d6}', '\u{00dc}', '\u{00a2}', '\u{00a3}', '\u{00a5}', '\u{20a7}', '\u{0192}',
    '\u{00e1}', '\u{00ed}', '\u{00f3}', '\u{00fa}', '\u{00f1}', '\u{00d1}', '\u{00aa}', '\u{00ba}',
    '\u{00bf}', '\u{2310}', '\u{00ac}', '\u{00bd}', '\u{00bc}', '\u{00a1}', '\u{00ab}', '\u{00bb}',
    '\u{2591}', '\u{2592}', '\u{2593}', '\u{2502}', '\u{2524}', '\u{2561}', '\u{2562}', '\u{2556}',
    '\u{2555}', '\u{2563}', '\u{2551}', '\u{2557}', '\u{255d}', '\u{255c}', '\u{255b}', '\u{2510}',
    '\u{2514}', '\u{2534}', '\u{252c}', '\u{251c}', '\u{2500}', '\u{253c}', '\u{255e}', '\u{255f}',
    '\u{255a}', '\u{2554}', '\u{2569}', '\u{2566}', '\u{2560}', '\u{2550}', '\u{256c}', '\u{2567}',
    '\u{2568}', '\u{2564}', '\u{2565}', '\u{2559}', '\u{2558}', '\u{2552}', '\u{2553}', '\u{256b}',
    '\u{256a}', '\u{2518}', '\u{250c}', '\u{2588}', '\u{2584}', '\u{258c}', '\u{2590}', '\u{2580}',
    '\u{03b1}', '\u{00df}', '\u{0393}', '\u{03c0}', '\u{03a3}', '\u{03c3}', '\u{00b5}', '\u{03c4}',
    '\u{03a6}', '\u{0398}', '\u{03a9}', '\u{03b4}', '\u{221e}', '\u{03c6}', '\u{03b5}', '\u{2229}',
    '\u{2261}', '\u{00b1}', '\u{2265}', '\u{2264}', '\u{2320}', '\u{2321}', '\u{00f7}', '\u{2248}',
    '\u{00b0}', '\u{2219}', '\u{00b7}', '\u{221a}', '\u{207f}', '\u{00b2}', '\u{25a0}', '\u{00a0}',
];

fn decode_cp437(bytes: &[u8]) -> String {
    bytes
        .iter()
        .map(|&byte| {
            if byte < 0x80 {
                byte as char
            } else {
                CP437_HIGH[(byte - 0x80) as usize]
            }
        })
        .collect()
}

fn decode_with_encoding(bytes: &[u8], encoding: Option<&str>) -> Result<String, String> {
    match encoding {
        Some("gbk") => {
            let (text, _, had_errors) = encoding_rs::GBK.decode(bytes);
            if had_errors {
                Err("'gbk' codec can't decode bytes".to_string())
            } else {
                Ok(text.into_owned())
            }
        }
        _ => Ok(decode_cp437(bytes)),
    }
}

fn sanitize_filename(filename: &str) -> String {
    match filename.find('\0') {
        Some(index) => filename[..index].to_string(),
        None => filename.to_string(),
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ZipInfo {
    pub filename: String,
    pub flag_bits: u16,
    pub compress_type: u16,
    pub file_size: u64,
    pub compress_size: u64,
    pub header_offset: u64,
    pub zip_index: usize,
}

impl ZipInfo {
    pub fn is_dir(&self) -> bool {
        self.filename.ends_with('/')
    }
}

#[derive(Debug)]
enum InfoError {
    Encoding(String),
    BadZip(String),
}

fn parse_extra_fields(
    extra: &[u8],
    filename: &mut String,
    raw_name_crc: u32,
    file_size: &mut u64,
    compress_size: &mut u64,
    header_offset: &mut u64,
) -> Result<(), InfoError> {
    let mut rest = extra;
    while rest.len() >= 4 {
        let field_type = read_u16_le(&rest[0..2]);
        let length = read_u16_le(&rest[2..4]) as usize;
        if length + 4 > rest.len() {
            return Err(InfoError::BadZip(format!(
                "Corrupt extra field {field_type:04x} (size={length})"
            )));
        }
        let mut data = &rest[4..4 + length];
        if field_type == 0x0001 {
            if *file_size == 0xffff_ffff {
                if data.len() < 8 {
                    return Err(InfoError::BadZip(
                        "Corrupt zip64 extra field. File size not found.".into(),
                    ));
                }
                *file_size = read_u64_le(&data[..8]);
                data = &data[8..];
            }
            if *compress_size == 0xffff_ffff {
                if data.len() < 8 {
                    return Err(InfoError::BadZip(
                        "Corrupt zip64 extra field. Compress size not found.".into(),
                    ));
                }
                *compress_size = read_u64_le(&data[..8]);
                data = &data[8..];
            }
            if *header_offset == 0xffff_ffff {
                if data.len() < 8 {
                    return Err(InfoError::BadZip(
                        "Corrupt zip64 extra field. Header offset not found.".into(),
                    ));
                }
                *header_offset = read_u64_le(&data[..8]);
            }
        } else if field_type == 0x7075 {
            if data.len() < 5 {
                return Err(InfoError::BadZip(
                    "Corrupt unicode path extra field (0x7075)".into(),
                ));
            }
            let version = data[0];
            let name_crc = read_u32_le(&data[1..5]);
            if version == 1 && name_crc == raw_name_crc {
                let unicode = std::str::from_utf8(&data[5..]).map_err(|_| {
                    InfoError::BadZip(
                        "Corrupt unicode path extra field (0x7075): invalid utf-8 bytes".into(),
                    )
                })?;
                if !unicode.is_empty() {
                    *filename = sanitize_filename(unicode);
                }
            }
        }
        rest = &rest[length + 4..];
    }
    Ok(())
}

fn parse_infos_bytes(raw: &[u8], encoding: Option<&str>) -> Result<Vec<ZipInfo>, InfoError> {
    let mut infos = Vec::new();
    let mut offset = 0usize;
    while offset < raw.len() {
        if raw.len() - offset < 46 {
            return Err(InfoError::BadZip("Truncated central directory".into()));
        }
        let header = &raw[offset..offset + 46];
        if read_u32_le(&header[0..4]) != 0x0201_4b50 {
            return Err(InfoError::BadZip(
                "Bad magic number for central directory".into(),
            ));
        }
        let flag_bits = read_u16_le(&header[8..10]);
        let compress_type = read_u16_le(&header[10..12]);
        let crc32_value = read_u32_le(&header[16..20]);
        let mut compress_size = read_u32_le(&header[20..24]) as u64;
        let mut file_size = read_u32_le(&header[24..28]) as u64;
        let name_len = read_u16_le(&header[28..30]) as usize;
        let extra_len = read_u16_le(&header[30..32]) as usize;
        let comment_len = read_u16_le(&header[32..34]) as usize;
        let mut header_offset = read_u32_le(&header[42..46]) as u64;

        let name_start = offset + 46;
        let name_end = name_start
            .checked_add(name_len)
            .filter(|end| *end <= raw.len())
            .ok_or_else(|| InfoError::BadZip("Truncated central directory".into()))?;
        let raw_name = &raw[name_start..name_end];
        let raw_name_crc = crc32(raw_name);
        let mut filename = if flag_bits & 0x800 != 0 {
            std::str::from_utf8(raw_name)
                .map_err(|error| InfoError::Encoding(format!("'utf-8' codec: {error}")))?
                .to_string()
        } else {
            decode_with_encoding(raw_name, encoding).map_err(InfoError::Encoding)?
        };

        let extra_start = name_end;
        let extra_end = extra_start
            .checked_add(extra_len)
            .filter(|end| *end <= raw.len())
            .ok_or_else(|| InfoError::BadZip("Truncated central directory".into()))?;
        let extra = &raw[extra_start..extra_end];
        let comment_end = extra_end
            .checked_add(comment_len)
            .filter(|end| *end <= raw.len())
            .ok_or_else(|| InfoError::BadZip("Truncated central directory".into()))?;

        parse_extra_fields(
            extra,
            &mut filename,
            raw_name_crc,
            &mut file_size,
            &mut compress_size,
            &mut header_offset,
        )?;

        let zip_index = infos.len();
        infos.push(ZipInfo {
            filename,
            flag_bits,
            compress_type,
            file_size,
            compress_size,
            header_offset,
            zip_index,
        });
        let _ = crc32_value;
        offset = comment_end;
    }
    Ok(infos)
}

/// 对应 `pack.py::parseCentralOffset` 的内部布局结果（同时保留 centralSize 供解析目录）。
fn parse_central_layout(tail: &[u8], tail_offset: u64) -> Result<(u64, u64), TaskError> {
    let end =
        rfind_subslice(tail, b"PK\x05\x06").ok_or_else(|| bad_zip("找不到中央目录结束记录"))?;
    if tail.len() < end + 16 {
        return Err(bad_zip("找不到中央目录结束记录"));
    }
    let mut central_size = read_u32_le(&tail[end + 12..end + 16]) as u64;
    let mut end_index = end as i64;
    let locator = end_index - 20;
    if locator >= 0
        && locator as usize + 4 <= tail.len()
        && &tail[locator as usize..locator as usize + 4] == b"PK\x06\x07"
    {
        end_index = locator - 56;
        if end_index < 0
            || end_index as usize + 4 > tail.len()
            || &tail[end_index as usize..end_index as usize + 4] != b"PK\x06\x06"
        {
            return Err(bad_zip("找不到 ZIP64 中央目录结束记录"));
        }
        if end_index as usize + 48 > tail.len() {
            return Err(bad_zip("找不到 ZIP64 中央目录结束记录"));
        }
        central_size = read_u64_le(&tail[end_index as usize + 40..end_index as usize + 48]);
    }
    let absolute_end = tail_offset as i128 + end_index as i128;
    let offset = absolute_end - central_size as i128;
    if offset < 0 {
        return Err(bad_zip("中央目录偏移无效"));
    }
    Ok((offset as u64, central_size))
}

/// 对应 `pack.py::parseCentralOffset`。
pub fn parse_central_offset(tail: &[u8], tail_offset: u64) -> Result<u64, TaskError> {
    Ok(parse_central_layout(tail, tail_offset)?.0)
}

/// 对应 `pack.py::parseInfos`：先整体按 GBK 解析，任一文件名解码失败则回退默认
/// （UTF-8 flag 用 UTF-8，否则 CP437）。
fn parse_infos_from_bytes(central: &[u8]) -> Result<(String, Vec<ZipInfo>), TaskError> {
    match parse_infos_bytes(central, Some("gbk")) {
        Ok(infos) => Ok(("gbk".to_string(), infos)),
        Err(InfoError::Encoding(_)) => match parse_infos_bytes(central, None) {
            Ok(infos) => Ok((String::new(), infos)),
            Err(InfoError::Encoding(detail)) => Err(encoding_error(detail)),
            Err(InfoError::BadZip(detail)) => Err(bad_zip(detail)),
        },
        Err(InfoError::BadZip(detail)) => Err(bad_zip(detail)),
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ZipEntry {
    pub index: i32,
    pub relative_path: String,
    pub size: u64,
    pub selected: bool,
    pub downloaded_bytes: u64,
    pub completed: bool,
    pub inner_path: String,
    pub local_header_offset: u64,
    pub window_end: u64,
    pub zip_index: usize,
}

impl ZipEntry {
    pub fn to_task_file(&self) -> TaskFile {
        TaskFile {
            index: self.index,
            relative_path: self.relative_path.clone(),
            size: self.size,
            selected: self.selected,
            downloaded_bytes: self.downloaded_bytes,
            completed: self.completed,
        }
    }

    pub fn window_len(&self) -> u64 {
        self.window_end.saturating_sub(self.local_header_offset)
    }
}

/// 对应 `pack.py::buildEntries`。
pub fn build_entries(infos: &[ZipInfo], central_offset: u64) -> Result<Vec<ZipEntry>, TaskError> {
    let mut starts: Vec<u64> = infos
        .iter()
        .filter(|info| !info.is_dir())
        .map(|info| info.header_offset)
        .collect();
    starts.push(central_offset);
    starts.sort_unstable();
    starts.dedup();

    let mut sorted = infos.to_vec();
    sorted.sort_by_key(|info| info.header_offset);

    let mut entries = Vec::new();
    let mut relative_paths: HashSet<String> = HashSet::new();
    for info in sorted {
        if info.is_dir() {
            continue;
        }
        if info.flag_bits & 0x1 != 0 || !SUPPORTED_COMPRESSIONS.contains(&info.compress_type) {
            return Err(bad_zip(format!("不支持的条目 {}", info.filename)));
        }
        let parts: Vec<&str> = info
            .filename
            .split('/')
            .filter(|part| !part.is_empty() && *part != ".")
            .collect();
        if parts.is_empty() || parts.iter().any(|part| *part == "..") {
            return Err(bad_zip(format!("不安全的路径 {}", info.filename)));
        }
        let relative_path = parts
            .iter()
            .map(|part| to_safe_filename(part, "_", 200))
            .collect::<Vec<_>>()
            .join("/");
        if relative_paths.contains(&relative_path.to_lowercase()) {
            return Err(bad_zip(format!("重复的路径 {relative_path}")));
        }
        relative_paths.insert(relative_path.to_lowercase());
        let next_index = starts.partition_point(|start| *start <= info.header_offset);
        let window_end = *starts.get(next_index).unwrap_or(&central_offset);
        let index = entries.len() as i32;
        entries.push(ZipEntry {
            index,
            relative_path,
            size: info.file_size,
            selected: true,
            downloaded_bytes: 0,
            completed: false,
            inner_path: info.filename,
            local_header_offset: info.header_offset,
            window_end,
            zip_index: info.zip_index,
        });
    }
    if entries.is_empty() {
        return Err(bad_zip("压缩包里没有文件"));
    }
    Ok(entries)
}

/// 对应 `pack.py::toSpans`：相邻且上一窗口末尾正好接上下一本地头部的条目并为一组。
pub fn to_spans(files: &[ZipEntry]) -> Vec<Vec<ZipEntry>> {
    let mut spans: Vec<Vec<ZipEntry>> = Vec::new();
    for file in files {
        let merge = spans
            .last()
            .and_then(|span| span.last())
            .map(|last| last.window_end == file.local_header_offset)
            .unwrap_or(false);
        if merge {
            spans.last_mut().unwrap().push(file.clone());
        } else {
            spans.push(vec![file.clone()]);
        }
    }
    spans
}

/// 对应 `pack.py::fetchRange`：Range GET 并严格校验 206 / Content-Range / 长度。
pub fn fetch_range(options: &TaskOptions, offset: u64, length: u64) -> Result<Vec<u8>, TaskError> {
    if length == 0 {
        return Ok(Vec::new());
    }
    let end = offset + length - 1;
    let mut template = HttpTaskStep::new(0);
    template.url = options.url.clone();
    template.headers = options.headers.clone();
    template.client_profile = options.client_profile.clone();
    template.user_agent = options.user_agent.clone();
    template.subworker_count = options.subworker_count;
    let (filtered_headers, identity_ua) = template.client_identity();

    let mut builder = crate::engines::ghost::configure_ghost_client(Client::builder())
        .connect_timeout(Duration::from_secs(30))
        .timeout(Duration::from_secs(30))
        .redirect(Policy::limited(10));
    if !identity_ua.is_empty() {
        builder = builder.user_agent(identity_ua);
    }
    let client = builder.build().map_err(|error| to_task_error(&error))?;
    let mut request = client.get(&options.url);
    for (key, value) in &filtered_headers {
        if key.eq_ignore_ascii_case("accept-encoding")
            || key.eq_ignore_ascii_case("range")
            || key.eq_ignore_ascii_case("user-agent")
        {
            continue;
        }
        request = request.header(key.as_str(), value.as_str());
    }
    request = request.header("accept-encoding", "identity");
    request = request.header("range", format!("bytes={offset}-{end}"));

    let response = request.send().map_err(|error| to_task_error(&error))?;
    let status = response.status().as_u16();
    let content_range = response
        .headers()
        .get("content-range")
        .and_then(|value| value.to_str().ok())
        .unwrap_or("")
        .to_string();
    if status != 206 || !match_range(&content_range, offset as i64, end as i64, None) {
        return Err(
            TaskError::new("服务器拒绝了范围请求，状态码：{status}").with_param("status", status)
        );
    }
    let data = response
        .bytes()
        .map_err(|error| to_task_error(&error))?
        .to_vec();
    if data.len() as u64 != length {
        return Err(TaskError::new("服务器返回的数据不完整"));
    }
    Ok(data)
}

// ---------------------------------------------------------------------------
// ZipTask / ZipExtractStep（对应 task.py）
// ---------------------------------------------------------------------------

#[derive(Clone, Debug)]
pub struct ZipExtractStep {
    pub base: TaskStep,
}

impl ZipExtractStep {
    pub fn new(step_index: i32) -> Self {
        Self {
            base: TaskStep::new(step_index),
        }
    }
}

/// 对应 `ZipTask`。本地 `Task` 与 `HttpTaskStep` 分离，因此用组合持有。
#[derive(Clone, Debug)]
pub struct ZipTask {
    pub task: Task,
    pub archive_step: HttpTaskStep,
    pub extract_step: ZipExtractStep,
    pub entries: Vec<ZipEntry>,
    pub tail_offset: u64,
    pub metadata_encoding: String,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ZipStepKind {
    Archive,
    Extract,
}

impl ZipTask {
    pub fn is_whole(&self) -> bool {
        self.selected_indexes().len() == self.entries.len()
    }

    pub fn archive_path(&self) -> PathBuf {
        self.task.output_folder.join(&self.task.name)
    }

    pub fn folder_path(&self) -> PathBuf {
        let (stem, _) = split_stem_ext(&self.task.name);
        self.task.output_folder.join(stem)
    }

    pub fn output_path(&self) -> PathBuf {
        if self.is_whole() {
            self.archive_path()
        } else {
            self.folder_path()
        }
    }

    pub fn output_path_string(&self) -> String {
        self.output_path().to_string_lossy().to_string()
    }

    pub fn has_archive(&self) -> bool {
        self.archive_step.base.status == TaskStatus::Completed
            || self.archive_step.base.received_bytes > 0
    }

    pub fn is_output_folder(&self) -> bool {
        !self.is_whole()
    }

    pub fn to_file_path(&self, file_index: Option<i32>) -> PathBuf {
        if !self.is_whole() {
            if let Some(entry) =
                file_index.and_then(|index| self.entries.iter().find(|entry| entry.index == index))
            {
                return self.folder_path().join(&entry.relative_path);
            }
        }
        self.archive_path()
    }

    pub fn set_options(&mut self, output_folder: Option<&Path>, category: Option<Option<String>>) {
        if let Some(folder) = output_folder {
            self.task.output_folder = folder.to_path_buf();
        }
        if let Some(value) = category {
            self.task.category = value;
        }
        self.sync_base();
        self.update_status();
    }

    /// 任务名覆盖（应用侧新建任务时填写的文件名）：同步归档/解压输出路径。
    pub fn set_name(&mut self, name: &str) {
        self.task.set_name(name);
        self.sync_base();
        self.update_status();
    }

    pub fn to_display_path(&self, entry: &ZipEntry) -> String {
        entry.relative_path.clone()
    }

    pub fn selected_indexes(&self) -> HashSet<i32> {
        self.entries
            .iter()
            .filter(|entry| entry.selected)
            .map(|entry| entry.index)
            .collect()
    }

    pub fn is_step_selected(&self, step: &TaskStep, selected: &HashSet<i32>) -> bool {
        let is_whole = selected.len() == self.entries.len();
        if step.step_id == self.extract_step.base.step_id {
            !is_whole
        } else {
            is_whole
        }
    }

    fn sync_base(&mut self) {
        self.archive_step.base.can_pause = self.archive_step.can_pause();
        self.archive_step.task_output_path = self.output_path();
        self.archive_step.base.output_path = self
            .archive_step
            .output_path()
            .to_string_lossy()
            .to_string();
        self.extract_step.base.output_path.clear();
        self.task.files = Some(
            self.entries
                .iter()
                .map(ZipEntry::to_task_file)
                .collect::<Vec<_>>(),
        );
        self.task.steps = vec![
            self.archive_step.base.clone(),
            self.extract_step.base.clone(),
        ];
    }

    pub fn current_snapshot(&self) -> (f64, u64, u64) {
        let selected = self.selected_indexes();
        let is_whole = selected.len() == self.entries.len();
        let step = if is_whole {
            &self.archive_step.base
        } else {
            &self.extract_step.base
        };
        (step.progress, step.speed, step.received_bytes)
    }

    /// 上游覆写的 `updateStatus`：全选时只看归档步骤，部分选择时只看解压步骤。
    pub fn update_status(&mut self) -> TaskStatus {
        self.sync_base();
        let selected = self.selected_indexes();
        let is_whole = selected.len() == self.entries.len();
        let status = if is_whole {
            self.archive_step.base.status
        } else {
            self.extract_step.base.status
        };
        let next = match status {
            TaskStatus::Failed => TaskStatus::Failed,
            TaskStatus::Completed => {
                if self.task.completed_at == 0 {
                    self.task.completed_at = std::time::SystemTime::now()
                        .duration_since(std::time::UNIX_EPOCH)
                        .map(|value| value.as_secs() as i64)
                        .unwrap_or(0);
                }
                if self.task.file_size == 0 {
                    let (_, _, received) = self.current_snapshot();
                    if received > 0 {
                        self.task.file_size = received;
                    }
                }
                TaskStatus::Completed
            }
            TaskStatus::Running => TaskStatus::Running,
            TaskStatus::Paused => TaskStatus::Paused,
            TaskStatus::Waiting => TaskStatus::Waiting,
        };
        self.task.status = next;
        next
    }

    pub fn set_status(&mut self, status: TaskStatus) -> TaskStatus {
        self.sync_base();
        let selected = self.selected_indexes();
        let is_whole = selected.len() == self.entries.len();
        let step = if is_whole {
            &mut self.archive_step.base
        } else {
            &mut self.extract_step.base
        };
        if step.status != TaskStatus::Completed {
            if matches!(status, TaskStatus::Waiting | TaskStatus::Running)
                && step.status == TaskStatus::Failed
            {
                step.status = TaskStatus::Waiting;
                step.progress = 0.0;
                step.received_bytes = 0;
                step.speed = 0;
                step.error = None;
            }
            step.status = status;
            step.speed = 0;
            if status == TaskStatus::Completed {
                step.progress = 100.0;
                step.error = None;
            } else if matches!(status, TaskStatus::Waiting | TaskStatus::Paused) {
                step.error = None;
            }
        }
        self.sync_base();
        self.update_status()
    }

    pub fn set_selection(&mut self, selected_indexes: &[i32]) {
        let selected: HashSet<i32> = selected_indexes.iter().copied().collect();
        for entry in &mut self.entries {
            entry.selected = selected.contains(&entry.index);
        }
        let is_whole =
            self.entries.iter().filter(|entry| entry.selected).count() == self.entries.len();
        if is_whole {
            self.task.file_size = self.archive_step.file_size.max(0) as u64;
        } else {
            self.task.file_size = self
                .entries
                .iter()
                .filter(|entry| entry.selected)
                .map(|entry| entry.size)
                .sum();
            if self.extract_step.base.status == TaskStatus::Completed
                && self
                    .entries
                    .iter()
                    .any(|entry| entry.selected && !entry.completed)
            {
                self.extract_step.base.reset();
            }
        }
        self.sync_base();
        self.update_status();
    }

    pub fn reset(&mut self) -> TaskStatus {
        for entry in &mut self.entries {
            entry.downloaded_bytes = 0;
            entry.completed = false;
        }
        self.task.completed_at = 0;
        self.task.should_seed = true;
        self.task.checksums.clear();
        self.archive_step.base.reset();
        self.extract_step.base.reset();
        self.sync_base();
        self.update_status()
    }

    pub fn relink(&mut self, new_task: &mut ZipTask) -> Result<(), TaskError> {
        let same_size = new_task.archive_step.file_size == self.archive_step.file_size;
        let old_files: Vec<(String, u64)> = self
            .entries
            .iter()
            .map(|entry| (entry.relative_path.clone(), entry.size))
            .collect();
        let new_files: Vec<(String, u64)> = new_task
            .entries
            .iter()
            .map(|entry| (entry.relative_path.clone(), entry.size))
            .collect();
        if !same_size || old_files != new_files {
            return Err(TaskError::new("新链接的内容与原任务不同，请重新添加任务"));
        }
        let old_status = self.archive_step.base.status;
        new_task.archive_step.base.status =
            if matches!(old_status, TaskStatus::Running | TaskStatus::Failed) {
                TaskStatus::Paused
            } else {
                old_status
            };
        new_task.archive_step.base.progress = self.archive_step.base.progress;
        new_task.archive_step.base.received_bytes = self.archive_step.base.received_bytes;
        if matches!(
            self.extract_step.base.status,
            TaskStatus::Running | TaskStatus::Failed
        ) {
            self.extract_step.base.status = TaskStatus::Paused;
            self.extract_step.base.error = None;
        }
        self.task.url = new_task.task.url.clone();
        self.archive_step = new_task.archive_step.clone();
        self.sync_base();
        self.update_status();
        Ok(())
    }

    pub fn placeholder_paths(&self) -> Vec<PathBuf> {
        let mut paths = vec![self.output_path()];
        for step in &self.task.steps {
            if self.is_output_folder() && step.file_index.is_some() {
                continue;
            }
            if step.output_path.is_empty() {
                continue;
            }
            let path = PathBuf::from(&step.output_path);
            if path.parent() == Some(self.task.output_folder.as_path()) && !paths.contains(&path) {
                paths.push(path);
            }
        }
        paths
    }

    pub fn delete_files(&self) {
        for path in self.placeholder_paths() {
            if path.is_dir() {
                if let Ok(entries) = fs::read_dir(&path) {
                    for entry in entries.flatten() {
                        delete_path(&entry.path());
                    }
                }
            } else if path.is_file() {
                if let Ok(file) = File::options().write(true).open(&path) {
                    let _ = file.set_len(0);
                }
            }
            let _ = fs::remove_file(format!("{}.ghd", path.display()));
        }
        if !self.is_whole() && self.has_archive() {
            delete_path(&self.archive_path());
        }
        if self.is_whole() && self.entries.iter().any(|entry| entry.completed) {
            delete_path(&self.folder_path());
        }
    }

    pub fn delete_placeholders(&self) {
        delete_path(&PathBuf::from(format!(
            "{}.ghd",
            self.archive_path().display()
        )));
        delete_path(&PathBuf::from(format!(
            "{}.ghd",
            self.folder_path().display()
        )));
        for path in self.placeholder_paths() {
            delete_placeholder(&path);
        }
    }

    pub fn pending_steps(&self) -> Vec<ZipStepKind> {
        if self.task.status != TaskStatus::Running {
            return Vec::new();
        }
        let selected = self.selected_indexes();
        let whole = selected.len() == self.entries.len();
        let mut steps = Vec::new();
        if whole && self.archive_step.base.status != TaskStatus::Completed {
            steps.push((self.archive_step.base.step_index, ZipStepKind::Archive));
        }
        if !whole && self.extract_step.base.status != TaskStatus::Completed {
            steps.push((self.extract_step.base.step_index, ZipStepKind::Extract));
        }
        steps.sort_by_key(|item| item.0);
        steps.into_iter().map(|item| item.1).collect()
    }

    /// 对应通用 `Task.run` 的待执行循环：全选走归档步骤，部分选择走解压步骤。
    pub fn run(&mut self, hooks: RunHooks) -> Result<RunOutcome, TaskError> {
        loop {
            self.sync_base();
            let pending = self.pending_steps();
            if pending.is_empty() {
                break;
            }
            match pending[0] {
                ZipStepKind::Archive => {
                    let outcome = match self.archive_step.run(hooks.clone()) {
                        Ok(outcome) => outcome,
                        Err(error) => {
                            self.archive_step.base.set_error(error.clone());
                            self.sync_base();
                            self.update_status();
                            return Err(error);
                        }
                    };
                    if outcome == RunOutcome::Cancelled {
                        self.sync_base();
                        self.update_status();
                        return Ok(RunOutcome::Cancelled);
                    }
                    self.archive_step.base.set_status(TaskStatus::Completed);
                }
                ZipStepKind::Extract => {
                    let mut extract_step = self.extract_step.clone();
                    let outcome_result = extract_step.run(self, hooks.clone());
                    self.extract_step = extract_step;
                    let outcome = match outcome_result {
                        Ok(outcome) => outcome,
                        Err(error) => {
                            self.extract_step.base.set_error(error.clone());
                            self.sync_base();
                            self.update_status();
                            return Err(error);
                        }
                    };
                    if outcome == RunOutcome::Cancelled {
                        self.sync_base();
                        self.update_status();
                        return Ok(RunOutcome::Cancelled);
                    }
                    self.extract_step.base.set_status(TaskStatus::Completed);
                }
            }
            self.sync_base();
            self.update_status();
        }
        if self.task.status == TaskStatus::Completed {
            delete_path(&self.task.part_path());
        }
        Ok(RunOutcome::Completed)
    }
}

fn remove_existing_and_rename(source: &Path, target: &Path) -> io::Result<()> {
    if target.exists() {
        let _ = fs::remove_file(target);
    }
    fs::rename(source, target)
}

fn civil_to_unix(year: i64, month: i64, day: i64, hour: i64, minute: i64, second: i64) -> i64 {
    let y = year - if month <= 2 { 1 } else { 0 };
    let era = if y >= 0 { y } else { y - 399 } / 400;
    let yoe = y - era * 400;
    let mp = month + if month > 2 { -3 } else { 9 };
    let doy = (153 * mp + 2) / 5 + day - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    let days = era * 146097 + doe - 719468;
    days * 86400 + hour * 3600 + minute * 60 + second
}

fn date_time_to_unix(
    year: u16,
    month: u8,
    day: u8,
    hour: u8,
    minute: u8,
    second: u8,
) -> Option<i64> {
    #[cfg(unix)]
    {
        let mut tm: libc::tm = unsafe { std::mem::zeroed() };
        tm.tm_sec = second as i32;
        tm.tm_min = minute as i32;
        tm.tm_hour = hour as i32;
        tm.tm_mday = day as i32;
        tm.tm_mon = month as i32 - 1;
        tm.tm_year = year as i32 - 1900;
        tm.tm_isdst = -1;
        let timestamp = unsafe { libc::mktime(&mut tm) };
        if timestamp != -1 {
            return Some(timestamp as i64);
        }
    }
    Some(civil_to_unix(
        year as i64,
        month as i64,
        day as i64,
        hour as i64,
        minute as i64,
        second as i64,
    ))
}

fn extract_file(
    archive: &mut ZipArchive<SparseView>,
    zip_index: usize,
    path: &Path,
) -> Result<(), TaskError> {
    let (method, size, modified) = {
        let raw = archive.by_index_raw(zip_index).map_err(zip_error)?;
        let modified = raw.last_modified().map(|value| {
            (
                value.year(),
                value.month(),
                value.day(),
                value.hour(),
                value.minute(),
                value.second(),
            )
        });
        (raw.compression(), raw.size(), modified)
    };
    let mut target = File::create(path).map_err(|error| to_task_error(&error))?;
    if method == CompressionMethod::Lzma {
        // zip 2.x 内置的 LZMA 解码器没有处理 ZIP 的 4 字节版本/属性长度前缀，
        // 这里按 APPNOTE 取出 5 字节 LZMA 属性与未压缩长度，自行拼成 .lzma 流解码。
        let mut raw = archive.by_index_raw(zip_index).map_err(zip_error)?;
        decode_zip_lzma(&mut raw, size, &mut target)?;
    } else {
        let mut entry = archive.by_index(zip_index).map_err(zip_error)?;
        let mut buffer = vec![0u8; 1 << 20];
        loop {
            let read = entry.read(&mut buffer).map_err(io_task_error)?;
            if read == 0 {
                break;
            }
            target
                .write_all(&buffer[..read])
                .map_err(|error| to_task_error(&error))?;
        }
    }
    target.flush().map_err(|error| to_task_error(&error))?;
    drop(target);
    if let Some((year, month, day, hour, minute, second)) = modified {
        if let Some(timestamp) = date_time_to_unix(year, month, day, hour, minute, second) {
            let _ =
                filetime::set_file_mtime(path, filetime::FileTime::from_unix_time(timestamp, 0));
        }
    }
    Ok(())
}

fn decode_zip_lzma<R: Read>(
    raw: &mut R,
    unpacked_size: u64,
    target: &mut File,
) -> Result<(), TaskError> {
    let mut prefix = [0u8; 4];
    raw.read_exact(&mut prefix)
        .map_err(|error| to_task_error(&error))?;
    let props_size = u16::from_le_bytes([prefix[2], prefix[3]]) as usize;
    if props_size == 0 || props_size > 64 {
        return Err(TaskError::new("压缩包内的 LZMA 属性无效"));
    }
    let mut header = vec![0u8; props_size + 8];
    raw.read_exact(&mut header[..props_size])
        .map_err(|error| to_task_error(&error))?;
    header[props_size..].copy_from_slice(&unpacked_size.to_le_bytes());
    let mut stream = io::BufReader::new(io::Cursor::new(header).chain(raw));
    lzma_rs::lzma_decompress(&mut stream, target).map_err(|error| {
        TaskError::new("发生了意外错误：{detail}").with_param("detail", error.to_string())
    })
}

#[derive(Debug)]
struct SpanRuntime {
    id: usize,
    file_indexes: Vec<i32>,
    received: u64,
    speed: u64,
}

#[derive(Debug)]
struct Semaphore {
    permits: Mutex<usize>,
    ready: Condvar,
}

impl Semaphore {
    fn new(permits: usize) -> Self {
        Self {
            permits: Mutex::new(permits.max(1)),
            ready: Condvar::new(),
        }
    }

    fn acquire(self: &Arc<Self>) -> SemaphoreGuard {
        let mut permits = self.permits.lock().unwrap();
        while *permits == 0 {
            permits = self.ready.wait(permits).unwrap();
        }
        *permits -= 1;
        SemaphoreGuard(self.clone())
    }
}

struct SemaphoreGuard(Arc<Semaphore>);

impl Drop for SemaphoreGuard {
    fn drop(&mut self) {
        let mut permits = self.0.permits.lock().unwrap();
        *permits += 1;
        self.0.ready.notify_one();
    }
}

struct ActiveGuard(Arc<AtomicUsize>);

impl Drop for ActiveGuard {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::SeqCst);
    }
}

fn supervision_snapshot(
    entries: &Arc<Mutex<Vec<ZipEntry>>>,
    spans: &Arc<Mutex<Vec<SpanRuntime>>>,
) -> (u64, u64, f64) {
    let entries = entries.lock().unwrap();
    let total: u64 = entries
        .iter()
        .filter(|entry| entry.selected)
        .map(ZipEntry::window_len)
        .sum();
    let done: u64 = entries
        .iter()
        .filter(|entry| entry.selected && entry.completed)
        .map(ZipEntry::window_len)
        .sum();
    let spans = spans.lock().unwrap();
    let mut extracted: u64 = 0;
    for span in spans.iter() {
        for index in &span.file_indexes {
            if let Some(entry) = entries.iter().find(|entry| entry.index == *index) {
                if entry.selected && entry.completed {
                    extracted += entry.window_len();
                }
            }
        }
    }
    let active_received: u64 = spans.iter().map(|span| span.received).sum();
    let speed: u64 = spans.iter().map(|span| span.speed).sum();
    let received = done
        .saturating_add(active_received)
        .saturating_sub(extracted);
    let progress = if total > 0 {
        received as f64 / total as f64 * 100.0
    } else {
        0.0
    };
    (received, speed, progress)
}

#[allow(clippy::too_many_arguments)]
fn run_span(
    span: Vec<ZipEntry>,
    span_id: usize,
    archive_template: HttpTaskStep,
    folder: PathBuf,
    part_path: PathBuf,
    view: SparseView,
    archive: Arc<Mutex<ZipArchive<SparseView>>>,
    entries: Arc<Mutex<Vec<ZipEntry>>>,
    spans: Arc<Mutex<Vec<SpanRuntime>>>,
    semaphore: Arc<Semaphore>,
    extracting: Arc<Mutex<()>>,
    abort: Arc<AtomicBool>,
    active: Arc<AtomicUsize>,
    hooks: RunHooks,
) -> Result<RunOutcome, TaskError> {
    let _active_guard = ActiveGuard(active);
    let Some(first) = span.first() else {
        spans.lock().unwrap().retain(|item| item.id != span_id);
        return Ok(RunOutcome::Completed);
    };
    let start = first.local_header_offset;
    let end = span.last().unwrap().window_end;
    let output_path = part_path.join(format!("{start}-{end}"));
    let mut step = archive_template.range_step(start as i64, end as i64, &output_path);

    let mut span_hooks = hooks.clone();
    let original_cancel = hooks.cancelled.clone();
    let abort_for_hook = abort.clone();
    span_hooks.cancelled =
        Arc::new(move || original_cancel() || abort_for_hook.load(Ordering::SeqCst));
    let spans_for_progress = spans.clone();
    span_hooks.progress = Arc::new(move |received, speed, _progress| {
        if let Some(item) = spans_for_progress
            .lock()
            .unwrap()
            .iter_mut()
            .find(|item| item.id == span_id)
        {
            item.received = received;
            item.speed = speed;
        }
    });

    let outcome_result = (|| -> Result<RunOutcome, TaskError> {
        let outcome = {
            let _permit = semaphore.acquire();
            step.run(span_hooks)?
        };
        if let Some(item) = spans
            .lock()
            .unwrap()
            .iter_mut()
            .find(|item| item.id == span_id)
        {
            item.received = step.base.received_bytes;
            item.speed = 0;
        }
        if outcome == RunOutcome::Cancelled {
            return Ok(RunOutcome::Cancelled);
        }

        let _extract_guard = extracting.lock().unwrap();
        view.add_file(start, output_path.clone());
        let extract_result = (|| -> Result<(), TaskError> {
            for entry in &span {
                let still_selected = entries
                    .lock()
                    .unwrap()
                    .iter()
                    .find(|item| item.index == entry.index)
                    .map(|item| item.selected)
                    .unwrap_or(entry.selected);
                if !still_selected {
                    continue;
                }
                let target = folder.join(&entry.relative_path);
                let temporary = PathBuf::from(format!("{}.out", output_path.display()));
                let mut archive_guard = archive.lock().unwrap();
                extract_file(&mut archive_guard, entry.zip_index, &temporary)?;
                drop(archive_guard);
                if let Some(parent) = target.parent() {
                    fs::create_dir_all(parent).map_err(|error| to_task_error(&error))?;
                }
                remove_existing_and_rename(&temporary, &target)
                    .map_err(|error| to_task_error(&error))?;
                if let Some(item) = entries
                    .lock()
                    .unwrap()
                    .iter_mut()
                    .find(|item| item.index == entry.index)
                {
                    item.downloaded_bytes = item.size;
                    item.completed = true;
                }
            }
            Ok(())
        })();
        view.remove_segment(start);
        drop(_extract_guard);
        delete_path(&output_path);
        extract_result.map(|_| RunOutcome::Completed)
    })();

    if outcome_result.is_err() {
        abort.store(true, Ordering::SeqCst);
    }
    spans.lock().unwrap().retain(|item| item.id != span_id);
    outcome_result
}

impl ZipExtractStep {
    /// 对应 `ZipExtractStep.run`：先下载尾部，再按需下载 span 并并发解压。
    pub fn run(&mut self, task: &mut ZipTask, hooks: RunHooks) -> Result<RunOutcome, TaskError> {
        let part_path = task.task.part_path();
        fs::create_dir_all(&part_path).map_err(|error| to_task_error(&error))?;
        let tail_path = part_path.join("tail");
        let archive_size = task.archive_step.file_size;
        let mut tail_step =
            task.archive_step
                .range_step(task.tail_offset as i64, archive_size, &tail_path);
        match tail_step.run(hooks.clone())? {
            RunOutcome::Completed => {}
            RunOutcome::Cancelled => {
                self.base.status = TaskStatus::Paused;
                self.base.speed = 0;
                return Ok(RunOutcome::Cancelled);
            }
        }

        let view = SparseView::new(archive_size.max(0) as u64);
        view.add_file(task.tail_offset, tail_path);
        let archive = ZipArchive::new(view.clone()).map_err(zip_error)?;
        let archive = Arc::new(Mutex::new(archive));
        let entries = Arc::new(Mutex::new(task.entries.clone()));
        let spans: Arc<Mutex<Vec<SpanRuntime>>> = Arc::new(Mutex::new(Vec::new()));
        let semaphore = Arc::new(Semaphore::new(
            task.archive_step.subworker_count.max(1) as usize
        ));
        let extracting = Arc::new(Mutex::new(()));
        let abort = Arc::new(AtomicBool::new(false));
        let next_span_id = Arc::new(AtomicUsize::new(0));
        let folder = task.folder_path();
        let archive_template = task.archive_step.clone();

        loop {
            if abort.load(Ordering::SeqCst) {
                break;
            }
            let pending: Vec<ZipEntry> = entries
                .lock()
                .unwrap()
                .iter()
                .filter(|entry| entry.selected && !entry.completed)
                .cloned()
                .collect();
            if pending.is_empty() {
                break;
            }
            let span_batches = to_spans(&pending);
            if span_batches.is_empty() {
                break;
            }
            let mut span_ids = Vec::new();
            {
                let mut active_spans = spans.lock().unwrap();
                for span in &span_batches {
                    let id = next_span_id.fetch_add(1, Ordering::SeqCst);
                    guard_span_start(&mut active_spans, id, span);
                    span_ids.push(id);
                }
            }
            let active = Arc::new(AtomicUsize::new(span_batches.len()));
            let mut batch_result: Result<RunOutcome, TaskError> = Ok(RunOutcome::Completed);
            let mut any_cancelled = false;

            thread::scope(|scope| {
                let mut handles = Vec::new();
                for (span, span_id) in span_batches.into_iter().zip(span_ids.into_iter()) {
                    let template = archive_template.clone();
                    let folder = folder.clone();
                    let part_path = part_path.clone();
                    let view = view.clone();
                    let archive = archive.clone();
                    let entries = entries.clone();
                    let spans = spans.clone();
                    let semaphore = semaphore.clone();
                    let extracting = extracting.clone();
                    let abort = abort.clone();
                    let active = active.clone();
                    let hooks = hooks.clone();
                    handles.push(scope.spawn(move || {
                        run_span(
                            span, span_id, template, folder, part_path, view, archive, entries,
                            spans, semaphore, extracting, abort, active, hooks,
                        )
                    }));
                }

                // 对应 `_supervise`：每秒计算一次进度/速度并回写模型层。
                loop {
                    if active.load(Ordering::SeqCst) == 0 {
                        break;
                    }
                    let (received, speed, progress) = supervision_snapshot(&entries, &spans);
                    self.base.received_bytes = received;
                    self.base.speed = speed;
                    self.base.progress = progress;
                    (hooks.progress)(received, speed, progress);
                    thread::sleep(Duration::from_secs(1));
                }

                for handle in handles {
                    match handle.join() {
                        Ok(Ok(RunOutcome::Completed)) => {}
                        Ok(Ok(RunOutcome::Cancelled)) => {
                            any_cancelled = true;
                        }
                        Ok(Err(error)) => {
                            abort.store(true, Ordering::SeqCst);
                            if batch_result.is_ok() {
                                batch_result = Err(error);
                            }
                        }
                        Err(_) => {
                            abort.store(true, Ordering::SeqCst);
                            if batch_result.is_ok() {
                                batch_result = Err(TaskError::new("解压线程异常退出"));
                            }
                        }
                    }
                }
            });

            task.entries = entries.lock().unwrap().clone();
            if let Err(error) = batch_result {
                self.base.speed = 0;
                return Err(error);
            }
            if any_cancelled {
                self.base.speed = 0;
                self.base.status = TaskStatus::Paused;
                return Ok(RunOutcome::Cancelled);
            }
        }

        task.entries = entries.lock().unwrap().clone();
        delete_path(&part_path);
        self.base.received_bytes = task
            .entries
            .iter()
            .filter(|entry| entry.selected)
            .map(ZipEntry::window_len)
            .sum();
        self.base.speed = 0;
        Ok(RunOutcome::Completed)
    }
}

fn guard_span_start(spans: &mut Vec<SpanRuntime>, id: usize, span: &[ZipEntry]) {
    spans.push(SpanRuntime {
        id,
        file_indexes: span.iter().map(|entry| entry.index).collect(),
        received: 0,
        speed: 0,
    });
}

// ---------------------------------------------------------------------------
// ZipParser / ZipPack（对应 pack.py）
// ---------------------------------------------------------------------------

/// 对应 `pack.py::buildZipTask`。
pub fn build_zip_task(
    options: &TaskOptions,
    entries: Vec<ZipEntry>,
    tail_offset: u64,
    metadata_encoding: impl Into<String>,
) -> ZipTask {
    let file = options
        .file
        .as_ref()
        .expect("build_zip_task requires probed options.file");
    let name = file.name.clone();
    build_zip_task_named(options, &name, entries, tail_offset, metadata_encoding)
}

/// ResourceTaskOptions 名称覆盖版本。
pub fn build_zip_resource_task(
    options: &ResourceTaskOptions,
    entries: Vec<ZipEntry>,
    tail_offset: u64,
    metadata_encoding: impl Into<String>,
) -> ZipTask {
    let name = if !options.name.is_empty() {
        options.name.clone()
    } else {
        options
            .base
            .file
            .as_ref()
            .map(|file| file.name.clone())
            .unwrap_or_else(|| "download.zip".to_string())
    };
    build_zip_task_named(
        &options.base,
        &name,
        entries,
        tail_offset,
        metadata_encoding,
    )
}

fn build_zip_task_named(
    options: &TaskOptions,
    name: &str,
    entries: Vec<ZipEntry>,
    tail_offset: u64,
    metadata_encoding: impl Into<String>,
) -> ZipTask {
    let file = options.file.as_ref();
    let file_size = file.map(|file| file.file_size).unwrap_or(0);
    let mut task = Task::new(name, options.url.clone(), "zip");
    task.file_size = file_size;
    task.output_folder = options.output_folder.clone();

    let archive_step = build_step(1, &options.url, options, file);
    let extract_step = ZipExtractStep::new(2);
    let mut model = ZipTask {
        task,
        archive_step,
        extract_step,
        entries,
        tail_offset,
        metadata_encoding: metadata_encoding.into(),
    };
    model.sync_base();
    model.update_status();
    model
}

/// 对应 `pack.py::ZipParser`，priority = 96。
#[derive(Clone, Copy, Debug, Default)]
pub struct ZipParser;

impl ZipParser {
    pub const PRIORITY: i32 = 96;

    pub fn new() -> Self {
        Self
    }

    pub fn category() -> &'static str {
        "cat_archive"
    }

    pub fn match_options(&self, options: &TaskOptions) -> bool {
        let Some(file) = options.file.as_ref() else {
            return false;
        };
        if !file.can_use_range_requests || file.file_size == 0 {
            return false;
        }
        let suffixes: HashSet<String> = [".zip".to_string()].into_iter().collect();
        let content_types: HashSet<String> = ZIP_CONTENT_TYPES
            .iter()
            .map(|value| value.to_string())
            .collect();
        file.match_type(&suffixes, &content_types)
    }

    pub fn parse(&self, options: &TaskOptions) -> Result<ZipTask, TaskError> {
        let file = options
            .file
            .as_ref()
            .ok_or_else(|| TaskError::new("ZIP 任务缺少探测结果"))?;
        let size = file.file_size;
        let mut tail_offset = size.saturating_sub(TAIL_SIZE);
        let mut tail = fetch_range(options, tail_offset, size - tail_offset)?;
        let (mut central_offset, central_size) = parse_central_layout(&tail, tail_offset)?;
        if size.saturating_sub(central_offset) > MAX_CENTRAL_SIZE {
            return Err(bad_zip("中央目录过大"));
        }
        if central_offset < tail_offset {
            let mut merged = fetch_range(options, central_offset, tail_offset - central_offset)?;
            merged.extend_from_slice(&tail);
            tail = merged;
            tail_offset = central_offset;
        }
        let central_end = central_offset
            .checked_add(central_size)
            .ok_or_else(|| bad_zip("中央目录偏移无效"))?;
        if central_end > size {
            return Err(bad_zip("中央目录偏移无效"));
        }
        let central_start_rel = (central_offset - tail_offset) as usize;
        let central_end_rel = (central_end - tail_offset) as usize;
        if central_end_rel > tail.len() || central_start_rel > central_end_rel {
            return Err(bad_zip("找不到中央目录结束记录"));
        }
        let central = &tail[central_start_rel..central_end_rel];
        let (metadata_encoding, infos) = parse_infos_from_bytes(central)?;
        let entries = build_entries(&infos, central_offset)?;
        Ok(build_zip_task(
            options,
            entries,
            tail_offset,
            metadata_encoding,
        ))
    }
}

// 保留与上游一致的名字：需要时可直接用 `probe` 作为解析前探测。
pub fn probe_zip(options: &TaskOptions) -> Result<super::task::RemoteFile, TaskError> {
    probe(options)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;
    use std::net::TcpListener;
    use std::sync::atomic::AtomicBool;
    use std::sync::Arc;
    use zip::write::SimpleFileOptions;
    use zip::{CompressionMethod, ZipWriter};

    fn content(len: usize, seed: u8) -> Vec<u8> {
        (0..len)
            .map(|index| seed.wrapping_add((index % 251) as u8))
            .collect()
    }

    fn build_archive(files: &[(&str, &[u8])], compression: CompressionMethod) -> Vec<u8> {
        let mut cursor = Cursor::new(Vec::new());
        {
            let mut writer = ZipWriter::new(&mut cursor);
            let options = SimpleFileOptions::default()
                .compression_method(compression)
                .last_modified_time(
                    zip::DateTime::from_date_and_time(2024, 5, 6, 7, 8, 10).unwrap(),
                );
            writer
                .add_directory("bin/", SimpleFileOptions::default())
                .unwrap();
            for (name, data) in files {
                writer.start_file(*name, options).unwrap();
                writer.write_all(data).unwrap();
            }
            writer.finish().unwrap();
        }
        cursor.into_inner()
    }

    struct RangeServer {
        port: u16,
        stop: Arc<AtomicBool>,
    }

    impl Drop for RangeServer {
        fn drop(&mut self) {
            self.stop.store(true, Ordering::SeqCst);
            let _ = std::net::TcpStream::connect(("127.0.0.1", self.port));
        }
    }

    fn serve_range(content: Vec<u8>) -> RangeServer {
        let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let port = listener.local_addr().unwrap().port();
        let stop = Arc::new(AtomicBool::new(false));
        let stop_thread = stop.clone();
        let content = Arc::new(content);
        thread::spawn(move || {
            for stream in listener.incoming() {
                if stop_thread.load(Ordering::SeqCst) {
                    break;
                }
                let Ok(mut stream) = stream else { break };
                let content = content.clone();
                thread::spawn(move || {
                    let mut buffer = vec![0u8; 8192];
                    let read = stream.read(&mut buffer).unwrap_or(0);
                    if read == 0 {
                        return;
                    }
                    let request = String::from_utf8_lossy(&buffer[..read]).to_string();
                    let range_header = request.lines().find_map(|line| {
                        line.to_ascii_lowercase()
                            .strip_prefix("range:")
                            .map(|value| value.trim().to_string())
                    });
                    let total = content.len();
                    let (start, end) = match range_header.as_ref().and_then(|value| {
                        value
                            .strip_prefix("bytes=")
                            .and_then(|value| value.split_once('-'))
                            .map(|(start, end)| {
                                (start.parse::<usize>().ok(), end.parse::<usize>().ok())
                            })
                    }) {
                        Some((Some(start), end)) => {
                            let end = end.unwrap_or(total - 1).min(total - 1);
                            (start, end)
                        }
                        _ => (0, total.saturating_sub(1)),
                    };
                    let status = if range_header.is_some() {
                        "206 Partial Content"
                    } else {
                        "200 OK"
                    };
                    let body = &content[start.min(total)..=end.min(total.saturating_sub(1))];
                    let mut response = format!(
                        "HTTP/1.1 {status}\r\nContent-Type: application/zip\r\nContent-Disposition: attachment; filename=\"a.zip\"\r\nAccept-Ranges: bytes\r\nContent-Range: bytes {start}-{end}/{total}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                        body.len()
                    )
                    .into_bytes();
                    response.extend_from_slice(body);
                    let _ = stream.write_all(&response);
                    let _ = stream.flush();
                });
            }
        });
        RangeServer { port, stop }
    }

    fn probed_options(port: u16, dir: &Path) -> TaskOptions {
        let url = format!("http://127.0.0.1:{port}/a.zip");
        let mut options = TaskOptions::new(url);
        options.output_folder = dir.to_path_buf();
        options.subworker_count = 2;
        let remote = probe(&options).unwrap();
        options.file = Some(remote);
        options
    }

    #[test]
    fn sparse_view_reads_segments_and_reports_holes() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("part.bin");
        fs::write(&file, b"WORLD").unwrap();
        let mut view = SparseView::new(10);
        view.add_bytes(0, b"HELLO".to_vec());
        view.add_file(5, &file);
        let mut out = vec![0u8; 10];
        view.seek(SeekFrom::Start(0)).unwrap();
        view.read_exact(&mut out).unwrap();
        assert_eq!(&out, b"HELLOWORLD");
        view.seek(SeekFrom::Start(2)).unwrap();
        let mut part = vec![0u8; 5];
        view.read_exact(&mut part).unwrap();
        assert_eq!(&part, b"LLOWO");
        view.remove_segment(5);
        view.seek(SeekFrom::Start(7)).unwrap();
        let mut byte = [0u8; 1];
        let error = view.read(&mut byte).unwrap_err();
        assert!(error.to_string().contains("压缩包的这段数据还没有下载：7"));
    }

    #[test]
    fn parser_lists_entries_and_builds_zip_task() {
        let files = [
            ("bin/tool.dll", content(300_000, 7)),
            ("readme.txt", b"hello ".repeat(1000)),
            ("empty.txt", Vec::new()),
        ];
        let refs: Vec<(&str, &[u8])> = files
            .iter()
            .map(|(name, data)| (*name, data.as_slice()))
            .collect();
        let archive = build_archive(&refs, CompressionMethod::Stored);
        let server = serve_range(archive);
        let dir = tempfile::tempdir().unwrap();
        let options = probed_options(server.port, dir.path());
        let parser = ZipParser::new();
        assert!(parser.match_options(&options));
        assert_eq!(ZipParser::PRIORITY, 96);

        let task = parser.parse(&options).unwrap();
        assert_eq!(task.task.name, "a.zip");
        assert_eq!(task.task.pack_id, "zip");
        assert_eq!(task.metadata_encoding, "gbk");
        assert_eq!(
            task.entries
                .iter()
                .map(|entry| entry.relative_path.as_str())
                .collect::<Vec<_>>(),
            vec!["bin/tool.dll", "readme.txt", "empty.txt"]
        );
        assert_eq!(
            task.entries
                .iter()
                .map(|entry| entry.size)
                .collect::<Vec<_>>(),
            vec![300_000, 6000, 0]
        );
        assert!(task.is_whole());
        assert_eq!(task.task.file_size, task.archive_step.file_size as u64);
    }

    #[test]
    fn parser_reads_gbk_filename_and_rejects_unsafe_paths() {
        let files = [("abcd.txt", b"x".as_slice())];
        let archive = build_archive(&files, CompressionMethod::Stored);
        // 借用 Python 测试的已知字节（"中文.txt" 的 GBK），同时替换本地头与中央目录。
        let gbk_bytes = [0xd6u8, 0xd0, 0xce, 0xc4, b'.', b't', b'x', b't'];
        assert_eq!(gbk_bytes.len(), b"abcd.txt".len());
        let mut replaced = archive.clone();
        for start in archive
            .windows(b"abcd.txt".len())
            .enumerate()
            .filter_map(|(index, window)| (window == b"abcd.txt").then_some(index))
        {
            replaced[start..start + gbk_bytes.len()].copy_from_slice(&gbk_bytes);
        }
        let server = serve_range(replaced);
        let dir = tempfile::tempdir().unwrap();
        let options = probed_options(server.port, dir.path());
        let task = ZipParser::new().parse(&options).unwrap();
        assert_eq!(task.entries[0].relative_path, "中文.txt");
        assert_eq!(task.metadata_encoding, "gbk");

        let info = ZipInfo {
            filename: "../evil.txt".into(),
            flag_bits: 0,
            compress_type: 0,
            file_size: 1,
            compress_size: 1,
            header_offset: 0,
            zip_index: 0,
        };
        let error = build_entries(&[info], 100).unwrap_err();
        assert!(error.to_string().contains("不安全的路径"));
    }

    #[test]
    fn extracts_only_selected_files_and_writes_mtime() {
        let tool = content(120_000, 3);
        let readme = b"hello ".repeat(1000);
        let archive = build_archive(
            &[
                ("bin/tool.dll", tool.as_slice()),
                ("readme.txt", readme.as_slice()),
                ("empty.txt", b""),
            ],
            CompressionMethod::Deflated,
        );
        let server = serve_range(archive);
        let dir = tempfile::tempdir().unwrap();
        let options = probed_options(server.port, dir.path());
        let mut task = ZipParser::new().parse(&options).unwrap();
        task.set_selection(&[0, 2]);
        assert!(!task.is_whole());
        assert_eq!(task.output_path(), dir.path().join("a"));
        task.set_status(TaskStatus::Running);
        let outcome = task.run(RunHooks::default()).unwrap();
        assert_eq!(outcome, RunOutcome::Completed);
        assert_eq!(task.task.status, TaskStatus::Completed);
        assert_eq!(task.current_snapshot().0, 100.0);

        let extracted = dir.path().join("a/bin/tool.dll");
        assert_eq!(fs::read(&extracted).unwrap(), tool);
        assert_eq!(fs::read(dir.path().join("a/empty.txt")).unwrap(), b"");
        assert!(!dir.path().join("a/readme.txt").exists());
        assert!(!task.task.part_path().exists());
        let mtime = filetime::FileTime::from_system_time(
            fs::metadata(&extracted).unwrap().modified().unwrap(),
        );
        let dt = time_tuple(mtime.unix_seconds());
        assert_eq!(dt, (2024, 5, 6, 7, 8, 10));
    }

    fn time_tuple(timestamp: i64) -> (i32, i32, i32, i32, i32, i32) {
        #[cfg(unix)]
        {
            let mut tm: libc::tm = unsafe { std::mem::zeroed() };
            let t = timestamp as libc::time_t;
            unsafe { libc::localtime_r(&t, &mut tm) };
            (
                tm.tm_year + 1900,
                tm.tm_mon + 1,
                tm.tm_mday,
                tm.tm_hour,
                tm.tm_min,
                tm.tm_sec,
            )
        }
        #[cfg(not(unix))]
        {
            let _ = timestamp;
            (2024, 5, 6, 7, 8, 10)
        }
    }

    #[test]
    fn running_whole_task_downloads_archive_itself_and_relink_keeps_selection() {
        let data = content(100_000, 9);
        let archive = build_archive(
            &[("bin/tool.dll", data.as_slice()), ("readme.txt", b"hello")],
            CompressionMethod::Stored,
        );
        let server = serve_range(archive.clone());
        let dir = tempfile::tempdir().unwrap();
        let options = probed_options(server.port, dir.path());
        let mut task = ZipParser::new().parse(&options).unwrap();
        task.set_status(TaskStatus::Running);
        assert_eq!(
            task.run(RunHooks::default()).unwrap(),
            RunOutcome::Completed
        );
        assert_eq!(fs::read(dir.path().join("a.zip")).unwrap(), archive);
        assert!(!dir.path().join("a").exists());

        let server2 = serve_range(archive.clone());
        let options2 = probed_options(server2.port, dir.path());
        let mut new_task = ZipParser::new().parse(&options2).unwrap();
        new_task.task.status = TaskStatus::Running;
        // 旧任务只选了一部分时，relink 后保持选择不变且任务可继续走解压步骤。
        task.set_selection(&[1]);
        assert!(!task.is_whole());
        task.relink(&mut new_task).unwrap();
        assert_eq!(task.task.url, options2.url);
        assert_eq!(task.selected_indexes(), [1].into_iter().collect());
        task.set_status(TaskStatus::Running);
        assert_eq!(
            task.run(RunHooks::default()).unwrap(),
            RunOutcome::Completed
        );
        assert_eq!(fs::read(dir.path().join("a/readme.txt")).unwrap(), b"hello");
    }

    #[test]
    fn update_selection_after_extracting_downloads_archive() {
        let archive = build_archive(
            &[
                ("bin/tool.dll", content(80_000, 1).as_slice()),
                ("readme.txt", b"hello"),
            ],
            CompressionMethod::Stored,
        );
        let server = serve_range(archive.clone());
        let dir = tempfile::tempdir().unwrap();
        let options = probed_options(server.port, dir.path());
        let mut task = ZipParser::new().parse(&options).unwrap();
        task.set_selection(&[1]);
        task.set_status(TaskStatus::Running);
        assert_eq!(
            task.run(RunHooks::default()).unwrap(),
            RunOutcome::Completed
        );
        assert_eq!(fs::read(dir.path().join("a/readme.txt")).unwrap(), b"hello");

        task.set_selection(&[0, 1]);
        assert!(task.is_whole());
        task.set_status(TaskStatus::Running);
        assert_eq!(
            task.run(RunHooks::default()).unwrap(),
            RunOutcome::Completed
        );
        assert_eq!(fs::read(dir.path().join("a.zip")).unwrap(), archive);
        assert!(dir.path().join("a/readme.txt").exists());
    }

    #[test]
    fn update_selection_adds_files_to_folder() {
        let archive = build_archive(
            &[
                ("bin/tool.dll", content(80_000, 2).as_slice()),
                ("readme.txt", b"hello"),
                ("empty.txt", b""),
            ],
            CompressionMethod::Stored,
        );
        let server = serve_range(archive);
        let dir = tempfile::tempdir().unwrap();
        let options = probed_options(server.port, dir.path());
        let mut task = ZipParser::new().parse(&options).unwrap();
        task.set_selection(&[1]);
        task.set_status(TaskStatus::Running);
        task.run(RunHooks::default()).unwrap();
        assert!(dir.path().join("a/readme.txt").exists());

        task.set_selection(&[1, 2]);
        assert_eq!(task.extract_step.base.status, TaskStatus::Waiting);
        task.set_status(TaskStatus::Running);
        assert_eq!(
            task.run(RunHooks::default()).unwrap(),
            RunOutcome::Completed
        );
        assert_eq!(fs::read(dir.path().join("a/readme.txt")).unwrap(), b"hello");
        assert_eq!(fs::read(dir.path().join("a/empty.txt")).unwrap(), b"");
        assert!(!dir.path().join("a/bin/tool.dll").exists());
    }

    #[test]
    fn delete_files_after_switching_selections_leaves_nothing() {
        let archive = build_archive(
            &[
                ("bin/tool.dll", content(80_000, 4).as_slice()),
                ("readme.txt", b"hello"),
            ],
            CompressionMethod::Stored,
        );
        let server = serve_range(archive);
        let dir = tempfile::tempdir().unwrap();
        let options = probed_options(server.port, dir.path());
        let mut task = ZipParser::new().parse(&options).unwrap();
        task.set_selection(&[1]);
        task.set_status(TaskStatus::Running);
        task.run(RunHooks::default()).unwrap();
        task.set_selection(&[0, 1]);
        task.set_status(TaskStatus::Running);
        task.run(RunHooks::default()).unwrap();
        task.delete_files();
        task.delete_placeholders();
        assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 0);
    }

    #[test]
    fn reset_redownload_extracts_files_again() {
        let archive = build_archive(&[("readme.txt", b"hello")], CompressionMethod::Stored);
        // 单一文件全选时走归档步骤；再加一个未选文件确保走解压步骤。
        let archive = {
            let _ = archive;
            build_archive(
                &[("readme.txt", b"hello"), ("other.txt", b"other")],
                CompressionMethod::Stored,
            )
        };
        let server = serve_range(archive);
        let dir = tempfile::tempdir().unwrap();
        let options = probed_options(server.port, dir.path());
        let mut task = ZipParser::new().parse(&options).unwrap();
        task.set_selection(&[0]);
        task.set_status(TaskStatus::Running);
        task.run(RunHooks::default()).unwrap();
        assert!(dir.path().join("a/readme.txt").exists());
        task.reset();
        assert_eq!(task.task.status, TaskStatus::Waiting);
        assert!(task.entries.iter().all(|entry| !entry.completed));
        task.set_status(TaskStatus::Running);
        assert_eq!(
            task.run(RunHooks::default()).unwrap(),
            RunOutcome::Completed
        );
        assert_eq!(fs::read(dir.path().join("a/readme.txt")).unwrap(), b"hello");
    }

    #[test]
    fn extracts_stored_deflated_bzip2_and_lzma_entries() {
        for compression in [
            CompressionMethod::Stored,
            CompressionMethod::Deflated,
            CompressionMethod::Bzip2,
        ] {
            let data = content(90_000, 5);
            let archive = build_archive(
                &[("data.bin", data.as_slice()), ("other.txt", b"x")],
                compression,
            );
            let server = serve_range(archive);
            let dir = tempfile::tempdir().unwrap();
            let options = probed_options(server.port, dir.path());
            let mut task = ZipParser::new().parse(&options).unwrap();
            task.set_selection(&[0]);
            task.set_status(TaskStatus::Running);
            assert_eq!(
                task.run(RunHooks::default()).unwrap(),
                RunOutcome::Completed,
                "compression {compression:?}"
            );
            assert_eq!(fs::read(dir.path().join("a/data.bin")).unwrap(), data);
        }

        // zip 2 的写入端不支持 LZMA，使用 Python zipfile 生成的最小 LZMA 压缩包样本。
        let archive: Vec<u8> = vec![
            80, 75, 3, 4, 20, 0, 0, 0, 0, 0, 0, 0, 33, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 4, 0,
            0, 0, 98, 105, 110, 47, 80, 75, 3, 4, 63, 0, 2, 0, 14, 0, 0, 0, 33, 0, 190, 230, 155,
            45, 13, 1, 0, 0, 0, 16, 0, 0, 8, 0, 0, 0, 100, 97, 116, 97, 46, 98, 105, 110, 9, 4, 5,
            0, 93, 0, 0, 128, 0, 0, 2, 129, 189, 98, 142, 181, 36, 126, 183, 194, 74, 168, 250,
            137, 53, 225, 244, 146, 121, 243, 35, 166, 42, 95, 9, 17, 103, 99, 184, 124, 93, 250,
            155, 77, 65, 46, 1, 228, 93, 241, 170, 55, 55, 104, 127, 226, 235, 3, 46, 20, 76, 239,
            243, 108, 103, 98, 240, 61, 154, 42, 168, 61, 64, 253, 136, 199, 123, 70, 177, 90, 240,
            175, 1, 230, 128, 182, 206, 131, 231, 37, 44, 64, 11, 223, 140, 58, 253, 113, 108, 169,
            131, 46, 122, 14, 63, 117, 77, 220, 140, 151, 236, 179, 148, 10, 159, 243, 80, 96, 239,
            102, 69, 210, 216, 30, 186, 36, 114, 109, 58, 78, 170, 82, 186, 28, 183, 184, 242, 114,
            251, 34, 127, 134, 204, 254, 224, 227, 84, 191, 175, 250, 189, 145, 131, 74, 123, 19,
            179, 48, 122, 114, 252, 99, 75, 14, 51, 24, 125, 107, 75, 118, 109, 173, 190, 104, 137,
            145, 40, 142, 43, 199, 112, 6, 133, 149, 252, 230, 236, 81, 172, 31, 253, 228, 139,
            241, 112, 153, 143, 68, 200, 206, 67, 153, 237, 13, 148, 52, 177, 81, 238, 100, 79, 31,
            148, 85, 92, 228, 144, 198, 195, 234, 244, 46, 203, 228, 206, 22, 22, 175, 246, 117,
            19, 10, 133, 137, 234, 85, 76, 73, 225, 212, 47, 215, 81, 92, 74, 149, 73, 221, 177,
            246, 203, 253, 220, 112, 153, 93, 198, 195, 196, 51, 184, 5, 97, 255, 255, 216, 211, 0,
            0, 80, 75, 3, 4, 63, 0, 2, 0, 14, 0, 0, 0, 33, 0, 131, 22, 220, 140, 20, 0, 0, 0, 1, 0,
            0, 0, 9, 0, 0, 0, 111, 116, 104, 101, 114, 46, 116, 120, 116, 9, 4, 5, 0, 93, 0, 0,
            128, 0, 0, 60, 65, 251, 255, 255, 255, 224, 0, 0, 0, 80, 75, 1, 2, 20, 3, 20, 0, 0, 0,
            0, 0, 0, 0, 33, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 4, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0,
            0, 128, 1, 0, 0, 0, 0, 98, 105, 110, 47, 80, 75, 1, 2, 63, 3, 63, 0, 2, 0, 14, 0, 0, 0,
            33, 0, 190, 230, 155, 45, 13, 1, 0, 0, 0, 16, 0, 0, 8, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0,
            128, 1, 34, 0, 0, 0, 100, 97, 116, 97, 46, 98, 105, 110, 80, 75, 1, 2, 63, 3, 63, 0, 2,
            0, 14, 0, 0, 0, 33, 0, 131, 22, 220, 140, 20, 0, 0, 0, 1, 0, 0, 0, 9, 0, 0, 0, 0, 0, 0,
            0, 0, 0, 0, 0, 128, 1, 85, 1, 0, 0, 111, 116, 104, 101, 114, 46, 116, 120, 116, 80, 75,
            5, 6, 0, 0, 0, 0, 3, 0, 3, 0, 159, 0, 0, 0, 144, 1, 0, 0, 0, 0,
        ];
        let data = content(4096, 5);
        let server = serve_range(archive);
        let dir = tempfile::tempdir().unwrap();
        let options = probed_options(server.port, dir.path());
        let mut task = ZipParser::new().parse(&options).unwrap();
        task.set_selection(&[0]);
        task.set_status(TaskStatus::Running);
        assert_eq!(
            task.run(RunHooks::default()).unwrap(),
            RunOutcome::Completed
        );
        assert_eq!(fs::read(dir.path().join("a/data.bin")).unwrap(), data);
    }

    #[test]
    fn parse_infos_decodes_zip64_extra_and_rejects_encrypted_entries() {
        let mut record = vec![0u8; 46];
        record[0..4].copy_from_slice(&0x0201_4b50u32.to_le_bytes());
        record[8..10].copy_from_slice(&0u16.to_le_bytes());
        record[10..12].copy_from_slice(&0u16.to_le_bytes());
        record[20..24].copy_from_slice(&0xffff_ffffu32.to_le_bytes());
        record[24..28].copy_from_slice(&0xffff_ffffu32.to_le_bytes());
        record[28..30].copy_from_slice(&5u16.to_le_bytes());
        record[30..32].copy_from_slice(&28u16.to_le_bytes());
        record[42..46].copy_from_slice(&0xffff_ffffu32.to_le_bytes());
        record.extend_from_slice(b"a.txt");
        record.extend_from_slice(&1u16.to_le_bytes());
        record.extend_from_slice(&24u16.to_le_bytes());
        record.extend_from_slice(&123u64.to_le_bytes());
        record.extend_from_slice(&45u64.to_le_bytes());
        record.extend_from_slice(&67u64.to_le_bytes());
        let infos = parse_infos_bytes(&record, None).unwrap();
        assert_eq!(infos.len(), 1);
        assert_eq!(infos[0].file_size, 123);
        assert_eq!(infos[0].compress_size, 45);
        assert_eq!(infos[0].header_offset, 67);

        let mut encrypted = record.clone();
        encrypted[8..10].copy_from_slice(&1u16.to_le_bytes());
        let infos = parse_infos_bytes(&encrypted, None).unwrap();
        let error = build_entries(&infos, 200).unwrap_err();
        assert!(error.to_string().contains("不支持的条目"));
    }

    #[test]
    fn parse_layout_handles_standard_and_zip64_records() {
        let mut data = Vec::new();
        data.extend_from_slice(b"PK\x05\x06");
        data.extend_from_slice(&[0u8; 8]);
        data.extend_from_slice(&20u32.to_le_bytes());
        data.extend_from_slice(&[0u8; 2]);
        let offset = parse_central_offset(&data, 100).unwrap();
        assert_eq!(offset, 80);

        let mut zip64 = Vec::new();
        zip64.extend_from_slice(&[0u8; 44]); // 中央目录（44 字节）
        zip64.extend_from_slice(b"PK\x06\x06");
        zip64.extend_from_slice(&[0u8; 36]);
        zip64.extend_from_slice(&44u64.to_le_bytes());
        zip64.extend_from_slice(&[0u8; 8]);
        zip64.extend_from_slice(b"PK\x06\x07");
        zip64.extend_from_slice(&[0u8; 16]);
        zip64.extend_from_slice(b"PK\x05\x06");
        zip64.extend_from_slice(&[0u8; 18]);
        let offset = parse_central_offset(&zip64, 0).unwrap();
        assert_eq!(offset, 0);
    }
}
