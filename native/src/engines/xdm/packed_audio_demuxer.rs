//! 逐行移植自 XDM `media/muxer/transmux/packed/PackedAudioDemuxer.kt`：
//! HLS packed audio 分段（RFC 8216 §3.4）：裸 ADTS/MPEG audio/AC-3/E-AC-3 帧，段首 ID3v2
//! PRIV `com.apple.streaming.transportStreamTimestamp` 携带首个 33 位 MPEG-TS PTS。
//!
//! 上游：XDM https://github.com/subhra74/xdm
//! Copyright 2026 Subhra Das Gupta
//! SPDX-License-Identifier: GPL-3.0-or-later WITH AdditionRef-XDM-Android-Official-Store-Builds
//! 本项目按 AGPL-3.0-or-later 兼容方式并入，保留上游版权与许可声明。

use std::cell::RefCell;
use std::fs;
use std::path::Path;
use std::rc::Rc;

use super::ac3_reader::Ac3Reader;
use super::adts_reader::AdtsReader;
use super::es_common::{ElementaryStreamReader, SampleSink};
use super::mpeg_audio_reader::MpegAudioReader;
use super::sample_track::Track;
use super::ts_types::UnsupportedCodecException;

const ID3_HEADER_SIZE: usize = 10;
const TIMESTAMP_OWNER: &[u8] = b"com.apple.streaming.transportStreamTimestamp\0";

struct SharedSink(Rc<RefCell<Box<dyn SampleSink>>>);

impl SampleSink for SharedSink {
    fn write_sample_data(&mut self, data: &[u8], offset: usize, length: usize) -> i64 {
        self.0.borrow_mut().write_sample_data(data, offset, length)
    }
}

/// 上游 `PackedAudioDemuxer`。
pub struct PackedAudioDemuxer {
    sink: Rc<RefCell<Box<dyn SampleSink>>>,
    reader: Option<Box<dyn ElementaryStreamReader>>,
    wrap_offset: i64,
    last_pts: i64,
}

impl PackedAudioDemuxer {
    pub fn new(sink: Box<dyn SampleSink>) -> Self {
        Self {
            sink: Rc::new(RefCell::new(sink)),
            reader: None,
            wrap_offset: 0,
            last_pts: -1,
        }
    }

    pub fn tracks(&self) -> Vec<Track> {
        self.reader
            .as_ref()
            .map(|r| vec![r.track().clone()])
            .unwrap_or_default()
    }

    /// Parses one packed-audio segment, whose audio (or its ID3 tag) starts `from` bytes in.
    pub fn parse_segment(&mut self, path: impl AsRef<Path>, from: i64) {
        let data = fs::read(path.as_ref()).expect("read packed audio segment");
        let len = data.len();
        let mut pos = from.clamp(0, len as i64) as usize;
        let mut pts = -1i64;
        while is_id3(&data, pos) {
            let tag_end = (pos + id3_tag_size(&data, pos)).min(len);
            if let Some(found) = find_timestamp(&data, pos + ID3_HEADER_SIZE, tag_end) {
                pts = self.unwrap_timestamp(found);
            }
            pos = tag_end;
        }
        if pos >= len {
            return;
        }
        if self.reader.is_none() {
            let reader = self.create_reader(&data, pos).unwrap_or_else(|| {
                panic!(
                    "{}",
                    UnsupportedCodecException::new(&format!(
                        "Unrecognized packed audio segment: {}",
                        path.as_ref().display()
                    ))
                )
            });
            self.reader = Some(reader);
        }
        let length = len - pos;
        self.reader
            .as_mut()
            .unwrap()
            .consume(&data, pos, length, pts, pts);
    }

    pub fn finish(&mut self) {
        if let Some(reader) = self.reader.as_mut() {
            reader.finish();
        }
    }

    /// Picks the reader from the first frame's sync word.
    fn create_reader(&self, data: &[u8], pos: usize) -> Option<Box<dyn ElementaryStreamReader>> {
        if pos + 6 > data.len() {
            return None;
        }
        let b0 = data[pos];
        let b1 = data[pos + 1];
        let reader: Box<dyn ElementaryStreamReader> = if b0 == 0xFF && (b1 & 0xF6) == 0xF0 {
            // ADTS: 0xFFF sync + layer bits 00.
            Box::new(AdtsReader::new(Box::new(SharedSink(Rc::clone(&self.sink)))))
        } else if b0 == 0xFF && (b1 & 0xE0) == 0xE0 && (b1 & 0x06) != 0 {
            // MPEG audio: 0xFFE sync + non-zero layer bits.
            Box::new(MpegAudioReader::new(Box::new(SharedSink(Rc::clone(
                &self.sink,
            )))))
        } else if b0 == 0x0B && b1 == 0x77 {
            // AC-3 / E-AC-3 share the 0x0B77 syncword; bsid (byte 5, top 5 bits) > 10 is E-AC-3.
            let eac3 = ((data[pos + 5] as u32 & 0xFF) >> 3) > 10;
            Box::new(Ac3Reader::new(
                Box::new(SharedSink(Rc::clone(&self.sink))),
                eac3,
            ))
        } else {
            return None;
        };
        Some(reader)
    }

    /// Unwraps the 33-bit PTS into a monotonic timeline (same rule as the TS PES assembler).
    fn unwrap_timestamp(&mut self, pts: i64) -> i64 {
        if self.last_pts >= 0 && self.last_pts - pts > (1i64 << 32) {
            self.wrap_offset += 1i64 << 33;
        }
        self.last_pts = pts;
        pts + self.wrap_offset
    }
}

