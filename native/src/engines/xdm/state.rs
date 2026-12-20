//! 上游 `downloaders/web/StateSaver.kt` 的 HTTP 部分逐行移植。
//!
//! 格式与上游一致：`DataOutputStream` 顺序（大端、字符串带长度）写入，
//! 只记录已确认落盘的进度（`Chunk.synced`）；`<id>.state` 用“写临时文件再改名”
//! 的方式原子替换（上游 `AtomicIO.writeTransacted`）。

use std::collections::HashMap;
use std::fs::{File, OpenOptions};
use std::io::{self, BufReader, BufWriter, Cursor, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex, OnceLock};

use super::models::{Chunk, ChunkStatus, HeaderMap, HttpTaskContext};
use super::progress::chunk_status;
use super::streaming::{DashTaskContext, HlsTaskContext, StreamingChunk};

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

fn write_i64<W: Write>(w: &mut W, value: i64) -> io::Result<()> {
    w.write_all(&value.to_be_bytes())
}

fn write_i32<W: Write>(w: &mut W, value: i32) -> io::Result<()> {
    w.write_all(&value.to_be_bytes())
}

fn write_optional_long<W: Write>(w: &mut W, value: Option<i64>) -> io::Result<()> {
    match value {
        Some(v) => {
            write_bool(w, true)?;
            write_i64(w, v)
        }
        None => write_bool(w, false),
    }
}

fn write_bool<W: Write>(w: &mut W, value: bool) -> io::Result<()> {
    w.write_all(&[value as u8])
}

fn read_bool<R: Read>(r: &mut R) -> io::Result<bool> {
    let mut b = [0u8; 1];
    r.read_exact(&mut b)?;
    Ok(b[0] != 0)
}

fn write_f64<W: Write>(w: &mut W, value: f64) -> io::Result<()> {
    w.write_all(&value.to_be_bytes())
}

fn read_f64<R: Read>(r: &mut R) -> io::Result<f64> {
    let mut bytes = [0u8; 8];
    r.read_exact(&mut bytes)?;
    Ok(f64::from_be_bytes(bytes))
}

fn write_streaming_chunks<W: Write>(
    w: &mut W,
    chunks: &[std::sync::Arc<StreamingChunk>],
) -> io::Result<()> {
    w.write_all(&(chunks.len() as i32).to_be_bytes())?;
    for chunk in chunks {
        w.write_all(&chunk.id.to_be_bytes())?;
        w.write_all(&chunk.sequence.to_be_bytes())?;
        w.write_all(&chunk.downloaded.load(Ordering::SeqCst).to_be_bytes())?;
        w.write_all(&chunk.length.load(Ordering::SeqCst).to_be_bytes())?;
        write_long_string(w, &format!("{:?}", chunk.status()))?;
        let content_type = chunk.content_type();
        write_nullable_string(w, content_type.as_deref())?;
        write_long_string(w, &chunk.url)?;
        match chunk.byte_range {
            Some((offset, length)) => {
                write_bool(w, true)?;
                w.write_all(&offset.to_be_bytes())?;
                w.write_all(&length.to_be_bytes())?;
            }
            None => write_bool(w, false)?,
        }
        write_nullable_string(w, chunk.key_url.as_deref())?;
        write_nullable_string(w, chunk.iv.as_deref())?;
        write_long_string(w, &chunk.tag)?;
        write_bool(w, chunk.is_encrypted())?;
    }
    Ok(())
}

