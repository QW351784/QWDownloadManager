//! 逐行移植自 Risuko `crates/risuko-engine/src/engine/http.rs` 的分片账本段
//! （v1.6，commit 5e2c66c）。
//!
//! 本批是 HTTP 执行层的“账本与布局”部分：`ChunkRange`/`PieceProgress`/`ChunkMeta`、
//! 断点记录（24 字节头的 `.chunk-meta` 等价 JSON）、校验器比较（强 ETag / Last-Modified）、
//! 多分片资格判定、分片尺寸选择、`.part` 命名与跨目录搬迁（含跨盘降级 + 目录 fsync）、
//! 文件名清洗、末尾超长截断、探测结果 `ProbeResult`。
//! 待搬：`PieceQueue` 调度、`piece_worker` 流式下载、镜像池与 Cloudflare 诊断、
//! 校验和验证（依赖 `hasher`）。

use std::fs;
use std::path::{Path, PathBuf};

use serde_json::{Map, Value};

use super::filename::{is_invisible_format_char, safe_filename, truncate_filename};

const PART_SUFFIX: &str = ".part";
const DEFAULT_MIN_SPLIT_SIZE: u64 = 1024 * 1024;
pub const PIECE_SIZE: u64 = 1024 * 1024;
const META_VERSION: u32 = 2;
const MAX_PIECE_SIZE: u64 = 16 * 1024 * 1024;
const MAX_MULTI_CHUNK_LENGTH: u64 = MAX_PIECE_SIZE << 20;
const MAX_FILENAME_BYTES: usize = 255 - PART_SUFFIX.len() - CHUNK_META_SUFFIX.len() - 8;
const CHUNK_META_SUFFIX: &str = ".chunk-meta";

/// 跨盘 rename 判定，等价上游 `engine/util.rs::is_cross_device_error`。
pub(crate) fn is_cross_device_error(e: &std::io::Error) -> bool {
    if e.kind() == std::io::ErrorKind::CrossesDevices {
        return true;
    }
    match e.raw_os_error() {
        #[cfg(unix)]
        Some(18) => true,
        #[cfg(windows)]
        Some(17) => true,
        _ => false,
    }
}

struct ChunkRange {
    start: u64,
    end: u64,
}

impl ChunkRange {
    fn new(start: u64, end: u64) -> Self {
        debug_assert!(end >= start);
        Self { start, end }
    }

    fn to_range_header_value(self) -> String {
        format!("bytes={}-{}", self.start, self.end)
    }
}

#[derive(serde::Serialize, serde::Deserialize)]
struct PieceProgress {
    i: u32,
    c: u32,
}

#[derive(serde::Serialize, serde::Deserialize)]
struct ChunkMeta {
    version: u32,
    content_length: u64,
    piece_size: u32,
    etag: Option<String>,
    #[serde(default)]
    last_modified: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    origin: Option<String>,
    pieces: Vec<PieceProgress>,
}

impl ChunkMeta {
    fn validated_elsewhere(&self, origin: &Option<String>) -> bool {
        has_resume_validator(&self.etag, &self.last_modified)
            && matches!((&self.origin, origin), (Some(saved), Some(current)) if saved != current)
    }
}

fn url_origin(uri: &str) -> Option<String> {
    let url = reqwest::Url::parse(uri).ok()?;
    let host = url.host_str()?.to_ascii_lowercase();
    Some(match url.port_or_known_default() {
        Some(port) => format!("{}://{host}:{port}", url.scheme()),
        None => format!("{}://{host}", url.scheme()),
    })
}

fn etags_strongly_equal(a: &str, b: &str) -> bool {
    fn is_strong(tag: &str) -> bool {
        let bytes = tag.as_bytes();
        bytes.len() >= 2
            && bytes.first() == Some(&b'"')
            && bytes.last() == Some(&b'"')
            && !tag.starts_with("W/")
    }

    is_strong(a) && is_strong(b) && a == b
}

fn is_strong_etag(tag: &str) -> bool {
    etags_strongly_equal(tag, tag)
}

