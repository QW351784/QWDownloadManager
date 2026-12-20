//! 逐行移植自 XDM `downloaders/web/streaming/downloader/PlaylistFolder.kt`：
//! 分段无法合并时把已解密分段移入 `playlist/` 文件夹并生成 HLS 播放列表（单轨媒体清单或音视频主清单），
//! 供 VLC/mpv/ffmpeg 直接播放，由宿主 `commitOutputFolder` 发布。
//!
//! 上游：XDM https://github.com/subhra74/xdm
//! Copyright 2026 Subhra Das Gupta
//! SPDX-License-Identifier: GPL-3.0-or-later WITH AdditionRef-XDM-Android-Official-Store-Builds
//! 本项目按 AGPL-3.0-or-later 兼容方式并入，保留上游版权与许可声明。

use std::fs::{self, File};
use std::io::Read;
use std::path::{Path, PathBuf};

use super::audio_frames::audio_frame_at;
use super::es_common::SampleSink;
use super::mp4_demuxer::Mp4Demuxer;
use super::segment_probe::{locate, Container};

pub const ENTRY: &str = "index.m3u8";
const PACKED_EXTENSIONS: [&str; 6] = ["aac", "ac3", "ec3", "eac3", "mp3", "mp2"];

/// 上游 `PlaylistFolder.Segment`。
#[derive(Clone, Debug)]
pub struct PlaylistSegment {
    pub file: PathBuf,
    pub duration: f64,
    pub section: i32,
    pub init: bool,
}

struct Rendition {
    playlist: String,
    bytes: i64,
    seconds: f64,
}

/// 上游 `PlaylistFolder`。
#[derive(Clone, Debug)]
pub struct PlaylistFolder {
    pub dir: PathBuf,
}

impl PlaylistFolder {
    pub fn new(temp_folder: impl AsRef<Path>) -> Self {
        Self {
            dir: temp_folder.as_ref().join("playlist"),
        }
    }

    pub fn is_built(&self) -> bool {
        self.dir.join(ENTRY).is_file()
    }

    /// 上游 `canCarry`：所有分段都是 HLS 播放列表能承载的 TS/fMP4/packed audio。
    pub fn can_carry(&self, segments: &[PlaylistSegment]) -> bool {
        !segments.is_empty()
            && segments.iter().all(|segment| match locate(&segment.file) {
                Some(located) => matches!(
                    located.container,
                    Container::Ts | Container::Mp4 | Container::PackedAudio
                ),
                None => false,
            })
    }

    /// 上游 `build`：移动音视频分段到 `dir` 并写播放列表；失败返回 false。
    pub fn build(&mut self, video: &[PlaylistSegment], audio: &[PlaylistSegment]) -> bool {
        let result = (|| -> std::io::Result<()> {
            fs::create_dir_all(&self.dir)?;
            let v = self.rendition("video", video)?;
            let a = if audio.is_empty() {
                None
            } else {
                Some(self.rendition("audio", audio)?)
            };
            match a {
                None => fs::write(self.dir.join(ENTRY), v.playlist)?,
                Some(a) => {
                    fs::write(self.dir.join("video.m3u8"), v.playlist)?;
                    fs::write(self.dir.join("audio.m3u8"), a.playlist)?;
                    let seconds = v.seconds.max(1.0);
                    let bandwidth = (((v.bytes + a.bytes) as f64 * 8.0) / seconds) as i64;
                    let bandwidth = bandwidth.max(1);
                    let master = format!(
                        "#EXTM3U\n#EXT-X-VERSION:7\n#EXT-X-MEDIA:TYPE=AUDIO,GROUP-ID=\"audio\",NAME=\"audio\",DEFAULT=YES,AUTOSELECT=YES,URI=\"audio.m3u8\"\n#EXT-X-STREAM-INF:BANDWIDTH={bandwidth},AUDIO=\"audio\"\nvideo.m3u8\n"
                    );
                    fs::write(self.dir.join(ENTRY), master)?;
                }
            }
            Ok(())
        })();
        result.is_ok()
    }

