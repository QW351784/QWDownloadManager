//! 逐行移植自 XDM `media/muxer/transmux/flv/FlvDemuxer.kt`：
//! FLV 文件/分段解复用器，读取 MP4/Matroska 可直接承载的 H.264、HEVC、AAC、MP3；
//! 时间戳是 FLV 毫秒解码时间加组合偏移（轨道时标 1000 Hz），配置变化成为另一 sample entry。
//!
//! 上游：XDM https://github.com/subhra74/xdm
//! Copyright 2026 Subhra Das Gupta
//! SPDX-License-Identifier: GPL-3.0-or-later WITH AdditionRef-XDM-Android-Official-Store-Builds
//! 本项目按 AGPL-3.0-or-later 兼容方式并入，保留上游版权与许可声明。

use std::collections::HashSet;
use std::fs::File;
use std::io::{Read, Seek, SeekFrom};
use std::path::Path;

use super::es_common::SampleSink;
use super::h264_reader::H264Reader;
use super::h265_reader::H265Reader;
use super::sample_codec::Codec;
use super::sample_entries::SampleEntries;
use super::sample_track::Track;

const AAC_RATES: [i32; 13] = [
    96000, 88200, 64000, 48000, 44100, 32000, 24000, 22050, 16000, 12000, 11025, 8000, 7350,
];
const MP3_RATES: [i32; 3] = [44100, 48000, 32000];

struct NoSink;

impl SampleSink for NoSink {
    fn write_sample_data(&mut self, _data: &[u8], _offset: usize, _length: usize) -> i64 {
        0
    }
}

/// 上游 `FlvDemuxer`。
pub struct FlvDemuxer {
    sink: Box<dyn SampleSink>,
    video: Option<Track>,
    audio: Option<Track>,
    /// Sample entry index the next video / audio frames use.
    video_entry: i32,
    audio_entry: i32,
    /// Codecs already reported as unsupported.
    reported: HashSet<String>,
    /// Audio/video codecs seen that this demuxer leaves out.
    pub lost_streams: Vec<String>,
}

impl FlvDemuxer {
    pub fn new(sink: Box<dyn SampleSink>) -> Self {
        Self {
            sink,
            video: None,
            audio: None,
            video_entry: 1,
            audio_entry: 1,
            reported: HashSet::new(),
            lost_streams: Vec::new(),
        }
    }

    pub fn tracks(&self) -> Vec<Track> {
        let mut out = Vec::new();
        if let Some(video) = &self.video {
            out.push(video.clone());
        }
        if let Some(audio) = &self.audio {
            out.push(audio.clone());
        }
        out
    }

    /// `from` is where the FLV header starts when the file has other bytes in front of it.
    pub fn parse_segment(&mut self, path: impl AsRef<Path>, from: i64) {
        let mut raf = File::open(path.as_ref()).expect("open flv segment");
        let length = raf.metadata().map(|m| m.len() as i64).unwrap_or(0);
        if from + 9 > length {
            return;
        }
        raf.seek(SeekFrom::Start((from + 5).max(0) as u64))
            .expect("seek flv header");
        let mut hs = [0u8; 4];
        raf.read_exact(&mut hs).expect("read flv header");
        let header_size = u32::from_be_bytes(hs) as i64;
        let mut pos = from + header_size + 4; // past PreviousTagSize0
        let mut header = [0u8; 11];
        while pos + 11 <= length {
            raf.seek(SeekFrom::Start(pos as u64)).expect("seek flv tag");
            raf.read_exact(&mut header).expect("read flv tag header");
            let ty = header[0] & 0x1F;
            let encrypted = header[0] & 0x20 != 0;
            let size = u24(&header, 1);
            // Timestamp: 24 bits plus an extension byte holding bits 24-31, signed.
            let ts32 = (u24(&header, 4) | (((header[7] as i64) & 0xFF) << 24)) as i32;
            let dts = ts32 as i64;
            let data_start = pos + 11;
            if data_start + size > length {
                eprintln!(
                    "FLV: segment cut short inside a tag, the rest dropped: {}",
                    path.as_ref().display()
                );
                break;
            }
            if !encrypted && size > 0 && (ty == 8 || ty == 9) {
                let mut data = vec![0u8; size as usize];
                raf.read_exact(&mut data).expect("read flv tag");
                if ty == 9 {
                    self.video_tag(&data, dts);
                } else {
                    self.audio_tag(&data, dts);
                }
            }
            pos = data_start + size + 4; // PreviousTagSize
        }
    }

