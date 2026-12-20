//! 逐行移植自 XDM `media/muxer/transmux/es/LatmReader.kt`：
//! LOAS/LATM 中的 AAC（ISO/IEC 14496-3 1.7；TS stream type 0x11，DVB 广播常见）转为普通 AAC：
//! MP4 没有 LATM，因此每个 AudioMuxElement 的负载成为裸 AAC 采样，StreamMuxConfig 的
//! AudioSpecificConfig 写入 esds（与 ADTS 输入相同）。
//!
//! 与多数解码器和广播流一样，仅支持：单 program/layer、所有流相同时间成帧、每个
//! AudioMuxElement 一个子帧、frameLengthType 0。其它情形只记录一次并丢弃其帧。
//!
//! 上游：XDM https://github.com/subhra74/xdm
//! Copyright 2026 Subhra Das Gupta
//! SPDX-License-Identifier: GPL-3.0-or-later WITH AdditionRef-XDM-Android-Official-Store-Builds
//! 本项目按 AGPL-3.0-or-later 兼容方式并入，保留上游版权与许可声明。

use super::adts_reader::{ADTS_CHANNELS, ADTS_SAMPLE_RATES};
use super::es_common::{ByteArrayBuilder, ElementaryStreamReader, FrameClock, SampleSink};
use super::sample_codec::Codec;
use super::sample_entries::SampleEntries;
use super::sample_track::Track;
use super::transmux_io::ParsableBitArray;

/// audioMuxLengthBytes 为 13 位。
const MAX_FRAME: usize = 3 + 8191;

struct AscInfo {
    sample_rate: i32,
    channels: i32,
    frame_length: i32,
}

/// 上游 `LatmReader`。
pub struct LatmReader {
    sink: Box<dyn SampleSink>,
    track: Track,
    clock: FrameClock,
    rate: i32,
    samples_per_frame: i32,
    description_index: i32,
    asc: Option<Vec<u8>>,
    unsupported_logged: bool,
    // AudioMuxElement 之间携带的 StreamMuxConfig 状态（useSameStreamMux）。
    config_read: bool,
    audio_mux_version_a: i32,
    other_data_present: bool,
    other_data_len_bits: i64,
    pending: ByteArrayBuilder,
    /// 结转的半帧开始所在 PES 的 PTS（该帧是它首个帧时）。
    carried_pts: i64,
}

impl LatmReader {
    pub fn new(sink: Box<dyn SampleSink>) -> Self {
        let track = Track::new(Codec::Aac);
        let clock = FrameClock::new(Some(track.samples.clone()));
        Self {
            sink,
            track,
            clock,
            rate: 0,
            samples_per_frame: 1024,
            description_index: 1,
            asc: None,
            unsupported_logged: false,
            config_read: false,
            audio_mux_version_a: 0,
            other_data_present: false,
            other_data_len_bits: 0,
            pending: ByteArrayBuilder::new(MAX_FRAME),
            carried_pts: -1,
        }
    }

    fn log_unsupported(&mut self, what: &str) -> bool {
        if !self.unsupported_logged {
            eprintln!("LATM: unsupported {what}; its frames are dropped");
            self.unsupported_logged = true;
        }
        false
    }

    /// AudioMuxElement(muxConfigPresent = 1)：裸 AAC 负载，不可读时返回 None。
    fn audio_mux_element(&mut self, b: &mut ParsableBitArray) -> Option<Vec<u8>> {
        let use_same_stream_mux = b.read_bit();
        if !use_same_stream_mux {
            if !self.stream_mux_config(b) {
                return None;
            }
        } else if !self.config_read {
            return None; // 尚无配置：等配置到来
        }
        if self.audio_mux_version_a != 0 {
            return None;
        }
        // PayloadLengthInfo（frameLengthType 0）：255 的连续串由一个更小的值结束。
        let mut size: usize = 0;
        loop {
            let tmp = b.read_bits(8) as usize;
            size += tmp;
            if tmp != 255 {
                break;
            }
        }
        let bits = size.checked_mul(8)?;
        if size == 0 || !b.can_read_bits(bits) {
            return None;
        }
        let mut out = vec![0u8; size];
        for k in 0..size {
            out[k] = b.read_bits(8) as u8;
        }
        if self.other_data_present {
            let skip = self.other_data_len_bits.min(b.bits_left()).max(0) as usize;
            b.skip_bits(skip);
        }
        Some(out)
    }

