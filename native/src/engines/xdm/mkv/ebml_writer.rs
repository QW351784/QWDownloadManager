//! 逐行移植自 XDM `media/muxer/transmux/mkv/EbmlWriter.kt`：
//! Matroska/WebM 写出用到的 EBML 元素 ID 常量、编码辅助与内存 EBML 构造器 `EbmlBuf`。
//!
//! 上游：XDM https://github.com/subhra74/xdm
//! Copyright 2026 Subhra Das Gupta
//! SPDX-License-Identifier: GPL-3.0-or-later WITH AdditionRef-XDM-Android-Official-Store-Builds
//! 本项目按 AGPL-3.0-or-later 兼容方式并入，保留上游版权与许可声明。

/// EBML element IDs (stored form, i.e. including their length-descriptor bits).
pub struct Ebml;

impl Ebml {
    // EBML header
    pub const EBML: i64 = 0x1A45_DFA3;
    pub const EBML_VERSION: i64 = 0x4286;
    pub const EBML_READ_VERSION: i64 = 0x42F7;
    pub const EBML_MAX_ID_LENGTH: i64 = 0x42F2;
    pub const EBML_MAX_SIZE_LENGTH: i64 = 0x42F3;
    pub const DOC_TYPE: i64 = 0x4282;
    pub const DOC_TYPE_VERSION: i64 = 0x4287;
    pub const DOC_TYPE_READ_VERSION: i64 = 0x4285;

    // Segment + top-level children
    pub const SEGMENT: i64 = 0x1853_8067;
    pub const SEEK_HEAD: i64 = 0x114D_9B74;
    pub const INFO: i64 = 0x1549_A966;
    pub const TIMECODE_SCALE: i64 = 0x2AD7_B1;
    pub const DURATION: i64 = 0x4489;
    pub const MUXING_APP: i64 = 0x4D80;
    pub const WRITING_APP: i64 = 0x5741;

    // Tracks
    pub const TRACKS: i64 = 0x1654_AE6B;
    pub const TRACK_ENTRY: i64 = 0xAE;
    pub const TRACK_NUMBER: i64 = 0xD7;
    pub const TRACK_UID: i64 = 0x73C5;
    pub const TRACK_TYPE: i64 = 0x83;
    pub const FLAG_LACING: i64 = 0x9C;
    pub const DEFAULT_DURATION: i64 = 0x23E3_83;
    pub const CODEC_DELAY: i64 = 0x56AA;
    pub const SEEK_PRE_ROLL: i64 = 0x56BB;
    pub const LANGUAGE: i64 = 0x22B5_9C;
    pub const FLAG_DEFAULT: i64 = 0x88;
    pub const CODEC_ID: i64 = 0x86;
    pub const CODEC_PRIVATE: i64 = 0x63A2;
    pub const VIDEO: i64 = 0xE0;
    pub const PIXEL_WIDTH: i64 = 0xB0;
    pub const PIXEL_HEIGHT: i64 = 0xBA;
    pub const PROJECTION: i64 = 0x7670;
    pub const PROJECTION_TYPE: i64 = 0x7671;
    pub const PROJECTION_POSE_YAW: i64 = 0x7673;
    pub const PROJECTION_POSE_PITCH: i64 = 0x7674;
    pub const PROJECTION_POSE_ROLL: i64 = 0x7675;
    pub const AUDIO: i64 = 0xE1;
    pub const SAMPLING_FREQUENCY: i64 = 0xB5;
    pub const CHANNELS: i64 = 0x9F;
    pub const BIT_DEPTH: i64 = 0x6264;
    pub const CONTENT_ENCODINGS: i64 = 0x6D80;
    pub const CONTENT_ENCODING: i64 = 0x6240;
    pub const CONTENT_ENCODING_ORDER: i64 = 0x5031;
    pub const CONTENT_ENCODING_SCOPE: i64 = 0x5032;
    pub const CONTENT_ENCODING_TYPE: i64 = 0x5033;
    pub const CONTENT_COMPRESSION: i64 = 0x5034;
    pub const CONTENT_COMP_ALGO: i64 = 0x4254;
    pub const CONTENT_COMP_SETTINGS: i64 = 0x4255;
    pub const BLOCK_ADDITION_MAPPING: i64 = 0x41E4;
    pub const BLOCK_ADD_ID_NAME: i64 = 0x41A4;
    pub const BLOCK_ADD_ID_TYPE: i64 = 0x41E7;
    pub const BLOCK_ADD_ID_EXTRA_DATA: i64 = 0x41ED;