    pub fn finish(&mut self) {}

    // ---- video ----

    fn video_tag(&mut self, d: &[u8], dts: i64) {
        if d.is_empty() {
            return;
        }
        let b0 = d[0];
        if b0 & 0x80 != 0 {
            // Enhanced FLV: frame type, packet type, FourCC.
            if d.len() < 5 {
                return;
            }
            let frame_type = (b0 >> 4) & 0x07;
            let packet_type = b0 & 0x0F;
            let fourcc = String::from_utf8_lossy(&d[1..5]).into_owned();
            let hevc = match fourcc.as_str() {
                "avc1" => false,
                "hvc1" => true,
                _ => {
                    self.unsupported(&format!("video {fourcc}"));
                    return;
                }
            };
            match packet_type {
                0 => self.video_config(&d[5..], hevc),
                1 => {
                    if d.len() > 8 {
                        self.video_frame(d, 8, dts, si24(d, 5), frame_type == 1);
                    }
                }
                3 => self.video_frame(d, 5, dts, 0, frame_type == 1),
                2 | 4 => {}
                _ => self.unsupported(&format!("enhanced FLV packet type {packet_type}")),
            }
            return;
        }
        let frame_type = b0 >> 4;
        let hevc = match b0 & 0x0F {
            7 => false,
            12 => true, // HEVC under codec id 12, as Chinese CDNs and ffmpeg write it
            codec => {
                self.unsupported(&format!("video codec id {codec}"));
                return;
            }
        };
        if frame_type == 5 || d.len() < 5 {
            return; // video info / command frame
        }
        match d[1] {
            0 => self.video_config(&d[5..], hevc),
            1 => self.video_frame(d, 5, dts, si24(d, 2), frame_type == 1),
            _ => {}
        }
    }

    fn video_config(&mut self, record: &[u8], hevc: bool) {
        if record.len() < if hevc { 23 } else { 7 } {
            return;
        }
        // The picture size (and colour, aspect ratio) from the SPS, through the stream readers' parser.
        let (width, height, entry) = if hevc {
            let mut reader = H265Reader::new(Box::new(NoSink));
            for nal in parameter_sets(record, true) {
                reader.core.read_parameter_set(&nal);
            }
            let track = reader.core.track();
            let entry = SampleEntries::visual_entry("hvc1", track, "hvcC", record);
            (track.width, track.height, entry)
        } else {
            let mut reader = H264Reader::new(Box::new(NoSink));
            for nal in parameter_sets(record, false) {
                reader.core.read_parameter_set(&nal);
            }
            let track = reader.core.track();
            let entry = SampleEntries::visual_entry("avc1", track, "avcC", record);
            (track.width, track.height, entry)
        };
        if self.video.is_none() {
            let mut t = Track::new(Codec::OtherVideo);
            t.timescale = 1000;
            t.width = width;
            t.height = height;
            t.sample_entry_box = Some(entry);
            self.video = Some(t);
            self.video_entry = 1;
        } else if let Some(t) = self.video.as_mut() {
            self.video_entry = t.description_index_for(&entry);
        }
    }

    /// A frame at `from` in `d`: decode time `dts` ms, presented `cts` ms later.
    fn video_frame(&mut self, d: &[u8], from: usize, dts: i64, cts: i64, key: bool) {
        if self.video.is_none() || from >= d.len() {
            return;
        }
        let length = d.len() - from;
        let offset = self.sink.write_sample_data(d, from, length);
        let entry = self.video_entry;
        if let Some(t) = self.video.as_ref() {
            t.samples
                .add(offset, length as i32, dts + cts, dts, key, entry);
        }
    }

