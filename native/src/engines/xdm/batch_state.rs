//! 逐行移植自 XDM `downloaders/web/batch/BatchStateSaver.kt`：批量任务续传状态
//! `<id>.state` 的大端二进制读写与事务保存。
//!
//! 上游：XDM https://github.com/subhra74/xdm
//! Copyright 2026 Subhra Das Gupta
//! SPDX-License-Identifier: GPL-3.0-or-later WITH AdditionRef-XDM-Android-Official-Store-Builds
//! 本项目按 AGPL-3.0-or-later 兼容方式并入，保留上游版权与许可声明。

use std::io::{self, Cursor, Read, Write};
use std::sync::atomic::Ordering;
use std::sync::Arc;

use super::batch_models::{BatchFile, BatchTaskContext};
use super::binary_io::{
    read_long_string, read_nullable_long_string, read_transacted, write_long_string,
    write_nullable_long_string, write_transacted,
};
use super::models::ChunkStatus;
use super::retry::DownloadError;

/// 上游 `TRACKS_TAIL = 0x584D5654`（`"XMVT"`）：逐文件记录之后的合并轨道尾段标记。
pub const TRACKS_TAIL: i32 = 0x584D5654;

fn write_track<W: Write>(track: &BatchFile, out: &mut W) -> io::Result<()> {
    write_long_string(out, &format!("{:?}", track.status()))?;
    out.write_all(&track.downloaded.load(Ordering::SeqCst).to_be_bytes())?;
    out.write_all(&track.length.load(Ordering::SeqCst).to_be_bytes())?;
    let error = track.error().map(|error| format!("{error:?}"));
    write_nullable_long_string(out, error.as_deref())
}

fn parse_chunk_status(value: &str) -> io::Result<ChunkStatus> {
    match value {
        "Finished" => Ok(ChunkStatus::Finished),
        "Downloading" => Ok(ChunkStatus::Downloading),
        "Failed" => Ok(ChunkStatus::Failed),
        "Cancelled" => Ok(ChunkStatus::Cancelled),
        "Ready" => Ok(ChunkStatus::Ready),
        "Skipped" => Ok(ChunkStatus::Skipped),
        other => Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("unknown ChunkStatus: {other}"),
        )),
    }
}

/// 上游 `runCatching { DownloadError.valueOf(it) }.getOrNull()`：未知错误名按 None 处理。
fn parse_download_error(value: Option<String>) -> Option<DownloadError> {
    let value = value?;
    match value.as_str() {
        "NetworkError" => Some(DownloadError::NetworkError),
        "InvalidResponse" => Some(DownloadError::InvalidResponse),
        "SessionExpired" => Some(DownloadError::SessionExpired),
        "LinkExpired" => Some(DownloadError::LinkExpired),
        "DiskSpaceError" => Some(DownloadError::DiskSpaceError),
        "InternalError" => Some(DownloadError::InternalError),
        "ResumeNotSupported" => Some(DownloadError::ResumeNotSupported),
        "MuxError" => Some(DownloadError::MuxError),
        "TlsError" => Some(DownloadError::TlsError),
        "DecryptionError" => Some(DownloadError::DecryptionError),
        "OutputWriteError" => Some(DownloadError::OutputWriteError),
        "Cancelled" => Some(DownloadError::Cancelled),
        "ServerBusy" => Some(DownloadError::ServerBusy),
        _ => None,
    }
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

fn read_track<R: Read>(index: i32, r: &mut R) -> io::Result<BatchFile> {
    let status = parse_chunk_status(&read_long_string(r)?)?;
    let downloaded = read_i64(r)?;
    let length = read_i64(r)?;
    let error = parse_download_error(read_nullable_long_string(r)?);
    Ok(BatchFile::with_values(
        index, status, downloaded, length, None, error,
    ))
}

fn write_batch_context<W: Write>(context: &BatchTaskContext, out: &mut W) -> io::Result<()> {
    out.write_all(&context.id.to_be_bytes())?;
    write_long_string(out, &context.batch_folder)?;
    out.write_all(&(context.files.len() as i32).to_be_bytes())?;
    for file in &context.files {
        out.write_all(&file.index.to_be_bytes())?;
        write_long_string(out, &format!("{:?}", file.status()))?;
        out.write_all(&file.downloaded.load(Ordering::SeqCst).to_be_bytes())?;
        out.write_all(&file.length.load(Ordering::SeqCst).to_be_bytes())?;
        let final_name = file.final_name();
        write_nullable_long_string(out, final_name.as_deref())?;
        let error = file.error().map(|error| format!("{error:?}"));
        write_nullable_long_string(out, error.as_deref())?;
    }
    let merged: Vec<&Arc<BatchFile>> = context.files.iter().filter(|file| file.merged()).collect();
    if !merged.is_empty() {
        out.write_all(&TRACKS_TAIL.to_be_bytes())?;
        out.write_all(&(merged.len() as i32).to_be_bytes())?;
        for file in merged {
            out.write_all(&file.index.to_be_bytes())?;
            let video = file.video().ok_or_else(|| {
                io::Error::new(
                    io::ErrorKind::InvalidData,
                    "merged item missing video track",
                )
            })?;
            let audio = file.audio().ok_or_else(|| {
                io::Error::new(
                    io::ErrorKind::InvalidData,
                    "merged item missing audio track",
                )
            })?;
            write_track(&video, out)?;
            write_track(&audio, out)?;
        }
    }
    Ok(())
}

fn remaining(cursor: &Cursor<Vec<u8>>) -> usize {
    cursor
        .get_ref()
        .len()
        .saturating_sub(cursor.position() as usize)
}

fn read_batch_context(cursor: &mut Cursor<Vec<u8>>) -> io::Result<BatchTaskContext> {
    let id = read_i64(cursor)?;
    let folder = read_long_string(cursor)?;
    let count = read_i32(cursor)?;
    if count < 0 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("negative file count: {count}"),
        ));
    }
    let mut files: Vec<Arc<BatchFile>> = Vec::with_capacity(count as usize);
    for _ in 0..count {
        let index = read_i32(cursor)?;
        let status = parse_chunk_status(&read_long_string(cursor)?)?;
        let downloaded = read_i64(cursor)?;
        let length = read_i64(cursor)?;
        let final_name = read_nullable_long_string(cursor)?;
        let error = parse_download_error(read_nullable_long_string(cursor)?);
        files.push(Arc::new(BatchFile::with_values(
            index, status, downloaded, length, final_name, error,
        )));
    }
    if remaining(cursor) >= 4 {
        let marker = read_i32(cursor)?;
        if marker == TRACKS_TAIL {
            let merged_count = read_i32(cursor)?;
            for _ in 0..merged_count {
                let index = read_i32(cursor)?;
                let video = Arc::new(read_track(index, cursor)?);
                let audio = Arc::new(read_track(index, cursor)?);
                if let Some(file) = files.get(index as usize) {
                    file.set_tracks(video, audio);
                }
            }
        }
    }
    Ok(BatchTaskContext {
        id,
        batch_folder: folder,
        files,
    })
}