    // Clusters
    pub const CLUSTER: i64 = 0x1F43_B675;
    pub const TIMECODE: i64 = 0xE7;
    pub const SIMPLE_BLOCK: i64 = 0xA3;
    pub const BLOCK_GROUP: i64 = 0xA0;
    pub const BLOCK: i64 = 0xA1;
    pub const REFERENCE_BLOCK: i64 = 0xFB;

    // Other level-1 elements
    pub const CUES: i64 = 0x1C53_BB6B;
    pub const CUE_POINT: i64 = 0xBB;
    pub const CUE_TIME: i64 = 0xB3;
    pub const CUE_TRACK_POSITIONS: i64 = 0xB7;
    pub const CUE_TRACK: i64 = 0xF7;
    pub const CUE_CLUSTER_POSITION: i64 = 0xF1;
    pub const SEEK: i64 = 0x4DBB;
    pub const SEEK_ID: i64 = 0x53AB;
    pub const SEEK_POSITION: i64 = 0x53AC;
    pub const VOID: i64 = 0xEC;
    pub const TAGS: i64 = 0x1254_C367;

    pub const TRACK_TYPE_VIDEO: i64 = 1;
    pub const TRACK_TYPE_AUDIO: i64 = 2;

    /// The stored bytes of an element `id` (top marker bit already baked into the constant).
    pub fn id_bytes(id: i64) -> Vec<u8> {
        let n = if id <= 0xFF {
            1
        } else if id <= 0xFFFF {
            2
        } else if id <= 0xFF_FFFF {
            3
        } else {
            4
        };
        (0..n).map(|i| (id >> (8 * (n - 1 - i))) as u8).collect()
    }

    /// Minimal-length EBML variable-size integer encoding of a data size `value`.
    pub fn size_bytes(value: i64) -> Vec<u8> {
        let mut length = 1usize;
        // The all-ones value of a given width is reserved (unknown size), hence the "- 1".
        while length < 8 && value >= (1i64 << (7 * length)) - 1 {
            length += 1;
        }
        let mut out = vec![0u8; length];
        for i in 0..length {
            out[length - 1 - i] = (value >> (8 * i)) as u8;
        }
        out[0] |= 0x80u8 >> (length - 1);
        out
    }

    /// Fixed 8-byte size vint, used as a placeholder that is back-patched once the length is known.
    pub fn reserved_size_bytes(value: i64) -> Vec<u8> {
        let mut out = vec![0u8; 8];
        out[0] = 0x01;
        for i in 0..7 {
            out[7 - i] = (value >> (8 * i)) as u8;
        }
        out
    }

    /// Minimal big-endian bytes of an unsigned integer (at least one byte).
    pub fn uint_bytes(value: i64) -> Vec<u8> {
        if value == 0 {
            return vec![0];
        }
        let mut n = 8usize;
        while n > 1 && (value >> (8 * (n - 1))) == 0 {
            n -= 1;
        }
        (0..n).map(|i| (value >> (8 * (n - 1 - i))) as u8).collect()
    }
}

/// Tiny in-memory EBML builder for small, fully-known header elements (EBML header, Info, Tracks).
#[derive(Default)]
pub struct EbmlBuf {
    buf: Vec<u8>,
}

impl EbmlBuf {
    pub fn new() -> Self {
        Self {
            buf: Vec::with_capacity(4096),
        }
    }

    pub fn raw(&mut self, b: &[u8]) {
        self.buf.extend_from_slice(b);
    }

    fn header(&mut self, id: i64, size: i64) {
        self.raw(&Ebml::id_bytes(id));
        self.raw(&Ebml::size_bytes(size));
    }

    pub fn uint(&mut self, id: i64, value: i64) {
        let v = Ebml::uint_bytes(value);
        self.header(id, v.len() as i64);
        self.raw(&v);
    }

    pub fn float(&mut self, id: i64, value: f64) {
        self.header(id, 8);
        self.raw(&value.to_bits().to_be_bytes());
    }

    pub fn str(&mut self, id: i64, value: &str) {
        let b = value.as_bytes();
        self.header(id, b.len() as i64);
        self.raw(b);
    }

    pub fn bin(&mut self, id: i64, value: &[u8]) {
        self.header(id, value.len() as i64);
        self.raw(value);
    }

