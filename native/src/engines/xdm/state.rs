//! 上游 `downloaders/web/StateSaver.kt` 的 HTTP 部分逐行移植。
//!
//! 格式与上游一致：`DataOutputStream` 顺序（大端、字符串带长度）写入，
//! 只记录已确认落盘的进度（`Chunk.synced`）；`<id>.state` 用“写临时文件再改名”
//! 的方式原子替换（上游 `AtomicIO.writeTransacted`）。

use std::collections::HashMap;
use std::fs::{File, OpenOptions};
use std::io::{self, BufReader, BufWriter, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex, OnceLock};

use super::models::{Chunk, ChunkStatus, HeaderMap, HttpTaskContext};
use super::progress::chunk_status;

const NULL_STRING: i64 = -1;

/// 上游 `SensitiveHeaders`：`authorization` 不落盘，只在内存里按下载 id 保留。
fn sensitive_store() -> &'static Mutex<HashMap<i64, HeaderMap>> {
    static STORE: OnceLock<Mutex<HashMap<i64, HeaderMap>>> = OnceLock::new();
    STORE.get_or_init(|| Mutex::new(HashMap::new()))
}

fn is_sensitive(name: &str) -> bool {
    name.to_ascii_lowercase() == "authorization"
}

/// 上游 `SensitiveHeaders.strip(id, headers)`。
pub fn strip_sensitive(id: i64, headers: Option<HeaderMap>) -> Option<HeaderMap> {
    let Some(headers) = headers else {
        return None;
    };
    let mut secret = HeaderMap::new();
    let mut rest = HeaderMap::new();
    for (name, value) in headers {
        if is_sensitive(&name) {
            secret.insert(name, value);
        } else {
            rest.insert(name, value);
        }
    }
    let mut store = sensitive_store().lock().unwrap_or_else(|e| e.into_inner());
    if secret.is_empty() {
        store.remove(&id);
        return Some(rest);
    }
    store.insert(id, secret);
    Some(rest)
}

/// 上游 `SensitiveHeaders.restore(id, headers)`。
pub fn restore_sensitive(id: i64, headers: Option<HeaderMap>) -> Option<HeaderMap> {
    let Some(headers) = headers else {
        let store = sensitive_store().lock().unwrap_or_else(|e| e.into_inner());
        return store.get(&id).cloned();
    };
    let mut legacy = HeaderMap::new();
    let mut rest = HeaderMap::new();
    for (name, value) in headers {
        if is_sensitive(&name) {
            legacy.insert(name, value);
        } else {
            rest.insert(name, value);
        }
    }
    let store = sensitive_store().lock().unwrap_or_else(|e| e.into_inner());
    if !legacy.is_empty() {
        drop(store);
        let mut store = sensitive_store().lock().unwrap_or_else(|e| e.into_inner());
        store.insert(id, legacy.clone());
        let mut merged = rest;
        for (name, value) in legacy {
            merged.insert(name, value);
        }
        return Some(merged);
    }
    let mut merged = rest;
    if let Some(secret) = store.get(&id) {
        for (name, value) in secret {
            merged.insert(name.clone(), value.clone());
        }
    }
    Some(merged)
}

fn write_long_string<W: Write>(w: &mut W, value: &str) -> io::Result<()> {
    w.write_all(&(value.len() as i64).to_be_bytes())?;
    w.write_all(value.as_bytes())
}

fn write_nullable_string<W: Write>(w: &mut W, value: Option<&str>) -> io::Result<()> {
    match value {
        Some(value) => write_long_string(w, value),
        None => w.write_all(&NULL_STRING.to_be_bytes()),
    }
}

fn write_nullable_headers<W: Write>(w: &mut W, headers: Option<&HeaderMap>) -> io::Result<()> {
    match headers {
        None => w.write_all(&NULL_STRING.to_be_bytes()),
        Some(headers) => {
            w.write_all(&(headers.len() as i64).to_be_bytes())?;
            for (name, value) in headers {
                write_long_string(w, name)?;
                write_long_string(w, value)?;
            }
            Ok(())
        }
    }
}

