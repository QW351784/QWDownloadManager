//! 逐行移植自 JDownloader 2 `src/jd/plugins/download/raf/ChunkRange.java`、
//! `HTTPChunk.java`（错误枚举、复用连接/新连接的 Range 校验、EOF 空读判定）与
//! `HTTPDownloadHints.java`（Range/最大分片数提示键）。
//! 上游 Copyright (C) 2009 JD-Team support@jdownloader.org（GPL-3.0，按 AGPL-3.0-or-later 兼容移植）。

use super::contract::{PluginException, PropertyValue};
use std::fmt;

pub const HINT_RANGE_REQUEST_SUPPORTED: &str = "RANGE_REQUEST_SUPPORTED";
pub const HINT_MAX_CHUNKS_SUPPORTED: &str = "MAX_CHUNKS_SUPPORTED";

/// 对应 `HTTPChunk.ERROR`。
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum ChunkError {
    #[default]
    None,
    Abort,
    Redirect,
    InvalidContent,
    InvalidResponse,
    Range,
    Connecting,
    Downloading,
    Flushing,
    NotEnoughSpaceOnDisk,
}

impl ChunkError {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::None => "NONE",
            Self::Abort => "ABORT",
            Self::Redirect => "REDIRECT",
            Self::InvalidContent => "INVALID_CONTENT",
            Self::InvalidResponse => "INVALID_RESPONSE",
            Self::Range => "RANGE",
            Self::Connecting => "CONNECTING",
            Self::Downloading => "DOWNLOADING",
            Self::Flushing => "FLUSHING",
            Self::NotEnoughSpaceOnDisk => "NOT_ENOUGH_SPACE_ON_DISK",
        }
    }

    /// 对应 `setError` 的日志文本前缀（`NONE` 不记录）。
    pub fn log_message(self) -> Option<&'static str> {
        match self {
            Self::Connecting => Some("Connecting failed!"),
            Self::Downloading => Some("Downloading failed!"),
            Self::Range => Some("Range error!"),
            Self::Abort => Some("Aborted!"),
            Self::Redirect => Some("Redirect error!"),
            Self::InvalidContent => Some("Invalid_Content error!"),
            Self::None | Self::InvalidResponse | Self::Flushing | Self::NotEnoughSpaceOnDisk => {
                None
            }
        }
    }
}

/// 对应 `ChunkRange`（含 loaded/validLoaded 状态，Rust 侧用普通值保存，调用方持有可变引用）。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ChunkRange {
    from: i64,
    to: Option<i64>,
    loaded: i64,
    valid_loaded: bool,
    range_requested: bool,
}

impl Default for ChunkRange {
    fn default() -> Self {
        Self::new()
    }
}

impl ChunkRange {
    /// 对应无参构造：`from=0, to=null, rangeRequested=false`。
    pub fn new() -> Self {
        Self {
            from: 0,
            to: None,
            loaded: 0,
            valid_loaded: false,
            range_requested: false,
        }
    }

    /// 对应 `ChunkRange(long from)`：`to=null, rangeRequested=true`。
    pub fn from_start(from: i64) -> Result<Self, ChunkRangeError> {
        Self::new_range(from, None)
    }

    /// 对应 `ChunkRange(long from, Long to)`：校验 `from < 0` 与 `from > to`。
    pub fn new_range(from: i64, to: Option<i64>) -> Result<Self, ChunkRangeError> {
        if from < 0 {
            return Err(ChunkRangeError::FromNegative);
        }
        if let Some(to) = to {
            if to >= 0 && from > to {
                return Err(ChunkRangeError::FromGreaterThanTo);
            }
        }
        Ok(Self {
            from,
            to,
            loaded: 0,
            valid_loaded: false,
            range_requested: true,
        })
    }

    pub fn from(&self) -> i64 {
        self.from
    }

    pub fn to(&self) -> Option<i64> {
        self.to
    }

