//! 逐行移植自 XDM `downloaders/web/streaming/downloader/hls/HlsDownloaderTask.kt`：
//! 任务上下文构建、播放列表抓取与解析、AES-128 密钥获取/持久化、分段列表、
//! 字幕分段以及 AES-128-CBC 解密后处理。
//!
//! 上游：XDM https://github.com/subhra74/xdm
//! Copyright 2026 Subhra Das Gupta
//! SPDX-License-Identifier: GPL-3.0-or-later WITH AdditionRef-XDM-Android-Official-Store-Builds
//! 本项目按 AGPL-3.0-or-later 兼容方式并入，保留上游版权与许可声明。

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicI64, Ordering};
use std::sync::{Arc, Mutex};

use aes::cipher::{block_padding::Pkcs7, BlockModeDecrypt, KeyIvInit};

use super::hls::{
    parse_media_segments, HlsKeyStore, HlsMediaSegment, HlsPlaylist, HlsPlaylistStore,
    MAX_KEY_BYTES,
};
use super::manifest::{fetch_with_retry, FetchFailureFlags, FetchRetryOutcome, MAX_MANIFEST_BYTES};
use super::models::HeaderMap;
use super::retriever::XdmHttpClient;
use super::retry::{DownloadClock, RetryTimings};
use super::state::load_hls_state;
use super::streaming::{HlsTaskContext, StreamingChunk, SUBS_TAG};

type Aes128CbcDec = cbc::Decryptor<aes::Aes128>;

/// 上游 `HlsDownloadTaskInfo` 中启动任务与恢复上下文所需的字段。
#[derive(Clone, Debug)]
pub struct HlsTaskSpec {
    pub id: i64,
    pub temp_dir: String,
    pub url: String,
    pub audio_url: Option<String>,
    pub audio_only: bool,
    pub independent: bool,
    pub headers: Option<HeaderMap>,
    pub cookie: Option<String>,
    pub subtitle_playlist_url: Option<String>,
}

/// 上游 `hls.makeContext`：先恢复保存的状态，失败则新建空上下文。
pub fn make_hls_context(spec: &HlsTaskSpec, config_dir: &str) -> HlsTaskContext {
    if let Ok(context) = load_hls_state(spec.id, config_dir) {
        return context;
    }
    let context = HlsTaskContext::new(
        spec.id,
        Vec::new(),
        spec.temp_dir.clone(),
        format!("{}.mp4", spec.id),
        spec.url.clone(),
    );
    let mut context = context;
    context.headers = spec.headers.clone();
    context.cookie = spec.cookie.clone();
    context.audio_url = spec.audio_url.clone();
    context.audio_only = spec.audio_only;
    context
        .independent
        .store(spec.independent, Ordering::SeqCst);
    context.encrypted.store(false, Ordering::SeqCst);
    context
}

/// 上游 `DownloadStatusInfo.InitInfo`（`HlsDownloaderTask.initDownload` 返回值）。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HlsInitInfo {
    pub id: i64,
    pub url: String,
    pub is_redirect: bool,
    pub file_size: Option<i64>,
    pub content_disposition: Option<String>,
    pub content_type: Option<String>,
    pub video_ext: String,
}

/// 初始化失败原因；与上游 `setupError(DownloadError.InvalidResponse)` 对应。
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum HlsInitError {
    Stopped,
    TlsError,
    ServerBusy,
    InvalidResponse,
}

/// 初始化成功后的产物：任务信息与本次抓到的密钥缓存（同时已写入 `<id>.keys`）。
#[derive(Debug)]
pub struct HlsInitOutcome {
    pub info: HlsInitInfo,
    pub key_cache: BTreeMap<String, Vec<u8>>,
}

/// 上游 `HlsDownloaderTask.sectionNumbers`：每个分段的时间线区段号（含本段前的 DISCONTINUITY 计数）。
pub fn section_numbers(segments: &[HlsMediaSegment]) -> Vec<i32> {
    let mut number = 0;
    segments
        .iter()
        .map(|segment| {
            if segment.discontinuity {
                number += 1;
            }
            number
        })
        .collect()
}

/// 上游 `HlsDownloaderTask.strToIvBytes`：把十六进制 IV 右对齐进 16 字节。
/// 按 Java `BigInteger(str, 16).toByteArray()` 的有符号两补码语义处理前导 0 与最高位。
pub fn str_to_iv_bytes(value: &str) -> Result<[u8; 16], String> {
    let mut text = value;
    if text.len() >= 2 && text[..2].eq_ignore_ascii_case("0x") {
        text = &text[2..];
    }
    let (negative, digits) = match text.strip_prefix('-') {
        Some(rest) => (true, rest),
        None => (false, text.strip_prefix('+').unwrap_or(text)),
    };
    if digits.is_empty() || !digits.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(format!("Invalid IV: {value}"));
    }
    let trimmed = digits.trim_start_matches('0');
    let mut bytes = Vec::new();
    if trimmed.is_empty() {
        bytes.push(0);
    } else {
        let padded = if trimmed.len() % 2 == 1 {
            format!("0{trimmed}")
        } else {
            trimmed.to_string()
        };
        for chunk in padded.as_bytes().chunks(2) {
            let pair = std::str::from_utf8(chunk).map_err(|error| error.to_string())?;
            bytes.push(u8::from_str_radix(pair, 16).map_err(|error| error.to_string())?);
        }
        if negative {
            if bytes[0] & 0x80 != 0 {
                bytes.insert(0, 0);
            }
            for byte in &mut bytes {
                *byte = !*byte;
            }
            let mut carry = 1u16;
            for byte in bytes.iter_mut().rev() {
                let sum = *byte as u16 + carry;
                *byte = sum as u8;
                carry = sum >> 8;
                if carry == 0 {
                    break;
                }
            }
        } else if bytes[0] & 0x80 != 0 {
            bytes.insert(0, 0);
        }
    }
    let length = bytes.len();
    let offset = if length > 16 { length - 16 } else { 0 };
    let copy = length - offset;
    let mut output = [0u8; 16];
    let start = 16 - copy;
    output[start..start + copy].copy_from_slice(&bytes[offset..length]);
    Ok(output)
}

