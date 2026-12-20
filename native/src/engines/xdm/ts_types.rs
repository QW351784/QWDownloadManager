//! 逐行移植自 XDM `media/muxer/transmux/ts/{TimestampUnwrapper,StreamType,UnsupportedCodecException}.kt`：
//! - TimestampUnwrapper：把一条传输流所有流的 33 位 PES 时间戳展开到同一 64 位时间线，
//!   避免约 26.5 小时的 MPEG 时钟回绕把帧挪动一天（同 ffmpeg 的单一回绕基准，首个时间戳前 60 秒）。
//! - StreamReader / StreamMapping / StreamType：把 PMT stream_type 加 registration 与 DVB 描述符
//!   映射到基本流读取器（沿用 ffmpeg MPEG-TS demuxer 的表：ISO、带 HDMV/HDPR registration 的
//!   Blu-ray、ATSC、registration 与 descriptor；AAC 类型由内容确认，私有数据无描述符时按字节探测）。
//! - UnsupportedCodecException：原生 transmuxer 无法处理的音视频编解码器，导致 mux 失败。
//!
//! 上游：XDM https://github.com/subhra74/xdm
//! Copyright 2026 Subhra Das Gupta
//! SPDX-License-Identifier: GPL-3.0-or-later WITH AdditionRef-XDM-Android-Official-Store-Builds
//! 本项目按 AGPL-3.0-or-later 兼容方式并入，保留上游版权与许可声明。

use std::fmt;

/// 上游 `TimestampUnwrapper`。
pub struct TimestampUnwrapper {
    /// 首个时间戳之前 60 秒（可能为负：此时没有值会回绕）；首个时间戳前为 UNSET。
    reference: i64,
}

impl TimestampUnwrapper {
    const WRAP: i64 = 1i64 << 33;
    const REFERENCE_LEAD: i64 = 60 * 90_000;
    const UNSET: i64 = i64::MIN;

    pub fn new() -> Self {
        Self {
            reference: Self::UNSET,
        }
    }

    /// `v`（33 位，或负表示无时间戳）在共享时间线上的值；负数保持负数。
    pub fn unwrap(&mut self, v: i64) -> i64 {
        if v < 0 {
            return v;
        }
        if self.reference == Self::UNSET {
            self.reference = v - Self::REFERENCE_LEAD;
        }
        if v < self.reference {
            v + Self::WRAP
        } else {
            v
        }
    }

    pub fn reset(&mut self) {
        self.reference = Self::UNSET;
    }
}

impl Default for TimestampUnwrapper {
    fn default() -> Self {
        Self::new()
    }
}

/// 上游 `UnsupportedCodecException`。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct UnsupportedCodecException(pub String);

impl UnsupportedCodecException {
    pub fn new(message: impl Into<String>) -> Self {
        Self(message.into())
    }
}

impl fmt::Display for UnsupportedCodecException {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for UnsupportedCodecException {}

/// 上游 `StreamReader`：TS demuxer 可挂到 PID 上的基本流读取器。
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum StreamReader {
    H264,
    H265,
    Adts,
    Latm,
    MpegAudio,
    Ac3,
    Eac3,
    Opus,
    MpegVideo,
    Mpeg4Visual,
    Dts,
}

impl StreamReader {
    pub fn name(&self) -> &'static str {
        match self {
            StreamReader::H264 => "H264",
            StreamReader::H265 => "H265",
            StreamReader::Adts => "ADTS",
            StreamReader::Latm => "LATM",
            StreamReader::MpegAudio => "MPEG_AUDIO",
            StreamReader::Ac3 => "AC3",
            StreamReader::Eac3 => "EAC3",
            StreamReader::Opus => "OPUS",
            StreamReader::MpegVideo => "MPEG_VIDEO",
            StreamReader::Mpeg4Visual => "MPEG4_VISUAL",
            StreamReader::Dts => "DTS",
        }
    }
}

/// 上游 `StreamMapping`：一条 PMT 条目的处理方式。
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum StreamMapping {
    /// 交给指定读取器读取。
    Read(StreamReader),
    /// 由首批 PES 负载识别编解码器；无法判断时用 fallback（None 则跳过）。
    Probe(Option<StreamReader>),
    /// 不读取：非音视频（元数据、字幕、SCTE-35 等），或在 unsupported 给出时不支持的编解码器。
    Skip(Option<String>),
}

fn skip() -> StreamMapping {
    StreamMapping::Skip(None)
}

fn skip_unsupported(what: &str) -> StreamMapping {
    StreamMapping::Skip(Some(what.to_string()))
}

fn read(reader: StreamReader) -> StreamMapping {
    StreamMapping::Read(reader)
}

fn fourcc(s: &str) -> i32 {
    let b = s.as_bytes();
    ((b[0] as i32) << 24) | ((b[1] as i32) << 16) | ((b[2] as i32) << 8) | b[3] as i32
}