fn read_streaming_chunks<R: Read>(r: &mut R) -> io::Result<Vec<StreamingChunk>> {
    let count = read_i32(r)?;
    if count < 0 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "negative chunk count",
        ));
    }
    let mut chunks = Vec::with_capacity(count as usize);
    for _ in 0..count {
        let id = read_i64(r)?;
        let sequence = read_i64(r)?;
        let downloaded = read_i64(r)?;
        let length = read_i64(r)?;
        let status = parse_status(&read_long_string(r)?);
        let content_type = read_nullable_string(r)?;
        let url = read_long_string(r)?;
        let byte_range = if read_bool(r)? {
            Some((read_i64(r)?, read_i64(r)?))
        } else {
            None
        };
        let key_url = read_nullable_string(r)?;
        let iv = read_nullable_string(r)?;
        let tag = read_long_string(r)?;
        let encrypted = read_bool(r)?;
        let chunk = StreamingChunk::new(id, sequence, url, tag)
            .with_byte_range(byte_range)
            .with_key(key_url, iv)
            .with_encrypted(encrypted);
        chunk.set_status(status);
        chunk.downloaded.store(downloaded, Ordering::SeqCst);
        chunk.length.store(length, Ordering::SeqCst);
        *chunk.content_type.lock().unwrap_or_else(|e| e.into_inner()) = content_type;
        chunks.push(chunk);
    }
    Ok(chunks)
}

fn write_chunk_timeline<W: Write>(
    w: &mut W,
    chunks: &[std::sync::Arc<StreamingChunk>],
) -> io::Result<()> {
    w.write_all(&(chunks.len() as i32).to_be_bytes())?;
    for chunk in chunks {
        write_f64(w, chunk.duration)?;
        w.write_all(&chunk.discontinuity.to_be_bytes())?;
        write_bool(w, chunk.init)?;
    }
    Ok(())
}

fn read_chunk_timeline<R: Read>(r: &mut R, chunks: &mut [StreamingChunk]) -> io::Result<()> {
    let count = read_i32(r)?;
    for index in 0..count.max(0) as usize {
        let duration = read_f64(r)?;
        let discontinuity = read_i32(r)?;
        let init = read_bool(r)?;
        if let Some(chunk) = chunks.get_mut(index) {
            chunk.duration = duration;
            chunk.discontinuity = discontinuity;
            chunk.init = init;
        }
    }
    Ok(())
}

fn write_hls_context<W: Write>(w: &mut W, context: &HlsTaskContext) -> io::Result<()> {
    w.write_all(&context.id.to_be_bytes())?;
    write_long_string(w, &context.temp_folder)?;
    write_long_string(w, &context.temp_file_name)?;
    write_streaming_chunks(w, &context.chunks)?;
    write_bool(w, context.init.load(Ordering::SeqCst))?;
    match context.total_size() {
        Some(size) => {
            write_bool(w, true)?;
            w.write_all(&size.to_be_bytes())?;
        }
        None => write_bool(w, false)?,
    }
    w.write_all(&context.downloaded.load(Ordering::SeqCst).to_be_bytes())?;
    let content_type = context
        .content_type
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .clone();
    write_nullable_string(w, content_type.as_deref())?;
    let headers = strip_sensitive(context.id, context.headers.clone());
    write_nullable_headers(w, headers.as_ref())?;
    write_nullable_string(w, context.cookie.as_deref())?;
    write_bool(w, context.completed.load(Ordering::SeqCst))?;
    write_bool(w, context.has_separate_streams.load(Ordering::SeqCst))?;
    w.write_all(
        &context
            .piece_completed_count
            .load(Ordering::SeqCst)
            .to_be_bytes(),
    )?;
    write_long_string(w, &context.url)?;
    write_nullable_string(w, context.audio_url.as_deref())?;
    write_bool(w, context.audio_only)?;
    write_bool(w, context.independent.load(Ordering::SeqCst))?;
    write_bool(w, context.encrypted.load(Ordering::SeqCst))?;
    write_bool(w, context.discontinuous.load(Ordering::SeqCst))?;
    let mux_output = context.mux_output_path();
    write_nullable_string(w, mux_output.as_deref())?;
    let muxed = context.muxed_container();
    write_nullable_string(w, muxed.as_deref())?;
    write_chunk_timeline(w, &context.chunks)
}