/// 上游 `getFileExtFromUrl`：取 URL 末段文件名的扩展名（含前导点）。
pub fn file_ext_from_url(url: &str) -> String {
    let path = match url.rfind('/') {
        Some(index) => &url[index..],
        None => url,
    };
    let path = match path.find('?') {
        Some(index) => &path[..index],
        None => path,
    };
    let path = match path.find('#') {
        Some(index) => &path[..index],
        None => path,
    };
    match path.rfind('.') {
        Some(index) if index > 0 => path[index..].to_string(),
        _ => String::new(),
    }
}

fn chunk_temp_file_name_with(
    context: &HlsTaskContext,
    chunk_id: i64,
    url: &str,
    encrypted: bool,
) -> String {
    let ext = file_ext_from_url(url);
    let suffix = if encrypted { ".enc" } else { "" };
    PathBuf::from(&context.temp_folder)
        .join(format!("temp-{chunk_id}.tmp.{ext}{suffix}"))
        .to_string_lossy()
        .into_owned()
}

/// 上游 `StreamingDownloaderTask.getChunkTempFileName(chunk)`。
pub fn chunk_temp_file_name(context: &HlsTaskContext, chunk: &StreamingChunk) -> String {
    chunk_temp_file_name_with(context, chunk.id, &chunk.url, chunk.is_encrypted())
}

static NEXT_CHUNK_ID: AtomicI64 = AtomicI64::new(0x1234_5678_9abc_def);

/// 上游 `CoreUtils.uniqueId()`：每个分段一个唯一的 64 位 id。
pub fn unique_chunk_id() -> i64 {
    loop {
        let current = NEXT_CHUNK_ID.load(Ordering::Relaxed);
        let mut x = current as u64;
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        if x == 0 {
            continue;
        }
        if NEXT_CHUNK_ID
            .compare_exchange(current, x as i64, Ordering::SeqCst, Ordering::Relaxed)
            .is_ok()
        {
            return x as i64;
        }
    }
}

fn is_finished_playlist(bytes: &[u8]) -> bool {
    String::from_utf8_lossy(bytes)
        .lines()
        .any(|line| line.trim() == "#EXT-X-ENDLIST")
}

fn setup_error(flags: &FetchFailureFlags) -> HlsInitError {
    if flags.tls_failure.load(Ordering::SeqCst) {
        HlsInitError::TlsError
    } else if flags.busy_failure.load(Ordering::SeqCst) {
        HlsInitError::ServerBusy
    } else {
        HlsInitError::InvalidResponse
    }
}

