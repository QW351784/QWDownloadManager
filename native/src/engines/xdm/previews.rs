//! 逐行移植自 XDM `app/preview/Previews.kt`：正在预览的下载、随机令牌、播放列表与关闭语义。
//!
//! 上游：XDM https://github.com/subhra74/xdm
//! Copyright 2026 Subhra Das Gupta
//! SPDX-License-Identifier: GPL-3.0-or-later WITH AdditionRef-XDM-Android-Official-Store-Builds
//! 本项目按 AGPL-3.0-or-later 兼容方式并入，保留上游版权与许可声明。

use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Condvar, Mutex, OnceLock};
use std::time::{Duration, Instant};

use super::host::DownloadType;
use super::preview::{PreviewStatus, PREVIEW_ENTRY};

/// 上游 `Previews.CLOSE_WAIT_MS`：关闭预览时等待正在发送的回复退出。
pub const CLOSE_WAIT_MS: u64 = 2000;

/// 上游 `Previews.MEDIA_EXTENSIONS`：按扩展名判断能否边下边看。
pub const MEDIA_EXTENSIONS: &[&str] = &[
    "mp4", "m4v", "mov", "mkv", "webm", "avi", "flv", "wmv", "mpg", "mpeg", "ts", "m2ts", "mts",
    "3gp", "ogv", "mp3", "m4a", "aac", "ogg", "oga", "opus", "flac", "wav", "wma", "mka", "weba",
];

struct EntryState {
    closed: bool,
    replies: HashMap<u64, Arc<ReplyShared>>,
    next_reply: u64,
    listeners: Vec<Box<dyn FnOnce() + Send>>,
}

struct EntryInner {
    state: Mutex<EntryState>,
    all_left: Condvar,
}

struct ReplyShared {
    id: u64,
    held: Mutex<Vec<Box<dyn FnOnce() + Send>>>,
}

impl ReplyShared {
    fn take_held(&self) -> Vec<Box<dyn FnOnce() + Send>> {
        match self.held.lock() {
            Ok(mut held) => std::mem::take(&mut *held),
            Err(poisoned) => std::mem::take(&mut *poisoned.into_inner()),
        }
    }
}

/// 上游 `Previews.Entry`：一个被预览的下载，带不可猜测的随机令牌。
pub struct Entry {
    pub id: i64,
    pub token: String,
    inner: Arc<EntryInner>,
}

/// 上游 `Previews.Entry.Reply`：正在发送的一个回复；`hold` 的资源在预览结束时关闭。
///
/// 与 Kotlin 的 `Closeable` 对应，资源用一个 `FnOnce` 收尾闭包表示（例如置位连接关闭标志）。
pub struct Reply {
    entry: Arc<EntryInner>,
    shared: Arc<ReplyShared>,
}

impl Entry {
    /// 上游 `Entry.open()`：登记一个回复；预览已结束则返回 `None`。打开任何文件前调用。
    pub fn open(&self) -> Option<Reply> {
        let mut state = match self.inner.state.lock() {
            Ok(state) => state,
            Err(poisoned) => poisoned.into_inner(),
        };
        if state.closed {
            return None;
        }
        let id = state.next_reply;
        state.next_reply = state.next_reply.wrapping_add(1);
        let shared = Arc::new(ReplyShared {
            id,
            held: Mutex::new(Vec::new()),
        });
        state.replies.insert(id, shared.clone());
        Some(Reply {
            entry: self.inner.clone(),
            shared,
        })
    }

