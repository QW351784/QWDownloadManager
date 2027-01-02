//! 逐行移植自 XDM `downloaders/web/streaming/downloader/StreamingPreview.kt`：
//! 运行中的 HLS/DASH 下载按已完成分片生成持续增长的 `EVENT` 播放列表，支持
//! 音视频轨按同一时间对齐、首个播放列表只给开头、AES-128 密钥与 IV、
//! `EXT-X-MAP` 初始化分段与不连续段；另含 `interleaveByTime` 与 `ivBytes`。
//!
//! 上游：XDM https://github.com/subhra74/xdm
//! Copyright 2026 Subhra Das Gupta
//! SPDX-License-Identifier: GPL-3.0-or-later WITH AdditionRef-XDM-Android-Official-Store-Builds
//! 本项目按 AGPL-3.0-or-later 兼容方式并入，保留上游版权与许可声明。

use std::collections::{HashMap, HashSet, VecDeque};
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use super::file_names::get_file_ext_from_url;
use super::models::ChunkStatus;
use super::preview::{SegmentFile, SegmentPreview, PREVIEW_ENTRY};
use super::segment_probe::{self, Container};
use super::streaming::{StreamingChunk, SUBS_TAG};

const FIRST_SECONDS: f64 = 12.0;
const MAX_UNOPENED: usize = 64;
const PACKED_EXTENSIONS: [&str; 4] = ["aac", "ac3", "ec3", "mp3"];

#[derive(Clone)]
struct Media {
    extension: String,
    offset: Option<i64>,
}

type FileFn = Box<dyn Fn(&StreamingChunk) -> PathBuf + Send + Sync>;
type KeysFn = Box<dyn Fn() -> std::collections::BTreeMap<String, Vec<u8>> + Send + Sync>;
type EndedFn = Box<dyn Fn() -> bool + Send + Sync>;

/// 上游 `StreamingPreview`。
pub struct StreamingPreview {
    video: Vec<Arc<StreamingChunk>>,
    audio: Vec<Arc<StreamingChunk>>,
    by_name: HashMap<String, Arc<StreamingChunk>>,
    key_urls: Vec<String>,
    /// 入口播放列表引用、尚未读取过的媒体播放列表名；超过上限丢弃最旧的。
    unopened: Mutex<VecDeque<String>>,
    /// 已查看过的已完成分段内容，按分段 id 缓存。
    probed: Mutex<HashMap<i64, Media>>,
    file: FileFn,
    keys: KeysFn,
    is_ended: EndedFn,
}

impl StreamingPreview {
    pub fn new(
        chunks: Vec<Arc<StreamingChunk>>,
        file: impl Fn(&StreamingChunk) -> PathBuf + Send + Sync + 'static,
        keys: impl Fn() -> std::collections::BTreeMap<String, Vec<u8>> + Send + Sync + 'static,
        is_ended: impl Fn() -> bool + Send + Sync + 'static,
    ) -> Self {
        let video: Vec<_> = chunks.iter().filter(|c| c.tag == "VIDEO").cloned().collect();
        let audio: Vec<_> = chunks.iter().filter(|c| c.tag == "AUDIO").cloned().collect();
        let mut by_name = HashMap::new();
        let mut key_urls: Vec<String> = Vec::new();
        for chunk in &chunks {
            by_name.insert(id_of(chunk), chunk.clone());
            if chunk.is_encrypted() {
                if let Some(url) = chunk.key_url.as_ref() {
                    if !key_urls.contains(url) {
                        key_urls.push(url.clone());
                    }
                }
            }
        }
        Self {
            video,
            audio,
            by_name,
            key_urls,
            unopened: Mutex::new(VecDeque::new()),
            probed: Mutex::new(HashMap::new()),
            file: Box::new(file),
            keys: Box::new(keys),
            is_ended: Box::new(is_ended),
        }
    }

    /// 上游 `supported`：每个媒体分段都需要时长（纯字节范围/部分清单不给），
    /// 已完成分段必须是 TS、fMP4 或 packed audio 且能找到媒体起点。
    pub fn supported(&self) -> bool {
        let media = self.media_chunks();
        if !media.iter().any(|c| !c.init) || media.iter().any(|c| !c.init && c.duration <= 0.0) {
            return false;
        }
        [&self.video, &self.audio].iter().all(|track| {
            track
                .iter()
                .find(|c| !c.init && c.is_finished())
                .map(|c| self.media_of(c).offset.is_some())
                .unwrap_or(true)
        })
    }