    /// StreamMuxConfig（14496-3 表 1.42）。
    fn stream_mux_config(&mut self, b: &mut ParsableBitArray) -> bool {
        let audio_mux_version = b.read_bits(1) as i32;
        self.audio_mux_version_a = if audio_mux_version == 1 {
            b.read_bits(1) as i32
        } else {
            0
        };
        if self.audio_mux_version_a != 0 {
            return self.log_unsupported("audioMuxVersionA 1");
        }
        if audio_mux_version == 1 {
            self.latm_get_value(b); // taraBufferFullness
        }
        if !b.read_bit() {
            return self.log_unsupported("streams with different time framing");
        }
        if b.read_bits(6) != 0 {
            return self.log_unsupported("several subframes per AudioMuxElement");
        }
        if b.read_bits(4) != 0 || b.read_bits(3) != 0 {
            return self.log_unsupported("several programs or layers");
        }
        let asc_start = b.position();
        let parsed: AscInfo;
        let config: Vec<u8>;
        if audio_mux_version == 0 {
            parsed = match self.parse_asc(b) {
                Some(p) => p,
                None => return false,
            };
            config = Self::bits_to_bytes(b, asc_start, b.position() - asc_start);
        } else {
            let asc_len = self.latm_get_value(b) as usize;
            parsed = match self.parse_asc(b) {
                Some(p) => p,
                None => return false,
            };
            config = Self::bits_to_bytes(b, asc_start, asc_len);
            b.set_position(asc_start + asc_len);
        }
        let frame_length_type = b.read_bits(3);
        if frame_length_type == 0 {
            b.skip_bits(8); // latmBufferFullness
        } else {
            return self.log_unsupported(&format!("frameLengthType {frame_length_type}"));
        }
        self.other_data_present = b.read_bit();
        self.other_data_len_bits = 0;
        if self.other_data_present {
            if audio_mux_version == 1 {
                self.other_data_len_bits = self.latm_get_value(b);
            } else {
                loop {
                    let escape = b.read_bit();
                    self.other_data_len_bits =
                        (self.other_data_len_bits << 8) + b.read_bits(8) as i64;
                    if !escape {
                        break;
                    }
                }
            }
        }
        if b.read_bit() {
            b.skip_bits(8); // crcCheckPresent: crcCheckSum
        }
        self.apply_config(config, &parsed);
        self.config_read = true;
        true
    }

    /// 足够解析 AudioSpecificConfig 的长度、采样率、声道数与帧长。
    fn parse_asc(&self, b: &mut ParsableBitArray) -> Option<AscInfo> {
        let mut aot = Self::audio_object_type(b)?;
        let mut rate = Self::sampling_frequency(b)?;
        let channel_config = b.read_bits(4);
        if aot == 5 || aot == 29 {
            // 显式 SBR（与 PS）
            Self::sampling_frequency(b)?; // 扩展采样率：仅输出用
            aot = Self::audio_object_type(b)?;
            if aot == 22 {
                b.skip_bits(4);
            }
        }
        let mut frame_length = 1024;
        if [1, 2, 3, 4, 6, 7, 17, 19, 20, 21, 22, 23].contains(&aot) {
            if b.read_bit() {
                frame_length = 960; // frameLengthFlag
            }
            if b.read_bit() {
                b.skip_bits(14); // dependsOnCoreCoder: coreCoderDelay
            }
            let extension_flag = b.read_bit();
            if channel_config == 0 {
                return None; // program_config_element
            }
            if aot == 6 || aot == 20 {
                b.skip_bits(3); // layerNr
            }
            if extension_flag {
                if aot == 22 {
                    b.skip_bits(5 + 11);
                }
                if [17, 19, 20, 23].contains(&aot) {
                    b.skip_bits(3);
                }
                b.skip_bits(1); // extensionFlag3
            }
        } else {
            return None; // audio object type aot
        }
        if [17, 19, 20, 21, 22, 23, 24, 25, 26, 27].contains(&aot) {
            let ep_config = b.read_bits(2);
            if ep_config == 2 || ep_config == 3 {
                return None; // epConfig
            }
        }
        let channels = if (1..=7).contains(&channel_config) {
            ADTS_CHANNELS[channel_config as usize]
        } else {
            channel_config as i32
        };
        Some(AscInfo {
            sample_rate: rate,
            channels,
            frame_length,
        })
    }