fn has_resume_validator(etag: &Option<String>, last_modified: &Option<String>) -> bool {
    etag.as_deref().is_some_and(is_strong_etag) || last_modified.is_some()
}

fn multi_chunk_eligible(probe: &ProbeResult, resume_multi: bool, min_split_size: u64) -> bool {
    probe.range_supported
        && (1..=MAX_MULTI_CHUNK_LENGTH).contains(&probe.content_length)
        && (resume_multi || probe.content_length / min_split_size >= 2)
}

fn choose_piece_size(content_length: u64, workers: usize) -> u64 {
    let target = content_length / (workers.max(1) as u64).saturating_mul(4);
    (target / PIECE_SIZE * PIECE_SIZE).clamp(PIECE_SIZE, MAX_PIECE_SIZE)
}

fn chunk_meta_path(part_path: &Path) -> PathBuf {
    let mut p = part_path.as_os_str().to_owned();
    p.push(CHUNK_META_SUFFIX);
    PathBuf::from(p)
}

fn part_file_path(dir: &Path, out: &str) -> PathBuf {
    let out = sanitize_filename(out);
    let name = if out.ends_with(PART_SUFFIX) {
        out
    } else {
        format!("{out}{PART_SUFFIX}")
    };
    dir.join(name)
}

pub fn relocate_partial(
    old_dir: &str,
    old_out: &str,
    new_dir: &str,
    new_out: &str,
) -> Result<bool, String> {
    if old_out.trim().is_empty() || new_out.trim().is_empty() {
        return Err("Cannot relocate partial: output name is empty".to_string());
    }
    if old_dir == new_dir && old_out == new_out {
        return Ok(false);
    }
    let old_part = part_file_path(Path::new(old_dir), old_out);
    let new_part = part_file_path(Path::new(new_dir), new_out);
    if !old_part.exists() {
        return Ok(false);
    }
    if old_part == new_part {
        return Ok(true);
    }
    let old_meta = chunk_meta_path(&old_part);
    let new_meta = chunk_meta_path(&new_part);
    if new_part.exists() || new_meta.exists() {
        let dest = if new_part.exists() {
            new_part.display().to_string()
        } else {
            new_meta.display().to_string()
        };
        return Err(format!(
            "Cannot relocate partial: destination already exists ({dest})"
        ));
    }
    if let Some(parent) = new_part.parent() {
        fs::create_dir_all(parent)
            .map_err(|e| format!("Failed to create destination dir {}: {e}", parent.display()))?;
    }
    relocate_file_pair(&old_part, &new_part, &old_meta, &new_meta)?;
    super::resume_meta::relocate(&old_part, &new_part);
    Ok(true)
}

fn sync_path(path: &Path) -> Result<(), String> {
    let file = fs::File::open(path)
        .map_err(|e| format!("Failed to open {} for sync: {e}", path.display()))?;
    file.sync_data()
        .map_err(|e| format!("Failed to sync {}: {e}", path.display()))
}

fn sync_directory(path: &Path) -> Result<(), String> {
    #[cfg(unix)]
    {
        let directory = fs::File::open(path)
            .map_err(|e| format!("Failed to open {} for sync: {e}", path.display()))?;
        directory
            .sync_all()
            .map_err(|e| format!("Failed to sync directory {}: {e}", path.display()))
    }
    #[cfg(not(unix))]
    {
        let _ = path;
        Ok(())
    }
}

fn copy_file_durable(src: &Path, dst: &Path, what: &str) -> Result<(), String> {
    fs::copy(src, dst).map_err(|e| {
        format!(
            "Failed to copy {what} {} -> {}: {e}",
            src.display(),
            dst.display()
        )
    })?;
    sync_path(dst)
}