    pub fn playlist(&self, name: &str) -> Option<String> {
        if name == PREVIEW_ENTRY {
            return self.master();
        }
        let track = if !name.ends_with(".m3u8") {
            None
        } else if name.starts_with("video") {
            Some(&self.video)
        } else if name.starts_with("audio") {
            Some(&self.audio)
        } else {
            None
        }?;
        let end = self.common_end();
        let first = self
            .unopened
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .contains(&name.to_string());
        let text = self.media(track, if first { end.min(self.first_end()) } else { end })?;
        if first {
            self.unopened
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .retain(|n| n != name);
        }
        Some(text)
    }

    pub fn segment(&self, name: &str) -> Option<SegmentFile> {
        let id = name.split('.').next()?;
        let chunk = self.by_name.get(id)?.clone();
        if !chunk.is_finished() {
            return None;
        }
        let offset = self.media_of(&chunk).offset?;
        Some(SegmentFile {
            path: (self.file)(&chunk).to_string_lossy().into_owned(),
            offset,
        })
    }

    pub fn key(&self, index: i32) -> Option<Vec<u8>> {
        if index < 0 {
            return None;
        }
        let url = self.key_urls.get(index as usize)?;
        (self.keys)().get(url).cloned()
    }

    fn media_chunks(&self) -> Vec<Arc<StreamingChunk>> {
        let mut out = self.video.clone();
        out.extend(self.audio.iter().cloned());
        out
    }

    /// 上游 `commonEnd`：每条轨都能播到的时间；已完成的轨不拖累其它轨。
    fn common_end(&self) -> f64 {
        let mut end = f64::MAX;
        let mut any = false;
        for track in [&self.video, &self.audio] {
            if track.iter().any(|c| !c.is_finished()) {
                let mut time = 0.0;
                for chunk in track.iter().take_while(|c| c.is_finished()) {
                    time += chunk.duration;
                }
                any = true;
                if time < end {
                    end = time;
                }
            }
        }
        if any {
            end
        } else {
            f64::MAX
        }
    }

    /// 上游 `firstEnd`：`FIRST_SECONDS` 内最后一个完整分段的结束时间，至少一个分段。
    fn first_end(&self) -> f64 {
        let track = if self.video.is_empty() {
            &self.audio
        } else {
            &self.video
        };
        let mut end = 0.0;
        for chunk in track {
            if end > 0.0 && end + chunk.duration > FIRST_SECONDS {
                break;
            }
            end += chunk.duration;
        }
        end
    }

    /// 上游 `master`：两条轨都必须有可播内容（播放器会放弃空轨）。
    fn master(&self) -> Option<String> {
        let tracks: Vec<&Vec<Arc<StreamingChunk>>> = [&self.video, &self.audio]
            .into_iter()
            .filter(|track| !track.is_empty())
            .collect();
        let end = self.common_end();
        if tracks.is_empty() || tracks.iter().any(|t| self.ready(t, end).is_none()) {
            return None;
        }
        let opening = next_opening_id();
        let video_name = format!("video-{opening}.m3u8");
        let audio_name = format!("audio-{opening}.m3u8");
        {
            let mut unopened = self.unopened.lock().unwrap_or_else(|e| e.into_inner());
            for name in [&video_name, &audio_name] {
                unopened.push_back(name.clone());
                while unopened.len() > MAX_UNOPENED {
                    unopened.pop_front();
                }
            }
        }
        let done: Vec<_> = self.media_chunks().into_iter().filter(|c| c.is_finished()).collect();
        let seconds = tracks[0]
            .iter()
            .filter(|c| c.is_finished())
            .map(|c| c.duration)
            .sum::<f64>()
            .max(1.0);
        let bytes: i64 = done
            .iter()
            .map(|c| std::fs::metadata((self.file)(c)).map(|m| m.len() as i64).unwrap_or(0))
            .sum();
        let bandwidth = ((bytes as f64 * 8.0 / seconds) as i64).max(1);
        let head = "#EXTM3U\n#EXT-X-VERSION:7\n";
        if tracks.len() == 1 {
            let name = if self.video.is_empty() {
                &audio_name
            } else {
                &video_name
            };
            return Some(format!("{head}#EXT-X-STREAM-INF:BANDWIDTH={bandwidth}\n{name}\n"));
        }
        Some(format!(
            "{head}#EXT-X-MEDIA:TYPE=AUDIO,GROUP-ID=\"audio\",NAME=\"audio\",DEFAULT=YES,AUTOSELECT=YES,URI=\"{audio_name}\"\n#EXT-X-STREAM-INF:BANDWIDTH={bandwidth},AUDIO=\"audio\"\n{video_name}\n"
        ))
    }