    /// 对应 `getLength()`：`to == null || to < 0` 返回 -1，否则 `to - from + 1`。
    pub fn length(&self) -> i64 {
        match self.to {
            Some(to) if to >= 0 => to - self.from + 1,
            _ => -1,
        }
    }

    pub fn is_range_requested(&self) -> bool {
        self.range_requested
    }

    /// 对应 `getRangeHeaderContent(openEnd)`；`from < 0` 返回 None。
    pub fn range_header_content(&self, open_end: bool) -> Option<String> {
        if self.from < 0 {
            return None;
        }
        match self.to {
            Some(to) if to >= 0 && !open_end => Some(format!("bytes={}-{}", self.from, to)),
            _ => Some(format!("bytes={}-", self.from)),
        }
    }

    pub fn loaded(&self) -> i64 {
        self.loaded
    }

    pub fn position(&self) -> i64 {
        self.from + self.loaded
    }

    pub fn inc_loaded(&mut self, incr: i64) {
        if incr > 0 {
            self.loaded += incr;
        }
    }

    pub fn reset(&mut self) {
        self.valid_loaded = false;
        self.loaded = 0;
    }

    pub fn is_valid_loaded(&self) -> bool {
        self.valid_loaded
    }

    pub fn set_valid_loaded(&mut self, value: bool) {
        self.valid_loaded = value;
    }

    /// 对应 `downloadConnection` 读到 EOF 的处理：若本次分片尚未读到任何字节则
    /// `ERROR_DOWNLOADING("No bytes read!")`，否则标记 `validLoaded=true` 并正常结束。
    pub fn finish_on_eof(&mut self) -> Result<(), ChunkError> {
        if self.loaded == 0 {
            Err(ChunkError::Downloading)
        } else {
            self.valid_loaded = true;
            Ok(())
        }
    }
}

impl fmt::Display for ChunkRange {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "ChunkRange: {}-{}/{}|{}={}",
            self.from,
            self.to
                .map(|value| value.to_string())
                .unwrap_or_else(|| "null".to_string()),
            self.length(),
            self.loaded,
            self.valid_loaded
        )
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ChunkRangeError {
    FromNegative,
    FromGreaterThanTo,
}

impl fmt::Display for ChunkRangeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::FromNegative => write!(f, "from < 0"),
            Self::FromGreaterThanTo => write!(f, "from > to"),
        }
    }
}

/// 对应 `HTTPDownloader.VALIDATION_RESULT` 中与 HTTPChunk 相关的三态：
/// 全部通过 / 仅 Content-Length 一项失败（分片可接受）/ 其他失败。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ChunkValidationOutcome {
    Ok,
    OnlyContentLengthFailed,
    Failed,
}

/// 对应 `HTTPChunk.openConnection` 校验结果：`accepted=true` 时可以读取流；
/// `error != None` 时对应上游 `setError(...)` 后返回 null；`warning` 记录上游日志分支。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ChunkResponseCheck {
    pub accepted: bool,
    pub error: ChunkError,
    pub warning: Option<String>,
}

impl ChunkResponseCheck {
    fn ok(warning: Option<String>) -> Self {
        Self {
            accepted: true,
            error: ChunkError::None,
            warning,
        }
    }

    fn rejected(error: ChunkError) -> Self {
        Self {
            accepted: false,
            error,
            warning: None,
        }
    }

    fn silently_rejected() -> Self {
        Self {
            accepted: false,
            error: ChunkError::None,
            warning: None,
        }
    }
}