    // ---- audio ----

    fn audio_tag(&mut self, d: &[u8], dts: i64) {
        if d.is_empty() {
            return;
        }
        let format = (d[0] >> 4) as i32;
        match format {
            10 => {
                // AAC
                if d.len() < 3 {
                    return;
                }
                if d[1] == 0 {
                    self.aac_config(&d[2..]);
                } else {
                    self.audio_frame(d, 2, dts);
                }
            }
            2 | 14 => {
                // MP3
                if d.len() < 5 {
                    return;
                }
                if self.audio.is_none() && self.mp3_track(d, 1).is_none() {
                    return;
                }
                self.audio_frame(d, 1, dts);
            }
            _ => self.unsupported(&format!("audio format {format}")),
        }
    }

    fn aac_config(&mut self, asc: &[u8]) {
        if asc.len() < 2 {
            return;
        }
        if self.audio.is_none() {
            let mut t = Track::new(Codec::Aac);
            t.timescale = 1000;
            configure_aac(&mut t, asc);
            self.audio = Some(t);
            self.audio_entry = 1;
            return;
        }
        let t = self.audio.as_mut().unwrap();
        if t.audio_specific_config.as_deref() == Some(asc) {
            return;
        }
        // A new config: the old one is frozen as a sample entry, the new one becomes the next.
        if t.sample_entry_box.is_none() {
            t.sample_entry_box = SampleEntries::build(t);
        }
        configure_aac(t, asc);
        let new_entry = SampleEntries::build(t)
            .map(|entry| t.description_index_for(&entry))
            .unwrap_or(self.audio_entry);
        self.audio_entry = new_entry;
    }

    /// An MP3 track from the frame header at `from`; None when it isn't one.
    fn mp3_track(&mut self, d: &[u8], from: usize) -> Option<Track> {
        let h1 = d[from + 1];
        let h2 = d[from + 2];
        let h3 = d[from + 3];
        if d[from] != 0xFF || h1 & 0xE0 != 0xE0 {
            return None;
        }
        let version = (h1 >> 3) & 0x03; // 3: MPEG-1, 2: MPEG-2, 0: MPEG-2.5
        let layer = match (h1 >> 1) & 0x03 {
            3 => 1,
            2 => 2,
            1 => 3,
            _ => return None,
        };
        let base = *MP3_RATES.get(((h2 >> 2) & 0x03) as usize)?;
        let rate = match version {
            3 => base,
            2 => base / 2,
            0 => base / 4,
            _ => return None,
        };
        let mut t = Track::new(Codec::Mp3);
        t.timescale = 1000;
        t.sample_rate = rate;
        t.channel_count = if (h3 >> 6) == 3 { 1 } else { 2 };
        t.mpeg_audio_layer = layer;
        self.audio = Some(t.clone());
        Some(t)
    }

    fn audio_frame(&mut self, d: &[u8], from: usize, dts: i64) {
        if self.audio.is_none() || from >= d.len() {
            return;
        }
        let length = d.len() - from;
        let offset = self.sink.write_sample_data(d, from, length);
        let entry = self.audio_entry;
        if let Some(t) = self.audio.as_ref() {
            t.samples.add(offset, length as i32, dts, dts, true, entry);
        }
    }

    // ---- helpers ----

    fn unsupported(&mut self, what: &str) {
        if self.reported.insert(what.to_string()) {
            eprintln!("FLV: {what} isn't supported, left out");
            if what.starts_with("video") || what.starts_with("audio") {
                let message = format!("FLV {what}");
                if !self.lost_streams.contains(&message) {
                    self.lost_streams.push(message);
                }
            }
        }
    }
}