pub(super) fn relocate_file_pair(
    old_part: &Path,
    new_part: &Path,
    old_meta: &Path,
    new_meta: &Path,
) -> Result<(), String> {
    let meta_exists = old_meta.exists();
    match fs::rename(old_part, new_part) {
        Ok(()) => {
            if meta_exists {
                if let Err(e) = fs::rename(old_meta, new_meta) {
                    let _ = fs::rename(new_part, old_part);
                    return Err(format!(
                        "Failed to move chunk meta {}: {e}",
                        old_meta.display()
                    ));
                }
            }
            Ok(())
        }
        Err(e) if is_cross_device_error(&e) => {
            copy_file_durable(old_part, new_part, "partial").inspect_err(|_| {
                let _ = fs::remove_file(new_part);
            })?;
            if meta_exists {
                if let Err(meta_err) = copy_file_durable(old_meta, new_meta, "chunk meta") {
                    let _ = fs::remove_file(new_meta);
                    let _ = fs::remove_file(new_part);
                    return Err(meta_err);
                }
            }
            if let Some(parent) = new_part.parent() {
                if let Err(e) = sync_directory(parent) {
                    let _ = fs::remove_file(new_part);
                    if meta_exists {
                        let _ = fs::remove_file(new_meta);
                    }
                    return Err(e);
                }
            }
            if let Err(e) = fs::remove_file(old_part) {
                eprintln!(
                    "Failed to remove source partial {}: {e}",
                    old_part.display()
                );
            }
            if meta_exists {
                if let Err(e) = fs::remove_file(old_meta) {
                    eprintln!(
                        "Failed to remove source chunk meta {}: {e}",
                        old_meta.display()
                    );
                }
            }
            Ok(())
        }
        Err(e) => Err(format!(
            "Failed to move partial {}: {e}",
            old_part.display()
        )),
    }
}

pub fn sanitize_filename(name: &str) -> String {
    let base = Path::new(name)
        .file_name()
        .map(|n| n.to_string_lossy().to_string())
        .unwrap_or_else(|| "download".to_string());
    let base = if base.is_empty() || base == "." || base == ".." {
        "download".to_string()
    } else if cfg!(windows) {
        super::filename::safe_filename(&base, "download")
    } else {
        base.chars()
            .map(|c| {
                if super::filename::is_invisible_format_char(c) || c.is_control() {
                    '_'
                } else {
                    c
                }
            })
            .collect()
    };
    super::filename::truncate_filename(&base, MAX_FILENAME_BYTES)
}

fn write_piece_meta(part_path: &Path, meta: &ChunkMeta) {
    let path = chunk_meta_path(part_path);
    if !has_resume_validator(&meta.etag, &meta.last_modified) && path.exists() {
        return;
    }
    if let Ok(json) = serde_json::to_string(meta) {
        let _ = super::resume_meta::write_file_atomically(&path, json.as_bytes());
    }
}

fn load_piece_meta(
    part_path: &Path,
    content_length: u64,
    etag: &Option<String>,
    last_modified: &Option<String>,
    origin: &Option<String>,
) -> Option<ChunkMeta> {
    let path = chunk_meta_path(part_path);
    let data = fs::read_to_string(&path).ok()?;
    let mut meta: ChunkMeta = serde_json::from_str(&data).ok()?;
    if meta.version != META_VERSION
        || meta.content_length != content_length
        || !(PIECE_SIZE..=MAX_PIECE_SIZE).contains(&u64::from(meta.piece_size))
    {
        let _ = fs::remove_file(&path);
        return None;
    }

    let file_len = match fs::metadata(part_path) {
        Ok(m) if m.len() <= content_length => m.len(),
        _ => {
            let _ = fs::remove_file(&path);
            return None;
        }
    };

    let saved_strong = meta.etag.as_deref().is_some_and(is_strong_etag);
    let current_strong = etag.as_deref().is_some_and(is_strong_etag);
    let validators_match = match (saved_strong, current_strong) {
        (true, true) => matches!(
            (&meta.etag, etag),
            (Some(saved), Some(current)) if etags_strongly_equal(saved, current)
        ),
        (false, false) => {
            matches!((&meta.last_modified, last_modified), (Some(a), Some(b)) if a == b)
        }
        _ => false,
    };
    if !validators_match && !meta.validated_elsewhere(origin) {
        let _ = fs::remove_file(&path);
        return None;
    }

    let piece_size = u64::from(meta.piece_size);
    for pp in &mut meta.pieces {
        let offset = u64::from(pp.i) * piece_size;
        let on_disk = file_len.saturating_sub(offset).min(u64::from(u32::MAX)) as u32;
        pp.c = pp.c.min(on_disk);
    }
    meta.pieces.retain(|pp| pp.c > 0);

    Some(meta)
}

