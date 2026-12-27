//! 逐行移植自 XDM `media/preview/Mp4PreviewReader.kt`：
//! 为预览按区间读取 MP4 的关键帧，任意时刻最多一个区间读请求，绝不下载整个文件。
//! - 渐进式：文件头、`moov`（放不下或位于 `mdat` 之后时再读一次）、随后按文件顺序读取各关键帧；
//! - fragmented：文件头（`moov` 与其后的 `sidx`），随后每个挑中的分片读一次分片起点
//!   （`moof` 与紧随其后的关键帧，长度由 `sidx` 决定），只有关键帧超出该次读取时才再读一次。
//!
//! 上游：XDM https://github.com/subhra74/xdm
//! Copyright 2026 Subhra Das Gupta
//! SPDX-License-Identifier: GPL-3.0-or-later WITH AdditionRef-XDM-Android-Official-Store-Builds
//! 本项目按 AGPL-3.0-or-later 兼容方式并入，保留上游版权与许可声明。

use std::fmt;

use super::mp4_init_probe::parse_sidx_box;
use super::mp4_keyframe_locator::{
    first_sample, fragments, plan, video_track, walk, Keyframe, Walk,
};

/// 上游 `Mp4PreviewReader.Frame`。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Frame {
    pub time_us: i64,
    pub data: Vec<u8>,
}

/// 上游 `Mp4PreviewReader.Preview`。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Preview {
    pub codec: String,
    pub description: Option<Vec<u8>>,
    pub width: i32,
    pub height: i32,
    pub duration_us: i64,
    pub frames: Vec<Frame>,
}

/// 上游 `Mp4PreviewReader.UnavailableException`：没有预览时的说明文本。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct UnavailableException(pub String);

impl fmt::Display for UnavailableException {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for UnavailableException {}

/// 读取回调的错误（对应上游 `read` 抛出的异常）。
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PreviewError {
    Unavailable(UnavailableException),
    Read(String),
}

impl fmt::Display for PreviewError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            PreviewError::Unavailable(error) => write!(f, "{}", error),
            PreviewError::Read(error) => write!(f, "{}", error),
        }
    }
}

impl std::error::Error for PreviewError {}

impl From<UnavailableException> for PreviewError {
    fn from(value: UnavailableException) -> Self {
        PreviewError::Unavailable(value)
    }
}

fn unavailable(message: impl Into<String>) -> PreviewError {
    PreviewError::Unavailable(UnavailableException(message.into()))
}

type PreviewResult<T> = Result<T, PreviewError>;
type ReadFn<'a> = Box<dyn Fn(i64, usize) -> Result<Vec<u8>, String> + 'a>;

/// 上游 `Mp4PreviewReader`：按区间读取并解析预览关键帧。
pub struct Mp4PreviewReader<'a> {
    head_bytes: usize,
    /// 查找盒时最后读到的字节，随后的盒或其中关键帧无需再读。
    buffer: Vec<u8>,
    buffer_at: i64,
    read: ReadFn<'a>,
}

impl<'a> Mp4PreviewReader<'a> {
    /// 首次读取、以及跳到后续盒时的读取大小：足够容纳典型 faststart `ftyp` + `moov`。
    pub const HEAD_BYTES: usize = 64 * 1024;

    /// `moov` 每个采样约 4 字节，数小时视频也只有几 MB；超过则放弃。
    pub const MAX_MOOV_BYTES: i64 = 8 * 1024 * 1024;

    /// 挑中分片的最小读取：即使 `sidx` 大小异常也足以覆盖其 `moof`。
    pub const FRAGMENT_HEAD_BYTES: usize = 16 * 1024;

    /// 挑中分片的最大读取：关键帧紧跟在 `moof` 后且占其很大部分
    /// （1080p 常见 100–500 KB），通常一次请求全带回。
    pub const MAX_FRAGMENT_READ_BYTES: i64 = 1024 * 1024;

    /// 每个分片 12 字节：数小时 1 秒分片也远低于此。
    pub const MAX_SIDX_BYTES: i64 = 1024 * 1024;

    /// `moof` 列出其采样，每个几字节：实际最多几十 KB。
    pub const MAX_MOOF_BYTES: i64 = 1024 * 1024;

    /// 超过此大小的关键帧（8K 帧内编码）跳过而非抓取。
    pub const MAX_FRAME_BYTES: i32 = 4 * 1024 * 1024;