/// AudioSpecificConfig, rate and channels from `asc` (ISO/IEC 14496-3 1.6.2.1).
fn configure_aac(t: &mut Track, asc: &[u8]) {
    let mut bits: i64 = (((asc[0] as i64 & 0xFF) << 8) | (asc[1] as i64 & 0xFF)) << 16;
    if asc.len() > 2 {
        bits |= (asc[2] as i64 & 0xFF) << 8;
    }
    if asc.len() > 3 {
        bits |= asc[3] as i64 & 0xFF;
    }
    let mut shift = 32i32;
    let mut take = |n: i32| -> i32 {
        shift -= n;
        ((bits >> shift) & ((1i64 << n) - 1)) as i32
    };
    if take(5) == 31 {
        take(6);
    }
    let freq_index = take(4);
    let rate = if freq_index == 15 {
        take(24)
    } else {
        AAC_RATES.get(freq_index as usize).copied().unwrap_or(0)
    };
    t.audio_specific_config = Some(asc.to_vec());
    t.sample_rate = rate;
    t.channel_count = match take(4) {
        7 => 8,
        it => it,
    };
}

/// The NAL units of an `avcC` / `hvcC` record's parameter set arrays.
fn parameter_sets(r: &[u8], hevc: bool) -> Vec<Vec<u8>> {
    let mut out = Vec::new();
    let u16_at = |o: usize| -> Option<usize> {
        Some(((*r.get(o)? as usize & 0xFF) << 8) | (*r.get(o + 1)? as usize & 0xFF))
    };
    if hevc {
        if r.len() < 23 {
            return out;
        }
        let mut p = 23usize;
        let arrays = r[22] as usize;
        for _ in 0..arrays {
            let Some(n) = r.get(p + 1).map(|v| *v as usize) else {
                break;
            };
            p += 3;
            for _ in 0..n {
                let Some(len) = u16_at(p) else { return out };
                if p + 2 + len > r.len() {
                    return out;
                }
                out.push(r[p + 2..p + 2 + len].to_vec());
                p += 2 + len;
            }
        }
    } else {
        if r.len() < 6 {
            return out;
        }
        let mut p = 6usize;
        let sps_count = r[5] as usize & 0x1F;
        for _ in 0..sps_count {
            let Some(len) = u16_at(p) else { return out };
            if p + 2 + len > r.len() {
                return out;
            }
            out.push(r[p + 2..p + 2 + len].to_vec());
            p += 2 + len;
        }
        let Some(&pps_count) = r.get(p) else {
            return out;
        };
        p += 1;
        for _ in 0..(pps_count as usize & 0xFF) {
            let Some(len) = u16_at(p) else { return out };
            if p + 2 + len > r.len() {
                return out;
            }
            out.push(r[p + 2..p + 2 + len].to_vec());
            p += 2 + len;
        }
    }
    out
}

fn u24(b: &[u8], o: usize) -> i64 {
    (((b[o] as i64) & 0xFF) << 16) | (((b[o + 1] as i64) & 0xFF) << 8) | ((b[o + 2] as i64) & 0xFF)
}