/// 对应 `HTTPChunk.openConnection` 中复用初始连接（`reuseConnection != null`）时的
/// Range 校验（117-137 行）。
pub fn check_reused_connection_range(
    chunk_range: &ChunkRange,
    verified_file_size: i64,
    response_range: Option<[i64; 3]>,
) -> ChunkResponseCheck {
    if let Some(range) = response_range {
        if range[0] != chunk_range.from() {
            return ChunkResponseCheck::rejected(ChunkError::Range);
        }
        if let Some(to) = chunk_range.to() {
            if to >= 0 && range[1] < to {
                // 上游此分支 if (true) 允许服务器返回更小的范围，仅记录 RangeWarning(To)。
                return ChunkResponseCheck::ok(Some(format!(
                    "RangeWarning(To):{range:?}|{chunk_range}|{}",
                    verified_file_size
                )));
            }
        }
        if verified_file_size >= 0 && range[2] != verified_file_size {
            if range[2] == -1 {
                return ChunkResponseCheck::ok(Some(format!(
                    "RangeWarning(size):{range:?}|{chunk_range}|{}",
                    verified_file_size
                )));
            }
            return ChunkResponseCheck::rejected(ChunkError::Range);
        }
        return ChunkResponseCheck::ok(None);
    }
    if chunk_range.from() > 0 {
        return ChunkResponseCheck::rejected(ChunkError::Range);
    }
    ChunkResponseCheck::ok(None)
}

/// 对应 `HTTPChunk.openConnection` 新开连接时的响应校验（170-288 行）。
/// `requested_range` 表示本次请求是否带了 `Range` 头（即 `chunkRange.isRangeRequested()`）；
/// `response_range` 为 `con.getRange()`（`[from, to, total]`，无则 None）；
/// `validation` 为 `dl.validateConnection(con)` 的三态结果。
#[allow(clippy::too_many_arguments)]
pub fn check_opened_chunk_response(
    chunk_range: &ChunkRange,
    verified_file_size: i64,
    requested_range: bool,
    response_range: Option<[i64; 3]>,
    status: Option<u16>,
    complete_content_length: i64,
    is_content_decoded: bool,
    validation: ChunkValidationOutcome,
) -> ChunkResponseCheck {
    let is_ok_status = matches!(status, Some(200 | 206));
    let validation_ok = matches!(
        validation,
        ChunkValidationOutcome::Ok | ChunkValidationOutcome::OnlyContentLengthFailed
    );
    if !validation_ok {
        let error = if is_ok_status {
            ChunkError::InvalidContent
        } else {
            ChunkError::InvalidResponse
        };
        return ChunkResponseCheck::rejected(error);
    }
    if !is_ok_status {
        // 上游在 validation 通过但状态码非 200/206 时直接跳出并返回 null（未 setError）。
        return ChunkResponseCheck::silently_rejected();
    }
    if requested_range {
        if let Some(range) = response_range {
            if range[0] != chunk_range.from() {
                return ChunkResponseCheck::rejected(ChunkError::Range);
            }
            if let Some(to) = chunk_range.to() {
                if to >= 0 && range[1] < to {
                    return ChunkResponseCheck::ok(Some(format!(
                        "Allow smaller response range:{range:?}|{chunk_range}|VerifiedFileSize:{verified_file_size}"
                    )));
                }
            }
            if verified_file_size >= 0 && range[2] != verified_file_size {
                if range[2] == -1 {
                    return ChunkResponseCheck::ok(Some(format!(
                        "RangeWarning(Size):{range:?}|{chunk_range}|VerifiedFileSize:{verified_file_size}"
                    )));
                }
                if is_content_decoded {
                    return ChunkResponseCheck::ok(Some(format!(
                        "RangeWarning(Size):{range:?}|{chunk_range}|VerifiedFileSize:{verified_file_size}|Content-Encoding"
                    )));
                }
                return ChunkResponseCheck::rejected(ChunkError::Range);
            }
        } else if chunk_range.from() > 0 {
            // 200 + 仅 Content-Length 校验失败 + 分片长度恰好等于完整长度：服务器返回 200 无 Content-Range 的兼容分支。
            let allowed_200 = status == Some(200)
                && validation == ChunkValidationOutcome::OnlyContentLengthFailed
                && chunk_range.length() == complete_content_length;
            if allowed_200 {
                return ChunkResponseCheck::ok(Some(
                    "ResponseWarning(invalid content-range?!)".to_string(),
                ));
            }
            return ChunkResponseCheck::rejected(ChunkError::Range);
        }
    }
    ChunkResponseCheck::ok(None)
}