    fn audio_object_type(b: &mut ParsableBitArray) -> Option<i32> {
        let t = b.read_bits(5) as i32;
        Some(if t == 31 {
            32 + b.read_bits(6) as i32
        } else {
            t
        })
    }

    fn sampling_frequency(b: &mut ParsableBitArray) -> Option<i32> {
        let index = b.read_bits(4) as usize;
        Some(if index == 15 {
            b.read_bits(24) as i32
        } else {
            ADTS_SAMPLE_RATES[index]
        })
    }

    /// 首个配置初始化轨道；变化了的配置增加一个 sample entry。
    fn apply_config(&mut self, config: Vec<u8>, info: &AscInfo) {
        if self.asc.as_deref() == Some(config.as_slice()) {
            return;
        }
        if info.sample_rate <= 0 {
            return;
        }
        if self.asc.is_none() {
            self.track.sample_rate = info.sample_rate;
            self.track.channel_count = info.channels;
            self.track.timescale = info.sample_rate;
            self.track.audio_specific_config = Some(config.clone());
        } else {
            if self.track.sample_entry_box.is_none() {
                self.track.sample_entry_box = SampleEntries::build(&self.track);
            }
            let mut next = Track::new(Codec::Aac);
            next.sample_rate = info.sample_rate;
            next.channel_count = info.channels;
            next.audio_specific_config = Some(config.clone());
            if let Some(entry) = SampleEntries::build(&next) {
                self.description_index = self.track.description_index_for(&entry);
            }
            eprintln!(
                "LATM AAC config changed to {} Hz, {} ch (sample entry {})",
                info.sample_rate, info.channels, self.description_index
            );
        }
        self.asc = Some(config);
        self.rate = info.sample_rate;
        self.samples_per_frame = info.frame_length;
    }

    fn latm_get_value(&mut self, b: &mut ParsableBitArray) -> i64 {
        let bytes = b.read_bits(2) as usize + 1;
        b.read_bits_long(bytes * 8) as i64
    }

    /// 从 `start_bit` 起的 `bit_length` 位组成字节，最后一个字节补零。
    fn bits_to_bytes(b: &mut ParsableBitArray, start_bit: usize, bit_length: usize) -> Vec<u8> {
        let resume = b.position();
        b.set_position(start_bit);
        let mut out = vec![0u8; (bit_length + 7) / 8];
        let mut left = bit_length;
        let mut k = 0;
        while left > 0 {
            let n = std::cmp::min(8, left);
            out[k] = (b.read_bits(n) << (8 - n)) as u8;
            k += 1;
            left -= n;
        }
        b.set_position(resume);
        out
    }

    pub fn consume(&mut self, data: &[u8], offset: usize, length: usize, pts: i64, _dts: i64) {
        let carried = self.pending.size;
        let combined: Vec<u8>;
        let buf: &[u8];
        let mut i: usize;
        let end: usize;
        if carried > 0 {
            let mut c = vec![0u8; carried + length];
            c[..carried].copy_from_slice(&self.pending.buffer[..carried]);
            c[carried..].copy_from_slice(&data[offset..offset + length]);
            i = 0;
            end = c.len();
            self.pending.reset();
            combined = c;
            buf = &combined;
        } else {
            buf = &data[..];
            i = offset;
            end = offset + length;
        }
        let pes_start = i + carried;
        let mut pes_anchor = pts;
        let mut carry_anchor = self.carried_pts;
        self.carried_pts = -1;

        while i + 3 <= end {
            // LOAS AudioSyncStream：syncword 0x2B7（11 位），audioMuxLengthBytes（13 位）。
            if buf[i] != 0x56 || (buf[i + 1] & 0xE0) != 0xE0 {
                i += 1;
                continue;
            }
            let len = (((buf[i + 1] & 0x1F) as usize) << 8) | buf[i + 2] as usize;
            if i + 3 + len > end {
                break; // 不完整：在下面结转
            }
            // 扫描到的 sync 后面必须跟另一个 sync（或者它是数据结尾）。
            let next = i + 3 + len;
            if next + 2 <= end && (buf[next] != 0x56 || (buf[next + 1] & 0xE0) != 0xE0) {
                i += 1;
                continue;
            }

            let mut bits = ParsableBitArray::from_bytes(&buf[i + 3..next]);
            let payload = match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                self.audio_mux_element(&mut bits)
            })) {
                Ok(v) => v,
                Err(_) => {
                    self.log_unsupported("malformed AudioMuxElement");
                    None
                }
            };
            if let Some(payload) = payload {
                if self.rate > 0 {
                    let timescale = self.track.timescale;
                    let anchor = if i < pes_start {
                        carry_anchor
                    } else {
                        pes_anchor
                    };
                    if anchor >= 0 {
                        self.clock.anchor(
                            anchor,
                            timescale,
                            self.samples_per_frame as i64 * timescale as i64 / self.rate as i64,
                        );
                        if i < pes_start {
                            carry_anchor = -1;
                        } else {
                            pes_anchor = -1;
                        }
                    }
                    let at = self.sink.write_sample_data(&payload, 0, payload.len());
                    let ts = self.clock.current();
                    self.track.samples.add(
                        at,
                        payload.len() as i32,
                        ts,
                        ts,
                        true,
                        self.description_index,
                    );
                    self.clock
                        .advance(self.samples_per_frame, self.rate, timescale);
                }
            }
            i = next;
        }
        let tail = end.saturating_sub(i);
        if (1..=MAX_FRAME).contains(&tail) {
            self.pending.write(buf, i, tail);
            self.carried_pts = if i < pes_start {
                carry_anchor
            } else {
                pes_anchor
            };
        }
    }
}