/// Whether an ID3v2 tag starts at `pos`.
pub fn is_id3(data: &[u8], pos: usize) -> bool {
    pos + ID3_HEADER_SIZE <= data.len()
        && data[pos] == b'I'
        && data[pos + 1] == b'D'
        && data[pos + 2] == b'3'
}

/// Total ID3v2 tag length: header + syncsafe body size + optional footer.
fn id3_tag_size(data: &[u8], pos: usize) -> usize {
    let mut body = 0usize;
    for k in 6..=9 {
        body = (body << 7) | (data[pos + k] as usize & 0x7F);
    }
    let footer = if data[pos + 5] & 0x10 != 0 { 10 } else { 0 };
    ID3_HEADER_SIZE + body + footer
}

/// Finds the transportStreamTimestamp PRIV payload in an ID3 tag body: owner string followed by an
/// 8-byte big-endian value whose low 33 bits are the PTS.
fn find_timestamp(data: &[u8], start: usize, end: usize) -> Option<i64> {
    let owner = TIMESTAMP_OWNER;
    let end = end.min(data.len());
    let mut i = start;
    while i + owner.len() + 8 <= end {
        if &data[i..i + owner.len()] == owner {
            let mut v = 0u64;
            for k in 0..8 {
                v = (v << 8) | (data[i + owner.len() + k] as u64 & 0xFF);
            }
            return Some((v & 0x1_FFFF_FFFF) as i64);
        }
        i += 1;
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engines::xdm::sample_codec::Codec;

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
            std::env::temp_dir().join(format!("qw-packed-audio-{}-{}", std::process::id(), name));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir.join("segment.aac")
    }

    fn adts_frame(payload: &[u8]) -> Vec<u8> {
        let frame_len = 7 + payload.len();
        let mut f = vec![0u8; 7];
        f[0] = 0xFF;
        f[1] = 0xF1;
        f[2] = 0x40 | (3 << 2);
        f[3] = ((2 << 6) as u8) | (((frame_len >> 11) & 3) as u8);
        f[4] = ((frame_len >> 3) & 0xFF) as u8;
        f[5] = (((frame_len & 7) << 5) | 0x1F) as u8;
        f[6] = 0xFC;
        f.extend_from_slice(payload);
        f
    }

    fn id3_timestamp_tag(pts: u64) -> Vec<u8> {
        let mut body = TIMESTAMP_OWNER.to_vec();
        body.extend_from_slice(&pts.to_be_bytes());
        let n = body.len();
        let mut tag = vec![b'I', b'D', b'3', 4, 0, 0];
        tag.extend_from_slice(&[
            ((n >> 21) & 0x7F) as u8,
            ((n >> 14) & 0x7F) as u8,
            ((n >> 7) & 0x7F) as u8,
            (n & 0x7F) as u8,
        ]);
        tag.extend_from_slice(&body);
        tag
    }

    #[test]
    fn parses_adts_segment_with_id3_timestamp() {
        let path = temp_file("adts");
        let p1 = vec![0x11u8; 10];
        let p2 = vec![0x22u8; 12];
        let mut segment = id3_timestamp_tag(90_000);
        segment.extend_from_slice(&adts_frame(&p1));
        segment.extend_from_slice(&adts_frame(&p2));
        fs::write(&path, &segment).unwrap();

        let out = Rc::new(RefCell::new(Vec::new()));
        let mut demuxer = PackedAudioDemuxer::new(Box::new(Capture(out.clone())));
        demuxer.parse_segment(&path, 0);
        demuxer.finish();
        let tracks = demuxer.tracks();
        assert_eq!(tracks.len(), 1);
        let t = &tracks[0];
        assert_eq!(t.codec, Codec::Aac);
        assert_eq!(t.sample_rate, 48_000);
        assert_eq!(t.samples.size(), 2);
        // 90 kHz 90000 -> 48 kHz anchor 48000, second frame +1024.
        assert_eq!(t.samples.pts(0), 48_000);
        assert_eq!(t.samples.pts(1), 49_024);
        assert_eq!(out.borrow().len(), 22);
        let _ = fs::remove_dir_all(path.parent().unwrap());
    }

    #[test]
    fn skips_leading_bytes_and_continues_without_tag() {
        let path = temp_file("cont");
        let dir = path.parent().unwrap();
        let seg1 = dir.join("s1.aac");
        let seg2 = dir.join("s2.aac");
        let f1 = adts_frame(&[0x33u8; 8]);
        let f2 = adts_frame(&[0x44u8; 8]);
        fs::write(&seg1, &f1).unwrap();
        // Segment 2 has no ID3 tag: continues the timeline from the first segment.
        fs::write(&seg2, &f2).unwrap();
        let out = Rc::new(RefCell::new(Vec::new()));
        let mut demuxer = PackedAudioDemuxer::new(Box::new(Capture(out.clone())));
        demuxer.parse_segment(&seg1, 0);
        demuxer.parse_segment(&seg2, 0);
        demuxer.finish();
        let tracks = demuxer.tracks();
        assert_eq!(tracks[0].samples.size(), 2);
        assert_eq!(tracks[0].samples.pts(0), 0);
        assert_eq!(tracks[0].samples.pts(1), 1024);
        assert_eq!(out.borrow().len(), 16);
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn rejects_unrecognized_payload() {
        let path = temp_file("bad");
        fs::write(&path, vec![0x12u8; 32]).unwrap();
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let mut demuxer =
                PackedAudioDemuxer::new(Box::new(Capture(Rc::new(RefCell::new(Vec::new())))));
            demuxer.parse_segment(&path, 0);
        }));
        assert!(result.is_err());
        let _ = fs::remove_dir_all(path.parent().unwrap());
    }
}