/// 对应 `HTTPDownloadHints` 的 link 属性读写。
pub fn range_request_supported(link: &super::contract::DownloadLink) -> Option<bool> {
    link.get_property(HINT_RANGE_REQUEST_SUPPORTED)
        .and_then(|value| match value {
            PropertyValue::Bool(value) => Some(*value),
            _ => None,
        })
}

pub fn set_range_request_supported(link: &mut super::contract::DownloadLink, value: Option<bool>) {
    match value {
        Some(value) => link.set_property(HINT_RANGE_REQUEST_SUPPORTED, PropertyValue::Bool(value)),
        None => link.remove_property(HINT_RANGE_REQUEST_SUPPORTED),
    }
}

pub fn max_chunks_supported(link: &super::contract::DownloadLink) -> Option<i32> {
    link.get_property(HINT_MAX_CHUNKS_SUPPORTED)
        .and_then(|value| match value {
            PropertyValue::Int(value) => Some(*value as i32),
            _ => None,
        })
}

pub fn set_max_chunks_supported(link: &mut super::contract::DownloadLink, value: Option<i32>) {
    match value {
        Some(value) => {
            link.set_property(HINT_MAX_CHUNKS_SUPPORTED, PropertyValue::Int(value as i64))
        }
        None => link.remove_property(HINT_MAX_CHUNKS_SUPPORTED),
    }
}

/// 对应 `HTTPDownloadHints.reset()`。
pub fn reset_hints(link: &mut super::contract::DownloadLink) {
    link.remove_property(HINT_RANGE_REQUEST_SUPPORTED);
    link.remove_property(HINT_MAX_CHUNKS_SUPPORTED);
}

