//! 逐行移植自 XDM `media/muxer/transmux/sample/{Codec,DisplayMatrix}.kt`：
//! 基本流编解码器标识与 MP4 tkhd 显示矩阵（旋转/镜像）和 Matroska pose 互转。
//!
//! 上游：XDM https://github.com/subhra74/xdm
//! Copyright 2026 Subhra Das Gupta
//! SPDX-License-Identifier: GPL-3.0-or-later WITH AdditionRef-XDM-Android-Official-Store-Builds
//! 本项目按 AGPL-3.0-or-later 兼容方式并入，保留上游版权与许可声明。

/// 上游 `Codec`：基本流编解码器标识。
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Codec {
    H264,
    H265,
    AV1,
    H266,
    VP8,
    VP9,
    /// MPEG-1 或 MPEG-2 视频（具体版本见 Track.objectTypeIndication）。
    MpegVideo,
    /// MPEG-4 Part 2 visual（ASP/SP）。
    Mpeg4Visual,
    Aac,
    Ac3,
    Eac3,
    Mp3,
    Opus,
    Vorbis,
    /// DTS（核心流；DTS-HD 扩展子流保留在同一采样内）。
    Dts,
    /// 从 MP4 输入原样复制的任意视频/音频编解码器。
    OtherVideo,
    OtherAudio,
    Unknown,
}

impl std::fmt::Display for Codec {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let name = match self {
            Codec::H264 => "H264",
            Codec::H265 => "H265",
            Codec::AV1 => "AV1",
            Codec::H266 => "H266",
            Codec::VP8 => "VP8",
            Codec::VP9 => "VP9",
            Codec::MpegVideo => "MPEG_VIDEO",
            Codec::Mpeg4Visual => "MPEG4_VISUAL",
            Codec::Aac => "AAC",
            Codec::Ac3 => "AC3",
            Codec::Eac3 => "EAC3",
            Codec::Mp3 => "MP3",
            Codec::Opus => "OPUS",
            Codec::Vorbis => "VORBIS",
            Codec::Dts => "DTS",
            Codec::OtherVideo => "OTHER_VIDEO",
            Codec::OtherAudio => "OTHER_AUDIO",
            Codec::Unknown => "UNKNOWN",
        };
        f.write_str(name)
    }
}

impl Codec {
    pub fn is_video(&self) -> bool {
        matches!(
            self,
            Codec::H264
                | Codec::H265
                | Codec::AV1
                | Codec::H266
                | Codec::VP8
                | Codec::VP9
                | Codec::MpegVideo
                | Codec::Mpeg4Visual
                | Codec::OtherVideo
        )
    }

    pub fn is_audio(&self) -> bool {
        matches!(
            self,
            Codec::Aac
                | Codec::Ac3
                | Codec::Eac3
                | Codec::Mp3
                | Codec::Opus
                | Codec::Vorbis
                | Codec::Dts
                | Codec::OtherAudio
        )
    }
}

const ONE: i32 = 0x0001_0000;

/// 上游 `DisplayMatrix`：MP4 tkhd 布局的九个 32 位值 `a b u / c d v / x y w`，
/// 其中 a b c d x y 为 16.16 定点，u v w 为 2.30 定点。
pub struct DisplayMatrix;

impl DisplayMatrix {
    pub const UNITY: [i32; 9] = [ONE, 0, 0, 0, ONE, 0, 0, 0, 0x4000_0000];

    pub fn is_unity(m: &[i32; 9]) -> bool {
        *m == Self::UNITY
    }

    /// 返回 `[yaw, roll]`（度）；单位矩阵、非单纯旋转/水平镜像（切变、纯平移、投影）返回 None。
    pub fn to_pose(m: &[i32; 9]) -> Option<[f64; 2]> {
        if Self::is_unity(m) {
            return None;
        }
        if m[2] != 0 || m[5] != 0 {
            return None; // 投影
        }
        if m[0] == 0 && m[1] == 0 {
            return None; // 奇异矩阵
        }
        let yaw = if m[3] == m[1] && (m[0] as i64) == -(m[4] as i64) {
            180.0 // 镜像后再旋转
        } else if m[0] == m[4] && (m[1] as i64) == -(m[3] as i64) {
            0.0
        } else {
            return None;
        };
        let roll = (m[3] as f64).atan2(m[4] as f64).to_degrees();
        if yaw == 0.0 && roll == 0.0 {
            None
        } else {
            Some([yaw, roll])
        }
    }