    /// 上游 `ready`：从轨道开头起已完成的连续分段（播放列表到达 [end] 之前），至少含一个媒体分段。
    fn ready(&self, track: &[Arc<StreamingChunk>], end: f64) -> Option<Vec<Arc<StreamingChunk>>> {
        let mut time = 0.0;
        let mut out = Vec::new();
        for chunk in track {
            let middle = time + chunk.duration / 2.0;
            time += chunk.duration;
            if chunk.is_finished() && middle <= end {
                out.push(chunk.clone());
            } else {
                break;
            }
        }
        if out.iter().any(|c| !c.init) {
            Some(out)
        } else {
            None
        }
    }

    /// 上游 `media`。
    fn media(&self, track: &[Arc<StreamingChunk>], end: f64) -> Option<String> {
        let ready = self.ready(track, end)?;
        let max_duration = track.iter().map(|c| c.duration).fold(0.0f64, f64::max).ceil().max(1.0) as i64;
        let mut sb = format!(
            "#EXTM3U\n#EXT-X-VERSION:7\n#EXT-X-TARGETDURATION:{max_duration}\n#EXT-X-MEDIA-SEQUENCE:0\n#EXT-X-PLAYLIST-TYPE:EVENT\n"
        );
        let mut section = ready[0].discontinuity;
        let mut key: Option<(Option<String>, Option<String>)> = None;
        for chunk in &ready {
            if chunk.discontinuity != section {
                sb.push_str("#EXT-X-DISCONTINUITY\n");
                section = chunk.discontinuity;
            }
            let chunk_key = if chunk.is_encrypted() {
                Some((chunk.key_url.clone(), chunk.iv.clone()))
            } else {
                None
            };
            if chunk_key != key {
                sb.push_str(&self.key_tag(chunk));
                sb.push('\n');
                key = chunk_key;
            }
            let media = self.media_of(chunk);
            let uri = format!("seg/{}.{}", id_of(chunk), media.extension);
            if chunk.init {
                sb.push_str(&format!("#EXT-X-MAP:URI=\"{uri}\"\n"));
            } else {
                sb.push_str(&format!("#EXTINF:{:.3},\n{uri}\n", chunk.duration));
            }
        }
        Some(sb)
    }

    fn key_tag(&self, chunk: &StreamingChunk) -> String {
        if !chunk.is_encrypted() {
            return "#EXT-X-KEY:METHOD=NONE".to_string();
        }
        let iv = chunk
            .iv
            .as_deref()
            .map(|iv| {
                let hex: String = iv_bytes(iv).iter().map(|b| format!("{b:02x}")).collect();
                format!(",IV=0x{hex}")
            })
            .unwrap_or_default();
        let index = chunk
            .key_url
            .as_ref()
            .and_then(|url| self.key_urls.iter().position(|u| u == url))
            .map(|i| i as i64)
            .unwrap_or(-1);
        format!("#EXT-X-KEY:METHOD=AES-128,URI=\"key/{index}\"{iv}")
    }

