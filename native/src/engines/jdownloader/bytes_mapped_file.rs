//! 逐行移植自 JDownloader 2 `src/jd/plugins/download/SparseFile.java`、
//! `src/jd/plugins/download/raf/BytesMappedFile.java` 与
//! `src/jd/plugins/download/raf/BytesMappedFileManager.java`：
//! 稀疏文件创建、`BytesMappedFile` 锁/打开/关闭/回调/跳过已标记字节的 flush/`flushed` 回调与
//! 上游 `ioException` 覆盖 quirk、`BytesMappedFileManager` 打开文件表、`.jdresume` 命名与
//! JSON 存取（`name`/`finalSize`/`markedAreas`）、文件长度与标记不一致时重置 map、`.bac` 安全写。
//! 上游 Copyright (C) 2009 JD-Team support@jdownloader.org（GPL-3.0，按 AGPL-3.0-or-later 兼容移植）。
//! 未移植：AppWork `IO.secureWrite` 全部平台 fsync/重试细节之外的日志；Windows 稀疏文件属性
//! （`FSCTL_SET_SPARSE`，当前与 Java NIO 失败的容错路径一致，仅创建文件）。

use std::collections::HashMap;
use std::ffi::OsString;
use std::fs::{self, OpenOptions};
use std::io::{self, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use md5::Digest;
use serde::{Deserialize, Serialize};

use super::bytes_map::{BytesMapError, FileBytesMap, FileBytesMapView};
use super::file_bytes_cache::FileBytesCacheFlusher;
use super::link_info::get_extension;

/// 对应 `SparseFile.createSparseFile(File file)`：文件不存在时以 CREATE_NEW 创建空文件并返回 true，
/// 已存在返回 false；其他创建错误以 `io::Error` 返回（对应上游 IllegalArgumentException -> IOException）。
pub fn create_sparse_file(file: &Path) -> io::Result<bool> {
    if file.exists() {
        return Ok(false);
    }
    let created = OpenOptions::new().write(true).create_new(true).open(file);
    match created {
        Ok(handle) => {
            drop(handle);
            Ok(true)
        }
        Err(err) if err.kind() == io::ErrorKind::AlreadyExists => Err(err),
        Err(err) => Err(err),
    }
}

/// 对应 `BytesMappedFile` 构造器抛出的 `IllegalStateException`。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BytesMappedFileError {
    message: String,
}

impl std::fmt::Display for BytesMappedFileError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for BytesMappedFileError {}

/// 对应 `BytesMappedFile.BytesMappedFileCallback`。
pub trait BytesMappedFileCallback: Send + Sync {
    fn on_flush(&self, bytes_mapped_file: &BytesMappedFile, io_exception: Option<&io::Error>);
}

type BytesMappedFileFlushHook = Arc<dyn Fn(&BytesMappedFile) -> io::Result<()> + Send + Sync>;

/// 对应 `BytesMappedFile implements FileBytesCacheFlusher`。
pub struct BytesMappedFile {
    file: PathBuf,
    bytes_map: FileBytesMap,
    raf: Option<fs::File>,
    callbacks: Vec<Arc<dyn BytesMappedFileCallback>>,
    locks: u32,
    io_exception: Option<io::Error>,
    flush_flag: bool,
    try_sparse: bool,
    on_flushed_hook: Option<BytesMappedFileFlushHook>,
}

impl BytesMappedFile {
    /// 对应 `BytesMappedFile(File file)`。
    pub fn new(file: impl Into<PathBuf>) -> Result<Self, BytesMappedFileError> {
        Self::with_sparse(file, true)
    }

    /// 对应 `BytesMappedFile(File file, boolean trySparse)`。
    pub fn with_sparse(
        file: impl Into<PathBuf>,
        try_sparse: bool,
    ) -> Result<Self, BytesMappedFileError> {
        Self::with_map(file, FileBytesMap::new(), try_sparse)
    }