    /// 目标盒前的盒很少：`ftyp`、可能还有 `free`/`uuid`、`mdat`、`styp`。
    pub const MAX_HOPS: usize = 6;

    /// 对应上游默认构造：`headBytes = HEAD_BYTES`、`head = None`。
    pub fn new(read: impl Fn(i64, usize) -> Result<Vec<u8>, String> + 'a) -> Self {
        Self::with_head(Self::HEAD_BYTES, None, read)
    }

    /// 对应上游带 `headBytes`/`head` 的构造；已从偏移 0 读到的 `head`
    /// （分轨捕获探测保留的那份）可省去文件头读取。
    pub fn with_head(
        head_bytes: usize,
        head: Option<&[u8]>,
        read: impl Fn(i64, usize) -> Result<Vec<u8>, String> + 'a,
    ) -> Self {
        Self {
            head_bytes,
            buffer: head.map(|bytes| bytes.to_vec()).unwrap_or_default(),
            buffer_at: 0,
            read: Box::new(read),
        }
    }

    /// 上游 `load(count, stop)` 的默认 `stop = { false }` 版本。
    pub fn load(&mut self, count: usize) -> PreviewResult<Preview> {
        self.load_with_stop(count, &|| false)
    }

    /// 加载最多 `count` 个关键帧。每次读取前询问 `stop`；一旦返回 true，
    /// 已读到的帧照常返回（一帧都没有时返回 `"timed out"` 不可用错误）。
    pub fn load_with_stop(
        &mut self,
        count: usize,
        stop: &dyn Fn() -> bool,
    ) -> PreviewResult<Preview> {
        let (moov_at, moov) =
            self.find_box("moov", 0, self.head_bytes, Self::MAX_MOOV_BYTES, stop)?;
        let track =
            video_track(&moov).ok_or_else(|| unavailable("no video track WebCodecs can decode"))?;
        let mut frames: Vec<Frame> = Vec::with_capacity(count);
        let duration_us: i64;
        if !track.fragmented {
            let plan =
                plan(&moov, &track, count).ok_or_else(|| unavailable("unusable sample tables"))?;
            duration_us = plan.duration_us;
            for keyframe in &plan.keyframes {
                if stop() {
                    break;
                }
                if let Some(frame) = self.read_frame(keyframe)? {
                    frames.push(frame);
                }
            }
        } else {
            let (sidx_at, sidx_box) = self.find_box(
                "sidx",
                moov_at + moov.len() as i64,
                self.head_bytes,
                Self::MAX_SIDX_BYTES,
                stop,
            )?;
            let sidx = parse_sidx_box(&sidx_box, sidx_at as u64)
                .ok_or_else(|| unavailable("unusable sidx"))?;
            duration_us = (sidx.duration_seconds() * 1_000_000.0) as i64;
            for fragment in fragments(&sidx, count) {
                if stop() {
                    break;
                }
                // 分片较小时整片读取，使 moof 与关键帧一次读回。
                let length = fragment
                    .size
                    .min(Self::MAX_FRAGMENT_READ_BYTES)
                    .max(Self::FRAGMENT_HEAD_BYTES as i64) as usize;
                let keyframe = match self.find_box(
                    "moof",
                    fragment.offset,
                    length,
                    Self::MAX_MOOF_BYTES,
                    stop,
                ) {
                    Ok((moof_at, moof)) => first_sample(&moof, moof_at, &track, fragment.time_us),
                    // 此分片与 sidx 所述不符；其余分片仍可能正常。
                    Err(PreviewError::Unavailable(_)) => {
                        if stop() {
                            break;
                        }
                        None
                    }
                    Err(error) => return Err(error),
                };
                let Some(keyframe) = keyframe else {
                    continue;
                };
                if let Some(frame) = self.read_frame(&keyframe)? {
                    frames.push(frame);
                }
            }
        }
        if frames.is_empty() {
            return Err(unavailable(if stop() {
                "timed out"
            } else {
                "no keyframe could be read"
            }));
        }
        Ok(Preview {
            codec: track.codec,
            description: track.description,
            width: track.width,
            height: track.height,
            duration_us,
            frames,
        })
    }