fn read_hls_context(r: &mut Cursor<&[u8]>, total: u64) -> io::Result<HlsTaskContext> {
    let id = read_i64(r)?;
    let temp_folder = read_long_string(r)?;
    let temp_file_name = read_long_string(r)?;
    let mut raw_chunks = read_streaming_chunks(r)?;
    let init = read_bool(r)?;
    let has_size = read_bool(r)?;
    let total_size = if has_size { Some(read_i64(r)?) } else { None };
    let downloaded = read_i64(r)?;
    let content_type = read_nullable_string(r)?;
    let headers =
        restore_sensitive(id, read_nullable_headers(r)?).or_else(|| Some(HeaderMap::new()));
    let cookie = read_nullable_string(r)?;
    let completed = read_bool(r)?;
    let has_separate_streams = read_bool(r)?;
    let piece_completed_count = read_i32(r)?;
    let url = read_long_string(r)?;
    let audio_url = read_nullable_string(r)?;
    let audio_only = read_bool(r)?;
    let independent = read_bool(r)?;
    let encrypted = read_bool(r)?;
    let discontinuous = read_bool(r)?;
    let mux_output_path = read_nullable_string(r)?;
    let muxed_container = if r.position() < total {
        read_nullable_string(r)?
    } else {
        None
    };
    if r.position() < total {
        read_chunk_timeline(r, &mut raw_chunks)?;
    }
    let chunks: Vec<std::sync::Arc<StreamingChunk>> =
        raw_chunks.into_iter().map(std::sync::Arc::new).collect();
    let mut context = HlsTaskContext::new(id, chunks, temp_folder, temp_file_name, url);
    context.init.store(init, Ordering::SeqCst);
    context.set_total_size(total_size);
    context.downloaded.store(downloaded, Ordering::SeqCst);
    *context
        .content_type
        .lock()
        .unwrap_or_else(|e| e.into_inner()) = content_type;
    context.headers = headers;
    context.cookie = cookie;
    context.completed.store(completed, Ordering::SeqCst);
    context
        .has_separate_streams
        .store(has_separate_streams, Ordering::SeqCst);
    context
        .piece_completed_count
        .store(piece_completed_count, Ordering::SeqCst);
    context.audio_url = audio_url;
    context.audio_only = audio_only;
    context.independent.store(independent, Ordering::SeqCst);
    context.encrypted.store(encrypted, Ordering::SeqCst);
    context.discontinuous.store(discontinuous, Ordering::SeqCst);
    context.set_mux_output_path(mux_output_path);
    context.set_muxed_container(muxed_container);
    Ok(context)
}

fn write_dash_context<W: Write>(w: &mut W, context: &DashTaskContext) -> io::Result<()> {
    w.write_all(&context.id.to_be_bytes())?;
    write_long_string(w, &context.temp_folder)?;
    write_long_string(w, &context.temp_file_name)?;
    write_streaming_chunks(w, &context.chunks)?;
    write_bool(w, context.init.load(Ordering::SeqCst))?;
    match context.total_size() {
        Some(size) => {
            write_bool(w, true)?;
            w.write_all(&size.to_be_bytes())?;
        }
        None => write_bool(w, false)?,
    }
    w.write_all(&context.downloaded.load(Ordering::SeqCst).to_be_bytes())?;
    let content_type = context
        .content_type
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .clone();
    write_nullable_string(w, content_type.as_deref())?;
    let headers = strip_sensitive(context.id, context.headers.clone());
    write_nullable_headers(w, headers.as_ref())?;
    write_nullable_string(w, context.cookie.as_deref())?;
    write_bool(w, context.completed.load(Ordering::SeqCst))?;
    write_bool(w, context.has_separate_streams.load(Ordering::SeqCst))?;
    w.write_all(
        &context
            .piece_completed_count
            .load(Ordering::SeqCst)
            .to_be_bytes(),
    )?;
    write_long_string(w, &context.url)?;
    write_long_string(w, &context.audio_mime)?;
    write_long_string(w, &context.video_mime)?;
    let mux_output = context.mux_output_path();
    write_nullable_string(w, mux_output.as_deref())?;
    let muxed = context.muxed_container();
    write_nullable_string(w, muxed.as_deref())?;
    write_chunk_timeline(w, &context.chunks)
}