/// Signed 24-bit composition offset.
fn si24(b: &[u8], o: usize) -> i64 {
    let v = u24(b, o);
    if v & 0x80_0000 != 0 {
        v - 0x100_0000
    } else {
        v
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;
    use std::rc::Rc;

    struct Capture(Rc<RefCell<Vec<u8>>>);
    impl SampleSink for Capture {
        fn write_sample_data(&mut self, data: &[u8], offset: usize, length: usize) -> i64 {
            let at = self.0.borrow().len() as i64;
            self.0
                .borrow_mut()
                .extend_from_slice(&data[offset..offset + length]);
            at
        }
    }

    fn temp_file(name: &str) -> std::path::PathBuf {
        let dir =
            std::env::temp_dir().join(format!("qw-flv-demuxer-{}-{}", std::process::id(), name));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir.join("in.flv")
    }

    fn flv_tag(ty: u8, dts: i64, data: &[u8]) -> Vec<u8> {
        let mut out = Vec::new();
        out.push(ty);
        let size = data.len();
        out.extend_from_slice(&[(size >> 16) as u8, (size >> 8) as u8, size as u8]);
        let ts = dts as u32;
        out.extend_from_slice(&[
            ((ts >> 16) & 0xFF) as u8,
            ((ts >> 8) & 0xFF) as u8,
            (ts & 0xFF) as u8,
        ]);
        out.push((ts >> 24) as u8);
        out.extend_from_slice(&[0, 0, 0]); // stream id
        out.extend_from_slice(data);
        out.extend_from_slice(&((11 + data.len()) as u32).to_be_bytes());
        out
    }

    fn flv_file(tags: &[Vec<u8>]) -> Vec<u8> {
        let mut out = b"FLV\x01\x05\x00\x00\x00\x09\x00\x00\x00\x00".to_vec();
        for tag in tags {
            out.extend_from_slice(tag);
        }
        out
    }

    fn avc_config() -> Vec<u8> {
        // version 1, baseline, level 3.1, lengthSizeMinusOne=3, 0 SPS, 0 PPS.
        vec![1, 0x42, 0, 0x1F, 0xFF, 0xE0, 0x00]
    }

    fn video_config_tag(dts: i64) -> Vec<u8> {
        let mut d = vec![0x17, 0, 0, 0, 0];
        d.extend_from_slice(&avc_config());
        flv_tag(9, dts, &d)
    }

    fn video_frame_tag(dts: i64, cts: i32, payload: &[u8]) -> Vec<u8> {
        let mut d = vec![0x27, 1];
        d.extend_from_slice(&cts.to_be_bytes()[1..]);
        d.extend_from_slice(payload);
        flv_tag(9, dts, &d)
    }

    fn aac_config_tag(dts: i64, asc: &[u8]) -> Vec<u8> {
        let mut d = vec![0xAF, 0];
        d.extend_from_slice(asc);
        flv_tag(8, dts, &d)
    }

    fn aac_frame_tag(dts: i64, payload: &[u8]) -> Vec<u8> {
        let mut d = vec![0xAF, 1];
        d.extend_from_slice(payload);
        flv_tag(8, dts, &d)
    }

    #[test]
    fn parses_h264_and_aac_tags_into_tracks() {
        let path = temp_file("av");
        let bytes = flv_file(&[
            video_config_tag(0),
            video_frame_tag(100, 40, &[1, 2, 3, 4]),
            aac_config_tag(0, &[0x11, 0x90]),
            aac_frame_tag(120, &[9, 8, 7]),
        ]);
        std::fs::write(&path, &bytes).unwrap();
        let out = Rc::new(RefCell::new(Vec::new()));
        let mut demuxer = FlvDemuxer::new(Box::new(Capture(out.clone())));
        demuxer.parse_segment(&path, 0);
        let tracks = demuxer.tracks();
        assert_eq!(tracks.len(), 2);
        let video = &tracks[0];
        assert_eq!(video.codec, Codec::OtherVideo);
        assert_eq!(video.timescale, 1000);
        assert!(video.sample_entry_box.as_ref().unwrap()[4..8].eq(b"avc1"));
        assert_eq!(video.samples.size(), 1);
        assert_eq!(video.samples.pts(0), 140);
        assert_eq!(video.samples.dts(0), 100);
        assert_eq!(video.samples.sample_size(0), 4);
        assert!(!video.samples.is_keyframe(0));
        assert_eq!(video.samples.description_index(0), 1);

        let audio = &tracks[1];
        assert_eq!(audio.codec, Codec::Aac);
        assert_eq!(audio.timescale, 1000);
        assert_eq!(audio.sample_rate, 48000);
        assert_eq!(audio.channel_count, 2);
        assert_eq!(audio.samples.size(), 1);
        assert_eq!(audio.samples.pts(0), 120);
        assert_eq!(*out.borrow(), vec![1, 2, 3, 4, 9, 8, 7]);
        let _ = std::fs::remove_dir_all(path.parent().unwrap());
    }

    #[test]
    fn aac_config_change_creates_another_sample_entry() {
        let path = temp_file("aac2");
        let seg1 = flv_file(&[aac_config_tag(0, &[0x11, 0x90]), aac_frame_tag(23, &[1, 2])]);
        // MPEG-2 AAC-LC 44.1k stereo asc (0x1210) differs from 48k (0x1190).
        let seg2 = flv_file(&[aac_config_tag(0, &[0x12, 0x10]), aac_frame_tag(46, &[3, 4])]);
        std::fs::write(&path, &seg1).unwrap();
        let path2 = path.with_file_name("b.flv");
        std::fs::write(&path2, &seg2).unwrap();
        let mut demuxer = FlvDemuxer::new(Box::new(Capture(Rc::new(RefCell::new(Vec::new())))));
        demuxer.parse_segment(&path, 0);
        demuxer.parse_segment(&path2, 0);
        let tracks = demuxer.tracks();
        let audio = &tracks[0];
        assert_eq!(audio.sample_rate, 44100);
        assert_eq!(audio.samples.size(), 2);
        assert_eq!(audio.samples.description_index(0), 1);
        assert_eq!(audio.samples.description_index(1), 2);
        assert_eq!(audio.additional_sample_entries.len(), 1);
        let _ = std::fs::remove_dir_all(path.parent().unwrap());
    }

    #[test]
    fn reports_unsupported_codecs_and_ignores_encrypted_tags() {
        let path = temp_file("lost");
        let vp6 = flv_tag(9, 0, &[0x14, 0, 0, 0, 0, 1, 2]);
        let rawaudio = flv_tag(8, 0, &[0xB0, 1, 2, 3]);
        let mut encrypted = video_frame_tag(10, 0, &[1, 2, 3]);
        encrypted[0] |= 0x20; // encrypted flag
        let bytes = flv_file(&[vp6, rawaudio, encrypted]);
        std::fs::write(&path, &bytes).unwrap();
        let out = Rc::new(RefCell::new(Vec::new()));
        let mut demuxer = FlvDemuxer::new(Box::new(Capture(out.clone())));
        demuxer.parse_segment(&path, 0);
        assert!(demuxer.tracks().is_empty());
        assert_eq!(demuxer.lost_streams.len(), 2);
        assert!(demuxer.lost_streams[0].contains("video codec id 4"));
        assert!(demuxer.lost_streams[1].contains("audio format 11"));
        assert!(out.borrow().is_empty());
        let _ = std::fs::remove_dir_all(path.parent().unwrap());
    }

    #[test]
    fn parses_mp3_audio_header_into_track() {
        let path = temp_file("mp3");
        // MPEG-1 Layer III, 128kbps, 44.1kHz, stereo: FF FB 90 64 + 4 payload bytes.
        let data = [0x2F, 0xFF, 0xFB, 0x90, 0x64, 1, 2, 3, 4];
        let tag = flv_tag(8, 50, &data);
        std::fs::write(&path, flv_file(&[tag])).unwrap();
        let mut demuxer = FlvDemuxer::new(Box::new(Capture(Rc::new(RefCell::new(Vec::new())))));
        demuxer.parse_segment(&path, 0);
        let tracks = demuxer.tracks();
        assert_eq!(tracks[0].codec, Codec::Mp3);
        assert_eq!(tracks[0].sample_rate, 44100);
        assert_eq!(tracks[0].channel_count, 2);
        assert_eq!(tracks[0].mpeg_audio_layer, 3);
        assert_eq!(tracks[0].samples.size(), 1);
        assert_eq!(tracks[0].samples.pts(0), 50);
        assert_eq!(tracks[0].samples.sample_size(0), 8);
        let _ = std::fs::remove_dir_all(path.parent().unwrap());
    }
}