    /// 上游 `Entry.whenClosed`：预览结束时在本线程执行 [action]；已经结束则立即执行。
    pub fn when_closed<F: FnOnce() + Send + 'static>(&self, action: F) {
        self.when_closed_action(Box::new(action));
    }

    /// 同 `when_closed`，直接以可失败的动作构造避免所有权歧义。
    pub fn when_closed_action(&self, action: Box<dyn FnOnce() + Send>) {
        let late = {
            let mut state = match self.inner.state.lock() {
                Ok(state) => state,
                Err(poisoned) => poisoned.into_inner(),
            };
            if state.closed {
                Some(action)
            } else {
                state.listeners.push(action);
                None
            }
        };
        if let Some(action) = late {
            let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(action));
        }
    }

    fn close(&self) {
        // 标记关闭并取走所有已登记回复持有的资源，然后在锁外关闭它们。
        let (held, replies): (Vec<Box<dyn FnOnce() + Send>>, Vec<Arc<ReplyShared>>) = {
            let mut state = match self.inner.state.lock() {
                Ok(state) => state,
                Err(poisoned) => poisoned.into_inner(),
            };
            state.closed = true;
            let replies: Vec<Arc<ReplyShared>> = state.replies.values().cloned().collect();
            let mut held = Vec::new();
            for reply in &replies {
                held.extend(reply.take_held());
            }
            (held, replies)
        };
        for close in held {
            let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(close));
        }
        let _ = replies;
        // 等待所有回复退出（最多 CLOSE_WAIT_MS），再取走监听器。
        let told = {
            let mut state = match self.inner.state.lock() {
                Ok(state) => state,
                Err(poisoned) => poisoned.into_inner(),
            };
            let deadline = Instant::now() + Duration::from_millis(CLOSE_WAIT_MS);
            while !state.replies.is_empty() {
                let now = Instant::now();
                if now >= deadline {
                    break;
                }
                let wait = deadline - now;
                let result = self.inner.all_left.wait_timeout(state, wait);
                state = match result {
                    Ok((state, _)) => state,
                    Err(poisoned) => poisoned.into_inner().0,
                };
            }
            std::mem::take(&mut state.listeners)
        };
        for action in told {
            let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(action));
        }
    }
}

impl Reply {
    /// 上游 `Reply.hold`：把收尾闭包交给预览；预览已结束则立即执行并返回 `false`。
    pub fn hold(&self, close: Box<dyn FnOnce() + Send>) -> bool {
        let state = match self.entry.state.lock() {
            Ok(state) => state,
            Err(poisoned) => poisoned.into_inner(),
        };
        if state.closed {
            drop(state);
            let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(close));
            return false;
        }
        match self.shared.held.lock() {
            Ok(mut held) => held.push(close),
            Err(poisoned) => poisoned.into_inner().push(close),
        }
        true
    }
}

impl Drop for Reply {
    fn drop(&mut self) {
        let held = {
            let mut state = match self.entry.state.lock() {
                Ok(state) => state,
                Err(poisoned) => poisoned.into_inner(),
            };
            let held = self.shared.take_held();
            state.replies.remove(&self.shared.id);
            self.entry.all_left.notify_all();
            held
        };
        for close in held {
            let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(close));
        }
    }
}

/// 上游 `Previews.Link`：预览入口和给播放器的链接。
#[derive(Clone)]
pub struct PreviewLink {
    pub entry: Arc<Entry>,
    pub url: String,
}

struct Registry {
    by_id: HashMap<i64, Arc<Entry>>,
    by_token: HashMap<String, Arc<Entry>>,
}

/// 上游 `Previews` 对象：令牌表、播放列表目录与清理。
pub struct Previews {
    folder: PathBuf,
    inner: Mutex<Registry>,
}

/// 上游 `URLEncoder.encode(fileName, UTF-8).replace("+", "%20")`。
/// Java 的 URLEncoder 只保留 ASCII 字母、数字与 `.-*_`，空格编码为 `+` 后替换成 `%20`。
pub fn encode_file_name(file_name: &str) -> String {
    let mut out = String::with_capacity(file_name.len());
    for &byte in file_name.as_bytes() {
        let ch = byte as char;
        if ch.is_ascii_alphanumeric() || matches!(ch, '-' | '_' | '.' | '*') {
            out.push(ch);
        } else {
            out.push('%');
            out.push_str(&format!("{byte:02X}"));
        }
    }
    out
}

impl Previews {
    pub fn new(folder: impl Into<PathBuf>) -> Self {
        Self {
            folder: folder.into(),
            inner: Mutex::new(Registry {
                by_id: HashMap::new(),
                by_token: HashMap::new(),
            }),
        }
    }

    pub fn folder(&self) -> &Path {
        &self.folder
    }

    /// 上游 `Previews.open`：返回 [id] 正在运行的预览，没有则新建一个。
    pub fn open(&self, id: i64) -> Arc<Entry> {
        let mut registry = match self.inner.lock() {
            Ok(registry) => registry,
            Err(poisoned) => poisoned.into_inner(),
        };
        if let Some(entry) = registry.by_id.get(&id) {
            return entry.clone();
        }
        let token = random_token();
        let entry = Arc::new(Entry {
            id,
            token: token.clone(),
            inner: Arc::new(EntryInner {
                state: Mutex::new(EntryState {
                    closed: false,
                    replies: HashMap::new(),
                    next_reply: 0,
                    listeners: Vec::new(),
                }),
                all_left: Condvar::new(),
            }),
        });
        registry.by_token.insert(token, entry.clone());
        registry.by_id.insert(id, entry.clone());
        entry
    }

