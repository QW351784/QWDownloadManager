//! 逐行移植自 JDownloader 2 `src/org/jdownloader/extensions/extraction/ExtractionStatus.java`。
//! 上游 Copyright (C) 2009 JD-Team support@jdownloader.org（GPL-3.0，按 AGPL-3.0-or-later 兼容移植）。

/// 对应 `ExtractionStatus`（枚举声明顺序与上游 `name()` 拼写一致，
/// 含上游拼写 `ERRROR_FILE_NOT_FOUND`）。
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum ExtractionStatus {
    Na,
    Idle,
    Running,
    ErrorPw,
    Error,
    Successful,
    ErrorCrc,
    ErrorNotEnoughSpace,
    ErrRorFileNotFound,
}

impl ExtractionStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Na => "NA",
            Self::Idle => "IDLE",
            Self::Running => "RUNNING",
            Self::ErrorPw => "ERROR_PW",
            Self::Error => "ERROR",
            Self::Successful => "SUCCESSFUL",
            Self::ErrorCrc => "ERROR_CRC",
            Self::ErrorNotEnoughSpace => "ERROR_NOT_ENOUGH_SPACE",
            Self::ErrRorFileNotFound => "ERRROR_FILE_NOT_FOUND",
        }
    }

    pub fn from_name(value: &str) -> Option<Self> {
        match value {
            "NA" => Some(Self::Na),
            "IDLE" => Some(Self::Idle),
            "RUNNING" => Some(Self::Running),
            "ERROR_PW" => Some(Self::ErrorPw),
            "ERROR" => Some(Self::Error),
            "SUCCESSFUL" => Some(Self::Successful),
            "ERROR_CRC" => Some(Self::ErrorCrc),
            "ERROR_NOT_ENOUGH_SPACE" => Some(Self::ErrorNotEnoughSpace),
            "ERRROR_FILE_NOT_FOUND" => Some(Self::ErrRorFileNotFound),
            _ => None,
        }
    }
}
