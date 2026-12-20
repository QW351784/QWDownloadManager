//! 逐行移植自 XDM `media/muxer/transmux/ogg/OggWriter.kt`：
//! 把一个 Opus 轨写成 Ogg Opus 文件（`.opus`，RFC 7845）：OpusHead 页、OpusTags 页、
//! 然后原样写出各个 Opus packet。采样字节先落到 spool 临时文件，finish 时读回组页。
//!
//! 上游：XDM https://github.com/subhra74/xdm
//! Copyright 2026 Subhra Das Gupta
//! SPDX-License-Identifier: GPL-3.0-or-later WITH AdditionRef-XDM-Android-Official-Store-Builds
//! 本项目按 AGPL-3.0-or-later 兼容方式并入，保留上游版权与许可声明。

use std::fs::{self, File, OpenOptions};
use std::io::{BufWriter, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use std::time::{SystemTime, UNIX_EPOCH};

use super::container_writer::ContainerWriter;
use super::es_common::SampleSink;
use super::mkv::TrackLostException;
use super::sample_codec::Codec;
use super::sample_track::Track;

/// A page is closed once it holds this much audio (1 s at 48 kHz), as ffmpeg's Ogg muxer does.
const PAGE_SAMPLES: i64 = 48_000;
const VENDOR: &str = "XDM";

/// 上游 `OggWriter`。
pub struct OggWriter {
    output: PathBuf,
    spool_file: PathBuf,
    spool: Option<BufWriter<File>>,
    spool_pos: i64,
    repair_timeline: bool,
    cancelled: Option<Box<dyn FnMut() -> bool>>,
}

impl OggWriter {
    pub fn new(output: impl AsRef<Path>) -> Self {
        Self::with_options(output, None, None)
    }

    pub fn with_options(
        output: impl AsRef<Path>,
        spool_dir: Option<&Path>,
        cancelled: Option<Box<dyn FnMut() -> bool>>,
    ) -> Self {
        let output = output.as_ref().to_path_buf();
        let dir = spool_dir.map(|d| d.to_path_buf()).unwrap_or_else(|| {
            output
                .parent()
                .filter(|p| !p.as_os_str().is_empty())
                .map(|p| p.to_path_buf())
                .unwrap_or_else(|| PathBuf::from("."))
        });
        let name = output
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_else(|| "output".to_string());
        let spool_file = dir.join(format!("{name}.spool"));
        let spool = BufWriter::with_capacity(
            1 << 20,
            OpenOptions::new()
                .create(true)
                .write(true)
                .truncate(true)
                .open(&spool_file)
                .expect("open opus spool"),
        );
        Self {
            output,
            spool_file,
            spool: Some(spool),
            spool_pos: 0,
            repair_timeline: false,
            cancelled,
        }
    }

    /// A page holding whole `packets`; `granule` is the sample position at the end of the last one.
    #[allow(clippy::too_many_arguments)]
    fn write_page(
        out: &mut dyn Write,
        serial: u32,
        sequence: &mut u32,
        packets: &[Vec<u8>],
        granule: i64,
        bos: bool,
        eos: bool,
    ) {
        let mut lacing: Vec<u8> = Vec::new();
        for p in packets {
            for _ in 0..p.len() / 255 {
                lacing.push(255);
            }
            lacing.push((p.len() % 255) as u8);
        }
        assert!(
            lacing.len() <= 255,
            "Ogg page with {} segments",
            lacing.len()
        );
        let body_size: usize = packets.iter().map(|p| p.len()).sum();
        let mut page = vec![0u8; 27 + lacing.len() + body_size];
        page[0..4].copy_from_slice(b"OggS");
        page[4] = 0; // version
        page[5] = (if bos { 0x02 } else { 0 }) | (if eos { 0x04 } else { 0 });
        le_write(&mut page, 6, granule as u64, 8);
        le_write(&mut page, 14, serial as u64, 4);
        le_write(&mut page, 18, *sequence as u64, 4);
        *sequence = sequence.wrapping_add(1);
        // 22..25: CRC, computed with the field zero
        page[26] = lacing.len() as u8;
        let mut at = 27;
        for l in &lacing {
            page[at] = *l;
            at += 1;
        }
        for p in packets {
            page[at..at + p.len()].copy_from_slice(p);
            at += p.len();
        }
        let crc = ogg_crc(&page);
        le_write(&mut page, 22, crc as u64, 4);
        out.write_all(&page).expect("write ogg page");
    }
}

fn le_write(b: &mut [u8], at: usize, v: u64, n: usize) {
    for i in 0..n {
        b[at + i] = (v >> (8 * i)) as u8;
    }
}

/// Whether `b` starts with an `OpusHead` header of at least 19 bytes.
pub fn is_opus_head(b: &[u8]) -> bool {
    b.len() >= 19 && &b[0..8] == b"OpusHead"
}

/// An `OpusTags` header (RFC 7845 §5.2): the vendor string and no comments.
pub fn opus_tags() -> Vec<u8> {
    let vendor = VENDOR.as_bytes();
    let mut b = vec![0u8; 8 + 4 + vendor.len() + 4];
    b[0..8].copy_from_slice(b"OpusTags");
    b[8] = vendor.len() as u8;
    b[12..12 + vendor.len()].copy_from_slice(vendor);
    b
}

/// 48 kHz samples in an Opus packet, from its TOC byte and frame count (RFC 6716 §3.1); 0 when empty.
pub fn samples_in(p: &[u8]) -> i32 {
    let Some(&toc_byte) = p.first() else {
        return 0;
    };
    let toc = toc_byte as i32;
    let config = toc >> 3;
    let frame_samples = if config < 12 {
        [480, 960, 1920, 2880][(config & 3) as usize] // SILK: 10, 20, 40, 60 ms
    } else if config < 16 {
        [480, 960][(config & 1) as usize] // Hybrid: 10, 20 ms
    } else {
        [120, 240, 480, 960][(config & 3) as usize] // CELT: 2.5, 5, 10, 20 ms
    };
    let frames = match toc & 3 {
        0 => 1,
        3 => {
            if p.len() > 1 {
                (p[1] & 0x3F) as i32
            } else {
                0
            }
        }
        _ => 2,
    };
    frame_samples * frames
}

/// The Ogg page checksum: CRC-32 with polynomial 0x04C11DB7, no reflection, initial value 0, no final XOR.
pub fn ogg_crc(b: &[u8]) -> u32 {
    static TABLE: OnceLock<[u32; 256]> = OnceLock::new();
    let table = TABLE.get_or_init(|| {
        let mut table = [0u32; 256];
        for (n, slot) in table.iter_mut().enumerate() {
            let mut c = (n as u32) << 24;
            for _ in 0..8 {
                c = if c & 0x8000_0000 != 0 {
                    (c << 1) ^ 0x04C1_1DB7
                } else {
                    c << 1
                };
            }
            *slot = c;
        }
        table
    });
    let mut crc = 0u32;
    for &x in b {
        crc = (crc << 8) ^ table[(((crc >> 24) ^ (x as u32 & 0xFF)) & 0xFF) as usize];
    }
    crc
}

fn random_serial() -> u32 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| (d.as_secs() as u32) ^ d.subsec_nanos())
        .unwrap_or(0x5844_4D00)
}