impl ElementaryStreamReader for LatmReader {
    fn track(&self) -> &Track {
        &self.track
    }
    fn track_mut(&mut self) -> &mut Track {
        &mut self.track
    }
    fn consume(&mut self, data: &[u8], offset: usize, length: usize, pts: i64, dts: i64) {
        LatmReader::consume(self, data, offset, length, pts, dts);
    }
    fn finish(&mut self) {}
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;
    use std::rc::Rc;

    struct SharedSink(Rc<RefCell<Vec<u8>>>);
    impl SampleSink for SharedSink {
        fn write_sample_data(&mut self, data: &[u8], offset: usize, length: usize) -> i64 {
            let mut out = self.0.borrow_mut();
            let start = out.len() as i64;
            out.extend_from_slice(&data[offset..offset + length]);
            start
        }
    }

    struct BitWriter {
        bytes: Vec<u8>,
        cur: u8,
        n: u32,
    }
    impl BitWriter {
        fn new() -> Self {
            Self {
                bytes: Vec::new(),
                cur: 0,
                n: 0,
            }
        }
        fn put(&mut self, v: u32, bits: u32) {
            for k in (0..bits).rev() {
                self.cur = (self.cur << 1) | (((v >> k) & 1) as u8);
                self.n += 1;
                if self.n == 8 {
                    self.bytes.push(self.cur);
                    self.cur = 0;
                    self.n = 0;
                }
            }
        }
        fn finish(mut self) -> Vec<u8> {
            if self.n > 0 {
                self.bytes.push(self.cur << (8 - self.n));
            }
            self.bytes
        }
    }

    fn loas(payload: &[u8]) -> Vec<u8> {
        let len = payload.len();
        let mut f = vec![0x56, 0xE0 | ((len >> 8) as u8 & 0x1F), len as u8];
        f.extend_from_slice(payload);
        f
    }

    /// 构建一个带新 StreamMuxConfig（version 0、freqIndex、channelConfig）的 AudioMuxElement。
    fn latm_new_config(freq_index: u32, channel_config: u32, aac: &[u8]) -> Vec<u8> {
        let mut b = BitWriter::new();
        b.put(0, 1); // useSameStreamMux = 0
        b.put(0, 1); // audioMuxVersion = 0
        b.put(1, 1); // allStreamsSameTimeFraming
        b.put(0, 6); // numSubFrames
        b.put(0, 4); // numProgram
        b.put(0, 3); // numLayer
        b.put(2, 5); // AOT LC
        b.put(freq_index, 4);
        b.put(channel_config, 4);
        b.put(0, 3); // GASpecificConfig flags
        b.put(0, 3); // frameLengthType = 0
        b.put(0, 8); // latmBufferFullness
        b.put(0, 1); // otherDataPresent
        b.put(0, 1); // crcCheckPresent
        b.put(aac.len() as u32, 8); // PayloadLengthInfo
        for byte in aac {
            b.put(*byte as u32, 8);
        }
        b.finish()
    }