fn read_long_string<R: Read>(r: &mut R) -> io::Result<String> {
    let mut len = [0u8; 8];
    r.read_exact(&mut len)?;
    let len = i64::from_be_bytes(len);
    if len < 0 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "negative string",
        ));
    }
    let mut bytes = vec![0u8; len as usize];
    r.read_exact(&mut bytes)?;
    Ok(String::from_utf8_lossy(&bytes).into_owned())
}

fn read_nullable_string<R: Read>(r: &mut R) -> io::Result<Option<String>> {
    let mut len = [0u8; 8];
    r.read_exact(&mut len)?;
    let len = i64::from_be_bytes(len);
    if len < 0 {
        return Ok(None);
    }
    let mut bytes = vec![0u8; len as usize];
    r.read_exact(&mut bytes)?;
    Ok(Some(String::from_utf8_lossy(&bytes).into_owned()))
}

fn read_nullable_headers<R: Read>(r: &mut R) -> io::Result<Option<HeaderMap>> {
    let mut len = [0u8; 8];
    r.read_exact(&mut len)?;
    let len = i64::from_be_bytes(len);
    if len < 0 {
        return Ok(None);
    }
    let mut headers = HeaderMap::new();
    for _ in 0..len {
        let name = read_long_string(r)?;
        let value = read_long_string(r)?;
        headers.insert(name, value);
    }
    Ok(Some(headers))
}

fn read_i64<R: Read>(r: &mut R) -> io::Result<i64> {
    let mut bytes = [0u8; 8];
    r.read_exact(&mut bytes)?;
    Ok(i64::from_be_bytes(bytes))
}

fn read_i32<R: Read>(r: &mut R) -> io::Result<i32> {
    let mut bytes = [0u8; 4];
    r.read_exact(&mut bytes)?;
    Ok(i32::from_be_bytes(bytes))
}

/// 上游 `writeChunk`：只写 `synced`，未全部落盘的 Finished 记成 Downloading。
fn write_chunk<W: Write>(w: &mut W, chunk: &Chunk) -> io::Result<()> {
    let synced = chunk.synced.load(Ordering::SeqCst);
    let status = match chunk_status(chunk) {
        ChunkStatus::Finished if synced < chunk.length() => ChunkStatus::Downloading,
        status => status,
    };
    w.write_all(&chunk.id.to_be_bytes())?;
    w.write_all(&chunk.offset.to_be_bytes())?;
    w.write_all(&chunk.length().to_be_bytes())?;
    w.write_all(&synced.to_be_bytes())?;
    write_long_string(w, &format!("{status:?}"))
}

fn write_context<W: Write>(
    w: &mut W,
    context: &HttpTaskContext,
    chunks: &HashMap<i64, Arc<Chunk>>,
) -> io::Result<()> {
    w.write_all(&context.id.to_be_bytes())?;
    w.write_all(&(chunks.len() as i32).to_be_bytes())?;
    for (id, chunk) in chunks.iter() {
        w.write_all(&id.to_be_bytes())?;
        write_chunk(w, chunk)?;
    }
    w.write_all(&[context.init.load(Ordering::SeqCst) as u8])?;
    match context.total_size() {
        Some(size) => {
            w.write_all(&[1u8])?;
            w.write_all(&size.to_be_bytes())?;
        }
        None => w.write_all(&[0u8])?,
    }
    let synced_total: i64 = chunks
        .values()
        .map(|c| c.synced.load(Ordering::SeqCst))
        .sum();
    w.write_all(&synced_total.to_be_bytes())?;
    write_long_string(w, &context.url())?;
    let content_type = context
        .content_type
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .clone();
    write_nullable_string(w, content_type.as_deref())?;
    let headers = strip_sensitive(context.id, context.headers.clone());
    write_nullable_headers(w, headers.as_ref())?;
    write_nullable_string(w, context.cookie.as_deref())?;
    w.write_all(&[context.completed.load(Ordering::SeqCst) as u8])?;
    w.write_all(&[context.temp_file_created.load(Ordering::SeqCst) as u8])?;
    w.write_all(&[context.disk_error.load(Ordering::SeqCst) as u8])?;
    let validator = context.validator();
    write_nullable_string(w, validator.as_deref())?;
    w.write_all(&[context.no_range_support.load(Ordering::SeqCst) as u8])?;
    Ok(())
}