    /// 对应 `BytesMappedFile(File file, FileBytesMap fileBytesMap, boolean trySparse)`：
    /// 若实际文件长度小于已标记字节数，或大于已知最终大小，抛出非法状态错误。
    pub fn with_map(
        file: impl Into<PathBuf>,
        bytes_map: FileBytesMap,
        try_sparse: bool,
    ) -> Result<Self, BytesMappedFileError> {
        let file = file.into();
        let file_size = fs::metadata(&file)
            .map(|meta| meta.len() as i64)
            .unwrap_or(0);
        let final_file_size = bytes_map.final_size();
        let marked_bytes = bytes_map.get_marked_bytes();
        if file_size < marked_bytes || final_file_size >= 0 && file_size > final_file_size {
            return Err(BytesMappedFileError {
                message: format!(
                    "File:{}|Length:{}|FileBytesMap:{:?}",
                    file.display(),
                    file_size,
                    bytes_map
                ),
            });
        }
        Ok(Self {
            file,
            bytes_map,
            raf: None,
            callbacks: Vec::new(),
            locks: 0,
            io_exception: None,
            flush_flag: false,
            try_sparse,
            on_flushed_hook: None,
        })
    }

    /// 测试/管理器注入：对应上游匿名子类覆盖 `onFlushed()`。
    pub fn set_on_flushed_hook(&mut self, hook: Option<BytesMappedFileFlushHook>) {
        self.on_flushed_hook = hook;
    }

    /// 对应 `synchronized void lock()`。
    pub fn lock(&mut self) {
        self.locks = self.locks.saturating_add(1);
    }

    /// 对应 `synchronized boolean unlock()`。
    pub fn unlock(&mut self) -> bool {
        if self.locks > 0 {
            self.locks -= 1;
            true
        } else {
            false
        }
    }

    /// 对应 `synchronized boolean open(BytesMappedFileCallback callback)`：
    /// 已打开时仅追加回调并返回 false；首次打开时可选创建稀疏文件并以 rw 创建/打开。
    pub fn open(&mut self, callback: Arc<dyn BytesMappedFileCallback>) -> io::Result<bool> {
        if self.raf.is_none() {
            if self.try_sparse {
                let _ = create_sparse_file(&self.file);
            }
            let raf = OpenOptions::new()
                .read(true)
                .write(true)
                .create(true)
                .open(&self.file)?;
            self.raf = Some(raf);
            self.callbacks.push(callback);
            Ok(true)
        } else {
            self.callbacks.push(callback);
            Ok(false)
        }
    }

    /// 对应 `synchronized boolean isOpen()`。
    pub fn is_open(&self) -> bool {
        self.raf.is_some() && !self.callbacks.is_empty()
    }

    /// 对应 `synchronized boolean isLocked()`。
    pub fn is_locked(&self) -> bool {
        self.locks > 0
    }

    /// 对应 `getFile()`。
    pub fn get_file(&self) -> &Path {
        &self.file
    }

    /// 对应 `getFileBytesMap()`。
    pub fn get_file_bytes_map(&self) -> &FileBytesMap {
        &self.bytes_map
    }

    /// 对应 `getFileBytesMap()` 的可变访问（上游直接返回同一对象）。
    pub fn get_file_bytes_map_mut(&mut self) -> &mut FileBytesMap {
        &mut self.bytes_map
    }

    /// 对应 `synchronized boolean close(BytesMappedFileCallback callback)`：
    /// 移除首个同一回调对象；回调为空时 `force(true)` 并关闭文件，重置 `ioException` 与 `raf`。
    pub fn close(&mut self, callback: &Arc<dyn BytesMappedFileCallback>) -> io::Result<bool> {
        let Some(index) = self
            .callbacks
            .iter()
            .position(|entry| Arc::ptr_eq(entry, callback))
        else {
            return Ok(false);
        };
        self.callbacks.remove(index);
        if !self.callbacks.is_empty() {
            return Ok(false);
        }
        let mut close_result = Ok(());
        if let Some(mut raf) = self.raf.take() {
            if let Err(err) = raf.sync_all() {
                close_result = Err(err);
            }
            drop(raf);
        }
        self.io_exception = None;
        self.raf = None;
        close_result.map(|_| true)
    }

    /// 对应 `synchronized void flushed()`。
    pub fn flushed(&mut self) {
        if self.raf.is_some() && self.flush_flag {
            if self.io_exception.is_none() {
                let mut sync_error: Option<io::Error> = None;
                if let Some(raf) = self.raf.as_mut() {
                    if let Err(err) = raf.sync_all() {
                        sync_error = Some(err);
                    }
                }
                if sync_error.is_none() {
                    if let Some(hook) = self.on_flushed_hook.clone() {
                        if let Err(err) = hook(self) {
                            sync_error = Some(err);
                        }
                    }
                }
                // 上游 catch (IOException e) { if (this.ioException != null) this.ioException = e; }
                // 的 quirk：此时 ioException 必然为 null，sync/onFlushed 的 IOException 不会写入。
                if let Some(err) = sync_error {
                    if self.io_exception.is_some() {
                        self.io_exception = Some(err);
                    }
                }
            }
            self.flush_flag = false;
            let callbacks = self.callbacks.clone();
            for callback in callbacks {
                callback.on_flush(self, self.io_exception.as_ref());
            }
        }
    }