    /// 上游 `Previews.find`：按令牌查预览。
    pub fn find(&self, token: &str) -> Option<Arc<Entry>> {
        let registry = match self.inner.lock() {
            Ok(registry) => registry,
            Err(poisoned) => poisoned.into_inner(),
        };
        registry.by_token.get(token).cloned()
    }

    /// 上游 `Previews.close`：结束 [id] 的预览，切断回复、旧链失效并删除播放列表。
    /// 返回时正在读取的文件已关闭（最多等 `CLOSE_WAIT_MS`）。
    pub fn close(&self, id: i64) {
        let entry = {
            let mut registry = match self.inner.lock() {
                Ok(registry) => registry,
                Err(poisoned) => poisoned.into_inner(),
            };
            let entry = registry.by_id.remove(&id);
            if let Some(entry) = &entry {
                registry.by_token.remove(&entry.token);
            }
            entry
        };
        let Some(entry) = entry else { return };
        entry.close();
        let _ = fs::remove_file(self.playlist_file(id));
    }

    /// 上游 `Previews.offeredFor`：仅下载中的媒体任务提供预览入口。
    pub fn offered_for(downloading: bool, download_type: DownloadType, file_name: &str) -> bool {
        if !downloading {
            return false;
        }
        match download_type {
            DownloadType::Hls | DownloadType::Dash => true,
            DownloadType::Http => Self::is_media(Some(file_name)),
            _ => false,
        }
    }

    /// 上游 `Previews.isMedia`：按最后一个 `.` 后的扩展名判断音视频文件。
    pub fn is_media(file_name: Option<&str>) -> bool {
        let extension = file_name
            .and_then(|name| name.rsplit_once('.').map(|(_, ext)| ext))
            .unwrap_or("")
            .to_ascii_lowercase();
        MEDIA_EXTENSIONS.contains(&extension.as_str())
    }

    /// 上游 `Previews.link`：给 [id] 生成播放器链接；拿不到可预览源时返回 `None`。
    pub fn link_with<F>(
        &self,
        id: i64,
        file_name: &str,
        port: u16,
        source_of: F,
    ) -> Option<PreviewLink>
    where
        F: FnOnce(i64) -> PreviewStatus,
    {
        let source = match source_of(id) {
            PreviewStatus::Ready(source) => source,
            _ => return None,
        };
        let name = if source.as_segment().is_some() {
            PREVIEW_ENTRY.to_string()
        } else if source.as_file().is_some() {
            encode_file_name(file_name)
        } else {
            return None;
        };
        let entry = self.open(id);
        Some(PreviewLink {
            url: format!(
                "http://127.0.0.1:{port}/play/{}/{}",
                entry.token, name
            ),
            entry,
        })
    }

    /// 上游 `Previews.writePlaylist`：写单条目的 `.m3u` 播放列表。
    pub fn write_playlist(&self, id: i64, file_name: &str, link: &str) -> std::io::Result<PathBuf> {
        // 播放器把逗号前当歌手名。
        let title: String = file_name.chars().filter(|ch| !ch.is_control()).collect();
        let title = title.replace(", ", " ").replace(',', " ");
        let path = self.playlist_file(id);
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)?;
        }
        fs::write(&path, format!("#EXTM3U\n#EXTINF:-1,{title}\n{link}\n"))?;
        Ok(path)
    }

    /// 上游 `Previews.playlistFile`：`preview-<id 的无符号十六进制>.m3u`。
    pub fn playlist_file(&self, id: i64) -> PathBuf {
        self.folder
            .join(format!("preview-{:x}.m3u", id as u64))
    }

    /// 上游 `Previews.cleanUp`：启动时删除上次运行留下的预览播放列表。
    pub fn clean_up(&self) {
        let Ok(entries) = fs::read_dir(&self.folder) else {
            return;
        };
        for entry in entries.flatten() {
            let name = entry.file_name().to_string_lossy().into_owned();
            if name.starts_with("preview-") && name.ends_with(".m3u") {
                let _ = fs::remove_file(entry.path());
            }
        }
    }
}

