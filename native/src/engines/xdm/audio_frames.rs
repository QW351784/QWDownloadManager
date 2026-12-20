//! 逐行移植自 XDM `media/muxer/impl/AudioFrames.kt`：HLS packed audio 允许的
//! ADTS AAC、MPEG audio、AC-3、E-AC-3 帧头解析（帧长、每声道采样数、采样率）。
//!
//! 上游：XDM https://github.com/subhra74/xdm
//! Copyright 2026 Subhra Das Gupta
//! SPDX-License-Identifier: GPL-3.0-or-later WITH AdditionRef-XDM-Android-Official-Store-Builds
//! 本项目按 AGPL-3.0-or-later 兼容方式并入，保留上游版权与许可声明。

const AAC_RATES: [i32; 13] = [
    96000, 88200, 64000, 48000, 44100, 32000, 24000, 22050, 16000, 12000, 11025, 8000, 7350,
];
const MPEG_RATES: [i32; 3] = [44100, 48000, 32000];
const MPEG1_L1: [i32; 15] = [
    0, 32, 64, 96, 128, 160, 192, 224, 256, 288, 320, 352, 384, 416, 448,
];
const MPEG1_L2: [i32; 15] = [
    0, 32, 48, 56, 64, 80, 96, 112, 128, 160, 192, 224, 256, 320, 384,
];
const MPEG1_L3: [i32; 15] = [
    0, 32, 40, 48, 56, 64, 80, 96, 112, 128, 160, 192, 224, 256, 320,
];
const MPEG2_L1: [i32; 15] = [
    0, 32, 48, 56, 64, 80, 96, 112, 128, 144, 160, 176, 192, 224, 256,
];
const MPEG2_L23: [i32; 15] = [0, 8, 16, 24, 32, 40, 48, 56, 64, 80, 96, 112, 128, 144, 160];
const AC3_KBPS: [i32; 19] = [
    32, 40, 48, 56, 64, 80, 96, 112, 128, 160, 192, 224, 256, 320, 384, 448, 512, 576, 640,
];

/// 上游 `Ac3Reader.FRAME_SIZE_TAB`，供 `SegmentProbe` 的 AC-3 帧长判定共用。
pub(crate) const AC3_FRAME_SIZE_TAB: [[i32; 3]; 38] = [
    [64, 69, 96],
    [64, 70, 96],
    [80, 87, 120],
    [80, 88, 120],
    [96, 104, 144],
    [96, 105, 144],
    [112, 121, 168],
    [112, 122, 168],
    [128, 139, 192],
    [128, 140, 192],
    [160, 174, 240],
    [160, 175, 240],
    [192, 208, 288],
    [192, 209, 288],
    [224, 243, 336],
    [224, 244, 336],
    [256, 278, 384],
    [256, 279, 384],
    [320, 348, 480],
    [320, 349, 480],
    [384, 417, 576],
    [384, 418, 576],
    [448, 487, 672],
    [448, 488, 672],
    [512, 557, 768],
    [512, 558, 768],
    [640, 696, 960],
    [640, 697, 960],
    [768, 835, 1152],
    [768, 836, 1152],
    [896, 975, 1344],
    [896, 976, 1344],
    [1024, 1114, 1536],
    [1024, 1115, 1536],
    [1152, 1253, 1728],
    [1152, 1254, 1728],
    [1280, 1393, 1920],
    [1280, 1394, 1920],
];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AudioKind {
    Adts,
    Mpeg1Audio,
    Mpeg2Audio,
    Ac3,
    Eac3,
}

impl AudioKind {
    pub fn stream_type(&self) -> i32 {
        match self {
            AudioKind::Adts => 0x0F,
            AudioKind::Mpeg1Audio => 0x03,
            AudioKind::Mpeg2Audio => 0x04,
            AudioKind::Ac3 => 0x81,
            AudioKind::Eac3 => 0x87,
        }
    }

    pub fn stream_id(&self) -> i32 {
        match self {
            AudioKind::Adts | AudioKind::Mpeg1Audio | AudioKind::Mpeg2Audio => 0xC0,
            AudioKind::Ac3 | AudioKind::Eac3 => 0xBD,
        }
    }