fn parse_status(value: &str) -> ChunkStatus {
    match value {
        "Finished" => ChunkStatus::Finished,
        "Downloading" => ChunkStatus::Downloading,
        "Failed" => ChunkStatus::Failed,
        "Cancelled" => ChunkStatus::Cancelled,
        "Skipped" => ChunkStatus::Skipped,
        _ => ChunkStatus::Ready,
    }
}

fn read_chunk<R: Read>(r: &mut R) -> io::Result<Chunk> {
    let id = read_i64(r)?;
    let offset = read_i64(r)?;
    let length = read_i64(r)?;
    let downloaded = read_i64(r)?;
    let status = parse_status(&read_long_string(r)?);
    let chunk = Chunk::with_downloaded(id, offset, length, downloaded);
    chunk.set_status(status);
    Ok(chunk)
}

fn read_context<R: Read>(
    r: &mut R,
    temp_folder: &str,
    temp_file_name: &str,
) -> io::Result<HttpTaskContext> {
    let id = read_i64(r)?;
    let count = read_i32(r)?;
    let mut chunk_map: HashMap<i64, Arc<Chunk>> = HashMap::new();
    for _ in 0..count {
        let key = read_i64(r)?;
        chunk_map.insert(key, Arc::new(read_chunk(r)?));
    }
    let init = {
        let mut b = [0u8; 1];
        r.read_exact(&mut b)?;
        b[0] != 0
    };
    let has_size = {
        let mut b = [0u8; 1];
        r.read_exact(&mut b)?;
        b[0] != 0
    };
    let total_size = if has_size { Some(read_i64(r)?) } else { None };
    let downloaded = read_i64(r)?;
    let url = read_long_string(r)?;
    let content_type = read_nullable_string(r)?;
    let headers = restore_sensitive(id, read_nullable_headers(r)?);
    let cookie = read_nullable_string(r)?;
    let completed = {
        let mut b = [0u8; 1];
        r.read_exact(&mut b)?;
        b[0] != 0
    };
    let temp_file_created = {
        let mut b = [0u8; 1];
        r.read_exact(&mut b)?;
        b[0] != 0
    };
    let disk_error = {
        let mut b = [0u8; 1];
        r.read_exact(&mut b)?;
        b[0] != 0
    };
    let validator = read_nullable_string(r)?;
    let no_range_support = {
        let mut b = [0u8; 1];
        let _ = r.read_exact(&mut b);
        b[0] != 0
    };

    let context = HttpTaskContext::new(
        id,
        url,
        headers.or_else(|| Some(HeaderMap::new())),
        cookie,
        temp_folder,
        temp_file_name,
    );
    *context.chunks.lock() = chunk_map;
    context.init.store(init, Ordering::SeqCst);
    context.set_total_size(total_size);
    context.downloaded.store(downloaded, Ordering::SeqCst);
    *context
        .content_type
        .lock()
        .unwrap_or_else(|e| e.into_inner()) = content_type;
    context.completed.store(completed, Ordering::SeqCst);
    context
        .temp_file_created
        .store(temp_file_created, Ordering::SeqCst);
    context.disk_error.store(disk_error, Ordering::SeqCst);
    *context.validator.lock().unwrap_or_else(|e| e.into_inner()) = validator;
    context
        .no_range_support
        .store(no_range_support, Ordering::SeqCst);
    Ok(context)
}

fn state_path(id: i64, config_dir: &str) -> PathBuf {
    Path::new(config_dir).join(format!("{id}.state"))
}

/// 上游 `saveState(context, configDir)`：写临时文件再改名。
pub fn save_state(context: &HttpTaskContext, config_dir: &str) -> io::Result<()> {
    let chunks = context.chunks.lock();
    save_state_with(context, &chunks, config_dir)
}