    /// 关键帧字节；过大而不值得为预览抓取时返回 None。
    fn read_frame(&self, keyframe: &Keyframe) -> PreviewResult<Option<Frame>> {
        if keyframe.size > Self::MAX_FRAME_BYTES {
            return Ok(None);
        }
        let data = self.bytes_at(keyframe.offset, keyframe.size as usize)?;
        if data.len() != keyframe.size as usize {
            return Err(unavailable("file ended inside a keyframe"));
        }
        Ok(Some(Frame {
            time_us: keyframe.time_us,
            data,
        }))
    }

    /// 缓冲区持有全部区间时直接切片，否则读取 `[offset, offset + length)`。
    fn bytes_at(&self, offset: i64, length: usize) -> PreviewResult<Vec<u8>> {
        let from = offset - self.buffer_at;
        if from >= 0 && from as usize + length <= self.buffer.len() {
            return Ok(self.buffer[from as usize..from as usize + length].to_vec());
        }
        self.read_at(offset, length)
    }

    fn read_at(&self, offset: i64, length: usize) -> PreviewResult<Vec<u8>> {
        (self.read)(offset, length).map_err(PreviewError::Read)
    }

    /// 在 `from` 起查找顶层 `target` 盒，按盒头跳过其他盒，返回其文件偏移与完整字节。
    /// 每一步读取 `read_length` 字节，除非缓冲区已持有下一个盒头。
    fn find_box(
        &mut self,
        target: &str,
        from: i64,
        read_length: usize,
        max_size: i64,
        stop: &dyn Fn() -> bool,
    ) -> PreviewResult<(i64, Vec<u8>)> {
        let mut at = from;
        for _ in 0..Self::MAX_HOPS {
            let in_buffer = at - self.buffer_at;
            let bytes = if in_buffer >= 0 && in_buffer + 8 <= self.buffer.len() as i64 {
                self.buffer[in_buffer as usize..].to_vec()
            } else {
                if stop() {
                    return Err(unavailable("timed out"));
                }
                let bytes = self.read_at(at, read_length)?;
                self.buffer = bytes.clone();
                self.buffer_at = at;
                bytes
            };
            if bytes.len() < 8 {
                return Err(unavailable(format!("no {} in the file", target)));
            }
            match walk(&bytes, at, target) {
                Walk::Found { offset, size } => {
                    if size > max_size {
                        return Err(unavailable(format!(
                            "{} too large ({} bytes)",
                            target, size
                        )));
                    }
                    let size = size as usize;
                    let box_bytes = self.bytes_at(offset, size)?;
                    if box_bytes.len() != size {
                        return Err(unavailable(format!("file ended inside {}", target)));
                    }
                    return Ok((offset, box_bytes));
                }
                Walk::Next { offset } => {
                    if offset <= at {
                        return Err(unavailable(format!("no {} in the file", target)));
                    }
                    at = offset;
                }
                Walk::Unsupported { reason } => return Err(unavailable(reason)),
            }
        }
        Err(unavailable(format!(
            "no {} within {} reads",
            target,
            Self::MAX_HOPS
        )))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn push_u32(out: &mut Vec<u8>, value: u32) {
        out.extend_from_slice(&value.to_be_bytes());
    }

    fn push_box(out: &mut Vec<u8>, kind: &str, body: &[u8]) {
        push_u32(out, (body.len() + 8) as u32);
        out.extend_from_slice(kind.as_bytes());
        out.extend_from_slice(body);
    }

    fn build_simple_mp4() -> Vec<u8> {
        // ftyp + mdat(2KB) + moov with 2 keyframes at offsets 6000 and 7000 (outside head)
        let mut ftyp = Vec::new();
        push_box(&mut ftyp, "ftyp", b"isom0000");
        let mut mdat = Vec::new();
        push_box(&mut mdat, "mdat", &vec![0u8; 8000]);

        let mut avcc = Vec::new();
        push_box(&mut avcc, "avcC", &[1, 0x64, 0, 0x1f, 0xff]);
        let mut entry_body = vec![0u8; 78];
        entry_body[6..8].copy_from_slice(&1u16.to_be_bytes());
        entry_body[24..26].copy_from_slice(&320u16.to_be_bytes());
        entry_body[26..28].copy_from_slice(&240u16.to_be_bytes());
        entry_body.extend_from_slice(&avcc);
        let mut entry = Vec::new();
        push_box(&mut entry, "avc1", &entry_body);
        let mut stsd_body = Vec::new();
        push_u32(&mut stsd_body, 0);
        push_u32(&mut stsd_body, 1);
        stsd_body.extend_from_slice(&entry);
        let mut stsd = Vec::new();
        push_box(&mut stsd, "stsd", &stsd_body);
        let mut stts = Vec::new();
        push_box(
            &mut stts,
            "stts",
            &[0, 0, 0, 0, 0, 0, 0, 1, 0, 0, 0, 2, 0, 0, 0x03, 0xe8],
        );
        let mut stsc = Vec::new();
        push_box(
            &mut stsc,
            "stsc",
            &[0, 0, 0, 0, 0, 0, 0, 1, 0, 0, 0, 1, 0, 0, 0, 1, 0, 0, 0, 1],
        );
        let mut stsz_body = vec![0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 2];
        push_u32(&mut stsz_body, 300);
        push_u32(&mut stsz_body, 400);
        let mut stsz = Vec::new();
        push_box(&mut stsz, "stsz", &stsz_body);
        let mut stco_body = vec![0, 0, 0, 0, 0, 0, 0, 2];
        push_u32(&mut stco_body, 9000);
        push_u32(&mut stco_body, 10000);
        let mut stco = Vec::new();
        push_box(&mut stco, "stco", &stco_body);
        let mut stbl = Vec::new();
        for b in [&stsd, &stts, &stsc, &stsz, &stco] {
            stbl.extend_from_slice(b);
        }
        let mut stbl_box = Vec::new();
        push_box(&mut stbl_box, "stbl", &stbl);
        let mut minf = Vec::new();
        push_box(&mut minf, "minf", &stbl_box);
        let mut hdlr_body = vec![0u8; 24];
        hdlr_body[8..12].copy_from_slice(b"vide");
        let mut hdlr = Vec::new();
        push_box(&mut hdlr, "hdlr", &hdlr_body);
        let mut mdhd_body = vec![0u8; 20];
        mdhd_body[12..16].copy_from_slice(&1000u32.to_be_bytes());
        let mut mdhd = Vec::new();
        push_box(&mut mdhd, "mdhd", &mdhd_body);
        let mut mdia = Vec::new();
        for b in [&mdhd, &hdlr, &minf] {
            mdia.extend_from_slice(b);
        }
        let mut mdia_box = Vec::new();
        push_box(&mut mdia_box, "mdia", &mdia);
        let mut tkhd_body = vec![0u8; 20];
        tkhd_body[12..16].copy_from_slice(&1u32.to_be_bytes());
        let mut tkhd = Vec::new();
        push_box(&mut tkhd, "tkhd", &tkhd_body);
        let mut trak = Vec::new();
        trak.extend_from_slice(&tkhd);
        trak.extend_from_slice(&mdia_box);
        let mut trak_box = Vec::new();
        push_box(&mut trak_box, "trak", &trak);
        let mut moov = Vec::new();
        push_box(&mut moov, "moov", &trak_box);
        let mut file = Vec::new();
        file.extend_from_slice(&ftyp);
        file.extend_from_slice(&mdat);
        file.extend_from_slice(&moov);
        // extend file to cover keyframes at 9000 and 10000
        let needed = 10000 + 400;
        if file.len() < needed {
            file.resize(needed, 0xAB);
        }
        file
    }

    #[test]
    fn progressive_preview_reads_only_ranges_and_returns_frames() {
        let file = build_simple_mp4();
        let requests: std::cell::RefCell<Vec<(i64, usize)>> = std::cell::RefCell::new(Vec::new());
        let mut reader = Mp4PreviewReader::with_head(512, None, |offset, length| {
            requests.borrow_mut().push((offset, length));
            let start = offset as usize;
            let end = (start + length).min(file.len());
            let bytes = if start >= file.len() {
                Vec::new()
            } else {
                file[start..end].to_vec()
            };
            Ok(bytes)
        });
        let preview = reader.load(2).unwrap();
        assert_eq!(preview.codec, "avc1.64001f");
        assert_eq!(preview.width, 320);
        assert_eq!(preview.height, 240);
        assert_eq!(preview.duration_us, 2_000_000);
        assert_eq!(preview.frames.len(), 2);
        assert_eq!(preview.frames[0].time_us, 0);
        assert_eq!(preview.frames[0].data.len(), 300);
        assert_eq!(preview.frames[1].time_us, 1_000_000);
        assert_eq!(preview.frames[1].data.len(), 400);
        // Never requests the whole file: first head request then keyframe ranges.
        let reqs = requests.borrow();
        assert!(reqs.iter().all(|(_, len)| *len < file.len()));
        assert_eq!(reqs[0], (0, 512));
        assert!(reqs.len() > 1, "should read moov after hopping over mdat");
    }

    fn build_fragmented_mp4() -> Vec<u8> {
        let mut ftyp = Vec::new();
        push_box(&mut ftyp, "ftyp", b"isom0000");
        // trak with stsd(avc1)
        let mut avcc = Vec::new();
        push_box(&mut avcc, "avcC", &[1, 0x64, 0, 0x1f, 0xff]);
        let mut entry_body = vec![0u8; 78];
        entry_body[6..8].copy_from_slice(&1u16.to_be_bytes());
        entry_body[24..26].copy_from_slice(&640u16.to_be_bytes());
        entry_body[26..28].copy_from_slice(&360u16.to_be_bytes());
        entry_body.extend_from_slice(&avcc);
        let mut entry = Vec::new();
        push_box(&mut entry, "avc1", &entry_body);
        let mut stsd_body = Vec::new();
        push_u32(&mut stsd_body, 0);
        push_u32(&mut stsd_body, 1);
        stsd_body.extend_from_slice(&entry);
        let mut stsd = Vec::new();
        push_box(&mut stsd, "stsd", &stsd_body);
        let mut stbl = Vec::new();
        push_box(&mut stbl, "stbl", &stsd);
        let mut minf = Vec::new();
        push_box(&mut minf, "minf", &stbl);
        let mut hdlr_body = vec![0u8; 24];
        hdlr_body[8..12].copy_from_slice(b"vide");
        let mut hdlr = Vec::new();
        push_box(&mut hdlr, "hdlr", &hdlr_body);
        let mut mdhd_body = vec![0u8; 20];
        mdhd_body[12..16].copy_from_slice(&1000u32.to_be_bytes());
        let mut mdhd = Vec::new();
        push_box(&mut mdhd, "mdhd", &mdhd_body);
        let mut mdia = Vec::new();
        for b in [&mdhd, &hdlr, &minf] {
            mdia.extend_from_slice(b);
        }
        let mut mdia_box = Vec::new();
        push_box(&mut mdia_box, "mdia", &mdia);
        let mut tkhd_body = vec![0u8; 20];
        tkhd_body[12..16].copy_from_slice(&1u32.to_be_bytes());
        let mut tkhd = Vec::new();
        push_box(&mut tkhd, "tkhd", &tkhd_body);
        let mut trak = Vec::new();
        trak.extend_from_slice(&tkhd);
        trak.extend_from_slice(&mdia_box);
        let mut trak_box = Vec::new();
        push_box(&mut trak_box, "trak", &trak);
        // mvex(trex track_ID=1, default_sample_size=0)
        let mut trex_body = Vec::new();
        push_u32(&mut trex_body, 0);
        push_u32(&mut trex_body, 1);
        push_u32(&mut trex_body, 1);
        push_u32(&mut trex_body, 0);
        push_u32(&mut trex_body, 0);
        push_u32(&mut trex_body, 0);
        let mut trex = Vec::new();
        push_box(&mut trex, "trex", &trex_body);
        let mut mvex = Vec::new();
        push_box(&mut mvex, "mvex", &trex);
        let mut moov_body = Vec::new();
        moov_body.extend_from_slice(&trak_box);
        moov_body.extend_from_slice(&mvex);
        let mut moov = Vec::new();
        push_box(&mut moov, "moov", &moov_body);

        // Two fragments, each moof(72) + mdat(8+100)=180 bytes.
        let mut fragment = |payload: u8| -> Vec<u8> {
            let mut trun_body = Vec::new();
            push_u32(&mut trun_body, 0x201);
            push_u32(&mut trun_body, 1);
            push_u32(&mut trun_body, 72 + 8); // data offset from moof start
            push_u32(&mut trun_body, 100);
            let mut trun = Vec::new();
            push_box(&mut trun, "trun", &trun_body);
            let mut tfhd_body = Vec::new();
            push_u32(&mut tfhd_body, 0);
            push_u32(&mut tfhd_body, 1);
            let mut tfhd = Vec::new();
            push_box(&mut tfhd, "tfhd", &tfhd_body);
            let mut traf = Vec::new();
            traf.extend_from_slice(&tfhd);
            traf.extend_from_slice(&trun);
            let mut traf_box = Vec::new();
            push_box(&mut traf_box, "traf", &traf);
            let mut mfhd = Vec::new();
            push_box(&mut mfhd, "mfhd", &[0, 0, 0, 0, 0, 0, 0, 1]);
            let mut moof_body = Vec::new();
            moof_body.extend_from_slice(&mfhd);
            moof_body.extend_from_slice(&traf_box);
            let mut moof = Vec::new();
            push_box(&mut moof, "moof", &moof_body);
            assert_eq!(moof.len(), 72);
            let mut mdat = Vec::new();
            push_box(&mut mdat, "mdat", &vec![payload; 100]);
            let mut out = Vec::new();
            out.extend_from_slice(&moof);
            out.extend_from_slice(&mdat);
            assert_eq!(out.len(), 180);
            out
        };
        let frag0 = fragment(0x11);
        let frag1 = fragment(0x22);

        // sidx: timescale 1000, 2 refs of size 180, duration 2000 each.
        let mut sidx_body = Vec::new();
        push_u32(&mut sidx_body, 0);
        push_u32(&mut sidx_body, 1); // reference_ID
        push_u32(&mut sidx_body, 1000); // timescale
        push_u32(&mut sidx_body, 0); // earliest_presentation_time
        push_u32(&mut sidx_body, 0); // first_offset: right after sidx box
        push_u32(&mut sidx_body, 2); // reserved + reference_count
        for _ in 0..2 {
            push_u32(&mut sidx_body, 180);
            push_u32(&mut sidx_body, 2000);
            push_u32(&mut sidx_body, 0x9000_0000); // starts with SAP
        }
        let mut sidx = Vec::new();
        push_box(&mut sidx, "sidx", &sidx_body);

        let mut file = Vec::new();
        file.extend_from_slice(&ftyp);
        file.extend_from_slice(&moov);
        file.extend_from_slice(&sidx);
        file.extend_from_slice(&frag0);
        file.extend_from_slice(&frag1);
        file
    }

    #[test]
    fn fragmented_preview_uses_sidx_then_moof_and_reads_one_fragment_at_a_time() {
        let file = build_fragmented_mp4();
        let requests: std::cell::RefCell<Vec<(i64, usize)>> = std::cell::RefCell::new(Vec::new());
        let mut reader = Mp4PreviewReader::with_head(128, None, |offset, length| {
            let start = offset as usize;
            let end = (start + length).min(file.len());
            let bytes = if start >= file.len() {
                Vec::new()
            } else {
                file[start..end].to_vec()
            };
            requests.borrow_mut().push((offset, bytes.len()));
            Ok(bytes)
        });
        let preview = reader.load(2).unwrap();
        assert_eq!(preview.codec, "avc1.64001f");
        assert_eq!(preview.width, 640);
        assert_eq!(preview.height, 360);
        assert_eq!(preview.duration_us, 4_000_000);
        assert_eq!(preview.frames.len(), 2);
        assert_eq!(preview.frames[0].time_us, 0);
        assert_eq!(preview.frames[0].data, vec![0x11; 100]);
        assert_eq!(preview.frames[1].time_us, 2_000_000);
        assert_eq!(preview.frames[1].data, vec![0x22; 100]);
        assert!(requests.borrow().iter().all(|(_, len)| *len < file.len()));
    }

    #[test]
    fn stop_before_read_returns_timed_out_when_no_frame_read() {
        let file = build_simple_mp4();
        let mut reader = Mp4PreviewReader::with_head(
            Mp4PreviewReader::HEAD_BYTES,
            Some(&file[..Mp4PreviewReader::HEAD_BYTES.min(file.len())]),
            |offset, length| {
                let start = offset as usize;
                let end = (start + length).min(file.len());
                Ok(if start >= file.len() {
                    Vec::new()
                } else {
                    file[start..end].to_vec()
                })
            },
        );
        let error = reader.load_with_stop(2, &|| true).unwrap_err();
        assert_eq!(error.to_string(), "timed out");
    }
}