    /// 对应 `synchronized void flush(byte[] writeCache, int writeCachePosition, int length, long fileWritePosition)`：
    /// 跳过 `FileBytesMap.skippable` 已标记前缀后写入剩余区间并标记；IO 错误存入 `io_exception`，
    /// `mark` 的长度/越界错误按上游未捕获运行时异常语义 panic（由 `FileBytesCache` 分组捕获）。
    pub fn flush(
        &mut self,
        write_cache: &[u8],
        write_cache_position: usize,
        length: usize,
        file_write_position: i64,
    ) {
        if self.raf.as_ref().is_none() || self.io_exception.is_some() {
            return;
        }
        let skippable = self.bytes_map.skippable(file_write_position, length as i64);
        if skippable < length as i64 {
            let cache_position = write_cache_position + skippable as usize;
            let write_length = length - skippable as usize;
            let file_position = file_write_position + skippable;
            let result = (|| -> io::Result<()> {
                if file_position < 0 {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidInput,
                        "Negative seek offset",
                    ));
                }
                let raf = self.raf.as_mut().expect("raf checked above");
                raf.seek(SeekFrom::Start(file_position as u64))?;
                raf.write_all(&write_cache[cache_position..cache_position + write_length])?;
                Ok(())
            })();
            if let Err(err) = result {
                self.io_exception = Some(err);
                return;
            }
            if let Err(err) = self.bytes_map.mark(file_position, write_length as i64) {
                panic!("{}", map_error_message(&err));
            }
            self.flush_flag = true;
        }
    }
}

fn map_error_message(error: &BytesMapError) -> String {
    error.to_string()
}

impl FileBytesCacheFlusher for Mutex<BytesMappedFile> {
    fn flush(
        &self,
        write_cache: &[u8],
        write_cache_position: usize,
        length: usize,
        file_write_position: i64,
    ) {
        self.lock().unwrap().flush(
            write_cache,
            write_cache_position,
            length,
            file_write_position,
        );
    }

    fn flushed(&self) {
        self.lock().unwrap().flushed();
    }
}

/// 对应 `BytesMappedFileManager.BytesMappedFileStorable` 的 `.jdresume` JSON 结构。
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
struct BytesMappedFileStorable {
    #[serde(rename = "markedAreas", default)]
    marked_areas: Option<Vec<[i64; 2]>>,
    #[serde(default)]
    name: Option<String>,
    #[serde(rename = "finalSize", default = "default_final_size")]
    final_size: i64,
}

fn default_final_size() -> i64 {
    -1
}

/// 对应 `BytesMappedFileManager`：打开文件表 + `.jdresume` 持久化。
pub struct BytesMappedFileManager {
    open_files: Mutex<HashMap<PathBuf, Arc<Mutex<BytesMappedFile>>>>,
    force_case_insensitive: bool,
}

static GLOBAL_MANAGER: OnceLock<BytesMappedFileManager> = OnceLock::new();

impl Default for BytesMappedFileManager {
    fn default() -> Self {
        Self::new()
    }
}

impl BytesMappedFileManager {
    pub fn new() -> Self {
        Self::with_case_insensitive(cfg!(windows))
    }

    /// 对应上游 `CrossSystem.isWindows() || DownloadWatchDog.isForceMirrorDetectionCaseInsensitive()`。
    pub fn with_case_insensitive(force_case_insensitive: bool) -> Self {
        Self {
            open_files: Mutex::new(HashMap::new()),
            force_case_insensitive,
        }
    }