fn read_dash_context(r: &mut Cursor<&[u8]>, total: u64) -> io::Result<DashTaskContext> {
    let id = read_i64(r)?;
    let temp_folder = read_long_string(r)?;
    let temp_file_name = read_long_string(r)?;
    let mut raw_chunks = read_streaming_chunks(r)?;
    let init = read_bool(r)?;
    let has_size = read_bool(r)?;
    let total_size = if has_size { Some(read_i64(r)?) } else { None };
    let downloaded = read_i64(r)?;
    let content_type = read_nullable_string(r)?;
    let headers =
        restore_sensitive(id, read_nullable_headers(r)?).or_else(|| Some(HeaderMap::new()));
    let cookie = read_nullable_string(r)?;
    let completed = read_bool(r)?;
    let has_separate_streams = read_bool(r)?;
    let piece_completed_count = read_i32(r)?;
    let url = read_long_string(r)?;
    let audio_mime = read_long_string(r)?;
    let video_mime = read_long_string(r)?;
    let mux_output_path = read_nullable_string(r)?;
    let muxed_container = if r.position() < total {
        read_nullable_string(r)?
    } else {
        None
    };
    if r.position() < total {
        read_chunk_timeline(r, &mut raw_chunks)?;
    }
    let chunks: Vec<std::sync::Arc<StreamingChunk>> =
        raw_chunks.into_iter().map(std::sync::Arc::new).collect();
    let mut context = DashTaskContext::new(
        id,
        chunks,
        temp_folder,
        temp_file_name,
        url,
        audio_mime,
        video_mime,
    );
    context.init.store(init, Ordering::SeqCst);
    context.set_total_size(total_size);
    context.downloaded.store(downloaded, Ordering::SeqCst);
    *context
        .content_type
        .lock()
        .unwrap_or_else(|e| e.into_inner()) = content_type;
    context.headers = headers;
    context.cookie = cookie;
    context.completed.store(completed, Ordering::SeqCst);
    context
        .has_separate_streams
        .store(has_separate_streams, Ordering::SeqCst);
    context
        .piece_completed_count
        .store(piece_completed_count, Ordering::SeqCst);
    context.set_mux_output_path(mux_output_path);
    context.set_muxed_container(muxed_container);
    Ok(context)
}

fn write_streaming_state<F>(id: i64, config_dir: &str, write: F) -> io::Result<()>
where
    F: FnOnce(&mut BufWriter<File>) -> io::Result<()>,
{
    std::fs::create_dir_all(config_dir)?;
    let path = state_path(id, config_dir);
    let tmp = path.with_extension("state.tmp");
    {
        let file = OpenOptions::new()
            .create(true)
            .write(true)
            .truncate(true)
            .open(&tmp)?;
        let mut writer = BufWriter::new(file);
        write(&mut writer)?;
        writer.flush()?;
        writer.get_ref().sync_all()?;
    }
    std::fs::rename(&tmp, &path)
}

/// 上游 `saveState(context: HlsTaskContext, configDir)`。
pub fn save_hls_state(context: &HlsTaskContext, config_dir: &str) -> io::Result<()> {
    write_streaming_state(context.id, config_dir, |writer| {
        write_hls_context(writer, context)
    })
}

/// 上游 `saveState(context: DashTaskContext, configDir)`。
pub fn save_dash_state(context: &DashTaskContext, config_dir: &str) -> io::Result<()> {
    write_streaming_state(context.id, config_dir, |writer| {
        write_dash_context(writer, context)
    })
}

/// 上游 `loadHlsState(id, configDir, ...)`。
pub fn load_hls_state(id: i64, config_dir: &str) -> io::Result<HlsTaskContext> {
    let data = std::fs::read(state_path(id, config_dir))?;
    let mut cursor = Cursor::new(data.as_slice());
    let total = data.len() as u64;
    read_hls_context(&mut cursor, total)
}