fn delete_chunk_meta(part_path: &Path) {
    let path = chunk_meta_path(part_path);
    let _ = fs::remove_file(&path);
    let mut tmp = path.into_os_string();
    tmp.push(".tmp");
    let _ = fs::remove_file(tmp);
}

fn truncate_oversized_part(file: &fs::File, content_length: u64) -> std::io::Result<()> {
    if file.metadata()?.len() > content_length {
        file.set_len(content_length)?;
    }
    Ok(())
}

struct ProbeResult {
    content_length: u64,
    etag: Option<String>,
    last_modified: Option<String>,
    suggested_filename: Option<String>,
    content_type: Option<String>,
    range_supported: bool,
    final_url: Option<String>,
}

#[cfg(test)]
mod tests {
    use super::*;

    struct TempDir(PathBuf);

    impl TempDir {
        fn new() -> Self {
            let unique = format!(
                "qw-risuko-http-{}-{:?}",
                std::process::id(),
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .unwrap()
                    .as_nanos()
            );
            let path = std::env::temp_dir().join(unique);
            fs::create_dir_all(&path).unwrap();
            Self(path)
        }

        fn path(&self) -> &Path {
            &self.0
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn probe(content_length: u64, range_supported: bool) -> ProbeResult {
        ProbeResult {
            content_length,
            etag: Some("\"abc\"".to_string()),
            last_modified: None,
            suggested_filename: None,
            content_type: None,
            range_supported,
            final_url: None,
        }
    }

    #[test]
    fn piece_size_stays_on_piece_grid_and_clamps() {
        assert_eq!(choose_piece_size(PIECE_SIZE, 4), PIECE_SIZE);
        // 上游公式是 content_length / (workers * 4)，64MiB / 32 = 2MiB
        assert_eq!(choose_piece_size(64 * 1024 * 1024, 8), 2 * PIECE_SIZE);
        assert_eq!(choose_piece_size(u64::MAX / 2, 64), MAX_PIECE_SIZE);
        assert_eq!(choose_piece_size(3 * PIECE_SIZE, 1), PIECE_SIZE);
    }

    #[test]
    fn multi_chunk_needs_range_and_enough_pieces() {
        let big = 8 * DEFAULT_MIN_SPLIT_SIZE;
        assert!(multi_chunk_eligible(
            &probe(big, true),
            false,
            DEFAULT_MIN_SPLIT_SIZE
        ));
        assert!(!multi_chunk_eligible(
            &probe(big, false),
            false,
            DEFAULT_MIN_SPLIT_SIZE
        ));
        assert!(!multi_chunk_eligible(
            &probe(DEFAULT_MIN_SPLIT_SIZE / 2, true),
            false,
            DEFAULT_MIN_SPLIT_SIZE
        ));
        assert!(multi_chunk_eligible(
            &probe(DEFAULT_MIN_SPLIT_SIZE / 2, true),
            true,
            DEFAULT_MIN_SPLIT_SIZE
        ));
    }

    #[test]
    fn etag_comparison_requires_strong_tags() {
        assert!(etags_strongly_equal("\"a\"", "\"a\""));
        assert!(!etags_strongly_equal("W/\"a\"", "W/\"a\""));
        assert!(!etags_strongly_equal("\"a\"", "W/\"a\""));
        assert!(is_strong_etag("\"a\""));
        assert!(!has_resume_validator(&None, &None));
        assert!(has_resume_validator(&None, &Some("date".into())));
    }

    #[test]
    fn part_names_get_suffix_and_sanitizing() {
        let dir = Path::new("/tmp/x");
        assert_eq!(
            part_file_path(dir, "a.bin").file_name().unwrap(),
            "a.bin.part"
        );
        let with_control = part_file_path(dir, "dir/a\u{7}b.bin");
        assert_eq!(with_control.file_name().unwrap(), "a_b.bin.part");
        let plain = part_file_path(dir, "dir/a:b.bin");
        assert!(plain.to_string_lossy().ends_with(".part"));
    }

    #[test]
    fn chunk_meta_round_trips_and_is_dropped_on_size_mismatch() {
        let tmp = TempDir::new();
        let part = tmp.path().join("f.bin.part");
        fs::write(&part, vec![0u8; 32]).unwrap();
        let meta = ChunkMeta {
            version: META_VERSION,
            content_length: 32,
            piece_size: PIECE_SIZE as u32,
            etag: Some("\"abc\"".to_string()),
            last_modified: None,
            origin: None,
            pieces: vec![PieceProgress { i: 0, c: 32 }],
        };
        write_piece_meta(&part, &meta);
        let loaded = load_piece_meta(&part, 32, &Some("\"abc\"".to_string()), &None, &None)
            .expect("meta should load");
        assert_eq!(loaded.pieces.len(), 1);
        assert_eq!(loaded.pieces[0].c, 32);

        assert!(load_piece_meta(&part, 64, &Some("\"abc\"".to_string()), &None, &None).is_none());
        assert!(!chunk_meta_path(&part).exists());
    }

    #[test]
    fn chunk_meta_pieces_are_clamped_to_disk_length() {
        let tmp = TempDir::new();
        let part = tmp.path().join("g.bin.part");
        fs::write(&part, vec![0u8; 8]).unwrap();
        let meta = ChunkMeta {
            version: META_VERSION,
            content_length: 16,
            piece_size: PIECE_SIZE as u32,
            etag: Some("\"abc\"".to_string()),
            last_modified: None,
            origin: None,
            pieces: vec![PieceProgress { i: 0, c: 12 }, PieceProgress { i: 1, c: 4 }],
        };
        write_piece_meta(&part, &meta);
        let loaded =
            load_piece_meta(&part, 16, &Some("\"abc\"".to_string()), &None, &None).unwrap();
        assert_eq!(loaded.pieces.len(), 1);
        assert_eq!(loaded.pieces[0].c, 8);
    }

    #[test]
    fn relocate_moves_part_and_meta() {
        let tmp = TempDir::new();
        let old_dir = tmp.path().join("old");
        let new_dir = tmp.path().join("new");
        fs::create_dir_all(&old_dir).unwrap();
        fs::create_dir_all(&new_dir).unwrap();
        let part = part_file_path(&old_dir, "movie.bin");
        fs::write(&part, b"hello").unwrap();
        let meta = ChunkMeta {
            version: META_VERSION,
            content_length: 5,
            piece_size: PIECE_SIZE as u32,
            etag: Some("\"abc\"".to_string()),
            last_modified: None,
            origin: None,
            pieces: vec![PieceProgress { i: 0, c: 5 }],
        };
        write_piece_meta(&part, &meta);

        assert!(relocate_partial(
            old_dir.to_str().unwrap(),
            "movie.bin",
            new_dir.to_str().unwrap(),
            "renamed.bin"
        )
        .unwrap());

        assert!(!part.exists());
        let moved = part_file_path(&new_dir, "renamed.bin");
        assert_eq!(fs::read(&moved).unwrap(), b"hello");
        assert!(chunk_meta_path(&moved).exists());
    }

    #[test]
    fn truncate_oversized_part_shrinks_file() {
        let tmp = TempDir::new();
        let path = tmp.path().join("big.part");
        fs::write(&path, vec![0u8; 16]).unwrap();
        let file = fs::OpenOptions::new().write(true).open(&path).unwrap();
        truncate_oversized_part(&file, 8).unwrap();
        assert_eq!(fs::metadata(&path).unwrap().len(), 8);
        truncate_oversized_part(&file, 16).unwrap();
        assert_eq!(fs::metadata(&path).unwrap().len(), 8);
    }
}