    /// 对应 `BytesMappedFileManager.getInstance()`。
    pub fn global() -> &'static BytesMappedFileManager {
        GLOBAL_MANAGER.get_or_init(Self::new)
    }

    /// 对应 `static String getFileBytesMapID(String fileName)`；`case_insensitive` 对应
    /// Windows 或强制大小写不敏感时先将 `fileName` 英文小写，再计算长度与 MD5。
    /// 无扩展名时上游字符串拼接 `null` 得到 `.null.jdresume`。
    pub fn get_file_bytes_map_id(file_name: &str, case_insensitive: bool) -> String {
        let name = if case_insensitive {
            file_name.to_ascii_lowercase()
        } else {
            file_name.to_string()
        };
        let ext = get_extension(Some(&name)).unwrap_or_else(|| "null".to_string());
        let digest = md5::Md5::digest(name.as_bytes());
        let md5_hex: String = digest.iter().map(|byte| format!("{byte:02x}")).collect();
        let utf16_len = name.encode_utf16().count();
        format!("{utf16_len}-{md5_hex}.{ext}.jdresume")
    }

    /// 对应 `static File getMapFile(File file)`；按本管理器的大小写不敏感设置生成 sidecar 路径。
    pub fn get_map_file(&self, file: &Path) -> PathBuf {
        let file_name = file
            .file_name()
            .map(|name| name.to_string_lossy().to_string())
            .unwrap_or_default();
        let id = Self::get_file_bytes_map_id(&file_name, self.force_case_insensitive);
        match file.parent() {
            Some(parent) => parent.join(id),
            None => PathBuf::from(id),
        }
    }

    /// 对应 `synchronized FileBytesMapView getFileBytesMapView(File file)`。
    pub fn get_file_bytes_map_view(&self, file: &Path) -> io::Result<FileBytesMapView> {
        let map_file = self.get_map_file(file);
        let files = self.open_files.lock().unwrap();
        if let Some(ret) = files.get(&map_file) {
            let guard = ret.lock().unwrap();
            return Ok(guard.get_file_bytes_map().view());
        }
        drop(files);
        let map = self.read_file_bytes_map(file)?;
        Ok(map.view())
    }

    /// 对应 `synchronized BytesMappedFile get(File file)`。
    pub fn get(&self, file: &Path) -> Option<Arc<Mutex<BytesMappedFile>>> {
        let map_file = self.get_map_file(file);
        self.open_files.lock().unwrap().get(&map_file).cloned()
    }

    /// 对应 `synchronized BytesMappedFile lock(File file)`。
    pub fn lock(&self, file: &Path) -> io::Result<Arc<Mutex<BytesMappedFile>>> {
        let map_file = self.get_map_file(file);
        let ret = {
            let mut files = self.open_files.lock().unwrap();
            if let Some(ret) = files.get(&map_file) {
                Arc::clone(ret)
            } else {
                let ret = Self::create_entry(file, &map_file)?;
                files.insert(map_file, Arc::clone(&ret));
                ret
            }
        };
        ret.lock().unwrap().lock();
        Ok(ret)
    }

    /// 对应 `synchronized Boolean unlock(BytesMappedFile mappedFile)`：
    /// 找到表中对象并解锁；解锁后未打开且无锁则移除并返回 `Some(true)`，否则 `Some(false)`；
    /// 不在表中返回 `None`。
    pub fn unlock(&self, mapped_file: &Arc<Mutex<BytesMappedFile>>) -> io::Result<Option<bool>> {
        let file = mapped_file.lock().unwrap().get_file().to_path_buf();
        let map_file = self.get_map_file(&file);
        let mut files = self.open_files.lock().unwrap();
        let Some(ret) = files.get(&map_file) else {
            return Ok(None);
        };
        let mut guard = ret.lock().unwrap();
        if guard.unlock() && !guard.is_open() && !guard.is_locked() {
            drop(guard);
            files.remove(&map_file);
            return Ok(Some(true));
        }
        Ok(Some(false))
    }

    /// 对应 `synchronized BytesMappedFile open(BytesMappedFile mappedFile, BytesMappedFileCallback callback)`：
    /// 仅当传入对象与表中对象是同一对象时打开并返回该对象，否则返回 `None`。
    pub fn open(
        &self,
        mapped_file: &Arc<Mutex<BytesMappedFile>>,
        callback: Arc<dyn BytesMappedFileCallback>,
    ) -> io::Result<Option<Arc<Mutex<BytesMappedFile>>>> {
        let file = mapped_file.lock().unwrap().get_file().to_path_buf();
        let map_file = self.get_map_file(&file);
        let files = self.open_files.lock().unwrap();
        let Some(ret) = files.get(&map_file) else {
            return Ok(None);
        };
        if !Arc::ptr_eq(ret, mapped_file) {
            return Ok(None);
        }
        let ret = Arc::clone(ret);
        ret.lock().unwrap().open(callback)?;
        Ok(Some(ret))
    }

    /// 对应 `synchronized BytesMappedFile open(File file, BytesMappedFileCallback callback)`。
    pub fn open_file(
        &self,
        file: &Path,
        callback: Arc<dyn BytesMappedFileCallback>,
    ) -> io::Result<Arc<Mutex<BytesMappedFile>>> {
        let map_file = self.get_map_file(file);
        let ret = {
            let mut files = self.open_files.lock().unwrap();
            if let Some(ret) = files.get(&map_file) {
                Arc::clone(ret)
            } else {
                let ret = Self::create_entry(file, &map_file)?;
                files.insert(map_file, Arc::clone(&ret));
                ret
            }
        };
        ret.lock().unwrap().open(callback)?;
        Ok(ret)
    }

    /// 对应 `synchronized Boolean close(BytesMappedFile mappedFile, BytesMappedFileCallback callback)`：
    /// 关闭成功后若未加锁则从表中移除并返回 `Some(true)`，仍被使用或关闭失败返回 `Some(false)`，
    /// 不在表中返回 `None`。
    pub fn close(
        &self,
        mapped_file: &Arc<Mutex<BytesMappedFile>>,
        callback: &Arc<dyn BytesMappedFileCallback>,
    ) -> io::Result<Option<bool>> {
        let file = mapped_file.lock().unwrap().get_file().to_path_buf();
        let map_file = self.get_map_file(&file);
        let mut files = self.open_files.lock().unwrap();
        let Some(ret) = files.get(&map_file) else {
            return Ok(None);
        };
        let mut guard = ret.lock().unwrap();
        if guard.close(callback)? && !guard.is_locked() {
            drop(guard);
            files.remove(&map_file);
            return Ok(Some(true));
        }
        Ok(Some(false))
    }

    /// 对应 `synchronized void write(BytesMappedFile bytesMappedFile)`。
    pub fn write(&self, bytes_mapped_file: &BytesMappedFile) -> io::Result<()> {
        let map_file = self.get_map_file(bytes_mapped_file.get_file());
        Self::write_bytes_mapped_file(&map_file, bytes_mapped_file)
    }

    /// 对应 `protected FileBytesMap readFileBytesMap(File file)`。
    pub fn read_file_bytes_map(&self, file: &Path) -> io::Result<FileBytesMap> {
        let map_file = self.get_map_file(file);
        Self::read_file_bytes_map_at(&map_file)
    }

    fn create_entry(file: &Path, map_file: &Path) -> io::Result<Arc<Mutex<BytesMappedFile>>> {
        let mut map = Self::read_file_bytes_map_at(map_file)?;
        let file_size = fs::metadata(file)
            .map(|meta| meta.len() as i64)
            .unwrap_or(0);
        let final_file_size = map.final_size();
        let marked_bytes = map.get_marked_bytes();
        if file_size < marked_bytes || final_file_size >= 0 && file_size > final_file_size {
            // 上游记录 severe 日志 "PartFileReset:File:..."，随后重置 map。
            map.reset();
        }
        let mut mapped = BytesMappedFile::with_map(file, map, true)
            .map_err(|err| io::Error::new(io::ErrorKind::InvalidData, err.to_string()))?;
        let map_file_for_hook = map_file.to_path_buf();
        mapped.set_on_flushed_hook(Some(Arc::new(move |mapped_file: &BytesMappedFile| {
            Self::write_bytes_mapped_file(&map_file_for_hook, mapped_file)
        })));
        Ok(Arc::new(Mutex::new(mapped)))
    }

    fn read_file_bytes_map_at(map_file: &Path) -> io::Result<FileBytesMap> {
        let mut ret = FileBytesMap::new();
        if map_file.exists() {
            let bytes = fs::read(map_file)?;
            let text = String::from_utf8(bytes)
                .map_err(|err| io::Error::new(io::ErrorKind::InvalidData, err))?;
            let storable: BytesMappedFileStorable = serde_json::from_str(&text)
                .map_err(|err| io::Error::new(io::ErrorKind::InvalidData, err))?;
            let view = FileBytesMapView {
                final_size: storable.final_size,
                marked_areas: storable.marked_areas.unwrap_or_default(),
                marked: 0,
                size: 0,
            };
            ret.set_from_view(&view)
                .map_err(|err| io::Error::new(io::ErrorKind::InvalidData, err.to_string()))?;
        }
        Ok(ret)
    }

    fn write_bytes_mapped_file(
        map_file: &Path,
        bytes_mapped_file: &BytesMappedFile,
    ) -> io::Result<()> {
        let view = bytes_mapped_file.get_file_bytes_map().view();
        let storable = BytesMappedFileStorable {
            marked_areas: Some(view.marked_areas),
            name: bytes_mapped_file
                .get_file()
                .file_name()
                .map(|name| name.to_string_lossy().to_string()),
            final_size: view.final_size,
        };
        let bytes = serde_json::to_vec(&storable)
            .map_err(|err| io::Error::new(io::ErrorKind::InvalidData, err))?;
        secure_write(map_file, &bytes)
    }
}