/// 上游 `loadDashState(id, configDir, ...)`。
pub fn load_dash_state(id: i64, config_dir: &str) -> io::Result<DashTaskContext> {
    let data = std::fs::read(state_path(id, config_dir))?;
    let mut cursor = Cursor::new(data.as_slice());
    let total = data.len() as u64;
    read_dash_context(&mut cursor, total)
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

    fn big(prefix: &str) -> String {
        let mut value = prefix.to_string();
        while value.len() < 70 * 1024 {
            value.push('x');
        }
        value
    }

    #[test]
    fn hls_state_segment_url_over_64kb_round_trips() {
        let dir = temp_dir("hls-big");
        let long_url = big("https://cdn.example.com/seg0.ts?token=");
        let chunk = StreamingChunk::new(1, 0, long_url.clone(), "video")
            .with_encrypted(true)
            .with_key(
                Some(big("https://cdn.example.com/key?token=")),
                Some("0x01".to_string()),
            )
            .with_duration(4.0)
            .with_discontinuity(1)
            .with_init(true);
        chunk.set_status(ChunkStatus::Ready);
        let mut context = HlsTaskContext::new(
            7,
            vec![Arc::new(chunk)],
            dir.to_string_lossy(),
            "h.tmp",
            big("https://cdn.example.com/index.m3u8?token="),
        );
        context.cookie = Some(big("cf="));
        context.encrypted.store(true, Ordering::SeqCst);
        context.init.store(true, Ordering::SeqCst);
        context.set_total_size(Some(10));
        context.downloaded.store(5, Ordering::SeqCst);
        context.piece_completed_count.store(2, Ordering::SeqCst);
        context.set_mux_output_path(Some("out.ts".into()));
        context.set_muxed_container(Some("mkv".into()));

        save_hls_state(&context, &dir.to_string_lossy()).unwrap();
        let loaded = load_hls_state(7, &dir.to_string_lossy()).unwrap();
        assert_eq!(loaded.url, context.url);
        assert_eq!(loaded.cookie, context.cookie);
        assert_eq!(loaded.chunks[0].url, long_url);
        assert_eq!(loaded.chunks[0].key_url, context.chunks[0].key_url);
        assert_eq!(loaded.chunks[0].iv.as_deref(), Some("0x01"));
        assert_eq!(loaded.chunks[0].status(), ChunkStatus::Ready);
        assert!(loaded.chunks[0].is_encrypted());
        assert_eq!(loaded.piece_completed_count.load(Ordering::SeqCst), 2);
        assert_eq!(loaded.muxed_container().as_deref(), Some("mkv"));
        assert_eq!(loaded.chunks[0].duration, 4.0);
        assert_eq!(loaded.chunks[0].discontinuity, 1);
        assert!(loaded.chunks[0].init);
        assert!(loaded.completed.load(Ordering::SeqCst) == false);
    }

    #[test]
    fn hls_state_keeps_the_muxed_container() {
        let dir = temp_dir("hls-mux");
        for container in [Some("mkv"), None] {
            let context = HlsTaskContext::new(
                8,
                Vec::new(),
                dir.to_string_lossy(),
                "h.tmp",
                "https://cdn.example.com/i.m3u8",
            );
            context.set_muxed_container(container.map(str::to_string));
            save_hls_state(&context, &dir.to_string_lossy()).unwrap();
            let loaded = load_hls_state(8, &dir.to_string_lossy()).unwrap();
            assert_eq!(
                loaded.muxed_container().as_deref(),
                container,
                "a commit retried after a restart names the file after it"
            );
            assert!(loaded.chunks.is_empty());
        }
    }

    #[test]
    fn dash_state_round_trips_all_fields() {
        let dir = temp_dir("dash");
        let chunk = StreamingChunk::new(3, 2, "https://cdn.example.com/v.mp4", "video")
            .with_byte_range(Some((100, 200)))
            .with_duration(6.5)
            .with_discontinuity(2)
            .with_init(true);
        chunk.set_status(ChunkStatus::Downloading);
        chunk.downloaded.store(40, Ordering::SeqCst);
        chunk.length.store(200, Ordering::SeqCst);
        let mut context = DashTaskContext::new(
            9,
            vec![Arc::new(chunk)],
            dir.to_string_lossy(),
            "d.tmp",
            "https://cdn.example.com/manifest.mpd",
            "audio/mp4",
            "video/mp4",
        );
        context.has_separate_streams.store(true, Ordering::SeqCst);
        context.headers = Some(HeaderMap::from([("Accept".to_string(), "*/*".to_string())]));
        context.cookie = Some("sid=1".into());
        context.set_total_size(Some(1000));
        context.downloaded.store(400, Ordering::SeqCst);
        context.set_muxed_container(Some("mp4".into()));

        save_dash_state(&context, &dir.to_string_lossy()).unwrap();
        let loaded = load_dash_state(9, &dir.to_string_lossy()).unwrap();
        assert_eq!(loaded.audio_mime, "audio/mp4");
        assert_eq!(loaded.video_mime, "video/mp4");
        assert_eq!(loaded.url, context.url);
        assert_eq!(loaded.cookie.as_deref(), Some("sid=1"));
        assert_eq!(
            loaded
                .headers
                .as_ref()
                .unwrap()
                .get("Accept")
                .map(String::as_str),
            Some("*/*")
        );
        assert_eq!(loaded.total_size(), Some(1000));
        assert_eq!(loaded.downloaded.load(Ordering::SeqCst), 400);
        assert!(loaded.has_separate_streams.load(Ordering::SeqCst));
        assert_eq!(loaded.muxed_container().as_deref(), Some("mp4"));
        let chunk = &loaded.chunks[0];
        assert_eq!(chunk.byte_range, Some((100, 200)));
        assert_eq!(chunk.downloaded.load(Ordering::SeqCst), 40);
        assert_eq!(chunk.length.load(Ordering::SeqCst), 200);
        assert_eq!(chunk.status(), ChunkStatus::Downloading);
        assert_eq!(chunk.duration, 6.5);
        assert_eq!(chunk.discontinuity, 2);
        assert!(chunk.init);
    }

    #[test]
    fn old_hls_state_without_muxed_container_or_timeline_still_loads() {
        let dir = temp_dir("hls-old");
        let path = state_path(11, &dir.to_string_lossy());
        let mut bytes = Vec::new();
        write_i64(&mut bytes, 11).unwrap();
        write_long_string(&mut bytes, &dir.to_string_lossy()).unwrap();
        write_long_string(&mut bytes, "h.tmp").unwrap();
        write_i32(&mut bytes, 1).unwrap();
        write_i64(&mut bytes, 1).unwrap();
        write_i64(&mut bytes, 0).unwrap();
        write_i64(&mut bytes, 10).unwrap();
        write_i64(&mut bytes, 10).unwrap();
        write_long_string(&mut bytes, "Finished").unwrap();
        write_nullable_string(&mut bytes, Some("video/mp2t")).unwrap();
        write_long_string(&mut bytes, "https://cdn.example.com/seg.ts").unwrap();
        write_bool(&mut bytes, false).unwrap();
        write_nullable_string(&mut bytes, None).unwrap();
        write_nullable_string(&mut bytes, None).unwrap();
        write_long_string(&mut bytes, "video").unwrap();
        write_bool(&mut bytes, false).unwrap();
        write_bool(&mut bytes, false).unwrap();
        write_optional_long(&mut bytes, None).unwrap();
        write_i64(&mut bytes, 10).unwrap();
        write_nullable_string(&mut bytes, None).unwrap();
        write_nullable_headers(&mut bytes, None).unwrap();
        write_nullable_string(&mut bytes, None).unwrap();
        write_bool(&mut bytes, true).unwrap();
        write_bool(&mut bytes, false).unwrap();
        write_i32(&mut bytes, 1).unwrap();
        write_long_string(&mut bytes, "https://cdn.example.com/i.m3u8").unwrap();
        write_nullable_string(&mut bytes, None).unwrap();
        write_bool(&mut bytes, false).unwrap();
        write_bool(&mut bytes, false).unwrap();
        write_bool(&mut bytes, false).unwrap();
        write_bool(&mut bytes, false).unwrap();
        write_nullable_string(&mut bytes, None).unwrap();
        std::fs::write(&path, bytes).unwrap();

        let loaded = load_hls_state(11, &dir.to_string_lossy()).unwrap();
        assert!(loaded.completed.load(Ordering::SeqCst));
        assert_eq!(loaded.muxed_container(), None);
        assert_eq!(loaded.chunks[0].status(), ChunkStatus::Finished);
        assert_eq!(loaded.chunks[0].duration, 0.0);
        assert!(loaded.headers.is_some());
    }
}