    pub fn master<F: FnOnce(&mut EbmlBuf)>(&mut self, id: i64, body: F) {
        let mut child = EbmlBuf::new();
        body(&mut child);
        let payload = child.to_byte_array();
        self.raw_header_and_payload(id, &payload);
    }

    /// Used by `master`; kept public so the closure body can reach it.
    pub fn raw_header_and_payload(&mut self, id: i64, payload: &[u8]) {
        self.header(id, payload.len() as i64);
        self.raw(payload);
    }

    pub fn to_byte_array(&self) -> Vec<u8> {
        self.buf.clone()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn encodes_ids_and_sizes() {
        assert_eq!(Ebml::id_bytes(Ebml::EBML), vec![0x1A, 0x45, 0xDF, 0xA3]);
        assert_eq!(Ebml::id_bytes(Ebml::TRACK_ENTRY), vec![0xAE]);
        assert_eq!(Ebml::id_bytes(Ebml::TRACKS), vec![0x16, 0x54, 0xAE, 0x6B]);
        assert_eq!(Ebml::size_bytes(0), vec![0x80]);
        assert_eq!(Ebml::size_bytes(126), vec![0xFE]);
        assert_eq!(Ebml::size_bytes(127), vec![0x40, 0x7F]);
        assert_eq!(Ebml::size_bytes(0x3FFF), vec![0x20, 0x3F, 0xFF]);
        assert_eq!(Ebml::size_bytes(0x4000), vec![0x20, 0x40, 0x00]);
        assert_eq!(
            Ebml::reserved_size_bytes(0x0102_0304_0506),
            vec![0x01, 0x00, 0x01, 0x02, 0x03, 0x04, 0x05, 0x06]
        );
    }

    #[test]
    fn builds_master_and_leaves() {
        let mut b = EbmlBuf::new();
        b.master(Ebml::INFO, |b| {
            b.uint(Ebml::TIMECODE_SCALE, 1_000_000);
            b.float(Ebml::DURATION, 1234.5);
            b.str(Ebml::MUXING_APP, "XDM");
            b.bin(Ebml::CODEC_PRIVATE, &[1, 2, 3]);
            b.master(Ebml::AUDIO, |b| {
                b.float(Ebml::SAMPLING_FREQUENCY, 48000.0);
                b.uint(Ebml::CHANNELS, 2);
            });
        });
        let bytes = b.to_byte_array();
        // INFO id (4) + size vint; body must be decoded to confirm.
        assert_eq!(&bytes[0..4], &[0x15, 0x49, 0xA9, 0x66]);
        let mut r = crate::engines::xdm::mkv::ebml_reader::EbmlReader::new({
            let path = std::env::temp_dir().join(format!(
                "qw-ebml-buf-{}-{}.bin",
                std::process::id(),
                bytes.len()
            ));
            std::fs::write(&path, &bytes).unwrap();
            let f = std::fs::File::open(&path).unwrap();
            let _ = std::fs::remove_file(&path);
            f
        });
        assert_eq!(r.read_id(), Ebml::INFO);
        let size = r.read_size();
        assert_eq!(r.read_id(), Ebml::TIMECODE_SCALE);
        assert_eq!(r.read_size(), 3);
        assert_eq!(r.read_uint(3), 1_000_000);
        assert_eq!(r.read_id(), Ebml::DURATION);
        assert_eq!(r.read_size(), 8);
        assert_eq!(r.read_float(8), 1234.5);
        assert_eq!(r.read_id(), Ebml::MUXING_APP);
        assert_eq!(r.read_size(), 3);
        assert_eq!(r.read_string(3), "XDM");
        assert_eq!(r.read_id(), Ebml::CODEC_PRIVATE);
        assert_eq!(r.read_size(), 3);
        assert_eq!(r.read_bytes(3), vec![1, 2, 3]);
        assert_eq!(r.read_id(), Ebml::AUDIO);
        assert_eq!(r.read_size(), 13);
        assert_eq!(r.read_id(), Ebml::SAMPLING_FREQUENCY);
        assert_eq!(r.read_size(), 8);
        assert_eq!(r.read_float(8), 48000.0);
        assert_eq!(r.read_id(), Ebml::CHANNELS);
        assert_eq!(r.read_size(), 1);
        assert_eq!(r.read_uint(1), 2);
        assert_eq!(r.position(), bytes.len() as i64);
        let _ = size;
        assert_eq!(Ebml::uint_bytes(0), vec![0]);
        assert_eq!(Ebml::uint_bytes(0x0102), vec![1, 2]);
    }
}