    /// 上游 `mediaOf`：分段的扩展名与媒体起点；加密分段不能探测，按 URL 与清单决定。
    fn media_of(&self, chunk: &Arc<StreamingChunk>) -> Media {
        if let Some(media) = self
            .probed
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(&chunk.id)
            .cloned()
        {
            return media;
        }
        let media = if chunk.is_encrypted() {
            Media {
                extension: self.encrypted_extension(chunk),
                offset: Some(0),
            }
        } else {
            match segment_probe::locate(&(self.file)(chunk)) {
                Some(located) => match located.container {
                    Container::Ts => Media {
                        extension: "ts".into(),
                        offset: Some(located.offset),
                    },
                    Container::Mp4 => Media {
                        extension: if chunk.init { "mp4" } else { "m4s" }.into(),
                        offset: Some(located.offset),
                    },
                    Container::PackedAudio => Media {
                        extension: url_extension(chunk)
                            .filter(|ext| PACKED_EXTENSIONS.contains(&ext.as_str()))
                            .unwrap_or_else(|| "aac".into()),
                        offset: Some(located.offset),
                    },
                    _ => Media {
                        extension: "bin".into(),
                        offset: None,
                    },
                },
                None => Media {
                    extension: "bin".into(),
                    offset: None,
                },
            }
        };
        self.probed
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(chunk.id, media.clone());
        media
    }

    fn encrypted_extension(&self, chunk: &StreamingChunk) -> String {
        if chunk.init {
            return "mp4".into();
        }
        let has_init = self.media_chunks().iter().any(|c| c.init && c.tag == chunk.tag);
        if has_init {
            return "m4s".into();
        }
        url_extension(chunk)
            .filter(|ext| PACKED_EXTENSIONS.contains(&ext.as_str()))
            .unwrap_or_else(|| "ts".into())
    }
}

impl super::preview::PreviewSource for StreamingPreview {
    fn ended(&self) -> bool {
        (self.is_ended)()
    }
    fn as_segment(&self) -> Option<&dyn SegmentPreview> {
        Some(self)
    }
}

impl SegmentPreview for StreamingPreview {
    fn playlist(&self, name: &str) -> Option<String> {
        StreamingPreview::playlist(self, name)
    }
    fn segment(&self, name: &str) -> Option<SegmentFile> {
        StreamingPreview::segment(self, name)
    }
    fn key(&self, index: i32) -> Option<Vec<u8>> {
        StreamingPreview::key(self, index)
    }
}

impl StreamingChunk {
    fn is_finished(&self) -> bool {
        self.status() == ChunkStatus::Finished
    }
}

fn url_extension(chunk: &StreamingChunk) -> Option<String> {
    get_file_ext_from_url(&chunk.url).map(|ext| ext.trim_start_matches('.').to_ascii_lowercase())
}

fn id_of(chunk: &StreamingChunk) -> String {
    format!("{:x}", chunk.id as u64)
}

fn next_opening_id() -> String {
    static NEXT: AtomicU64 = AtomicU64::new(1);
    let n = NEXT.fetch_add(1, Ordering::Relaxed);
    let ms = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0);
    format!("{:x}{:x}", ms & 0xffff_ffff, n)
}

/// 上游 `interleaveByTime`：按播放位置交错视频与音频分段，使边下边看时两条轨同步增长；
/// 字幕排最后，同一轨内保持原顺序。
pub fn interleave_by_time(chunks: Vec<Arc<StreamingChunk>>) -> Vec<Arc<StreamingChunk>> {
    let (subtitles, media): (Vec<_>, Vec<_>) = chunks.into_iter().partition(|c| c.tag == SUBS_TAG);
    let mut tracks: Vec<Vec<Arc<StreamingChunk>>> = Vec::new();
    let mut tags: Vec<String> = Vec::new();
    for chunk in &media {
        if let Some(index) = tags.iter().position(|t| t == &chunk.tag) {
            tracks[index].push(chunk.clone());
        } else {
            tags.push(chunk.tag.clone());
            tracks.push(vec![chunk.clone()]);
        }
    }
    if tracks.len() < 2 {
        return media.into_iter().chain(subtitles).collect();
    }
    let timed = tracks
        .iter()
        .all(|track| track.iter().all(|c| c.init || c.duration > 0.0));
    let mut place: HashMap<i64, f64> = HashMap::new();
    for track in &tracks {
        let mut time = 0.0;
        for (i, chunk) in track.iter().enumerate() {
            let p = if timed { time } else { i as f64 / track.len() as f64 };
            place.insert(chunk.id, p);
            time += chunk.duration;
        }
    }
    let mut media = media;
    media.sort_by(|a, b| {
        place
            .get(&a.id)
            .unwrap_or(&0.0)
            .partial_cmp(place.get(&b.id).unwrap_or(&0.0))
            .unwrap_or(std::cmp::Ordering::Equal)
    });
    media.into_iter().chain(subtitles).collect()
}