    fn rendition(&self, prefix: &str, segments: &[PlaylistSegment]) -> std::io::Result<Rendition> {
        let mut names = Vec::with_capacity(segments.len());
        let mut inits = vec![false; segments.len()];
        for (index, segment) in segments.iter().enumerate() {
            let located = locate(&segment.file);
            let is_init = segment.init
                || located
                    .map(|found| {
                        found.container == Container::Mp4
                            && is_init_segment(&segment.file, found.offset)
                    })
                    .unwrap_or(false);
            inits[index] = is_init;
            let ext = match located.map(|found| found.container) {
                Some(Container::Ts) => "ts".to_string(),
                Some(Container::Mp4) => {
                    if is_init {
                        "mp4".to_string()
                    } else {
                        "m4s".to_string()
                    }
                }
                Some(Container::PackedAudio) => segment
                    .file
                    .file_name()
                    .map(|name| name.to_string_lossy().to_lowercase())
                    .and_then(|name| name.rsplit('.').next().map(str::to_string))
                    .filter(|ext| PACKED_EXTENSIONS.contains(&ext.as_str()))
                    .unwrap_or_else(|| "aac".to_string()),
                _ => "bin".to_string(),
            };
            let name = format!("{prefix}_{index:05}.{ext}");
            let target = self.dir.join(&name);
            if !target.is_file() && fs::rename(&segment.file, &target).is_err() {
                fs::copy(&segment.file, &target)?;
                let _ = fs::remove_file(&segment.file);
            }
            names.push(name);
        }
        let files: Vec<PathBuf> = names.iter().map(|name| self.dir.join(name)).collect();
        let durations = durations(segments, &files, &inits);
        let mut playlist = String::from("#EXTM3U\n#EXT-X-VERSION:7\n");
        let target_duration = durations
            .iter()
            .copied()
            .fold(None::<f64>, |max, value| {
                Some(max.map_or(value, |m| m.max(value)))
            })
            .unwrap_or(1.0)
            .ceil() as i64;
        playlist.push_str(&format!(
            "#EXT-X-TARGETDURATION:{}\n",
            target_duration.max(1)
        ));
        playlist.push_str("#EXT-X-MEDIA-SEQUENCE:0\n#EXT-X-PLAYLIST-TYPE:VOD\n");
        let mut section = segments.first().map(|segment| segment.section);
        for index in 0..segments.len() {
            if section != Some(segments[index].section) {
                playlist.push_str("#EXT-X-DISCONTINUITY\n");
                section = Some(segments[index].section);
            }
            if inits[index] {
                playlist.push_str(&format!("#EXT-X-MAP:URI=\"{}\"\n", names[index]));
                continue;
            }
            playlist.push_str(&format!(
                "#EXTINF:{:.3},\n{}\n",
                durations[index], names[index]
            ));
        }
        playlist.push_str("#EXT-X-ENDLIST\n");
        let bytes = files
            .iter()
            .map(|file| {
                fs::metadata(file)
                    .map(|meta| meta.len() as i64)
                    .unwrap_or(0)
            })
            .sum();
        Ok(Rendition {
            playlist,
            bytes,
            seconds: durations.iter().sum(),
        })
    }
}

fn durations(segments: &[PlaylistSegment], files: &[PathBuf], inits: &[bool]) -> Vec<f64> {
    let mut out: Vec<f64> = (0..segments.len())
        .map(|index| {
            if inits[index] {
                0.0
            } else {
                segments[index].duration
            }
        })
        .collect();
    if out
        .iter()
        .enumerate()
        .all(|(index, value)| inits[index] || *value > 0.0)
    {
        return out;
    }
    let container = files
        .iter()
        .find(|file| {
            !file
                .file_name()
                .map(|name| name.to_string_lossy().ends_with(".mp4"))
                .unwrap_or(false)
        })
        .and_then(|file| locate(file))
        .map(|found| found.container);
    let measured = match container {
        Some(Container::Ts) => ts_durations(files, inits),
        Some(Container::Mp4) => fmp4_durations(files, inits),
        Some(Container::PackedAudio) => (0..files.len())
            .map(|index| {
                if inits[index] {
                    0.0
                } else {
                    packed_duration(&files[index])
                }
            })
            .collect(),
        _ => vec![0.0; files.len()],
    };
    let mut known: Vec<f64> = out
        .iter()
        .copied()
        .filter(|value| *value > 0.0)
        .chain(measured.iter().copied().filter(|value| *value > 0.0))
        .collect();
    let fallback = if known.is_empty() {
        6.0
    } else {
        known.iter().sum::<f64>() / known.len() as f64
    };
    for index in 0..out.len() {
        if !inits[index] && out[index] <= 0.0 {
            out[index] = if measured[index] > 0.0 {
                measured[index]
            } else {
                fallback
            };
        }
    }
    let _ = &mut known;
    out
}