fn random_token() -> String {
    let mut bytes = [0u8; 16];
    if getrandom::getrandom(&mut bytes).is_ok() {
        let mut token = String::with_capacity(32);
        for byte in bytes {
            token.push_str(&format!("{byte:02x}"));
        }
        token
    } else {
        uuid::Uuid::new_v4().simple().to_string()
    }
}

fn config_root() -> PathBuf {
    std::env::var_os("QW_CONFIG_DIR")
        .map(PathBuf::from)
        .or_else(dirs::config_dir)
        .unwrap_or_else(|| PathBuf::from("."))
        .join("QWDownloadManager")
}

/// 上游 `AppDirs.root/preview`。
pub fn default_preview_folder() -> PathBuf {
    config_root().join("preview")
}

static GLOBAL_PREVIEWS: OnceLock<Arc<Previews>> = OnceLock::new();

/// 进程级 `Previews` 对象。
pub fn global_previews() -> Arc<Previews> {
    GLOBAL_PREVIEWS
        .get_or_init(|| Arc::new(Previews::new(default_preview_folder())))
        .clone()
}

type SourceProvider = Arc<dyn Fn() -> PreviewStatus + Send + Sync>;

fn source_providers() -> &'static Mutex<HashMap<i64, SourceProvider>> {
    static PROVIDERS: OnceLock<Mutex<HashMap<i64, SourceProvider>>> = OnceLock::new();
    PROVIDERS.get_or_init(|| Mutex::new(HashMap::new()))
}

/// 把运行中的 XDM 任务登记为预览数据源，直到任务结束调用 [unregister_preview_source]。
pub fn register_preview_source<F>(id: i64, provider: F)
where
    F: Fn() -> PreviewStatus + Send + Sync + 'static,
{
    let mut providers = match source_providers().lock() {
        Ok(providers) => providers,
        Err(poisoned) => poisoned.into_inner(),
    };
    providers.insert(id, Arc::new(provider));
}

pub fn unregister_preview_source(id: i64) {
    let mut providers = match source_providers().lock() {
        Ok(providers) => providers,
        Err(poisoned) => poisoned.into_inner(),
    };
    providers.remove(&id);
}

/// 当前 [id] 的预览状态；没有登记的任务视为 `NotReady`。
pub fn preview_status_for(id: i64) -> PreviewStatus {
    let provider = {
        let providers = match source_providers().lock() {
            Ok(providers) => providers,
            Err(poisoned) => poisoned.into_inner(),
        };
        providers.get(&id).cloned()
    };
    match provider {
        Some(provider) => provider(),
        None => PreviewStatus::NotReady,
    }
}