/// 上游 `ivBytes`：HLS IV 十六进制转 16 字节（右侧补零/截断到 16 字节）。
pub fn iv_bytes(iv: &str) -> Vec<u8> {
    let hex = iv.strip_prefix("0x").or_else(|| iv.strip_prefix("0X")).unwrap_or(iv);
    let mut nibbles: Vec<u8> = hex
        .bytes()
        .filter_map(|b| (b as char).to_digit(16).map(|v| v as u8))
        .collect();
    let mut out = vec![0u8; 16];
    if nibbles.len() % 2 == 1 {
        nibbles.insert(0, 0);
    }
    let bytes: Vec<u8> = nibbles.chunks(2).map(|c| (c[0] << 4) | c[1]).collect();
    let start = bytes.len().saturating_sub(16);
    let slice = &bytes[start..];
    out[16 - slice.len()..].copy_from_slice(slice);
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicBool, AtomicI64};
    use std::sync::Mutex as StdMutex;

    struct TempFiles {
        dir: PathBuf,
        next_id: AtomicI64,
    }

    impl TempFiles {
        fn new(tag: &str) -> Arc<Self> {
            static SEQ: AtomicU64 = AtomicU64::new(1);
            let n = SEQ.fetch_add(1, Ordering::Relaxed);
            let dir = std::env::temp_dir().join(format!("qxdm-preview-{tag}-{}-{n}", std::process::id()));
            let _ = std::fs::remove_dir_all(&dir);
            std::fs::create_dir_all(&dir).unwrap();
            Arc::new(Self {
                dir,
                next_id: AtomicI64::new(1),
            })
        }

        fn chunk(&self, tag: &str, duration: f64, done: bool, init: bool) -> Arc<StreamingChunk> {
            let id = self.next_id.fetch_add(1, Ordering::SeqCst);
            let chunk = Arc::new(
                StreamingChunk::new(id, 0, "https://cdn.example.com/s.ts", tag)
                    .with_duration(duration)
                    .with_init(init),
            );
            if done {
                chunk.set_status(ChunkStatus::Finished);
            }
            chunk
        }

        fn chunk_section(&self, tag: &str, duration: f64, section: i32, init: bool) -> Arc<StreamingChunk> {
            let id = self.next_id.fetch_add(1, Ordering::SeqCst);
            Arc::new(
                StreamingChunk::new(id, 0, "https://cdn.example.com/s.ts", tag)
                    .with_duration(duration)
                    .with_discontinuity(section)
                    .with_init(init),
            )
        }

        fn file(&self, chunk: &StreamingChunk) -> PathBuf {
            self.dir.join(chunk.id.to_string())
        }

        fn finish(&self, chunk: &Arc<StreamingChunk>, content: &[u8]) {
            std::fs::write(self.file(chunk), content).unwrap();
            chunk.set_status(ChunkStatus::Finished);
        }
    }

    fn ts() -> Vec<u8> {
        let mut data = vec![0u8; 188 * 20];
        let mut i = 0;
        while i < data.len() {
            data[i] = 0x47;
            i += 188;
        }
        data
    }

    fn mp4() -> Vec<u8> {
        let mut data = vec![0, 0, 0, 16];
        data.extend_from_slice(b"ftypiso5");
        data.extend_from_slice(&[0; 4]);
        data
    }

    fn preview(
        files: &Arc<TempFiles>,
        chunks: &[Arc<StreamingChunk>],
        keys: std::collections::BTreeMap<String, Vec<u8>>,
    ) -> StreamingPreview {
        let files = files.clone();
        let keys = Arc::new(StdMutex::new(keys));
        StreamingPreview::new(
            chunks.to_vec(),
            move |chunk| files.file(chunk),
            move || keys.lock().unwrap().clone(),
            || false,
        )
    }

    fn master_names(master: &str) -> (String, String) {
        let extract = |prefix: &str| {
            let start = master.find(prefix).unwrap();
            let end = master[start..].find(".m3u8").unwrap() + start + 5;
            master[start..end].to_string()
        };
        (extract("video-"), extract("audio-"))
    }

    #[test]
    fn playlist_lists_finished_segments_up_to_first_missing() {
        let files = TempFiles::new("list");
        let chunks: Vec<_> = (0..4)
            .map(|i| files.chunk("VIDEO", 3.5 + i as f64, false, false))
            .collect();
        let p = preview(&files, &chunks, Default::default());
        assert!(p.supported());
        assert!(p.playlist("index.m3u8").is_none());
        files.finish(&chunks[0], &ts());
        files.finish(&chunks[1], &ts());
        files.finish(&chunks[3], &ts());
        let text = p.playlist("video.m3u8").unwrap();
        assert_eq!(
            "#EXTM3U\n#EXT-X-VERSION:7\n#EXT-X-TARGETDURATION:7\n#EXT-X-MEDIA-SEQUENCE:0\n#EXT-X-PLAYLIST-TYPE:EVENT\n#EXTINF:3.500,\nseg/1.ts\n#EXTINF:4.500,\nseg/2.ts\n",
            text
        );
        assert_eq!(
            p.segment("2.ts").unwrap().path,
            files.file(&chunks[1]).to_string_lossy()
        );
        assert!(p.segment("3.ts").is_none());
        assert!(p.segment("../1.ts").is_none());
        assert!(p.playlist("other.m3u8").is_none());
    }

    #[test]
    fn separate_audio_gets_master_once_both_have_media() {
        let files = TempFiles::new("master");
        let v = files.chunk("VIDEO", 4.0, false, false);
        let a = files.chunk("AUDIO", 4.0, false, false);
        let p = preview(&files, &[v.clone(), a.clone()], Default::default());
        files.finish(&v, &ts());
        assert!(p.playlist("index.m3u8").is_none());
        files.finish(&a, &ts());
        let master = p.playlist("index.m3u8").unwrap();
        let (video, audio) = master_names(&master);
        assert!(master.contains("#EXT-X-MEDIA:TYPE=AUDIO"));
        assert!(p.playlist(&video).unwrap().contains("seg/1.ts"));
        assert!(p.playlist(&audio).unwrap().contains("seg/2.ts"));
    }

    #[test]
    fn first_read_gives_only_beginning_then_reload_gives_rest() {
        let files = TempFiles::new("first");
        let mut chunks = Vec::new();
        for _ in 0..20 {
            let c = files.chunk("VIDEO", 4.0, false, false);
            files.finish(&c, &ts());
            chunks.push(c);
        }
        chunks.push(files.chunk("VIDEO", 4.0, false, false));
        for _ in 0..40 {
            let c = files.chunk("AUDIO", 2.0, false, false);
            files.finish(&c, &ts());
            chunks.push(c);
        }
        chunks.push(files.chunk("AUDIO", 2.0, false, false));
        let p = preview(&files, &chunks, Default::default());
        for _ in 0..2 {
            let master = p.playlist("index.m3u8").unwrap();
            let (video, audio) = master_names(&master);
            let vfirst = p.playlist(&video).unwrap();
            assert_eq!(vfirst.lines().filter(|l| l.starts_with("seg/")).count(), 3);
            let afirst = p.playlist(&audio).unwrap();
            assert_eq!(afirst.lines().filter(|l| l.starts_with("seg/")).count(), 6);
            assert_eq!(
                p.playlist(&video)
                    .unwrap()
                    .lines()
                    .filter(|l| l.starts_with("seg/"))
                    .count(),
                20
            );
            assert_eq!(
                p.playlist(&audio)
                    .unwrap()
                    .lines()
                    .filter(|l| l.starts_with("seg/"))
                    .count(),
                40
            );
        }
    }

    #[test]
    fn a_track_that_is_ahead_is_listed_only_as_far_as_the_other() {
        let files = TempFiles::new("ahead");
        let v: Vec<_> = (0..12).map(|_| files.chunk("VIDEO", 4.0, false, false)).collect();
        let a: Vec<_> = (0..12).map(|_| files.chunk("AUDIO", 3.99, false, false)).collect();
        let chunks: Vec<_> = v.iter().chain(a.iter()).cloned().collect();
        let p = preview(&files, &chunks, Default::default());
        for c in &v[..10] {
            files.finish(c, &ts());
        }
        for c in &a[..4] {
            files.finish(c, &ts());
        }
        let video = p.playlist("video.m3u8").unwrap();
        let audio = p.playlist("audio.m3u8").unwrap();
        assert_eq!(video.lines().filter(|l| l.starts_with("seg/")).count(), 4);
        assert_eq!(audio.lines().filter(|l| l.starts_with("seg/")).count(), 4);
        for c in &a {
            files.finish(c, &ts());
        }
        let video = p.playlist("video.m3u8").unwrap();
        assert_eq!(video.lines().filter(|l| l.starts_with("seg/")).count(), 10);
        for c in &v {
            files.finish(c, &ts());
        }
        let video = p.playlist("video.m3u8").unwrap();
        assert_eq!(video.lines().filter(|l| l.starts_with("seg/")).count(), 12);
    }

    #[test]
    fn long_segments_start_with_one_also_without_separate_audio() {
        let files = TempFiles::new("long");
        let mut chunks = Vec::new();
        for _ in 0..5 {
            let c = files.chunk("VIDEO", 15.0, false, false);
            files.finish(&c, &ts());
            chunks.push(c);
        }
        chunks.push(files.chunk("VIDEO", 15.0, false, false));
        let p = preview(&files, &chunks, Default::default());
        let master = p.playlist("index.m3u8").unwrap();
        assert!(!master.lines().any(|line| line.starts_with("audio-")));
        let video = master
            .lines()
            .find(|line| line.starts_with("video-") && line.ends_with(".m3u8"))
            .unwrap()
            .to_string();
        let first = p.playlist(&video).unwrap();
        assert_eq!(first.lines().filter(|l| l.starts_with("seg/")).count(), 1);
        let all = p.playlist(&video).unwrap();
        assert_eq!(all.lines().filter(|l| l.starts_with("seg/")).count(), 5);
    }

    #[test]
    fn webm_segment_is_not_supported() {
        let files = TempFiles::new("webm");
        let chunk = files.chunk("VIDEO", 4.0, false, false);
        let p = preview(&files, &[chunk.clone()], Default::default());
        assert!(p.supported());
        let mut webm = vec![0x1A, 0x45, 0xDF, 0xA3];
        webm.extend(vec![0u8; 64]);
        files.finish(&chunk, &webm);
        assert!(!p.supported());
        assert!(p.segment(&format!("{}.bin", chunk.id)).is_none());
    }

    #[test]
    fn fmp4_gets_map_and_discontinuities() {
        let files = TempFiles::new("fmp4");
        let chunks = vec![
            files.chunk("VIDEO", 0.0, false, true),
            files.chunk("VIDEO", 4.0, false, false),
            files.chunk_section("VIDEO", 0.0, 1, true),
            files.chunk_section("VIDEO", 4.0, 1, false),
        ];
        files.finish(&chunks[0], &mp4());
        let p = preview(&files, &chunks, Default::default());
        assert!(p.playlist("index.m3u8").is_none());
        for chunk in &chunks[1..] {
            files.finish(chunk, &mp4());
        }
        let text = p.playlist("video.m3u8").unwrap();
        let tail: Vec<&str> = text.trim().lines().skip(5).collect();
        assert_eq!(
            vec![
                "#EXT-X-MAP:URI=\"seg/1.mp4\"",
                "#EXTINF:4.000,",
                "seg/2.m4s",
                "#EXT-X-DISCONTINUITY",
                "#EXT-X-MAP:URI=\"seg/3.mp4\"",
                "#EXTINF:4.000,",
                "seg/4.m4s",
            ],
            tail
        );
    }

    #[test]
    fn encrypted_segments_carry_local_key_and_iv() {
        let files = TempFiles::new("key");
        let mk = |id: i64, key: Option<&str>, iv: Option<&str>| {
            let mut chunk = StreamingChunk::new(id, 0, "https://cdn.example.com/s.ts", "VIDEO").with_duration(4.0);
            if let Some(key) = key {
                chunk = chunk
                    .with_key(Some(key.into()), iv.map(str::to_string))
                    .with_encrypted(true);
            }
            let chunk = Arc::new(chunk);
            files.finish(&chunk, &ts());
            chunk
        };
        let orphan = Arc::new(
            StreamingChunk::new(5, 0, "https://cdn.example.com/s.ts", "VIDEO")
                .with_duration(4.0)
                .with_encrypted(true),
        );
        files.finish(&orphan, &ts());
        let chunks = vec![
            mk(1, Some("https://k/1"), Some("0x1")),
            mk(2, Some("https://k/1"), Some("0x1")),
            mk(3, Some("https://k/2"), Some("0xff")),
            mk(4, None, None),
            orphan,
        ];
        let mut keys = std::collections::BTreeMap::new();
        keys.insert("https://k/2".to_string(), (0u8..16).collect());
        let p = preview(&files, &chunks, keys);
        let text = p.playlist("video.m3u8").unwrap();
        let key_lines: Vec<&str> = text.lines().filter(|l| l.starts_with("#EXT-X-KEY")).collect();
        assert_eq!(
            vec![
                "#EXT-X-KEY:METHOD=AES-128,URI=\"key/0\",IV=0x00000000000000000000000000000001",
                "#EXT-X-KEY:METHOD=AES-128,URI=\"key/1\",IV=0x000000000000000000000000000000ff",
                "#EXT-X-KEY:METHOD=NONE",
                "#EXT-X-KEY:METHOD=AES-128,URI=\"key/-1\"",
            ],
            key_lines
        );
        assert!(!text.contains("https://"));
        assert_eq!(p.key(1), Some((0u8..16).collect::<Vec<u8>>()));
        assert!(p.key(0).is_none());
        assert!(p.key(9).is_none());
        assert!(p.key(-1).is_none());
    }

    #[test]
    fn unsupported_without_durations() {
        let files = TempFiles::new("unsupported");
        let chunks = vec![files.chunk("VIDEO", 0.0, false, false)];
        assert!(!preview(&files, &chunks, Default::default()).supported());
        assert!(!preview(&files, &[], Default::default()).supported());
        let init_only = vec![files.chunk("VIDEO", 4.0, false, true)];
        assert!(!preview(&files, &init_only, Default::default()).supported());
    }

    #[test]
    fn interleave_fetches_video_and_audio_of_same_time_together() {
        let files = TempFiles::new("interleave");
        let v: Vec<_> = (0..3).map(|_| files.chunk("VIDEO", 6.0, false, false)).collect();
        let a: Vec<_> = (0..6).map(|_| files.chunk("AUDIO", 3.0, false, false)).collect();
        let s = files.chunk(SUBS_TAG, 0.0, false, false);
        let mut input = vec![s.clone()];
        input.extend(v.clone());
        input.extend(a.clone());
        let ids: Vec<i64> = interleave_by_time(input).iter().map(|c| c.id).collect();
        let mut expected = vec![
            v[0].id, a[0].id, a[1].id, v[1].id, a[2].id, a[3].id, v[2].id, a[4].id, a[5].id, s.id,
        ];
        assert_eq!(ids, expected.drain(..).collect::<Vec<_>>());
    }

    #[test]
    fn interleave_without_durations_goes_by_share() {
        let files = TempFiles::new("share");
        let v: Vec<_> = (0..2).map(|_| files.chunk("VIDEO", 0.0, false, false)).collect();
        let a: Vec<_> = (0..4).map(|_| files.chunk("AUDIO", 0.0, false, false)).collect();
        let mut input = v.clone();
        input.extend(a.clone());
        let ids: Vec<i64> = interleave_by_time(input).iter().map(|c| c.id).collect();
        assert_eq!(ids, vec![v[0].id, a[0].id, a[1].id, v[1].id, a[2].id, a[3].id]);
        assert_eq!(interleave_by_time(v.clone()).len(), v.len());
    }

    #[test]
    fn iv_is_padded_and_cut_to_16_bytes() {
        assert_eq!(iv_bytes("0xA"), vec![0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 10]);
        assert_eq!(iv_bytes(&"f".repeat(32)), vec![0xff; 16]);
    }
}