fn ts_durations(files: &[PathBuf], inits: &[bool]) -> Vec<f64> {
    let first: Vec<Option<i64>> = files.iter().map(|file| first_pts(file)).collect();
    let mut out = vec![0.0; files.len()];
    for index in 0..files.len() {
        if inits[index] {
            continue;
        }
        let a = first[index];
        let b = first.get(index + 1).copied().flatten();
        if let (Some(a), Some(b)) = (a, b) {
            if b > a && b - a < 90_000i64 * 600 {
                out[index] = (b - a) as f64 / 90_000.0;
            }
        }
    }
    out
}

fn first_pts(file: &Path) -> Option<i64> {
    let mut data = Vec::new();
    File::open(file)
        .ok()?
        .take((188 * 2000) as u64)
        .read_to_end(&mut data)
        .ok()?;
    let n = data.len();
    let mut p = data.iter().position(|&b| b == 0x47).unwrap_or(0);
    while p + 188 <= n {
        if data[p] == 0x47 && data[p + 1] & 0x40 != 0 {
            let afc = (data[p + 3] >> 4) & 3;
            let mut i = p + 4;
            if afc == 3 {
                i += 1 + data[p + 4] as usize;
            }
            if afc != 2
                && i + 14 <= p + 188
                && data[i] == 0
                && data[i + 1] == 0
                && data[i + 2] == 1
                && (0xC0..=0xEF).contains(&data[i + 3])
                && data[i + 7] & 0x80 != 0
            {
                let o = i + 9;
                let pts = ((data[o] as i64 & 0x0E) << 29)
                    | ((data[o + 1] as i64 & 0xFF) << 22)
                    | ((data[o + 2] as i64 & 0xFE) << 14)
                    | ((data[o + 3] as i64 & 0xFF) << 7)
                    | ((data[o + 4] as i64 & 0xFE) >> 1);
                return Some(pts);
            }
        }
        p += 188;
    }
    None
}

/// 与上游 `Mp4Demuxer(object : SampleSink { writeSampleData(...) = 0L })` 一致：丢弃采样负载。
struct DiscardSamples;

impl SampleSink for DiscardSamples {
    fn write_sample_data(&mut self, _data: &[u8], _offset: usize, _length: usize) -> i64 {
        0
    }
}

fn fmp4_durations(files: &[PathBuf], inits: &[bool]) -> Vec<f64> {
    let mut out = vec![0.0; files.len()];
    let mut demux = Mp4Demuxer::new(Box::new(DiscardSamples));
    let mut first_sample = vec![0usize; files.len()];
    for (index, file) in files.iter().enumerate() {
        first_sample[index] = demux
            .tracks()
            .into_iter()
            .next()
            .map(|track| track.samples.size())
            .unwrap_or(0);
        let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            demux.parse_segment(file, 0);
        }));
    }
    let Some(track) = demux.tracks().into_iter().next() else {
        return out;
    };
    let samples = track.samples;
    let count = samples.size();
    for index in 0..files.len() {
        if inits[index] {
            continue;
        }
        let from = first_sample[index];
        let to = if index + 1 < files.len() {
            first_sample[index + 1]
        } else {
            count
        };
        if to < from + 1 || track.timescale <= 0 {
            continue;
        }
        let end = if to < count {
            samples.dts(to)
        } else {
            let last = samples.dts(to - 1);
            last + (last - samples.dts(from.max(to - 2))).max(0)
        };
        out[index] = (end - samples.dts(from)) as f64 / track.timescale as f64;
    }
    out
}

fn packed_duration(file: &Path) -> f64 {
    let Ok(data) = fs::read(file) else {
        return 0.0;
    };
    let mut pos = 0usize;
    let mut seconds = 0.0;
    while pos < data.len() {
        match audio_frame_at(&data, pos) {
            Some(frame) if frame.length > 0 => {
                seconds += frame.samples as f64 / frame.sample_rate as f64;
                pos += frame.length;
            }
            _ => pos += 1,
        }
    }
    seconds
}