impl SampleSink for OggWriter {
    fn write_sample_data(&mut self, data: &[u8], offset: usize, length: usize) -> i64 {
        let at = self.spool_pos;
        self.spool
            .as_mut()
            .expect("opus spool closed")
            .write_all(&data[offset..offset + length])
            .expect("write opus spool");
        self.spool_pos += length as i64;
        at
    }
}

impl ContainerWriter for OggWriter {
    fn repair_timeline(&self) -> bool {
        self.repair_timeline
    }

    fn set_repair_timeline(&mut self, value: bool) {
        self.repair_timeline = value;
    }

    fn finish(&mut self, tracks: &[Track]) -> bool {
        if let Some(mut spool) = self.spool.take() {
            spool.flush().expect("flush opus spool");
        }
        let usable: Vec<&Track> = tracks
            .iter()
            .filter(|t| !t.samples.is_empty() && t.is_ready())
            .collect();
        if usable.is_empty() {
            let _ = fs::remove_file(&self.spool_file);
            return false;
        }
        let single = if usable.len() == 1 {
            Some(usable[0])
        } else {
            None
        };
        let head = single.and_then(|t| t.decoder_config_record.as_ref());
        let Some(track) = single else {
            let _ = fs::remove_file(&self.spool_file);
            let names = usable
                .iter()
                .map(|t| t.codec.to_string())
                .collect::<Vec<_>>()
                .join(", ");
            std::panic::panic_any(TrackLostException::new(format!(
                "Ogg Opus holds one Opus track; got {names}"
            )));
        };
        let Some(head) = head else {
            let _ = fs::remove_file(&self.spool_file);
            std::panic::panic_any(TrackLostException::new(format!(
                "Ogg Opus holds one Opus track; got {}",
                track.codec
            )));
        };
        if track.codec != Codec::Opus || !is_opus_head(head) {
            let _ = fs::remove_file(&self.spool_file);
            std::panic::panic_any(TrackLostException::new(format!(
                "Ogg Opus holds one Opus track; got {}",
                usable
                    .iter()
                    .map(|t| t.codec.to_string())
                    .collect::<Vec<_>>()
                    .join(", ")
            )));
        }
        let pre_skip = (head[10] as i64 & 0xFF) | ((head[11] as i64 & 0xFF) << 8);
        let file = OpenOptions::new()
            .create(true)
            .write(true)
            .truncate(true)
            .open(&self.output)
            .expect("create opus output");
        let mut out = BufWriter::with_capacity(1 << 20, file);
        let serial = random_serial();
        let mut sequence = 0u32;
        Self::write_page(
            &mut out,
            serial,
            &mut sequence,
            &[head.clone()],
            0,
            true,
            false,
        );
        Self::write_page(
            &mut out,
            serial,
            &mut sequence,
            &[opus_tags()],
            0,
            false,
            false,
        );

        let s = &track.samples;
        let mut packets: Vec<Vec<u8>> = Vec::new();
        let mut segments: usize = 0;
        let mut granule = pre_skip;
        let mut page_start = granule;
        let mut spool_reader = File::open(&self.spool_file).expect("open opus spool");
        for i in 0..s.size() {
            let size = s.sample_size(i).max(0) as usize;
            let mut p = vec![0u8; size];
            spool_reader
                .seek(SeekFrom::Start(s.file_offset(i).max(0) as u64))
                .expect("seek opus spool");
            spool_reader.read_exact(&mut p).expect("read opus packet");
            let segs = p.len() / 255 + 1;
            if !packets.is_empty()
                && (segments + segs > 255 || granule - page_start >= PAGE_SAMPLES)
            {
                let cancelled = self.cancelled.as_mut().map(|cb| cb()).unwrap_or(false);
                if cancelled {
                    drop(out);
                    self.abort();
                    return false;
                }
                Self::write_page(
                    &mut out,
                    serial,
                    &mut sequence,
                    &packets,
                    granule,
                    false,
                    false,
                );
                packets.clear();
                segments = 0;
                page_start = granule;
            }
            granule += samples_in(&p) as i64;
            packets.push(p);
            segments += segs;
        }
        // End trimming from the input: the final granule position stops where the audio does.
        if track.end_padding_sample == s.size() as i32 - 1 && track.end_padding_ns > 0 {
            let trim = track.end_padding_ns * 48_000 / 1_000_000_000;
            granule = page_start.max(granule - trim);
        }
        Self::write_page(
            &mut out,
            serial,
            &mut sequence,
            &packets,
            granule,
            false,
            true,
        );
        out.flush().expect("flush opus output");
        drop(out);
        let _ = fs::remove_file(&self.spool_file);
        true
    }