/// 对应 AppWork `IO.secureWrite(final File file, final byte[] bytes, SYNC.META_AND_DATA)`：
/// 父目录不存在时创建；先写 `<file>.bac` 并 `force(true)`，删除旧目标后以退避重试 rename 覆盖，
/// 失败时清理 `.bac` 并抛 IOException。
fn secure_write(file: &Path, bytes: &[u8]) -> io::Result<()> {
    if let Some(parent) = file.parent() {
        if !parent.as_os_str().is_empty() && !parent.exists() {
            fs::create_dir_all(parent)?;
        }
    }
    let mut bac_os: OsString = file.as_os_str().to_os_string();
    bac_os.push(".bac");
    let bac = PathBuf::from(bac_os);
    if bac.exists() && fs::remove_file(&bac).is_err() {
        return Err(io::Error::new(
            io::ErrorKind::Other,
            format!("could not remove {}", bac.display()),
        ));
    }
    let write_result = (|| -> io::Result<()> {
        let mut handle = OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .open(&bac)?;
        handle.write_all(bytes)?;
        handle.sync_all()?;
        Ok(())
    })();
    if let Err(err) = write_result {
        let _ = fs::remove_file(&bac);
        return Err(err);
    }
    if file.exists() && fs::remove_file(file).is_err() {
        let _ = fs::remove_file(&bac);
        return Err(io::Error::new(
            io::ErrorKind::Other,
            format!("could not remove {}", file.display()),
        ));
    }
    let started = Instant::now();
    let mut attempts = 0u64;
    loop {
        match fs::rename(&bac, file) {
            Ok(()) => return Ok(()),
            Err(_) => {
                attempts += 1;
                if started.elapsed() > Duration::from_millis(1_000) {
                    let _ = fs::remove_file(&bac);
                    return Err(io::Error::new(
                        io::ErrorKind::Other,
                        format!("COuld not rename {} to {}", bac.display(), file.display()),
                    ));
                }
                std::thread::sleep(Duration::from_millis(attempts * 10));
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    struct RecordingCallback {
        events: Arc<Mutex<Vec<String>>>,
    }

    impl BytesMappedFileCallback for RecordingCallback {
        fn on_flush(&self, bytes_mapped_file: &BytesMappedFile, io_exception: Option<&io::Error>) {
            let name = bytes_mapped_file
                .get_file()
                .file_name()
                .unwrap()
                .to_string_lossy()
                .to_string();
            self.events.lock().unwrap().push(format!(
                "{}:{}",
                name,
                if io_exception.is_some() {
                    "error"
                } else {
                    "ok"
                }
            ));
        }
    }

    fn callback(events: &Arc<Mutex<Vec<String>>>) -> Arc<dyn BytesMappedFileCallback> {
        Arc::new(RecordingCallback {
            events: Arc::clone(events),
        })
    }

    #[test]
    fn sparse_file_creates_new_empty_file_once() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("sparse.bin");
        assert!(!file.exists());
        assert!(create_sparse_file(&file).unwrap());
        assert!(file.exists());
        assert_eq!(fs::metadata(&file).unwrap().len(), 0);
        assert!(!create_sparse_file(&file).unwrap());
    }

    #[test]
    fn bytes_mapped_file_constructor_validates_length_and_flushes_only_unmarked_bytes() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("part.bin");
        fs::write(&file, b"hello").unwrap();

        let mut map = FileBytesMap::new();
        map.set_final_size(10);
        map.mark(0, 5).unwrap();
        let mut mapped = BytesMappedFile::with_map(&file, map.clone(), true).unwrap();
        assert_eq!(mapped.get_file(), file.as_path());
        assert_eq!(mapped.get_file_bytes_map().final_size(), 10);

        // 文件长度小于已标记字节数，或大于 finalSize，均抛非法状态。
        fs::write(&file, b"hi").unwrap();
        let err = BytesMappedFile::with_map(&file, map, true).err().unwrap();
        assert!(err.to_string().contains("File:"));
        assert!(err.to_string().contains("|Length:2|"));
        fs::write(&file, b"hello").unwrap();
        let mut too_long = FileBytesMap::new();
        too_long.set_final_size(1);
        assert!(BytesMappedFile::with_map(&file, too_long, true).is_err());

        let events = Arc::new(Mutex::new(Vec::new()));
        let callback1 = callback(&events);
        let callback2 = callback(&events);
        assert!(mapped.open(Arc::clone(&callback1)).unwrap());
        assert!(!mapped.open(Arc::clone(&callback2)).unwrap());
        assert!(mapped.is_open());
        assert!(!mapped.is_locked());
        mapped.lock();
        mapped.lock();
        assert!(mapped.is_locked());
        assert!(mapped.unlock());
        assert!(mapped.is_locked());
        assert!(mapped.unlock());
        assert!(!mapped.unlock());

        let hook_calls = Arc::new(AtomicUsize::new(0));
        let hook_counter = Arc::clone(&hook_calls);
        mapped.set_on_flushed_hook(Some(Arc::new(move |_| {
            hook_counter.fetch_add(1, Ordering::SeqCst);
            Ok(())
        })));

        // 初始 flush_flag=false，flushed 不触发 sync/hook/callback。
        mapped.flushed();
        assert_eq!(hook_calls.load(Ordering::SeqCst), 0);
        assert!(events.lock().unwrap().is_empty());

        // 已标记 0..5，缓存窗口 0..10 中前 5 字节跳过，只从文件偏移 5 写入后 5 字节。
        mapped.flush(b"helloWORLD", 0, 10, 0);
        assert_eq!(fs::read(&file).unwrap(), b"helloWORLD");
        mapped.flushed();
        assert_eq!(hook_calls.load(Ordering::SeqCst), 1);
        // 两个回调对象均收到 onFlush。
        assert_eq!(
            *events.lock().unwrap(),
            vec!["part.bin:ok".to_string(), "part.bin:ok".to_string()]
        );
        assert_eq!(mapped.get_file_bytes_map().get_marked_bytes(), 10);

        // flush_flag 已清，再次 flushed 不重复回调。
        mapped.flushed();
        assert_eq!(hook_calls.load(Ordering::SeqCst), 1);
        assert_eq!(events.lock().unwrap().len(), 2);

        // 全区间已标记时 skippable == length，不写文件也不置 flush_flag。
        mapped.flush(b"XXXXX", 0, 5, 0);
        assert_eq!(fs::read(&file).unwrap(), b"helloWORLD");
        mapped.flushed();
        assert_eq!(hook_calls.load(Ordering::SeqCst), 1);

        // close 仅移除同一回调对象；最后一个回调移除时关闭文件并返回 true。
        let other = callback(&events);
        assert!(!mapped.close(&other).unwrap());
        assert!(!mapped.close(&callback1).unwrap());
        assert!(mapped.is_open());
        assert!(mapped.close(&callback2).unwrap());
        assert!(!mapped.is_open());
        assert!(!mapped.close(&callback2).unwrap());
    }

    #[test]
    fn bytes_mapped_file_manager_sidecar_ids_match_upstream() {
        let id = BytesMappedFileManager::get_file_bytes_map_id("part.bin", false);
        let expected_md5: String = md5::Md5::digest(b"part.bin")
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect();
        assert_eq!(id, format!("8-{expected_md5}.bin.jdresume"));
        let no_ext = BytesMappedFileManager::get_file_bytes_map_id("README", false);
        assert!(no_ext.ends_with(".null.jdresume"));
        assert!(no_ext.starts_with("6-"));
        let case_id = BytesMappedFileManager::get_file_bytes_map_id("Part.BIN", true);
        let lower_md5: String = md5::Md5::digest(b"part.bin")
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect();
        assert_eq!(case_id, format!("8-{lower_md5}.bin.jdresume"));
        // Java String.length() 使用 UTF-16 code units：emoji 占 2。
        let emoji = BytesMappedFileManager::get_file_bytes_map_id("😀.bin", false);
        assert!(emoji.starts_with("6-"));
    }

    #[test]
    fn bytes_mapped_file_manager_persists_map_and_handles_lock_open_close() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("part.bin");
        fs::write(&file, b"hello").unwrap();
        let mut map = FileBytesMap::new();
        map.set_final_size(10);
        map.mark(0, 5).unwrap();
        let mirrored = BytesMappedFile::with_map(&file, map, true).unwrap();

        let manager = BytesMappedFileManager::new();
        manager.write(&mirrored).unwrap();
        let map_file = manager.get_map_file(&file);
        assert!(map_file.exists());
        let json: serde_json::Value =
            serde_json::from_slice(&fs::read(&map_file).unwrap()).unwrap();
        assert_eq!(json["name"], "part.bin");
        assert_eq!(json["finalSize"], 10);
        assert_eq!(json["markedAreas"], serde_json::json!([[0, 5]]));

        let events = Arc::new(Mutex::new(Vec::new()));
        let cb = callback(&events);
        let mapped = manager.open_file(&file, Arc::clone(&cb)).unwrap();
        {
            let mut guard = mapped.lock().unwrap();
            assert!(guard.is_open());
            assert_eq!(guard.get_file_bytes_map().get_marked_bytes(), 5);
            guard.flush(b"helloWORLD", 0, 10, 0);
            assert_eq!(fs::read(&file).unwrap(), b"helloWORLD");
            guard.flushed();
        }
        assert_eq!(*events.lock().unwrap(), vec!["part.bin:ok".to_string()]);
        assert_eq!(
            manager.get_file_bytes_map_view(&file).unwrap().marked_areas,
            vec![[0, 10]]
        );

        // open 只接受表中同一个对象。
        let another = Arc::new(Mutex::new(
            BytesMappedFile::with_map(&file, FileBytesMap::new(), true).unwrap(),
        ));
        assert!(manager.open(&another, Arc::clone(&cb)).unwrap().is_none());
        assert!(manager
            .open(&mapped, Arc::clone(&cb))
            .unwrap()
            .unwrap()
            .lock()
            .unwrap()
            .is_open());

        // 上面 open 又追加了一次相同回调，第一次 close 只移除一个、仍打开返回 false。
        assert_eq!(manager.close(&mapped, &cb).unwrap(), Some(false));
        assert_eq!(manager.close(&mapped, &cb).unwrap(), Some(true));
        assert!(manager.get(&file).is_none());

        // 新管理器从 sidecar 恢复 map，验证 flush 钩子已把最终标记写盘。
        let manager2 = BytesMappedFileManager::new();
        let view = manager2.get_file_bytes_map_view(&file).unwrap();
        assert_eq!(view.final_size, 10);
        assert_eq!(view.marked_areas, vec![[0, 10]]);
        let locked = manager2.lock(&file).unwrap();
        assert!(locked.lock().unwrap().is_locked());
        assert_eq!(manager2.unlock(&locked).unwrap(), Some(true));
        assert!(manager2.get(&file).is_none());
        assert_eq!(manager2.unlock(&locked).unwrap(), None);
        assert_eq!(manager2.close(&mapped, &cb).unwrap(), None);
    }

    #[test]
    fn bytes_mapped_file_manager_resets_map_when_file_size_mismatches() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("mismatch.bin");
        fs::write(&file, b"01234").unwrap();
        let mut map = FileBytesMap::new();
        map.set_final_size(5);
        map.mark(0, 2).unwrap();
        let mirrored = BytesMappedFile::with_map(&file, map, true).unwrap();
        let manager = BytesMappedFileManager::new();
        manager.write(&mirrored).unwrap();

        // 文件长度 10 > finalSize 5，lock 时重置 map。
        fs::write(&file, b"0123456789").unwrap();
        let locked = manager.lock(&file).unwrap();
        {
            let guard = locked.lock().unwrap();
            assert_eq!(guard.get_file_bytes_map().final_size(), -1);
            assert_eq!(guard.get_file_bytes_map().get_marked_bytes(), 0);
        }
        assert_eq!(manager.unlock(&locked).unwrap(), Some(true));
    }
}