    /// Matroska pose 转显示矩阵；单位矩阵或非单纯旋转/镜像返回 None。
    pub fn from_pose(yaw: f64, pitch: f64, roll: f64) -> Option<[i32; 9]> {
        if pitch != 0.0 {
            return None;
        }
        let mirrored = if yaw == 0.0 {
            false
        } else if yaw == 180.0 || yaw == -180.0 {
            true
        } else {
            return None;
        };
        let r = roll.to_radians();
        let round_to_int = |value: f64| (value + 0.5).floor() as i32;
        let c = round_to_int(r.cos() * ONE as f64);
        let s = round_to_int(r.sin() * ONE as f64);
        let m = if mirrored {
            [-c, s, 0, s, c, 0, 0, 0, 0x4000_0000]
        } else {
            [c, -s, 0, s, c, 0, 0, 0, 0x4000_0000]
        };
        if Self::is_unity(&m) {
            None
        } else {
            Some(m)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn codec_video_and_audio_flags() {
        assert!(Codec::H264.is_video());
        assert!(Codec::MpegVideo.is_video());
        assert!(Codec::OtherVideo.is_video());
        assert!(!Codec::OtherVideo.is_audio());
        assert!(Codec::Aac.is_audio());
        assert!(Codec::Dts.is_audio());
        assert!(Codec::OtherAudio.is_audio());
        assert!(!Codec::OtherAudio.is_video());
        assert!(!Codec::Unknown.is_video());
        assert!(!Codec::Unknown.is_audio());
    }

    #[test]
    fn unity_and_rotation_matrices_round_trip() {
        assert!(DisplayMatrix::is_unity(&DisplayMatrix::UNITY));
        assert_eq!(DisplayMatrix::to_pose(&DisplayMatrix::UNITY), None);
        // 90 度旋转：cos=0, sin=1 => [0,-ONE,0, ONE,0,0...]
        let matrix = DisplayMatrix::from_pose(0.0, 0.0, 90.0).unwrap();
        assert_eq!(matrix, [0, -ONE, 0, ONE, 0, 0, 0, 0, 0x4000_0000]);
        let pose = DisplayMatrix::to_pose(&matrix).unwrap();
        assert_eq!(pose[0], 0.0);
        assert!((pose[1] - 90.0).abs() < 1e-9);
        assert_eq!(DisplayMatrix::from_pose(0.0, 0.0, 0.0), None);
        assert_eq!(DisplayMatrix::from_pose(90.0, 0.0, 0.0), None);
        assert_eq!(DisplayMatrix::from_pose(0.0, 1.0, 0.0), None);
    }

    #[test]
    fn mirrored_matrix_and_rejections() {
        // 180 度镜像（水平翻转）：fromPose(180, 0, 0) => [-ONE, 0, 0, 0, -ONE, 0...] 为单位取反？
        // 按上游公式 mirrored = true, roll=0 => c=ONE, s=0 => [-ONE, 0, 0, 0, ONE, 0...]（水平翻转）
        let matrix = DisplayMatrix::from_pose(180.0, 0.0, 0.0).unwrap();
        assert_eq!(matrix, [-ONE, 0, 0, 0, ONE, 0, 0, 0, 0x4000_0000]);
        let pose = DisplayMatrix::to_pose(&matrix).unwrap();
        assert_eq!(pose[0], 180.0);
        assert!(pose[1].abs() < 1e-9);
        // 投影或奇异矩阵返回 None
        assert_eq!(
            DisplayMatrix::to_pose(&[ONE, 0, 1, 0, ONE, 0, 0, 0, 0x4000_0000]),
            None
        );
        assert_eq!(
            DisplayMatrix::to_pose(&[0, 0, 0, 0, ONE, 0, 0, 0, 0x4000_0000]),
            None
        );
        // 切变矩阵返回 None
        assert_eq!(
            DisplayMatrix::to_pose(&[ONE, 0, 0, 1, ONE, 0, 0, 0, 0x4000_0000]),
            None
        );
    }
}