    fn abort(&mut self) {
        if let Some(mut spool) = self.spool.take() {
            let _ = spool.flush();
        }
        self.spool.take();
        let _ = fs::remove_file(&self.output);
        let _ = fs::remove_file(&self.spool_file);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_dir(name: &str) -> PathBuf {
        let dir =
            std::env::temp_dir().join(format!("qw-ogg-writer-{}-{}", std::process::id(), name));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn opus_head(pre_skip: u16) -> Vec<u8> {
        let mut h = vec![0u8; 19];
        h[0..8].copy_from_slice(b"OpusHead");
        h[8] = 1;
        h[9] = 2;
        h[10..12].copy_from_slice(&pre_skip.to_le_bytes());
        h[12..16].copy_from_slice(&48_000u32.to_le_bytes());
        h[16..18].copy_from_slice(&0u16.to_le_bytes());
        h[18] = 0;
        h
    }

    fn parse_pages(data: &[u8]) -> Vec<(u8, i64, u32, u32, Vec<u8>)> {
        let mut pages = Vec::new();
        let mut at = 0;
        while at + 27 <= data.len() {
            assert_eq!(&data[at..at + 4], b"OggS");
            let flags = data[at + 5];
            let granule = u64::from_le_bytes(data[at + 6..at + 14].try_into().unwrap()) as i64;
            let serial = u32::from_le_bytes(data[at + 14..at + 18].try_into().unwrap());
            let seq = u32::from_le_bytes(data[at + 18..at + 22].try_into().unwrap());
            let stored_crc = u32::from_le_bytes(data[at + 22..at + 26].try_into().unwrap());
            let nseg = data[at + 26] as usize;
            let lacing = &data[at + 27..at + 27 + nseg];
            let body: usize = lacing.iter().map(|&v| v as usize).sum();
            let page_len = 27 + nseg + body;
            let page = &data[at..at + page_len];
            let mut check = page.to_vec();
            check[22..26].fill(0);
            assert_eq!(stored_crc, ogg_crc(&check));
            pages.push((flags, granule, serial, seq, page[27 + nseg..].to_vec()));
            at += page_len;
        }
        assert_eq!(at, data.len());
        pages
    }

    #[test]
    fn samples_in_matches_rfc6716_tables() {
        assert_eq!(samples_in(&[]), 0);
        // SILK config 0 (10ms), 3 (60ms), Hybrid config 12 (10ms), CELT config 16 (2.5ms), 19 (20ms)
        assert_eq!(samples_in(&[0 << 3]), 480);
        assert_eq!(samples_in(&[3 << 3]), 2880);
        assert_eq!(samples_in(&[12 << 3]), 480);
        assert_eq!(samples_in(&[16 << 3]), 120);
        assert_eq!(samples_in(&[19 << 3]), 960);
        // frame count code 1 -> 2 frames, code 3 -> second byte low 6 bits.
        assert_eq!(samples_in(&[(16 << 3) | 1]), 240);
        assert_eq!(samples_in(&[(16 << 3) | 3, 3]), 360);
        assert_eq!(samples_in(&[(16 << 3) | 3]), 0);
        assert_eq!(&opus_tags()[0..8], b"OpusTags");
        assert_eq!(opus_tags().len(), 8 + 4 + 3 + 4);
        assert!(is_opus_head(&opus_head(312)));
        assert!(!is_opus_head(&opus_head(312)[..18]));
    }

    #[test]
    fn writes_rfc7845_headers_and_packet_pages() {
        let dir = temp_dir("basic");
        let path = dir.join("out.opus");
        let mut writer = OggWriter::new(&path);
        let mut track = Track::new(Codec::Opus);
        track.timescale = 48_000;
        track.decoder_config_record = Some(opus_head(312));
        let p1 = vec![0x80u8, 1, 2]; // CELT 2.5ms, 1 frame -> 120 samples
        let p2 = vec![0x99u8, 2, 3, 4, 5]; // CELT 20ms, code 1 -> 2 frames -> 1920 samples
        let at0 = writer.write_sample_data(&p1, 0, p1.len());
        track.samples.add(at0, 3, 0, 0, true, 1);
        let at1 = writer.write_sample_data(&p2, 0, p2.len());
        track.samples.add(at1, 5, 0, 0, true, 1);
        assert!(writer.finish(std::slice::from_ref(&track)));
        assert!(!path.with_extension("opus.spool").exists());
        assert!(!dir.join("out.opus.spool").exists());
        let data = fs::read(&path).unwrap();
        let pages = parse_pages(&data);
        assert_eq!(pages.len(), 3);
        assert_eq!(pages[0].0 & 0x02, 0x02);
        assert_eq!(pages[0].4, opus_head(312));
        assert_eq!(pages[1].4, opus_tags());
        assert_eq!(pages[2].0 & 0x04, 0x04);
        assert_eq!(pages[2].1, 312 + 120 + 1920);
        assert_eq!(pages[2].4.len(), 8);
        assert_eq!(pages[2].4[..3], p1[..]);
        assert_eq!(pages[2].4[3..], p2[..]);
        assert!(pages.iter().all(|p| p.2 == pages[0].2));
        assert_eq!(pages.iter().map(|p| p.3).collect::<Vec<_>>(), vec![0, 1, 2]);
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn splits_pages_after_one_second_and_trims_end_padding() {
        let dir = temp_dir("split");
        let path = dir.join("out.opus");
        let mut writer = OggWriter::new(&path);
        let mut track = Track::new(Codec::Opus);
        track.timescale = 48_000;
        track.decoder_config_record = Some(opus_head(312));
        // 51 packets * 20 ms = 1.02 s -> page split after 50 packets (48000 samples).
        let packet = vec![(19 << 3) as u8, 0];
        for _ in 0..51 {
            let at = writer.write_sample_data(&packet, 0, packet.len());
            track.samples.add(at, 2, 0, 0, true, 1);
        }
        track.end_padding_sample = 50;
        track.end_padding_ns = 20_000_000; // 20 ms = 960 samples
        assert!(writer.finish(std::slice::from_ref(&track)));
        let pages = parse_pages(&fs::read(&path).unwrap());
        // head, tags, first 50 packets, final 1 packet.
        assert_eq!(pages.len(), 4);
        assert_eq!(pages[2].1, 312 + 50 * 960);
        assert_eq!(pages[2].0 & 0x04, 0);
        assert_eq!(pages[3].0 & 0x04, 0x04);
        // granule = 312 + 51*960 - 960 = 312 + 50*960
        assert_eq!(pages[3].1, 312 + 50 * 960);
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn rejects_non_opus_track_and_abort_removes_files() {
        let dir = temp_dir("reject");
        let path = dir.join("out.opus");
        let mut writer = OggWriter::new(&path);
        let mut t = Track::new(Codec::Aac);
        t.sample_rate = 48_000;
        t.audio_specific_config = Some(vec![0x12, 0x10]);
        t.samples.add(0, 1, 0, 0, true, 1);
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            writer.finish(std::slice::from_ref(&t))
        }));
        assert!(result.is_err());
        assert!(!dir.join("out.opus.spool").exists());

        let path2 = dir.join("abort.opus");
        let mut writer = OggWriter::new(&path2);
        let at = writer.write_sample_data(&[1, 2], 0, 2);
        assert_eq!(at, 0);
        writer.abort();
        assert!(!path2.exists());
        assert!(!dir.join("abort.opus.spool").exists());
        let _ = fs::remove_dir_all(dir);
    }
}