/// 上游 `saveState`，由已持有分片表的调用方使用（避免在同一线程重复加锁）。
pub fn save_state_with(
    context: &HttpTaskContext,
    chunks: &HashMap<i64, Arc<Chunk>>,
    config_dir: &str,
) -> io::Result<()> {
    std::fs::create_dir_all(config_dir)?;
    let path = state_path(context.id, config_dir);
    let tmp = path.with_extension("state.tmp");
    {
        let file = OpenOptions::new()
            .create(true)
            .write(true)
            .truncate(true)
            .open(&tmp)?;
        let mut writer = BufWriter::new(file);
        write_context(&mut writer, context, chunks)?;
        writer.flush()?;
        writer.get_ref().sync_all()?;
    }
    std::fs::rename(&tmp, &path)
}

/// 上游 `loadState(id, configDir, http, host, tempFolder, tempFileName)`。
pub fn load_state(
    id: i64,
    config_dir: &str,
    temp_folder: &str,
    temp_file_name: &str,
) -> io::Result<HttpTaskContext> {
    let path = state_path(id, config_dir);
    let file = File::open(path)?;
    let mut reader = BufReader::new(file);
    read_context(&mut reader, temp_folder, temp_file_name)
}

#[cfg(test)]
mod tests {
    use super::super::models::Chunk;
    use super::*;

    fn temp_dir(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("xdm-state-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn round_trips_a_context() {
        let dir = temp_dir("roundtrip");
        let mut headers = HeaderMap::new();
        headers.insert("Accept".into(), "*/*".into());
        headers.insert("Authorization".into(), "Bearer secret".into());
        let ctx = HttpTaskContext::new(
            42,
            "http://example/f",
            Some(headers),
            Some("a=b".into()),
            dir.to_string_lossy(),
            ".2a.xdm-part",
        );
        ctx.init.store(true, Ordering::SeqCst);
        ctx.set_total_size(Some(1000));
        ctx.downloaded.store(400, Ordering::SeqCst);
        *ctx.content_type.lock().unwrap() = Some("application/octet-stream".into());
        *ctx.validator.lock().unwrap() = Some("etag-1".into());
        let chunk = Chunk::with_downloaded(7, 0, 1000, 400);
        chunk.synced.store(300, Ordering::SeqCst);
        chunk.set_status(ChunkStatus::Downloading);
        ctx.chunks.lock().insert(7, Arc::new(chunk));

        save_state(&ctx, &dir.to_string_lossy()).unwrap();
        let loaded = load_state(
            42,
            &dir.to_string_lossy(),
            &dir.to_string_lossy(),
            ".2a.xdm-part",
        )
        .unwrap();
        assert_eq!(loaded.id, 42);
        assert!(loaded.init.load(Ordering::SeqCst));
        assert_eq!(loaded.total_size(), Some(1000));
        assert_eq!(loaded.downloaded.load(Ordering::SeqCst), 300);
        assert_eq!(loaded.validator(), Some("etag-1".into()));
        let chunks = loaded.chunks.lock();
        let restored = chunks.get(&7).unwrap();
        assert_eq!(restored.length(), 1000);
        // 只记录已落盘的部分。
        assert_eq!(restored.synced.load(Ordering::SeqCst), 300);
        // 状态里只有已落盘的字节：读回的分片进度就是 synced。
        assert_eq!(restored.downloaded.load(Ordering::SeqCst), 300);
        assert_eq!(restored.status(), ChunkStatus::Downloading);
    }

    #[test]
    fn finished_without_full_sync_is_saved_as_downloading() {
        let dir = temp_dir("synced");
        let ctx = HttpTaskContext::new(9, "http://x", None, None, dir.to_string_lossy(), ".9");
        ctx.init.store(true, Ordering::SeqCst);
        ctx.set_total_size(Some(200));
        let chunk = Chunk::with_downloaded(1, 0, 200, 100);
        chunk.set_status(ChunkStatus::Finished);
        ctx.chunks.lock().insert(1, Arc::new(chunk));
        save_state(&ctx, &dir.to_string_lossy()).unwrap();
        let loaded = load_state(9, &dir.to_string_lossy(), &dir.to_string_lossy(), ".9").unwrap();
        let chunks = loaded.chunks.lock();
        assert_eq!(chunks.get(&1).unwrap().status(), ChunkStatus::Downloading);
    }
}