/// 上游 `saveBatchState(context, configDir)`：事务写 `<id>.state`（仅所有者可读写）。
pub fn save_batch_state(context: &BatchTaskContext, config_dir: &str) -> io::Result<()> {
    write_transacted(&format!("{}.state", context.id), config_dir, true, |out| {
        write_batch_context(context, out)
    })
}

/// 上游 `loadBatchState(id, configDir)`：读取并重置保存时正在下载的条目（含轨道）为 Ready；
/// 尾部标记 `TRACKS_TAIL` 仅在存在时读取，兼容没有合并轨道的旧状态。
pub fn load_batch_state(id: i64, config_dir: &str) -> io::Result<BatchTaskContext> {
    let context = read_transacted(&format!("{id}.state"), config_dir, read_batch_context)?;
    for file in &context.files {
        let mut all = Vec::with_capacity(3);
        all.push(file.clone());
        all.extend(file.tracks());
        for entry in all {
            entry.compare_and_set_status(ChunkStatus::Downloading, ChunkStatus::Ready);
        }
    }
    Ok(context)
}

/// 测试辅助：把上下文编码为字节（不含 `XDM-END!` 尾部）。
#[cfg(test)]
fn encode_context(context: &BatchTaskContext) -> Vec<u8> {
    let mut bytes = Vec::new();
    write_batch_context(context, &mut bytes).unwrap();
    bytes
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::path::PathBuf;
    use std::sync::atomic::AtomicU64;

    fn temp_dir(tag: &str) -> PathBuf {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let dir = std::env::temp_dir().join(format!(
            "qwget-xdm-batch-state-{}-{}-{}",
            tag,
            std::process::id(),
            NEXT.fetch_add(1, Ordering::SeqCst)
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn sample_context() -> BatchTaskContext {
        let plain = Arc::new(BatchFile::with_values(
            0,
            ChunkStatus::Finished,
            128,
            128,
            Some("a.bin".into()),
            None,
        ));
        let merged = Arc::new(BatchFile::new(1));
        merged.set_status(ChunkStatus::Downloading);
        merged.downloaded.store(40, Ordering::SeqCst);
        merged.length.store(100, Ordering::SeqCst);
        merged.set_final_name(Some("movie.mp4".into()));
        merged.set_error(Some(DownloadError::NetworkError));
        let video = Arc::new(BatchFile::with_values(
            1,
            ChunkStatus::Finished,
            60,
            60,
            None,
            None,
        ));
        let audio = Arc::new(BatchFile::with_values(
            1,
            ChunkStatus::Downloading,
            10,
            40,
            None,
            Some(DownloadError::TlsError),
        ));
        merged.set_tracks(video, audio);
        BatchTaskContext {
            id: 9,
            batch_folder: "/downloads/batch".into(),
            files: vec![plain, merged],
        }
    }

    #[test]
    fn binary_layout_matches_data_output_stream_and_includes_tracks_tail() {
        let context = sample_context();
        let bytes = encode_context(&context);
        let mut cursor = Cursor::new(bytes);
        assert_eq!(read_i64(&mut cursor).unwrap(), 9);
        assert_eq!(read_long_string(&mut cursor).unwrap(), "/downloads/batch");
        assert_eq!(read_i32(&mut cursor).unwrap(), 2);
        assert_eq!(read_i32(&mut cursor).unwrap(), 0);
        assert_eq!(read_long_string(&mut cursor).unwrap(), "Finished");
        assert_eq!(read_i64(&mut cursor).unwrap(), 128);
        assert_eq!(read_i64(&mut cursor).unwrap(), 128);
        assert_eq!(
            read_nullable_long_string(&mut cursor).unwrap().as_deref(),
            Some("a.bin")
        );
        assert_eq!(read_nullable_long_string(&mut cursor).unwrap(), None);
        assert_eq!(read_i32(&mut cursor).unwrap(), 1);
        assert_eq!(read_long_string(&mut cursor).unwrap(), "Downloading");
        assert_eq!(read_i64(&mut cursor).unwrap(), 40);
        assert_eq!(read_i64(&mut cursor).unwrap(), 100);
        assert_eq!(
            read_nullable_long_string(&mut cursor).unwrap().as_deref(),
            Some("movie.mp4")
        );
        assert_eq!(
            read_nullable_long_string(&mut cursor).unwrap().as_deref(),
            Some("NetworkError")
        );
        assert_eq!(read_i32(&mut cursor).unwrap(), TRACKS_TAIL);
        assert_eq!(read_i32(&mut cursor).unwrap(), 1);
        assert_eq!(read_i32(&mut cursor).unwrap(), 1);
        let video = read_track(1, &mut cursor).unwrap();
        let audio = read_track(1, &mut cursor).unwrap();
        assert_eq!(video.status(), ChunkStatus::Finished);
        assert_eq!(audio.error(), Some(DownloadError::TlsError));
        assert_eq!(remaining(&cursor), 0);
    }

    #[test]
    fn save_and_load_roundtrip_resets_downloading_entries_and_tracks() {
        let dir = temp_dir("roundtrip");
        let folder = dir.to_string_lossy().into_owned();
        let context = sample_context();
        save_batch_state(&context, &folder).unwrap();
        let loaded = load_batch_state(9, &folder).unwrap();
        assert_eq!(loaded.id, 9);
        assert_eq!(loaded.batch_folder, "/downloads/batch");
        assert_eq!(loaded.files.len(), 2);
        assert_eq!(loaded.files[0].status(), ChunkStatus::Finished);
        assert_eq!(loaded.files[0].final_name().as_deref(), Some("a.bin"));
        assert_eq!(loaded.files[1].status(), ChunkStatus::Ready);
        assert_eq!(loaded.files[1].error(), Some(DownloadError::NetworkError));
        assert_eq!(loaded.files[1].bytes(), 70);
        assert_eq!(loaded.files[1].size(), 100);
        let video = loaded.files[1].video().unwrap();
        let audio = loaded.files[1].audio().unwrap();
        assert_eq!(video.status(), ChunkStatus::Finished);
        assert_eq!(audio.status(), ChunkStatus::Ready);
        assert_eq!(audio.error(), Some(DownloadError::TlsError));
        assert_eq!(loaded.finished_count(), 1);
        assert_eq!(loaded.failed_count(), 0);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn old_state_without_tracks_tail_still_loads_and_ignores_unknown_error_names() {
        let dir = temp_dir("old");
        let folder = dir.to_string_lossy().into_owned();
        let mut bytes = Vec::new();
        bytes.extend_from_slice(&5i64.to_be_bytes());
        write_long_string(&mut bytes, "/out").unwrap();
        bytes.extend_from_slice(&1i32.to_be_bytes());
        bytes.extend_from_slice(&0i32.to_be_bytes());
        write_long_string(&mut bytes, "Failed").unwrap();
        bytes.extend_from_slice(&7i64.to_be_bytes());
        bytes.extend_from_slice(&(-1i64).to_be_bytes());
        write_nullable_long_string(&mut bytes, None).unwrap();
        write_nullable_long_string(&mut bytes, Some("LegacyBoom")).unwrap();
        let mut cursor = Cursor::new(bytes);
        let context = read_batch_context(&mut cursor).unwrap();
        assert_eq!(context.files[0].status(), ChunkStatus::Failed);
        assert_eq!(context.files[0].error(), None);
        assert_eq!(context.files[0].final_name(), None);
        // 尾部没有标记也不影响读取；保存路径按 id 命名。
        write_transacted("5.state", &folder, true, |_out| Ok(())).unwrap();
        assert!(dir.join("5.state").is_file());
        let _ = fs::remove_dir_all(&dir);
    }
}