    pub fn registration(&self) -> Option<&'static str> {
        match self {
            AudioKind::Adts | AudioKind::Mpeg1Audio | AudioKind::Mpeg2Audio => None,
            AudioKind::Ac3 => Some("AC-3"),
            AudioKind::Eac3 => Some("EAC3"),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct AudioFrame {
    pub kind: AudioKind,
    pub length: usize,
    pub samples: i32,
    pub sample_rate: i32,
}

fn u8_at(bytes: &[u8], i: usize) -> i32 {
    bytes[i] as i32 & 0xFF
}

/// 上游 `AudioFrames.at`：`at` 处是否有已知音频帧头。
pub fn audio_frame_at(bytes: &[u8], at: usize) -> Option<AudioFrame> {
    if at + 7 > bytes.len() {
        return None;
    }
    let b0 = u8_at(bytes, at);
    let b1 = u8_at(bytes, at + 1);
    if b0 == 0xFF && (b1 & 0xF6) == 0xF0 {
        adts(bytes, at)
    } else if b0 == 0xFF && (b1 & 0xE0) == 0xE0 {
        mpeg(bytes, at)
    } else if b0 == 0x0B && b1 == 0x77 {
        ac3(bytes, at)
    } else {
        None
    }
}

fn adts(b: &[u8], at: usize) -> Option<AudioFrame> {
    let freq = ((u8_at(b, at + 2) >> 2) & 0x0F) as usize;
    let len = (((u8_at(b, at + 3) & 0x03) << 11)
        | (u8_at(b, at + 4) << 3)
        | (u8_at(b, at + 5) >> 5)) as usize;
    if freq > 12 || len < 7 {
        return None;
    }
    Some(AudioFrame {
        kind: AudioKind::Adts,
        length: len,
        samples: 1024 * ((u8_at(b, at + 6) & 0x03) + 1),
        sample_rate: AAC_RATES[freq],
    })
}

fn mpeg(b: &[u8], at: usize) -> Option<AudioFrame> {
    let h = (u8_at(b, at + 1) << 16) | (u8_at(b, at + 2) << 8) | u8_at(b, at + 3);
    let version = (h >> 19) & 3; // 3: MPEG-1, 2: MPEG-2, 0: MPEG-2.5
    let layer = (h >> 17) & 3; // 3: I, 2: II, 1: III
    let br_index = ((h >> 12) & 0x0F) as usize;
    let sr_index = ((h >> 10) & 3) as usize;
    let pad = (h >> 9) & 1;
    if version == 1 || layer == 0 || br_index == 0 || br_index == 15 || sr_index == 3 {
        return None;
    }
    let mpeg1 = version == 3;
    let rate = MPEG_RATES[sr_index]
        / if mpeg1 {
            1
        } else if version == 2 {
            2
        } else {
            4
        };
    let kbps = match (mpeg1, layer) {
        (true, 3) => MPEG1_L1[br_index],
        (true, 2) => MPEG1_L2[br_index],
        (true, _) => MPEG1_L3[br_index],
        (false, 3) => MPEG2_L1[br_index],
        (false, _) => MPEG2_L23[br_index],
    };
    let len = if layer == 3 {
        (12 * kbps * 1000 / rate + pad) * 4
    } else if layer == 2 || mpeg1 {
        144 * kbps * 1000 / rate + pad
    } else {
        72 * kbps * 1000 / rate + pad
    };
    let samples = if layer == 3 {
        384
    } else if layer == 1 && !mpeg1 {
        576
    } else {
        1152
    };
    Some(AudioFrame {
        kind: if mpeg1 {
            AudioKind::Mpeg1Audio
        } else {
            AudioKind::Mpeg2Audio
        },
        length: len as usize,
        samples,
        sample_rate: rate,
    })
}

fn ac3(b: &[u8], at: usize) -> Option<AudioFrame> {
    let bsid = u8_at(b, at + 5) >> 3;
    if bsid > 10 {
        // E-AC-3: frame size in words, then fscod / numblkscod.
        let len = ((((u8_at(b, at + 2) & 0x07) << 8) | u8_at(b, at + 3)) + 1) * 2;
        let fscod = u8_at(b, at + 4) >> 6;
        let (rate, blocks) = if fscod == 3 {
            let index = ((u8_at(b, at + 4) >> 4) & 3) as usize;
            let rate = *[24000, 22050, 16000].get(index)?;
            (rate, 6)
        } else {
            let rate = [48000, 44100, 32000][fscod as usize];
            let blocks = [1, 2, 3, 6][((u8_at(b, at + 4) >> 4) & 3) as usize];
            (rate, blocks)
        };
        return Some(AudioFrame {
            kind: AudioKind::Eac3,
            length: len as usize,
            samples: 256 * blocks,
            sample_rate: rate,
        });
    }
    let fscod = (u8_at(b, at + 4) >> 6) as usize;
    let code = (u8_at(b, at + 4) & 0x3F) as usize;
    if fscod == 3 || code >= 38 {
        return None;
    }
    let kbps = AC3_KBPS[code / 2];
    let words = match fscod {
        0 => kbps * 2,
        1 => kbps * 320 / 147 + (code as i32 & 1),
        _ => kbps * 3,
    };
    Some(AudioFrame {
        kind: AudioKind::Ac3,
        length: (words * 2) as usize,
        samples: 1536,
        sample_rate: [48000, 44100, 32000][fscod],
    })
}