fn is_init_segment(file: &Path, from: i64) -> bool {
    let Ok(mut handle) = File::open(file) else {
        return false;
    };
    let length = fs::metadata(file)
        .map(|meta| meta.len() as i64)
        .unwrap_or(0);
    let mut pos = from;
    let mut moov = false;
    let mut header = [0u8; 8];
    while pos + 8 <= length {
        if std::io::Seek::seek(&mut handle, std::io::SeekFrom::Start(pos as u64)).is_err()
            || handle.read_exact(&mut header).is_err()
        {
            break;
        }
        let size = ((header[0] as i64) << 24)
            | ((header[1] as i64) << 16)
            | ((header[2] as i64) << 8)
            | header[3] as i64;
        match &header[4..8] {
            b"moov" => moov = true,
            b"moof" | b"mdat" => return false,
            _ => {}
        }
        if size < 8 {
            break;
        }
        pos += size;
    }
    moov
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};

    static NEXT: AtomicU64 = AtomicU64::new(1);

    fn temp_root(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "xdm-playlist-folder-{name}-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::SeqCst)
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn ts_segment(bytes: usize) -> Vec<u8> {
        let mut out = Vec::new();
        let mut frames = 0;
        while out.len() < bytes || frames < 5 {
            out.extend_from_slice(&[0x47, 0x1F, 0xFF, 0x10]);
            out.extend(std::iter::repeat_n(0xFFu8, 184));
            frames += 1;
        }
        out
    }

    fn init_mp4() -> Vec<u8> {
        // 16 字节 moov box（size + type + 8 字节负载）。
        let mut out = 16u32.to_be_bytes().to_vec();
        out.extend_from_slice(b"moov");
        out.extend_from_slice(&[0u8; 8]);
        out
    }

    #[test]
    fn single_rendition_builds_vod_playlist_and_moves_segments() {
        let root = temp_root("single");
        let temp = root.join("tmp");
        fs::create_dir_all(&temp).unwrap();
        let first = temp.join("temp-1.tmp.ts");
        let second = temp.join("temp-2.tmp.ts");
        fs::write(&first, ts_segment(188 * 6)).unwrap();
        fs::write(&second, ts_segment(188 * 6)).unwrap();
        let segments = vec![
            PlaylistSegment {
                file: first.clone(),
                duration: 2.5,
                section: 0,
                init: false,
            },
            PlaylistSegment {
                file: second.clone(),
                duration: 3.0,
                section: 1,
                init: false,
            },
        ];
        let mut folder = PlaylistFolder::new(&temp);
        assert!(!folder.is_built());
        assert!(folder.can_carry(&segments));
        assert!(folder.build(&segments, &[]));
        assert!(folder.is_built());
        assert!(!first.exists());
        assert!(!second.exists());
        let playlist = fs::read_to_string(folder.dir.join(ENTRY)).unwrap();
        assert_eq!(
            playlist,
            "#EXTM3U\n#EXT-X-VERSION:7\n#EXT-X-TARGETDURATION:3\n#EXT-X-MEDIA-SEQUENCE:0\n#EXT-X-PLAYLIST-TYPE:VOD\n#EXTINF:2.500,\nvideo_00000.ts\n#EXT-X-DISCONTINUITY\n#EXTINF:3.000,\nvideo_00001.ts\n#EXT-X-ENDLIST\n"
        );
        assert!(folder.dir.join("video_00000.ts").is_file());
        assert!(folder.dir.join("video_00001.ts").is_file());
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn audio_rendition_writes_master_playlist() {
        let root = temp_root("audio");
        let temp = root.join("tmp");
        fs::create_dir_all(&temp).unwrap();
        let video = temp.join("temp-1.tmp.ts");
        let audio = temp.join("temp-2.tmp.aac");
        fs::write(&video, ts_segment(188 * 6)).unwrap();
        fs::write(&audio, ts_segment(188 * 6)).unwrap();
        let video_segments = vec![PlaylistSegment {
            file: video,
            duration: 4.0,
            section: 0,
            init: false,
        }];
        let mut audio_segments = vec![PlaylistSegment {
            file: audio.clone(),
            duration: 5.0,
            section: 0,
            init: false,
        }];
        // .aac 扩展名真实内容是 TS 时仍按 TS 作为容器，播放列表扩展名跟随探测出的 TS；
        // 换成真实 packed audio 时扩展名保留 aac。
        let mut folder = PlaylistFolder::new(&temp);
        assert!(folder.build(&video_segments, &audio_segments));
        let master = fs::read_to_string(folder.dir.join(ENTRY)).unwrap();
        assert!(master.contains("#EXT-X-MEDIA:TYPE=AUDIO"));
        assert!(master.contains("URI=\"audio.m3u8\""));
        assert!(master.ends_with("video.m3u8\n"));
        let vplaylist = fs::read_to_string(folder.dir.join("video.m3u8")).unwrap();
        assert!(vplaylist.ends_with("#EXTINF:4.000,\nvideo_00000.ts\n#EXT-X-ENDLIST\n"));
        let aplaylist = fs::read_to_string(folder.dir.join("audio.m3u8")).unwrap();
        assert!(aplaylist.ends_with("#EXTINF:5.000,\naudio_00000.ts\n#EXT-X-ENDLIST\n"));
        assert!(!audio.exists());
        // 未知容器不可承载。
        let junk = temp.join("junk.bin");
        fs::write(&junk, b"not a media segment").unwrap();
        audio_segments[0].file = junk;
        assert!(!folder.can_carry(&audio_segments));
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn init_segment_uses_ext_x_map_and_zero_duration() {
        let root = temp_root("init");
        let temp = root.join("tmp");
        fs::create_dir_all(&temp).unwrap();
        let init = temp.join("temp-1.tmp.mp4");
        let frag = temp.join("temp-2.tmp.m4s");
        fs::write(&init, init_mp4()).unwrap();
        let mut frag_bytes = Vec::new();
        frag_bytes.extend_from_slice(&12u32.to_be_bytes());
        frag_bytes.extend_from_slice(b"mdat");
        frag_bytes.extend_from_slice(&[0u8; 4]);
        fs::write(&frag, frag_bytes).unwrap();
        let segments = vec![
            PlaylistSegment {
                file: init.clone(),
                duration: 0.0,
                section: 0,
                init: true,
            },
            PlaylistSegment {
                file: frag.clone(),
                duration: 1.25,
                section: 0,
                init: false,
            },
        ];
        let mut folder = PlaylistFolder::new(&temp);
        assert!(folder.can_carry(&segments));
        assert!(folder.build(&segments, &[]));
        let playlist = fs::read_to_string(folder.dir.join(ENTRY)).unwrap();
        assert!(playlist.contains("#EXT-X-MAP:URI=\"video_00000.mp4\"\n"));
        assert!(playlist.contains("#EXTINF:1.250,\nvideo_00001.m4s\n"));
        assert!(!playlist.contains("#EXTINF:0.000"));
        let _ = fs::remove_dir_all(&root);
    }

    fn fmp4_init() -> Vec<u8> {
        use crate::engines::xdm::box_buf::BoxBuf;
        use crate::engines::xdm::sample_codec::DisplayMatrix;
        let mut b = BoxBuf::new();
        b.boxed("ftyp", |b| {
            b.fourcc("isom");
            b.u32(0);
            b.fourcc("isom");
        });
        b.boxed("moov", |b| {
            b.boxed("mvhd", |b| {
                b.full_box_header(0, 0);
                b.u32(0);
                b.u32(0);
                b.u32(1000);
                b.u32(0);
                for _ in 0..80 {
                    b.u32(0);
                }
            });
            b.boxed("mvex", |b| {
                b.boxed("trex", |b| {
                    b.full_box_header(0, 0);
                    b.u32(1);
                    b.u32(1);
                    b.u32(3000);
                    b.u32(4);
                    b.u32(0);
                });
            });
            b.boxed("trak", |b| {
                b.boxed("tkhd", |b| {
                    b.full_box_header(0, 3);
                    for _ in 0..4 {
                        b.u32(1);
                    }
                    for _ in 0..4 {
                        b.u32(0);
                    }
                    for _ in 0..4 {
                        b.u16(0);
                    }
                    for v in DisplayMatrix::UNITY {
                        b.u32(v as u32 as i64);
                    }
                    b.u32((320u32 << 16) as i64);
                    b.u32((240u32 << 16) as i64);
                });
                b.boxed("mdia", |b| {
                    b.boxed("mdhd", |b| {
                        b.full_box_header(0, 0);
                        b.u32(0);
                        b.u32(0);
                        b.u32(90000);
                        b.u32(0);
                        b.u16(0x55c4);
                        b.u16(0);
                    });
                    b.boxed("hdlr", |b| {
                        b.full_box_header(0, 0);
                        b.u32(0);
                        b.fourcc("vide");
                        b.u32(0);
                        b.u32(0);
                        b.u32(0);
                        b.fourcc("VideoHandler");
                        b.u8(0);
                    });
                    b.boxed("minf", |b| {
                        b.boxed("stbl", |b| {
                            b.boxed("stsd", |b| {
                                b.full_box_header(0, 0);
                                b.u32(1);
                                b.bytes(&[
                                    0, 0, 0, 16, b'a', b'v', b'c', b'1', 0, 0, 0, 0, 0, 0, 0, 0,
                                ]);
                            });
                        });
                    });
                });
            });
        });
        b.to_byte_array()
    }

    fn fmp4_media(tfdt: i64, sample_count: usize, payload: &[u8]) -> Vec<u8> {
        use crate::engines::xdm::box_buf::BoxBuf;
        let build_moof = |offset: usize| {
            let mut b = BoxBuf::new();
            b.boxed("moof", |b| {
                b.boxed("traf", |b| {
                    b.boxed("tfhd", |b| {
                        b.full_box_header(0, 0x020000);
                        b.u32(1);
                    });
                    b.boxed("tfdt", |b| {
                        b.full_box_header(0, 0);
                        b.u32(tfdt);
                    });
                    b.boxed("trun", |b| {
                        b.full_box_header(0, 0x000001);
                        b.u32(sample_count as i64);
                        b.u32_i(offset as i32);
                    });
                });
            });
            b.to_byte_array()
        };
        let moof = build_moof(0);
        let mut moof = build_moof(moof.len() + 8);
        moof.extend_from_slice(&((8 + payload.len()) as u32).to_be_bytes());
        moof.extend_from_slice(b"mdat");
        moof.extend_from_slice(payload);
        moof
    }

    #[test]
    fn fmp4_durations_use_mp4_demuxer_sample_times() {
        let root = temp_root("fmp4-durations");
        let init_path = root.join("init.mp4");
        let first = root.join("seg1.m4s");
        let second = root.join("seg2.m4s");
        fs::write(&init_path, fmp4_init()).unwrap();
        fs::write(&first, fmp4_media(9000, 2, &[1, 2, 3, 4, 5, 6, 7, 8])).unwrap();
        fs::write(&second, fmp4_media(15000, 2, &[1, 2, 3, 4, 5, 6, 7, 8])).unwrap();
        let files = vec![init_path, first, second];
        let durations = fmp4_durations(&files, &[true, false, false]);
        assert_eq!(durations[0], 0.0);
        assert!((durations[1] - 6000.0 / 90000.0).abs() < 1e-9);
        assert!((durations[2] - 6000.0 / 90000.0).abs() < 1e-9);
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn missing_duration_falls_back_to_six_seconds_for_unknown_container() {
        let root = temp_root("fallback");
        let temp = root.join("tmp");
        fs::create_dir_all(&temp).unwrap();
        let seg = temp.join("temp-1.tmp.bin");
        fs::write(&seg, b"opaque").unwrap();
        let segments = vec![PlaylistSegment {
            file: seg,
            duration: 0.0,
            section: 0,
            init: false,
        }];
        let mut folder = PlaylistFolder::new(&temp);
        // 无法识别容器时 canCarry 为 false，但播放列表仍按 6 秒兜底生成 bin 引用。
        assert!(!folder.can_carry(&segments));
        assert!(folder.build(&segments, &[]));
        let playlist = fs::read_to_string(folder.dir.join(ENTRY)).unwrap();
        assert!(playlist.contains("#EXT-X-TARGETDURATION:6\n"));
        assert!(playlist.contains("#EXTINF:6.000,\nvideo_00000.bin\n"));
        let _ = fs::remove_dir_all(&root);
    }
}