#[allow(clippy::too_many_arguments)]
fn load_manifest_bytes(
    client: &dyn XdmHttpClient,
    url: &str,
    headers: Option<&HeaderMap>,
    cookie: Option<&str>,
    stop_flag: &AtomicBool,
    max_retries: u32,
    timings: RetryTimings,
    clock: Arc<DownloadClock>,
    flags: &FetchFailureFlags,
    saved: Option<&Vec<u8>>,
) -> Option<Vec<u8>> {
    if let Some(saved) = saved {
        if is_finished_playlist(saved) {
            return Some(saved.clone());
        }
    }
    let outcome = fetch_with_retry(
        client,
        url,
        headers,
        cookie,
        stop_flag,
        MAX_MANIFEST_BYTES,
        max_retries,
        timings,
        clock,
        flags,
    );
    match outcome {
        FetchRetryOutcome::Success(bytes) => Some(bytes),
        FetchRetryOutcome::Stopped => None,
        FetchRetryOutcome::Failed => {
            if let Some(saved) = saved {
                if !stop_flag.load(Ordering::SeqCst) {
                    return Some(saved.clone());
                }
            }
            None
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn retrieve_keys(
    context: &HlsTaskContext,
    video: &HlsPlaylist,
    audio: Option<&HlsPlaylist>,
    client: &dyn XdmHttpClient,
    config_dir: &str,
    stop_flag: &AtomicBool,
    max_retries: u32,
    timings: RetryTimings,
    clock: Arc<DownloadClock>,
    flags: &FetchFailureFlags,
) -> Result<(BTreeMap<String, Vec<u8>>, bool), HlsInitError> {
    let mut key_urls = BTreeSet::new();
    if video.encrypted {
        for segment in &video.media_segments {
            if let Some(url) = &segment.key_url {
                key_urls.insert(url.clone());
            }
        }
    }
    if let Some(audio) = audio {
        if audio.encrypted {
            for segment in &audio.media_segments {
                if let Some(url) = &segment.key_url {
                    key_urls.insert(url.clone());
                }
            }
        }
    }
    if stop_flag.load(Ordering::SeqCst) {
        return Ok((BTreeMap::new(), false));
    }
    if key_urls.is_empty() {
        return Ok((BTreeMap::new(), false));
    }
    let cache = Mutex::new(BTreeMap::new());
    let failed = AtomicBool::new(false);
    let headers = context.headers.as_ref();
    let cookie = context.cookie.as_deref();
    std::thread::scope(|scope| {
        for key_url in &key_urls {
            let cache = &cache;
            let failed = &failed;
            let clock = Arc::clone(&clock);
            scope.spawn(move || {
                if failed.load(Ordering::SeqCst) || stop_flag.load(Ordering::SeqCst) {
                    return;
                }
                let outcome = fetch_with_retry(
                    client,
                    key_url,
                    headers,
                    cookie,
                    stop_flag,
                    MAX_KEY_BYTES,
                    max_retries,
                    timings,
                    clock,
                    flags,
                );
                match outcome {
                    FetchRetryOutcome::Success(bytes) => {
                        if bytes.len() != 16 {
                            failed.store(true, Ordering::SeqCst);
                        } else {
                            cache
                                .lock()
                                .unwrap_or_else(|e| e.into_inner())
                                .insert(key_url.clone(), bytes);
                        }
                    }
                    FetchRetryOutcome::Stopped => {}
                    FetchRetryOutcome::Failed => {
                        failed.store(true, Ordering::SeqCst);
                    }
                }
            });
        }
    });
    if stop_flag.load(Ordering::SeqCst) {
        return Err(HlsInitError::Stopped);
    }
    if failed.load(Ordering::SeqCst) {
        return Err(setup_error(flags));
    }
    let key_cache = cache.into_inner().unwrap_or_else(|e| e.into_inner());
    // 持久化失败不致命：本次运行内存里已有密钥。
    let _ = HlsKeyStore::save(context.id, config_dir, &key_cache);
    Ok((key_cache, true))
}

fn build_segment_chunks(
    playlist: &HlsPlaylist,
    sequence_offset: i64,
    tag: &str,
    sections: &[i32],
) -> Vec<Arc<StreamingChunk>> {
    playlist
        .media_segments
        .iter()
        .enumerate()
        .map(|(index, segment)| {
            Arc::new(
                StreamingChunk::new(
                    unique_chunk_id(),
                    sequence_offset + index as i64,
                    segment.url.clone(),
                    tag,
                )
                .with_key(segment.key_url.clone(), segment.iv.clone())
                .with_byte_range(
                    segment
                        .byte_range
                        .map(|(offset, length)| (offset as i64, length as i64)),
                )
                .with_encrypted(segment.encrypted)
                .with_duration(segment.duration)
                .with_discontinuity(sections[index])
                .with_init(segment.init),
            )
        })
        .collect()
}

fn subtitle_chunks(
    manifest: Option<&Vec<u8>>,
    subtitle_url: &str,
    first_sequence: i64,
) -> Option<Vec<Arc<StreamingChunk>>> {
    let bytes = manifest?;
    let text = String::from_utf8_lossy(bytes);
    let playlist = parse_media_segments(&text, subtitle_url).ok()?;
    if playlist.encrypted {
        return None;
    }
    Some(
        playlist
            .media_segments
            .iter()
            .enumerate()
            .map(|(index, segment)| {
                Arc::new(
                    StreamingChunk::new(
                        unique_chunk_id(),
                        first_sequence + index as i64,
                        segment.url.clone(),
                        SUBS_TAG,
                    )
                    .with_byte_range(
                        segment
                            .byte_range
                            .map(|(offset, length)| (offset as i64, length as i64)),
                    ),
                )
            })
            .collect(),
    )
}

/// 上游 `HlsDownloaderTask.initDownload()`：抓取/解析播放列表、取密钥并生成全部流式分段。
#[allow(clippy::too_many_arguments)]
pub fn init_hls_download(
    context: &mut HlsTaskContext,
    client: &dyn XdmHttpClient,
    config_dir: &str,
    max_retries: u32,
    timings: RetryTimings,
    stop_flag: &AtomicBool,
    subtitle_url: Option<&str>,
) -> Result<HlsInitOutcome, HlsInitError> {
    context
        .has_separate_streams
        .store(context.audio_url.is_some(), Ordering::SeqCst);
    let saved = HlsPlaylistStore::load(context.id, config_dir);
    let flags = FetchFailureFlags::new();
    let clock = Arc::new(DownloadClock::new());
    clock.start_run();

    let video_bytes = load_manifest_bytes(
        client,
        &context.url,
        context.headers.as_ref(),
        context.cookie.as_deref(),
        stop_flag,
        max_retries,
        timings,
        Arc::clone(&clock),
        &flags,
        saved.get(&context.url),
    );
    let Some(video_bytes) = video_bytes else {
        if stop_flag.load(Ordering::SeqCst) {
            return Err(HlsInitError::Stopped);
        }
        return Err(setup_error(&flags));
    };
    let mut audio_bytes = None;
    if let Some(audio_url) = &context.audio_url {
        audio_bytes = load_manifest_bytes(
            client,
            audio_url,
            context.headers.as_ref(),
            context.cookie.as_deref(),
            stop_flag,
            max_retries,
            timings,
            Arc::clone(&clock),
            &flags,
            saved.get(audio_url),
        );
        if audio_bytes.is_none() {
            if stop_flag.load(Ordering::SeqCst) {
                return Err(HlsInitError::Stopped);
            }
            return Err(setup_error(&flags));
        }
    }
    let subtitle_bytes = subtitle_url.and_then(|url| {
        load_manifest_bytes(
            client,
            url,
            context.headers.as_ref(),
            context.cookie.as_deref(),
            stop_flag,
            max_retries,
            timings,
            Arc::clone(&clock),
            &flags,
            saved.get(url),
        )
    });

    let video_playlist =
        match parse_media_segments(&String::from_utf8_lossy(&video_bytes), &context.url) {
            Ok(playlist) => playlist,
            Err(_) => {
                return Err(if stop_flag.load(Ordering::SeqCst) {
                    HlsInitError::Stopped
                } else {
                    setup_error(&flags)
                });
            }
        };
    let audio_playlist = match (&context.audio_url, &audio_bytes) {
        (Some(url), Some(bytes)) => {
            match parse_media_segments(&String::from_utf8_lossy(bytes), url) {
                Ok(playlist) => Some(playlist),
                Err(_) => {
                    return Err(if stop_flag.load(Ordering::SeqCst) {
                        HlsInitError::Stopped
                    } else {
                        setup_error(&flags)
                    });
                }
            }
        }
        _ => None,
    };

    if !context.independent.load(Ordering::SeqCst) {
        context
            .independent
            .store(video_playlist.independent, Ordering::SeqCst);
    }
    let (key_cache, had_keys) = retrieve_keys(
        context,
        &video_playlist,
        audio_playlist.as_ref(),
        client,
        config_dir,
        stop_flag,
        max_retries,
        timings,
        Arc::clone(&clock),
        &flags,
    )?;
    let _ = had_keys;
    if video_playlist.encrypted || audio_playlist.as_ref().is_some_and(|p| p.encrypted) {
        context.encrypted.store(true, Ordering::SeqCst);
    }
    if video_playlist.has_discontinuity
        || audio_playlist.as_ref().is_some_and(|p| p.has_discontinuity)
    {
        context.discontinuous.store(true, Ordering::SeqCst);
    }

    let video_sections = section_numbers(&video_playlist.media_segments);
    let audio_sections = audio_playlist
        .as_ref()
        .map(|playlist| section_numbers(&playlist.media_segments))
        .unwrap_or_default();
    let video_chunks = build_segment_chunks(&video_playlist, 0, "VIDEO", &video_sections);
    let video_count = video_playlist.media_segments.len() as i64;
    context.chunks.extend(video_chunks);
    if let Some(audio) = &audio_playlist {
        context.chunks.extend(build_segment_chunks(
            audio,
            video_count,
            "AUDIO",
            &audio_sections,
        ));
    }
    if let Some(url) = subtitle_url {
        let first_sequence = context.chunks.len() as i64;
        if let Some(chunks) = subtitle_chunks(subtitle_bytes.as_ref(), url, first_sequence) {
            context.chunks.extend(chunks);
        }
    }

    let info = HlsInitInfo {
        id: context.id,
        url: context.url.clone(),
        is_redirect: false,
        file_size: None,
        content_disposition: None,
        content_type: None,
        video_ext: ".mp4".to_string(),
    };
    Ok(HlsInitOutcome { info, key_cache })
}

fn decrypt_aes_cbc(mut data: Vec<u8>, key: &[u8; 16], iv: &[u8; 16]) -> Result<Vec<u8>, String> {
    let decryptor = Aes128CbcDec::new(key.into(), iv.into());
    let length = decryptor
        .decrypt_padded::<Pkcs7>(&mut data)
        .map_err(|error| error.to_string())?
        .len();
    data.truncate(length);
    Ok(data)
}

/// 上游 `HlsDownloaderTask.decryptChunk`：解密一个分段，成功且未停止时把 `encrypted` 置回 false。
pub fn decrypt_hls_chunk(
    context: &HlsTaskContext,
    chunk: &StreamingChunk,
    key_cache: &BTreeMap<String, Vec<u8>>,
    stop_flag: &AtomicBool,
) -> Result<(), String> {
    if !chunk.is_encrypted() {
        return Ok(());
    }
    let enc_file = chunk_temp_file_name(context, chunk);
    let dec_file = enc_file
        .strip_suffix(".enc")
        .map(str::to_string)
        .unwrap_or_else(|| enc_file.clone());
    let key_name = chunk.key_url.clone().unwrap_or_else(|| "null".to_string());
    let key = key_cache
        .get(&key_name)
        .ok_or_else(|| format!("Key missing for {key_name}"))?;
    if key.len() != 16 {
        return Err(format!("Unable to decrypt {enc_file}"));
    }
    let iv_text = chunk
        .iv
        .as_deref()
        .ok_or_else(|| format!("Unable to decrypt {enc_file}"))?;
    let iv = str_to_iv_bytes(iv_text).map_err(|_| format!("Unable to decrypt {enc_file}"))?;
    let encrypted = fs::read(&enc_file).map_err(|_| format!("Unable to decrypt {enc_file}"))?;
    if stop_flag.load(Ordering::SeqCst) {
        return Ok(());
    }
    let key: &[u8; 16] = key
        .as_slice()
        .try_into()
        .map_err(|_| format!("Unable to decrypt {enc_file}"))?;
    let plain = decrypt_aes_cbc(encrypted, key, &iv)
        .map_err(|_| format!("Unable to decrypt {enc_file}"))?;
    fs::write(&dec_file, plain).map_err(|_| format!("Unable to decrypt {enc_file}"))?;
    if !stop_flag.load(Ordering::SeqCst) {
        chunk.set_encrypted(false);
    }
    Ok(())
}

/// 上游 `HlsDownloaderTask.postProcessChunks` 的错误类别。
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum HlsPostProcessError {
    Decryption(String),
}

/// 上游 `HlsDownloaderTask.postProcessChunks`：逐块解密；全部解密后保存状态、
/// 删除密钥库与 `.enc` 分段。恢复任务时从 `<id>.keys` 载入第一次运行存下的密钥。
pub fn post_process_chunks(
    context: &HlsTaskContext,
    key_cache: &mut BTreeMap<String, Vec<u8>>,
    config_dir: &str,
    stop_flag: &AtomicBool,
    save_context: &mut dyn FnMut(&HlsTaskContext),
) -> Result<(), HlsPostProcessError> {
    if !context.encrypted.load(Ordering::SeqCst) {
        return Ok(());
    }
    if key_cache.is_empty() && context.chunks.iter().any(|chunk| chunk.is_encrypted()) {
        key_cache.extend(HlsKeyStore::load(context.id, config_dir));
    }
    for chunk in &context.chunks {
        if stop_flag.load(Ordering::SeqCst) {
            return Ok(());
        }
        decrypt_hls_chunk(context, chunk, key_cache, stop_flag)
            .map_err(HlsPostProcessError::Decryption)?;
    }
    if context.chunks.iter().all(|chunk| !chunk.is_encrypted()) {
        save_context(context);
        HlsKeyStore::delete(context.id, config_dir);
        for chunk in &context.chunks {
            let dec_name = chunk_temp_file_name(context, chunk);
            let _ = fs::remove_file(format!("{dec_name}.enc"));
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engines::xdm::models::ChunkStatus;
    use crate::engines::xdm::response::{HttpResponseMeta, HttpResponseReader};
    use crate::engines::xdm::retriever::XdmClientError;
    use aes::cipher::{BlockModeEncrypt, KeyIvInit};
    use std::collections::HashMap;
    use std::io::Cursor;
    use std::sync::atomic::AtomicUsize;

    struct FakeClient {
        routes: Mutex<HashMap<String, (i32, Vec<u8>, HashMap<String, String>)>>,
        requests: Mutex<Vec<String>>,
    }

    impl FakeClient {
        fn new(routes: Vec<(String, i32, Vec<u8>)>) -> Self {
            let routes = routes
                .into_iter()
                .map(|(url, status, body)| (url, (status, body, HashMap::new())))
                .collect();
            Self {
                routes: Mutex::new(routes),
                requests: Mutex::new(Vec::new()),
            }
        }
    }

    impl XdmHttpClient for FakeClient {
        fn get_response(
            &self,
            url: &str,
            headers: Option<&HeaderMap>,
            cookie: Option<&str>,
            _start: i64,
            _end: Option<i64>,
        ) -> Result<HttpResponseReader, XdmClientError> {
            self.get_response_range(url, headers, cookie, None)
        }

        fn get_response_range(
            &self,
            url: &str,
            _headers: Option<&HeaderMap>,
            _cookie: Option<&str>,
            range: Option<(i64, Option<i64>)>,
        ) -> Result<HttpResponseReader, XdmClientError> {
            assert!(range.is_none(), "manifest/key fetch must not send Range");
            self.requests.lock().unwrap().push(url.to_string());
            let routes = self.routes.lock().unwrap();
            let Some((status, body, headers)) = routes.get(url) else {
                return Err(XdmClientError::Network("missing route".into()));
            };
            let meta = HttpResponseMeta {
                status_code: *status,
                content_length: Some(body.len() as i64),
                final_url: None,
                content_disposition: None,
                content_type: None,
                last_modified_millis: None,
                validator: None,
                headers: headers.clone(),
            };
            Ok(HttpResponseReader {
                meta,
                source: Box::new(Cursor::new(body.clone())),
            })
        }
    }

    fn fast_timings() -> RetryTimings {
        RetryTimings {
            stall_ms: 15_000,
            budget_ms: 5_000,
            max_wait_ms: 5_000,
            first_backoff_ms: 1,
            max_backoff_ms: 2,
            step_ms: 1,
        }
    }

    fn temp_dir(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "xdm-hls-task-{name}-{}-{}",
            std::process::id(),
            unique_chunk_id() as u64
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn make_spec(id: i64, dir: &PathBuf) -> HlsTaskSpec {
        HlsTaskSpec {
            id,
            temp_dir: dir.to_string_lossy().into_owned(),
            url: "https://cdn.example.com/video/index.m3u8".into(),
            audio_url: None,
            audio_only: false,
            independent: false,
            headers: None,
            cookie: None,
            subtitle_playlist_url: None,
        }
    }

    const KEY: [u8; 16] = [
        0x00, 0x11, 0x22, 0x33, 0x44, 0x55, 0x66, 0x77, 0x88, 0x99, 0xaa, 0xbb, 0xcc, 0xdd, 0xee,
        0xff,
    ];

    fn encrypt(plain: &[u8], key: &[u8; 16], iv: &[u8; 16]) -> Vec<u8> {
        let mut buffer = plain.to_vec();
        let needed = buffer.len() + 16 - (buffer.len() % 16);
        buffer.resize(needed, 0);
        let encryptor = cbc::Encryptor::<aes::Aes128>::new(key.into(), iv.into());
        let length = encryptor
            .encrypt_padded::<Pkcs7>(&mut buffer, plain.len())
            .unwrap()
            .len();
        buffer.truncate(length);
        buffer
    }

    #[test]
    fn section_numbers_count_before_assigning_each_segment() {
        let playlist = parse_media_segments(
            "#EXTM3U\n#EXTINF:1,\na.ts\n#EXT-X-DISCONTINUITY\n#EXTINF:1,\nb.ts\n#EXTINF:1,\nc.ts\n#EXT-X-DISCONTINUITY\n#EXTINF:1,\nd.ts\n",
            "https://x/i.m3u8",
        )
        .unwrap();
        assert_eq!(section_numbers(&playlist.media_segments), vec![0, 1, 1, 2]);
    }

    #[test]
    fn str_to_iv_bytes_matches_java_big_integer_layout() {
        assert_eq!(str_to_iv_bytes("0x01").unwrap()[15], 1);
        assert!(str_to_iv_bytes("0x01").unwrap()[..15]
            .iter()
            .all(|&b| b == 0));
        let mut first = str_to_iv_bytes("0x00000000000000000000000000000001").unwrap();
        assert_eq!(first[15], 1);
        first = str_to_iv_bytes("0x80000000000000000000000000000001").unwrap();
        assert_eq!(first[0], 0x80);
        assert_eq!(first[15], 1);
        let long = str_to_iv_bytes("0x0100000000000000000000000000000002").unwrap();
        assert_eq!(long[0], 0);
        assert_eq!(long[15], 0x02);
        let mut minus_one = [0u8; 16];
        minus_one[15] = 0xff;
        assert_eq!(str_to_iv_bytes("-1").unwrap(), minus_one);
        assert_eq!(
            str_to_iv_bytes("zz").unwrap_err(),
            "Invalid IV: zz".to_string()
        );
    }

    #[test]
    fn chunk_temp_file_name_follows_upstream_pattern_and_extension() {
        let dir = temp_dir("name");
        let context = HlsTaskContext::new(5, vec![], dir.to_string_lossy(), "5.mp4", "https://x");
        let plain = StreamingChunk::new(3, 0, "https://cdn/v/seg.m4s?token=1#t", "VIDEO");
        assert!(chunk_temp_file_name(&context, &plain).ends_with("temp-3.tmp..m4s"));
        let enc = StreamingChunk::new(3, 0, "https://cdn/v/seg.m4s?token=1#t", "VIDEO")
            .with_encrypted(true);
        assert!(chunk_temp_file_name(&context, &enc).ends_with("temp-3.tmp..m4s.enc"));
        let noext = StreamingChunk::new(4, 0, "https://cdn/v/segment?x=1.2", "VIDEO");
        assert!(chunk_temp_file_name(&context, &noext).ends_with("temp-4.tmp."));
    }

    #[test]
    fn make_context_restores_saved_state_or_starts_fresh() {
        let dir = temp_dir("make-context");
        let config = dir.to_string_lossy().into_owned();
        let spec = HlsTaskSpec {
            id: 21,
            temp_dir: dir.to_string_lossy().into_owned(),
            url: "https://x/i.m3u8".into(),
            audio_url: Some("https://x/a.m3u8".into()),
            audio_only: true,
            independent: true,
            headers: Some(HeaderMap::from([("X-A".into(), "1".into())])),
            cookie: Some("c=1".into()),
            subtitle_playlist_url: None,
        };
        let fresh = make_hls_context(&spec, &config);
        assert_eq!(fresh.temp_file_name, "21.mp4");
        assert_eq!(fresh.audio_url.as_deref(), Some("https://x/a.m3u8"));
        assert!(fresh.audio_only);
        assert!(fresh.independent.load(Ordering::SeqCst));
        assert_eq!(fresh.cookie.as_deref(), Some("c=1"));
        let mut saved = make_hls_context(&spec, &config);
        saved.completed.store(true, Ordering::SeqCst);
        crate::engines::xdm::state::save_hls_state(&saved, &config).unwrap();
        let restored = make_hls_context(&spec, &config);
        assert!(restored.completed.load(Ordering::SeqCst));
    }

    #[test]
    fn init_download_builds_video_audio_and_subtitle_chunks_and_keys() {
        let dir = temp_dir("init-all");
        let config = dir.to_string_lossy().into_owned();
        let spec = HlsTaskSpec {
            id: 22,
            temp_dir: config.clone(),
            url: "https://cdn/video/index.m3u8".into(),
            audio_url: Some("https://cdn/audio/index.m3u8".into()),
            audio_only: false,
            independent: false,
            headers: None,
            cookie: Some("sid=1".into()),
            subtitle_playlist_url: Some("https://cdn/subs/en.m3u8".into()),
        };
        let video = b"#EXTM3U\n#EXT-X-INDEPENDENT-SEGMENTS\n#EXT-X-KEY:METHOD=AES-128,URI=\"https://cdn/key\",IV=0x01\n#EXTINF:4.0,\n#EXT-X-DISCONTINUITY\nseg0.ts\n#EXTINF:2.0,\nseg1.ts\n".to_vec();
        let audio = b"#EXTM3U\n#EXTINF:6.0,\na0.aac\n".to_vec();
        let subs = b"#EXTM3U\n#EXTINF:6.0,\nen0.vtt\n".to_vec();
        let client = FakeClient::new(vec![
            (spec.url.clone(), 200, video),
            ("https://cdn/audio/index.m3u8".into(), 200, audio),
            ("https://cdn/subs/en.m3u8".into(), 200, subs),
            ("https://cdn/key".into(), 200, KEY.to_vec()),
        ]);
        let mut context = make_hls_context(&spec, &config);
        let stop = AtomicBool::new(false);
        let outcome = init_hls_download(
            &mut context,
            &client,
            &config,
            2,
            fast_timings(),
            &stop,
            spec.subtitle_playlist_url.as_deref(),
        )
        .unwrap();
        assert_eq!(outcome.info.id, 22);
        assert_eq!(outcome.info.video_ext, ".mp4");
        assert!(!outcome.info.is_redirect);
        assert_eq!(outcome.key_cache.get("https://cdn/key").unwrap(), &KEY);
        assert_eq!(
            HlsKeyStore::load(22, &config)
                .get("https://cdn/key")
                .unwrap(),
            &KEY
        );
        assert!(context.has_separate_streams.load(Ordering::SeqCst));
        assert!(context.independent.load(Ordering::SeqCst));
        assert!(context.encrypted.load(Ordering::SeqCst));
        assert!(context.discontinuous.load(Ordering::SeqCst));
        assert_eq!(context.chunks.len(), 4);
        assert_eq!(context.chunks[0].tag, "VIDEO");
        assert_eq!(context.chunks[0].sequence, 0);
        assert_eq!(context.chunks[0].byte_range, None);
        assert_eq!(context.chunks[0].discontinuity, 1);
        assert!(context.chunks[0].is_encrypted());
        assert_eq!(context.chunks[0].duration, 4.0);
        assert_eq!(context.chunks[1].sequence, 1);
        assert_eq!(context.chunks[1].discontinuity, 1);
        assert_eq!(context.chunks[2].tag, "AUDIO");
        assert_eq!(context.chunks[2].sequence, 2);
        assert_eq!(context.chunks[2].url, "https://cdn/audio/a0.aac");
        assert_eq!(context.chunks[3].tag, SUBS_TAG);
        assert_eq!(context.chunks[3].sequence, 3);
        assert!(!context.chunks[3].is_encrypted());
        assert_eq!(context.chunks[3].url, "https://cdn/subs/en0.vtt");
        assert_eq!(context.chunks[0].status(), ChunkStatus::Ready);
        assert_eq!(client.requests.lock().unwrap().len(), 4);
    }

    #[test]
    fn init_download_prefers_finished_captured_playlist_and_falls_back_when_fetch_fails() {
        let dir = temp_dir("captured");
        let config = dir.to_string_lossy().into_owned();
        let spec = make_spec(23, &dir);
        let client = FakeClient::new(vec![(spec.url.clone(), 404, Vec::new())]);
        let mut playlists = BTreeMap::new();
        playlists.insert(
            spec.url.clone(),
            b"#EXTM3U\n#EXTINF:1,\nsaved.ts\n#EXT-X-ENDLIST\n".to_vec(),
        );
        HlsPlaylistStore::save(23, &config, &playlists).unwrap();
        let mut context = make_hls_context(&spec, &config);
        let stop = AtomicBool::new(false);
        let outcome = init_hls_download(
            &mut context,
            &client,
            &config,
            2,
            fast_timings(),
            &stop,
            None,
        )
        .unwrap();
        assert_eq!(outcome.info.id, 23);
        assert_eq!(context.chunks.len(), 1);
        assert_eq!(
            context.chunks[0].url,
            "https://cdn.example.com/video/saved.ts"
        );
        assert!(client.requests.lock().unwrap().is_empty());

        // 未结束（live）的捕获文本仍尝试抓取；抓取失败时退回捕获文本。
        let mut live_playlists = BTreeMap::new();
        live_playlists.insert(spec.url.clone(), b"#EXTM3U\n#EXTINF:1,\nlive.ts\n".to_vec());
        HlsPlaylistStore::save(24, &config, &live_playlists).unwrap();
        let mut live_spec = spec.clone();
        live_spec.id = 24;
        let mut live_context = make_hls_context(&live_spec, &config);
        let outcome = init_hls_download(
            &mut live_context,
            &client,
            &config,
            2,
            fast_timings(),
            &stop,
            None,
        )
        .unwrap();
        assert_eq!(outcome.info.id, 24);
        assert_eq!(
            live_context.chunks[0].url,
            "https://cdn.example.com/video/live.ts"
        );
        assert_eq!(client.requests.lock().unwrap().len(), 1);
    }

    #[test]
    fn init_download_ignores_missing_or_encrypted_subtitle_but_keeps_video() {
        let dir = temp_dir("subs-missing");
        let config = dir.to_string_lossy().into_owned();
        let spec = HlsTaskSpec {
            subtitle_playlist_url: Some("https://cdn/subs/missing.m3u8".into()),
            ..make_spec(25, &dir)
        };
        let client = FakeClient::new(vec![
            (
                spec.url.clone(),
                200,
                b"#EXTM3U\n#EXTINF:1,\nv.ts\n".to_vec(),
            ),
            ("https://cdn/subs/missing.m3u8".into(), 404, Vec::new()),
        ]);
        let mut context = make_hls_context(&spec, &config);
        let stop = AtomicBool::new(false);
        let outcome = init_hls_download(
            &mut context,
            &client,
            &config,
            2,
            fast_timings(),
            &stop,
            spec.subtitle_playlist_url.as_deref(),
        )
        .unwrap();
        assert_eq!(outcome.info.id, 25);
        assert_eq!(context.chunks.len(), 1);
        assert_eq!(context.chunks[0].tag, "VIDEO");

        // 加密字幕清单被丢弃。
        let spec = HlsTaskSpec {
            subtitle_playlist_url: Some("https://cdn/subs/enc.m3u8".into()),
            ..make_spec(26, &dir)
        };
        let client = FakeClient::new(vec![
            (
                spec.url.clone(),
                200,
                b"#EXTM3U\n#EXTINF:1,\nv.ts\n".to_vec(),
            ),
            (
                "https://cdn/subs/enc.m3u8".into(),
                200,
                b"#EXTM3U\n#EXT-X-KEY:METHOD=AES-128,URI=\"https://cdn/k\"\n#EXTINF:1,\ns.vtt\n"
                    .to_vec(),
            ),
        ]);
        let mut context = make_hls_context(&spec, &config);
        init_hls_download(
            &mut context,
            &client,
            &config,
            2,
            fast_timings(),
            &stop,
            spec.subtitle_playlist_url.as_deref(),
        )
        .unwrap();
        assert_eq!(context.chunks.len(), 1);
    }

    #[test]
    fn init_download_reports_invalid_response_and_invalid_key_size() {
        let dir = temp_dir("errors");
        let config = dir.to_string_lossy().into_owned();
        let stop = AtomicBool::new(false);

        // 404 视为明确拒绝，不重试。
        let spec = make_spec(27, &dir);
        let client = FakeClient::new(vec![(spec.url.clone(), 404, Vec::new())]);
        let mut context = make_hls_context(&spec, &config);
        assert_eq!(
            init_hls_download(
                &mut context,
                &client,
                &config,
                2,
                fast_timings(),
                &stop,
                None
            )
            .unwrap_err(),
            HlsInitError::InvalidResponse
        );
        assert_eq!(client.requests.lock().unwrap().len(), 1);

        // 密钥返回错误大小 -> Failed(InvalidResponse)，且不缓存。
        let spec = make_spec(28, &dir);
        let client = FakeClient::new(vec![
            (
                spec.url.clone(),
                200,
                b"#EXTM3U\n#EXT-X-KEY:METHOD=AES-128,URI=\"https://cdn/key\"\n#EXTINF:1,\nv.ts\n"
                    .to_vec(),
            ),
            ("https://cdn/key".into(), 200, vec![1, 2, 3]),
        ]);
        let mut context = make_hls_context(&spec, &config);
        assert_eq!(
            init_hls_download(
                &mut context,
                &client,
                &config,
                2,
                fast_timings(),
                &stop,
                None
            )
            .unwrap_err(),
            HlsInitError::InvalidResponse
        );
        assert!(HlsKeyStore::load(28, &config).is_empty());
    }

    #[test]
    fn decrypt_and_post_process_removes_keys_and_enc_files() {
        let dir = temp_dir("decrypt");
        let config = dir.to_string_lossy().into_owned();
        let spec = make_spec(29, &dir);
        let mut context = make_hls_context(&spec, &config);
        let plain = b"hello decrypted hls segment payload".to_vec();
        let iv_text = "0x00000000000000000000000000000001";
        let iv = str_to_iv_bytes(iv_text).unwrap();
        let cipher = encrypt(&plain, &KEY, &iv);
        let chunk = Arc::new(
            StreamingChunk::new(7, 0, "https://cdn/seg.ts", "VIDEO")
                .with_key(Some("https://cdn/key".into()), Some(iv_text.into()))
                .with_encrypted(true)
                .with_duration(1.5),
        );
        let enc_path = chunk_temp_file_name(&context, &chunk);
        assert!(enc_path.ends_with(".enc"));
        fs::write(&enc_path, &cipher).unwrap();
        context.chunks.push(Arc::clone(&chunk));
        context.encrypted.store(true, Ordering::SeqCst);
        let mut cache = BTreeMap::new();
        cache.insert("https://cdn/key".to_string(), KEY.to_vec());
        HlsKeyStore::save(29, &config, &cache).unwrap();
        let stop = AtomicBool::new(false);
        let mut saved = false;
        let mut save_context = |_ctx: &HlsTaskContext| saved = true;
        post_process_chunks(&context, &mut cache, &config, &stop, &mut save_context).unwrap();
        assert!(saved);
        assert!(!chunk.is_encrypted());
        let dec_path = enc_path.strip_suffix(".enc").unwrap();
        assert_eq!(fs::read(dec_path).unwrap(), plain);
        assert!(!PathBuf::from(&enc_path).exists());
        assert!(HlsKeyStore::load(29, &config).is_empty());
    }

    #[test]
    fn post_process_loads_saved_keys_and_errors_on_missing_key() {
        let dir = temp_dir("decrypt-missing");
        let config = dir.to_string_lossy().into_owned();
        let spec = make_spec(30, &dir);
        let mut context = make_hls_context(&spec, &config);
        let chunk = Arc::new(
            StreamingChunk::new(8, 0, "https://cdn/seg.ts", "VIDEO")
                .with_key(Some("https://cdn/missing".into()), Some("0x01".into()))
                .with_encrypted(true),
        );
        context.chunks.push(Arc::clone(&chunk));
        context.encrypted.store(true, Ordering::SeqCst);
        let mut cache = BTreeMap::new();
        let stop = AtomicBool::new(false);
        let mut save_context = |_ctx: &HlsTaskContext| {};
        let error = post_process_chunks(&context, &mut cache, &config, &stop, &mut save_context)
            .unwrap_err();
        assert_eq!(
            error,
            HlsPostProcessError::Decryption("Key missing for https://cdn/missing".into())
        );
        assert!(chunk.is_encrypted());
    }

    #[test]
    fn unique_chunk_ids_do_not_repeat() {
        let mut seen = std::collections::HashSet::new();
        for _ in 0..1000 {
            assert!(seen.insert(unique_chunk_id()));
        }
        let _ = AtomicUsize::new(0);
    }
}