    /// 构建 useSameStreamMux=1 的 AudioMuxElement。
    fn latm_same_config(aac: &[u8]) -> Vec<u8> {
        let mut b = BitWriter::new();
        b.put(1, 1); // useSameStreamMux
        b.put(aac.len() as u32, 8);
        for byte in aac {
            b.put(*byte as u32, 8);
        }
        b.finish()
    }

    #[test]
    fn latm_emits_raw_aac_and_asc_from_config() {
        let sink = Rc::new(RefCell::new(Vec::new()));
        let mut reader = LatmReader::new(Box::new(SharedSink(sink.clone())));
        let p1 = vec![0x21, 0x01, 0x02, 0x03, 0x04];
        let p2 = vec![0x21, 0x05, 0x06];
        let mut stream = Vec::new();
        stream.extend_from_slice(&loas(&latm_new_config(3, 2, &p1)));
        stream.extend_from_slice(&loas(&latm_same_config(&p2)));
        reader.consume(&stream, 0, stream.len(), 90_000, -1);
        let track = reader.track();
        assert_eq!(track.codec, Codec::Aac);
        assert_eq!(track.sample_rate, 48_000);
        assert_eq!(track.channel_count, 2);
        assert_eq!(track.timescale, 48_000);
        assert_eq!(
            track.audio_specific_config.as_deref(),
            Some(&[0x11, 0x90][..])
        );
        assert_eq!(track.samples.size(), 2);
        assert_eq!(track.samples.pts(0), 48_000);
        assert_eq!(track.samples.pts(1), 49_024);
        assert_eq!(track.samples.sample_size(0) as usize, p1.len());
        assert_eq!(track.samples.sample_size(1) as usize, p2.len());
        let mut expected = p1.clone();
        expected.extend_from_slice(&p2);
        assert_eq!(*sink.borrow(), expected);
    }

    #[test]
    fn latm_split_loas_frame_across_pes_uses_original_pts() {
        let sink = Rc::new(RefCell::new(Vec::new()));
        let mut reader = LatmReader::new(Box::new(SharedSink(sink.clone())));
        let p1 = vec![0x21, 0x11, 0x12, 0x13, 0x14];
        let f1 = loas(&latm_new_config(3, 2, &p1));
        reader.consume(&f1[..8], 0, 8, 90_000, -1);
        let mut rest = f1[8..].to_vec();
        let p2 = vec![0x21, 0x21, 0x22];
        rest.extend_from_slice(&loas(&latm_same_config(&p2)));
        reader.consume(&rest, 0, rest.len(), 96_000, -1);
        let track = reader.track();
        assert_eq!(track.samples.size(), 2);
        assert_eq!(track.samples.pts(0), 48_000);
        // 96000 -> 51200，偏离累计 49024 超过一帧 1024 -> 重锚定
        assert_eq!(track.samples.pts(1), 51_200);
        let mut expected = p1.clone();
        expected.extend_from_slice(&p2);
        assert_eq!(*sink.borrow(), expected);
    }

    #[test]
    fn latm_config_change_creates_second_sample_entry() {
        let sink = Rc::new(RefCell::new(Vec::new()));
        let mut reader = LatmReader::new(Box::new(SharedSink(sink.clone())));
        let p1 = vec![0x21, 1, 2];
        let p2 = vec![0x21, 3, 4];
        let mut stream = Vec::new();
        stream.extend_from_slice(&loas(&latm_new_config(3, 2, &p1))); // 48k stereo
        stream.extend_from_slice(&loas(&latm_new_config(4, 2, &p2))); // 44.1k stereo
        reader.consume(&stream, 0, stream.len(), 0, -1);
        let track = reader.track();
        assert_eq!(track.samples.size(), 2);
        assert_eq!(track.samples.description_index(0), 1);
        assert_eq!(track.samples.description_index(1), 2);
        assert_eq!(track.additional_sample_entries.len(), 1);
        // 轨道自身保持首个配置
        assert_eq!(track.sample_rate, 48_000);
        assert_eq!(
            track.audio_specific_config.as_deref(),
            Some(&[0x11, 0x90][..])
        );
    }
}