/// 上游 `StreamType`。
pub struct StreamType;

impl StreamType {
    pub const PRIVATE_DATA: i32 = 0x06;
    const HDMV: i32 = 0x48444D56; // fourcc("HDMV")
    const HDPR: i32 = 0x48445052; // fourcc("HDPR")

    pub fn map(
        stream_type: i32,
        program_registration: Option<i32>,
        registration: Option<i32>,
        dvb_audio: Option<StreamReader>,
        non_av_descriptor: bool,
        ac4_descriptor: bool,
    ) -> StreamMapping {
        let blu_ray =
            program_registration == Some(Self::HDMV) || program_registration == Some(Self::HDPR);
        if blu_ray {
            match stream_type {
                0x80 => return skip_unsupported("Blu-ray LPCM"),
                0x81 => return read(StreamReader::Ac3),
                0x82 | 0x85 | 0x86 => return read(StreamReader::Dts),
                0x83 => return skip_unsupported("TrueHD"),
                0x84 | 0xA1 => return read(StreamReader::Eac3),
                0xA2 => return skip_unsupported("DTS Express"),
                0x90 | 0x91 | 0x92 => return skip(), // PGS / IGS / 文本字幕
                _ => {}
            }
        }
        match stream_type {
            0x01 | 0x02 => read(StreamReader::MpegVideo),
            0x03 => read(StreamReader::MpegAudio),
            0x04 => StreamMapping::Probe(Some(StreamReader::MpegAudio)),
            0x0F => StreamMapping::Probe(Some(StreamReader::Adts)),
            0x10 => read(StreamReader::Mpeg4Visual),
            0x11 => StreamMapping::Probe(Some(StreamReader::Latm)),
            0x1B => read(StreamReader::H264),
            0x24 => read(StreamReader::H265),
            0x1C => skip_unsupported("MPEG-4 audio without LATM/ADTS"),
            0x20 => skip_unsupported("H.264 MVC dependent view"),
            // LCEVC：基础视频之上的增强层，基础层保留；不是丢失的流。
            0x36 => skip(),
            0x21 => skip_unsupported("JPEG 2000"),
            0x32 => skip_unsupported("JPEG XS"),
            0x33 => skip_unsupported("H.266/VVC"),
            0x42 => skip_unsupported("AVS"),
            0xD1 => skip_unsupported("Dirac"),
            0xD2 | 0xD4 => skip_unsupported("AVS2/AVS3"),
            0xEA => skip_unsupported("VC-1"),
            0x81 => read(StreamReader::Ac3),  // ATSC
            0x87 => read(StreamReader::Eac3), // ATSC
            0x8A => read(StreamReader::Dts),
            Self::PRIVATE_DATA => {
                Self::private_data(registration, dvb_audio, non_av_descriptor, ac4_descriptor)
            }
            // Blu-ray 之外的 DigiCipher II 视频（MPEG-2），同 Media3；先由内容决定。
            0x80 => StreamMapping::Probe(Some(StreamReader::MpegVideo)),
            // 已知非 A/V：private sections、DSM-CC、ID3 timed metadata、SCTE-35。
            0x05 | 0x0A | 0x0B | 0x0C | 0x0D | 0x0E | 0x13 | 0x14 | 0x15 | 0x16 | 0x86 => skip(),
            _ => match registration {
                Some(r) if r == fourcc("HEVC") => read(StreamReader::H265),
                Some(r) if r == fourcc("drac") => skip_unsupported("Dirac"),
                Some(r) if r == fourcc("VVC ") => skip_unsupported("H.266/VVC"),
                Some(r) if r == fourcc("AC-3") => read(StreamReader::Ac3),
                Some(r) if r == fourcc("EAC3") => read(StreamReader::Eac3),
                Some(r) if r == fourcc("DTS1") || r == fourcc("DTS2") || r == fourcc("DTS3") => {
                    read(StreamReader::Dts)
                }
                // 其余任意类型：由内容识别，同 ffmpeg 对没有表项的流进行 probing
                //（例如没有 HDMV registration 时 0x82 上的 DTS）。
                _ => StreamMapping::Probe(None),
            },
        }
    }