/// `validateConnection` 在 HTTPChunk 使用场景下抛出的异常占位（便于上层接入）。
pub fn chunk_network_exception(message: impl Into<String>) -> PluginException {
    PluginException::with_message(
        super::contract::link_status::ERROR_TEMPORARILY_UNAVAILABLE,
        message,
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engines::jdownloader::contract::DownloadLink;

    #[test]
    fn chunk_range_constructors_and_validation_match_upstream() {
        let open = ChunkRange::new();
        assert_eq!(open.from(), 0);
        assert_eq!(open.to(), None);
        assert_eq!(open.length(), -1);
        assert!(!open.is_range_requested());
        assert_eq!(open.range_header_content(true).as_deref(), Some("bytes=0-"));

        let from_only = ChunkRange::from_start(100).unwrap();
        assert!(from_only.is_range_requested());
        assert_eq!(from_only.length(), -1);
        assert_eq!(
            from_only.range_header_content(false).as_deref(),
            Some("bytes=100-")
        );

        let fixed = ChunkRange::new_range(10, Some(19)).unwrap();
        assert_eq!(fixed.length(), 10);
        assert_eq!(
            fixed.range_header_content(false).as_deref(),
            Some("bytes=10-19")
        );
        assert_eq!(
            fixed.range_header_content(true).as_deref(),
            Some("bytes=10-")
        );
        assert_eq!(
            ChunkRange::new_range(10, Some(-1))
                .unwrap()
                .range_header_content(false)
                .as_deref(),
            Some("bytes=10-")
        );
        assert_eq!(
            ChunkRange::new_range(-1, None).unwrap_err(),
            ChunkRangeError::FromNegative
        );
        assert_eq!(
            ChunkRange::new_range(10, Some(9)).unwrap_err(),
            ChunkRangeError::FromGreaterThanTo
        );
    }

    #[test]
    fn chunk_range_loaded_position_and_eof_semantics() {
        let mut range = ChunkRange::new_range(100, Some(199)).unwrap();
        assert_eq!(range.loaded(), 0);
        assert_eq!(range.position(), 100);
        range.inc_loaded(-5);
        range.inc_loaded(0);
        assert_eq!(range.loaded(), 0);
        range.inc_loaded(25);
        assert_eq!(range.loaded(), 25);
        assert_eq!(range.position(), 125);
        assert!(!range.is_valid_loaded());
        range.finish_on_eof().unwrap();
        assert!(range.is_valid_loaded());
        range.reset();
        assert_eq!(range.loaded(), 0);
        assert!(!range.is_valid_loaded());

        let mut empty = ChunkRange::new_range(0, Some(0)).unwrap();
        assert_eq!(empty.finish_on_eof(), Err(ChunkError::Downloading));
        assert!(!empty.is_valid_loaded());
        assert_eq!(
            ChunkError::Downloading.log_message(),
            Some("Downloading failed!")
        );
        assert_eq!(ChunkError::None.log_message(), None);
        assert_eq!(
            ChunkRange::new_range(5, Some(9)).unwrap().to_string(),
            "ChunkRange: 5-9/5|0=false"
        );
        assert_eq!(
            ChunkRange::new().to_string(),
            "ChunkRange: 0-null/-1|0=false"
        );
    }

    #[test]
    fn reused_connection_range_checks_match_upstream() {
        let range = ChunkRange::new_range(100, Some(199)).unwrap();
        assert!(check_reused_connection_range(&range, 1000, None).error == ChunkError::Range);
        assert!(
            check_reused_connection_range(&range, 1000, Some([99, 199, 1000])).error
                == ChunkError::Range
        );
        let smaller = check_reused_connection_range(&range, 1000, Some([100, 150, 1000]));
        assert!(smaller.accepted);
        assert!(smaller.warning.unwrap().contains("RangeWarning(To)"));
        let unknown_size = check_reused_connection_range(&range, 1000, Some([100, 199, -1]));
        assert!(unknown_size.accepted);
        assert!(unknown_size.warning.unwrap().contains("RangeWarning(size)"));
        assert_eq!(
            check_reused_connection_range(&range, 1000, Some([100, 199, 999])).error,
            ChunkError::Range
        );
        assert!(check_reused_connection_range(&range, 1000, Some([100, 199, 1000])).accepted);
        assert_eq!(
            check_reused_connection_range(&ChunkRange::new(), 1000, None).error,
            ChunkError::None
        );
        assert_eq!(
            check_reused_connection_range(&ChunkRange::from_start(1).unwrap(), 1000, None).error,
            ChunkError::Range
        );
    }

    #[test]
    fn opened_chunk_response_validates_range_and_content_length() {
        let range = ChunkRange::new_range(100, Some(199)).unwrap();
        // 正常 206。
        assert!(
            check_opened_chunk_response(
                &range,
                1000,
                true,
                Some([100, 199, 1000]),
                Some(206),
                100,
                false,
                ChunkValidationOutcome::Ok
            )
            .accepted
        );
        // from 不匹配。
        assert_eq!(
            check_opened_chunk_response(
                &range,
                1000,
                true,
                Some([99, 199, 1000]),
                Some(206),
                100,
                false,
                ChunkValidationOutcome::Ok
            )
            .error,
            ChunkError::Range
        );
        // 服务器返回更小 to 允许但警告。
        let smaller = check_opened_chunk_response(
            &range,
            1000,
            true,
            Some([100, 120, 1000]),
            Some(206),
            21,
            false,
            ChunkValidationOutcome::Ok,
        );
        assert!(smaller.accepted);
        assert!(smaller
            .warning
            .unwrap()
            .contains("Allow smaller response range"));
        // total=-1 警告放行；非 -1 且未解码则 Range 错误；Content-Encoding 解码时放行。
        assert!(
            check_opened_chunk_response(
                &range,
                1000,
                true,
                Some([100, 199, -1]),
                Some(206),
                100,
                false,
                ChunkValidationOutcome::Ok
            )
            .accepted
        );
        assert_eq!(
            check_opened_chunk_response(
                &range,
                1000,
                true,
                Some([100, 199, 999]),
                Some(206),
                100,
                false,
                ChunkValidationOutcome::Ok
            )
            .error,
            ChunkError::Range
        );
        assert!(
            check_opened_chunk_response(
                &range,
                1000,
                true,
                Some([100, 199, 999]),
                Some(206),
                100,
                true,
                ChunkValidationOutcome::Ok
            )
            .accepted
        );
        // 无 Content-Range 且 from>0：200 + 仅 Content-Length 失败 + 分片长度等于完整长度放行，
        // 否则 Range(Missing)。
        let compat = check_opened_chunk_response(
            &range,
            1000,
            true,
            None,
            Some(200),
            100,
            false,
            ChunkValidationOutcome::OnlyContentLengthFailed,
        );
        assert!(compat.accepted);
        assert!(compat.warning.unwrap().contains("invalid content-range"));
        assert_eq!(
            check_opened_chunk_response(
                &range,
                1000,
                true,
                None,
                Some(206),
                100,
                false,
                ChunkValidationOutcome::Ok
            )
            .error,
            ChunkError::Range
        );
        // 非 Range 请求（首个初始分片）直接放行。
        let initial = ChunkRange::new();
        assert!(
            check_opened_chunk_response(
                &initial,
                1000,
                false,
                Some([0, 999, 1000]),
                Some(206),
                1000,
                false,
                ChunkValidationOutcome::Ok
            )
            .accepted
        );
    }

    #[test]
    fn opened_chunk_response_reports_invalid_content_and_response() {
        let range = ChunkRange::new_range(0, Some(99)).unwrap();
        assert_eq!(
            check_opened_chunk_response(
                &range,
                1000,
                true,
                Some([0, 99, 1000]),
                Some(200),
                100,
                false,
                ChunkValidationOutcome::Failed
            )
            .error,
            ChunkError::InvalidContent
        );
        assert_eq!(
            check_opened_chunk_response(
                &range,
                1000,
                true,
                None,
                Some(403),
                -1,
                false,
                ChunkValidationOutcome::Failed
            )
            .error,
            ChunkError::InvalidResponse
        );
        // 校验通过但状态码非 200/206：上游不 setError 直接返回 null。
        let silent = check_opened_chunk_response(
            &range,
            1000,
            true,
            None,
            Some(302),
            -1,
            false,
            ChunkValidationOutcome::Ok,
        );
        assert!(!silent.accepted);
        assert_eq!(silent.error, ChunkError::None);
        assert_eq!(ChunkError::InvalidResponse.log_message(), None);
        assert_eq!(ChunkError::Range.log_message(), Some("Range error!"));
    }

    #[test]
    fn chunk_hint_accessors_round_trip_link_properties() {
        let mut link = DownloadLink::new("a.bin", "https://cdn.example/a.bin", "cdn.example");
        assert_eq!(range_request_supported(&link), None);
        assert_eq!(max_chunks_supported(&link), None);
        set_range_request_supported(&mut link, Some(true));
        set_max_chunks_supported(&mut link, Some(8));
        assert_eq!(range_request_supported(&link), Some(true));
        assert_eq!(max_chunks_supported(&link), Some(8));
        assert_eq!(
            link.get_property(HINT_RANGE_REQUEST_SUPPORTED),
            Some(&PropertyValue::Bool(true))
        );
        reset_hints(&mut link);
        assert_eq!(range_request_supported(&link), None);
        assert_eq!(max_chunks_supported(&link), None);
        set_range_request_supported(&mut link, Some(false));
        assert_eq!(range_request_supported(&link), Some(false));
        set_range_request_supported(&mut link, None);
        assert_eq!(range_request_supported(&link), None);
    }
}