/// 结束 [id] 的预览并注销数据源；任务完成、停止或失败时调用，避免旧链接在文件改名后还能读。
pub fn close_preview(id: i64) {
    unregister_preview_source(id);
    global_previews().close(id);
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicBool, Ordering};
    use crate::engines::xdm::preview::{
        FilePreview, PreviewSource, SegmentFile, SegmentPreview,
    };

    struct FakeFile;
    impl PreviewSource for FakeFile {
        fn ended(&self) -> bool {
            false
        }
        fn as_file(&self) -> Option<&dyn FilePreview> {
            Some(self)
        }
    }
    impl FilePreview for FakeFile {
        fn path(&self) -> String {
            String::new()
        }
        fn size(&self) -> i64 {
            1
        }
        fn ready_bytes(&self) -> i64 {
            1
        }
    }

    struct FakeSegment;
    impl PreviewSource for FakeSegment {
        fn ended(&self) -> bool {
            false
        }
        fn as_segment(&self) -> Option<&dyn SegmentPreview> {
            Some(self)
        }
    }
    impl SegmentPreview for FakeSegment {
        fn playlist(&self, _name: &str) -> Option<String> {
            None
        }
        fn segment(&self, _name: &str) -> Option<SegmentFile> {
            None
        }
        fn key(&self, _index: i32) -> Option<Vec<u8>> {
            None
        }
    }

    fn temp_dir(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "qw-xdm-previews-{name}-{}-{}",
            std::process::id(),
            uuid::Uuid::new_v4()
        ));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn tokens_are_random_and_old_links_die_after_close() {
        let previews = Previews::new(temp_dir("tokens"));
        let first = previews.open(-7);
        assert_eq!(first.token.len(), 32);
        assert!(previews.find(&first.token).is_some());
        assert!(previews.find("-7").is_none(), "the id is no token");

        previews.close(-7);
        assert!(previews.find(&first.token).is_none());
        assert!(first.open().is_none());
        assert!(previews.open(-7).token != first.token);
    }

    #[test]
    fn closing_waits_for_replies_and_tells_listeners() {
        let previews = Previews::new(temp_dir("close"));
        let entry = previews.open(11);
        let reply = entry.open().unwrap();
        let closed = Arc::new(AtomicBool::new(false));
        let flag = closed.clone();
        assert!(reply.hold(Box::new(move || flag.store(true, Ordering::SeqCst))));

        let told = Arc::new(AtomicBool::new(false));
        let told_flag = told.clone();
        entry.when_closed_action(Box::new(move || told_flag.store(true, Ordering::SeqCst)));

        // 另一个线程在 200ms 后丢弃回复；close 应该等到它退出，然后执行监听。
        let dropper = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(200));
            drop(reply);
        });
        let started = Instant::now();
        previews.close(11);
        assert!(started.elapsed() < Duration::from_millis(1500));
        dropper.join().unwrap();
        assert!(closed.load(Ordering::SeqCst), "held resource closed");
        assert!(told.load(Ordering::SeqCst), "listener told");
    }

    #[test]
    fn when_closed_runs_at_once_after_close() {
        let previews = Previews::new(temp_dir("late"));
        let entry = previews.open(12);
        previews.close(12);
        let told = Arc::new(AtomicBool::new(false));
        let flag = told.clone();
        entry.when_closed_action(Box::new(move || flag.store(true, Ordering::SeqCst)));
        assert!(told.load(Ordering::SeqCst));
        assert!(entry.open().is_none());
    }

    #[test]
    fn media_is_told_by_extension() {
        assert!(Previews::is_media(Some("a.b.MP4")));
        assert!(Previews::is_media(Some("song.flac")));
        for name in [None, Some(""), Some("mp4"), Some("x.zip"), Some("x.mp4.part")] {
            assert!(!Previews::is_media(name), "{name:?}");
        }
    }

    #[test]
    fn preview_is_offered_only_for_downloading_media() {
        assert!(Previews::offered_for(true, DownloadType::Hls, "x.bin"));
        assert!(Previews::offered_for(true, DownloadType::Dash, "x.bin"));
        assert!(Previews::offered_for(true, DownloadType::Http, "movie.mp4"));
        assert!(!Previews::offered_for(true, DownloadType::Http, "archive.zip"));
        assert!(!Previews::offered_for(true, DownloadType::Torrent, "movie.mp4"));
        assert!(!Previews::offered_for(false, DownloadType::Hls, "movie.mp4"));
    }

    #[test]
    fn links_encode_file_names_and_pick_the_entry_name() {
        let previews = Previews::new(temp_dir("link"));
        let file = previews.link_with(1, "a b,电影.mp4", 1234, |_| {
            PreviewStatus::Ready(Arc::new(FakeFile))
        });
        let file = file.expect("file link");
        assert!(file.url.ends_with("/a%20b%2C%E7%94%B5%E5%BD%B1.mp4"));
        assert!(file.url.starts_with("http://127.0.0.1:1234/play/"));

        let segment = previews.link_with(2, "ignored.mkv", 1234, |_| {
            PreviewStatus::Ready(Arc::new(FakeSegment))
        });
        assert!(segment.expect("segment link").url.ends_with("/index.m3u8"));
        assert!(previews
            .link_with(3, "a.mp4", 1234, |_| PreviewStatus::NotReady)
            .is_none());
        assert_eq!(encode_file_name("x~y+z.mp4"), "x%7Ey%2Bz.mp4");
    }

    #[test]
    fn playlist_writes_one_entry_and_cleans_up() {
        let dir = temp_dir("playlist");
        let previews = Previews::new(&dir);
        let path = previews
            .write_playlist(-2, "a, b\u{0007},c.mp4", "http://127.0.0.1:1/play/x/movie.mp4")
            .unwrap();
        assert_eq!(path.file_name().unwrap().to_string_lossy(), "preview-fffffffffffffffe.m3u");
        let text = fs::read_to_string(&path).unwrap();
        assert_eq!(
            text,
            "#EXTM3U\n#EXTINF:-1,a b c.mp4\nhttp://127.0.0.1:1/play/x/movie.mp4\n"
        );
        let keep = dir.join("other.m3u");
        fs::write(&keep, "x").unwrap();
        previews.clean_up();
        assert!(!path.exists());
        assert!(keep.exists());
        let _ = fs::remove_dir_all(&dir);
    }
}