    fn private_data(
        registration: Option<i32>,
        dvb_audio: Option<StreamReader>,
        non_av: bool,
        ac4: bool,
    ) -> StreamMapping {
        if let Some(r) = registration {
            if r == fourcc("AC-3") {
                return read(StreamReader::Ac3);
            }
            if r == fourcc("EAC3") {
                return read(StreamReader::Eac3);
            }
            if r == fourcc("Opus") {
                return read(StreamReader::Opus);
            }
            if r == fourcc("DTS1") || r == fourcc("DTS2") || r == fourcc("DTS3") {
                return read(StreamReader::Dts);
            }
            if r == fourcc("HEVC") {
                return read(StreamReader::H265);
            }
            if r == fourcc("AV01") {
                return skip_unsupported("AV1 in MPEG-TS");
            }
            if r == fourcc("VC-1") {
                return skip_unsupported("VC-1");
            }
            if r == fourcc("VVC ") {
                return skip_unsupported("H.266/VVC");
            }
            if r == fourcc("drac") {
                return skip_unsupported("Dirac");
            }
            if r == fourcc("BSSD") {
                return skip_unsupported("SMPTE 302M");
            }
            if r == fourcc("AC-4") {
                return skip_unsupported("AC-4");
            }
            if r == fourcc("ID3 ") || r == fourcc("KLVA") || r == fourcc("VANC") {
                return skip();
            }
        }
        if let Some(r) = dvb_audio {
            return read(r);
        }
        if ac4 {
            return skip_unsupported("AC-4");
        }
        // Teletext、DVB 字幕、VBI 与数据流会在描述符里声明；其它（包括带未知描述符的流）
        // 由内容识别。
        if non_av {
            skip()
        } else {
            StreamMapping::Probe(None)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fcc(s: &str) -> i32 {
        fourcc(s)
    }

    #[test]
    fn unwrapper_uses_shared_reference_and_wraps_once() {
        let mut u = TimestampUnwrapper::new();
        assert_eq!(u.unwrap(-1), -1); // 负数不设置基准
        let first = 8_500_000_000i64;
        assert_eq!(u.unwrap(first), first);
        // 基准 = first - 60s*90000
        assert_eq!(u.unwrap(first - 1), first - 1);
        assert_eq!(u.unwrap(100), 100 + (1i64 << 33));
        assert_eq!(u.unwrap(first + 500), first + 500);
        u.reset();
        // 重置后首个时间戳接近 0，基准为负，没有回绕。
        assert_eq!(u.unwrap(10), 10);
        assert_eq!(u.unwrap(5), 5);
    }

    #[test]
    fn stream_type_tables_follow_ffmpeg_and_bluray() {
        assert_eq!(
            StreamType::map(0x1B, None, None, None, false, false),
            read(StreamReader::H264)
        );
        assert_eq!(
            StreamType::map(0x24, None, None, None, false, false),
            read(StreamReader::H265)
        );
        assert_eq!(
            StreamType::map(0x0F, None, None, None, false, false),
            StreamMapping::Probe(Some(StreamReader::Adts))
        );
        assert_eq!(
            StreamType::map(0x11, None, None, None, false, false),
            StreamMapping::Probe(Some(StreamReader::Latm))
        );
        // Blu-ray registration 重新映射 0x82/0x80/0x83 等
        assert_eq!(
            StreamType::map(0x82, Some(fcc("HDMV")), None, None, false, false),
            read(StreamReader::Dts)
        );
        assert_eq!(
            StreamType::map(0x80, Some(fcc("HDMV")), None, None, false, false),
            skip_unsupported("Blu-ray LPCM")
        );
        assert_eq!(
            StreamType::map(0x80, None, None, None, false, false),
            StreamMapping::Probe(Some(StreamReader::MpegVideo))
        );
        // 私有数据：registration 优先于 DVB 音频描述符，再是 AC-4 描述符与非 A/V 描述符
        assert_eq!(
            StreamType::map(
                0x06,
                None,
                Some(fcc("AC-3")),
                Some(StreamReader::Eac3),
                false,
                false
            ),
            read(StreamReader::Ac3)
        );
        assert_eq!(
            StreamType::map(0x06, None, Some(fcc("Opus")), None, false, false),
            read(StreamReader::Opus)
        );
        assert_eq!(
            StreamType::map(0x06, None, None, Some(StreamReader::Eac3), true, false),
            read(StreamReader::Eac3)
        );
        assert_eq!(
            StreamType::map(0x06, None, None, None, true, true),
            skip_unsupported("AC-4")
        );
        assert_eq!(StreamType::map(0x06, None, None, None, true, false), skip());
        assert_eq!(
            StreamType::map(0x06, None, None, None, false, false),
            StreamMapping::Probe(None)
        );
        // 未知类型按 registration 或内容探测
        assert_eq!(
            StreamType::map(0x99, None, Some(fcc("HEVC")), None, false, false),
            read(StreamReader::H265)
        );
        assert_eq!(
            StreamType::map(0x99, None, None, None, false, false),
            StreamMapping::Probe(None)
        );
        // 已知非 A/V
        assert_eq!(
            StreamType::map(0x86, None, None, None, false, false),
            skip()
        );
        assert_eq!(
            StreamType::map(0x1C, None, None, None, false, false),
            skip_unsupported("MPEG-4 audio without LATM/ADTS")
        );
    }
}
