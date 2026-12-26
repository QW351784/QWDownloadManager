//! 逐行移植自 JDownloader 2 `src/jd/plugins/download/raf/HTTPDownloader.java`：
//! `VALIDATION`/`VALIDATION_RESULT`、`validateConnection`（Content-Disposition 文件名、
//! Content-Type、verifiedFileSize/Content-Length 一致性，IIS 服务器跳过校验）、
//! `validateFileBytesMapView`、`isFileComplete`、`isDownloadComplete`。
//! 上游 Copyright (C) 2009 JD-Team support@jdownloader.org（GPL-3.0，按 AGPL-3.0-or-later 兼容移植）。

use std::collections::HashSet;

use super::bytes_map::FileBytesMap;
use super::chunk::ChunkValidationOutcome;
use super::download_executor::DownloadResponseHead;
use super::headers::is_none_content_encoding;
use super::plugin::parse_disposition_header_auto;

/// 对应 `HTTPDownloader.VALIDATION`。
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Validation {
    ContentDisposition,
    ContentDispositionName,
    ContentType,
    ContentLength,
    VerifiedSize,
    ConnectionMissing,
}

/// 对应 `HTTPDownloader.VALIDATION_RESULT`。
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ValidationResult {
    ok: HashSet<Validation>,
    failed: HashSet<Validation>,
}

impl ValidationResult {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn set_ok(&mut self, test: Validation) {
        self.failed.remove(&test);
        self.ok.insert(test);
    }

    pub fn set_failed(&mut self, test: Validation) {
        self.failed.insert(test);
        self.ok.remove(&test);
    }

    pub fn has_ok(&self, test: Validation) -> bool {
        self.ok.contains(&test)
    }

    pub fn has_failed(&self, test: Validation) -> bool {
        self.failed.contains(&test)
    }

    pub fn count_ok(&self) -> usize {
        self.ok.len()
    }

    pub fn count_failed(&self) -> usize {
        self.failed.len()
    }

    pub fn ok(&self) -> HashSet<Validation> {
        self.ok.clone()
    }

    pub fn failed(&self) -> HashSet<Validation> {
        self.failed.clone()
    }

    pub fn is_ok(&self) -> bool {
        self.failed.is_empty()
    }

    pub fn is_failed(&self) -> bool {
        !self.failed.is_empty()
    }
}

/// 对应 `HTTPDownloader.getCompleteContentLength(..., forceTrustContentLength=true)`：
/// 非 identity 编码直接 -1；优先 Content-Range total，其次 200/206 的 Content-Length。
fn complete_content_length(head: &DownloadResponseHead) -> i64 {
    if !is_none_content_encoding(head.header_first("content-encoding").as_deref()) {
        return -1;
    }
    if let Some(range) = head.content_range() {
        if range[2] >= 0 {
            return range[2];
        }
    }
    if matches!(head.status, Some(200 | 206)) {
        let length = head.content_length();
        if length >= 0 {
            return length;
        }
    }
    -1
}

/// 对应 `HTTPDownloader.validateConnection(URLConnectionAdapter)`。
/// `initial` 为首次连接响应头（上游 `connection` 字段，缺失时记 CONNECTION_MISSING）。
/// IIS 服务器跳过全部校验并直接返回空结果（`is_ok() == true`）。
pub fn validate_connection(
    initial: Option<&DownloadResponseHead>,
    validating: &DownloadResponseHead,
    verified_file_size: i64,
) -> ValidationResult {
    let mut result = ValidationResult::new();
    let Some(initial) = initial else {
        result.set_failed(Validation::ConnectionMissing);
        return result;
    };
    let validation_workaround = validating
        .header_first("server")
        .is_some_and(|server| server.contains("IIS"));
    if validation_workaround {
        return result;
    }
    let initial_disposition =
        parse_disposition_header_auto(initial.header_first("content-disposition").as_deref());
    let validating_disposition =
        parse_disposition_header_auto(validating.header_first("content-disposition").as_deref());
    if initial_disposition.is_some() && validating_disposition.is_some() {
        result.set_ok(Validation::ContentDisposition);
        let initial_name = initial_disposition.and_then(|header| header.filename);
        let validating_name = validating_disposition.and_then(|header| header.filename);
        if initial_name == validating_name {
            result.set_ok(Validation::ContentDispositionName);
        } else {
            result.set_failed(Validation::ContentDispositionName);
        }
    }
    let initial_content_type = initial.header_first("content-type");
    let validating_content_type = validating.header_first("content-type");
    if initial_content_type == validating_content_type {
        result.set_ok(Validation::ContentType);
    } else {
        result.set_failed(Validation::ContentType);
    }
    if verified_file_size >= 0 {
        let validating_length = complete_content_length(validating);
        if validating_length >= 0 && verified_file_size != validating_length {
            result.set_failed(Validation::VerifiedSize);
        } else if validating_length < 0 && complete_content_length(initial) >= 0 {
            result.set_failed(Validation::ContentLength);
        } else {
            result.set_ok(Validation::VerifiedSize);
            result.set_ok(Validation::ContentLength);
        }
    }
    result
}

/// 把 `validateConnection` 结果映射为 `HTTPChunk` 的三态验收结论：
/// 上游接受 `isOk()`，或只有 `CONTENT_LENGTH` 一项失败且至少有一项通过。
pub fn chunk_validation_outcome(result: &ValidationResult) -> ChunkValidationOutcome {
    if result.is_ok() {
        ChunkValidationOutcome::Ok
    } else if result.count_ok() > 0
        && result.count_failed() == 1
        && result.has_failed(Validation::ContentLength)
    {
        ChunkValidationOutcome::OnlyContentLengthFailed
    } else {
        ChunkValidationOutcome::Failed
    }
}

/// 对应 `HTTPDownloader.validateFileBytesMapView(FileBytesMap)`。
pub fn validate_file_bytes_map_view(map: Option<&FileBytesMap>, verified_file_size: i64) -> bool {
    let Some(map) = map else {
        return false;
    };
    if map.get_marked_bytes() == 0 {
        return false;
    }
    if verified_file_size >= 0 {
        let final_file_size = map.final_size();
        if final_file_size >= 0 {
            return final_file_size == verified_file_size;
        }
        return verified_file_size >= map.get_size();
    }
    false
}

/// 对应 `HTTPDownloader.isFileComplete()`：map 最终大小/verifiedFileSize 与已标记字节相等。
pub fn is_file_complete(map: Option<&FileBytesMap>, verified_file_size: i64) -> bool {
    let Some(map) = map else {
        return false;
    };
    let marked_size = map.get_marked_bytes();
    let expected_file_size = map.final_size();
    if expected_file_size >= 0 {
        return marked_size == expected_file_size;
    }
    if verified_file_size >= 0 {
        return marked_size == verified_file_size;
    }
    false
}

/// 对应 `HTTPDownloader.isDownloadComplete()`：文件完整或未外部停止且无错误时返回 true。
pub fn is_download_complete(
    file_complete: bool,
    external_download_stop: bool,
    has_errors: bool,
) -> bool {
    if file_complete {
        true
    } else {
        !external_download_stop && !has_errors
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn head(status: u16, headers: &[(&str, &str)]) -> DownloadResponseHead {
        DownloadResponseHead {
            status: Some(status),
            final_url: "https://dl.example.com/file.bin".to_string(),
            headers: headers
                .iter()
                .map(|(key, value)| (key.to_string(), value.to_string()))
                .collect(),
        }
    }

    #[test]
    fn missing_initial_connection_reports_connection_missing() {
        let validating = head(206, &[("Content-Length", "5")]);
        let result = validate_connection(None, &validating, 5);
        assert!(result.is_failed());
        assert!(result.has_failed(Validation::ConnectionMissing));
        assert_eq!(result.count_failed(), 1);
    }

    #[test]
    fn iis_validating_server_skips_all_checks() {
        let initial = head(
            200,
            &[
                ("Content-Type", "application/pdf"),
                ("Content-Length", "10"),
            ],
        );
        let validating = head(
            206,
            &[
                ("Server", "Microsoft-IIS/8.5"),
                ("Content-Type", "text/html"),
                ("Content-Length", "5"),
                ("Content-Range", "bytes 0-4/10"),
            ],
        );
        let result = validate_connection(Some(&initial), &validating, 10);
        assert!(result.is_ok());
        assert_eq!(result.count_ok(), 0);
        assert_eq!(result.count_failed(), 0);
    }

    #[test]
    fn matching_initial_and_chunk_headers_validate_ok() {
        let initial = head(
            200,
            &[
                ("Content-Disposition", "attachment; filename=\"a.bin\""),
                ("Content-Type", "application/octet-stream"),
                ("Content-Length", "10"),
            ],
        );
        let validating = head(
            206,
            &[
                ("Content-Disposition", "attachment; filename=\"a.bin\""),
                ("Content-Type", "application/octet-stream"),
                ("Content-Length", "5"),
                ("Content-Range", "bytes 0-4/10"),
            ],
        );
        let result = validate_connection(Some(&initial), &validating, 10);
        assert!(result.is_ok());
        assert!(result.has_ok(Validation::ContentDisposition));
        assert!(result.has_ok(Validation::ContentDispositionName));
        assert!(result.has_ok(Validation::ContentType));
        assert!(result.has_ok(Validation::VerifiedSize));
        assert!(result.has_ok(Validation::ContentLength));
        assert_eq!(result.count_ok(), 5);
    }

    #[test]
    fn disposition_type_and_size_mismatches_are_reported() {
        let initial = head(
            200,
            &[
                ("Content-Disposition", "attachment; filename=\"a.bin\""),
                ("Content-Type", "application/octet-stream"),
                ("Content-Length", "10"),
            ],
        );
        let validating = head(
            206,
            &[
                ("Content-Disposition", "attachment; filename=\"b.bin\""),
                ("Content-Type", "text/html"),
                ("Content-Length", "5"),
                ("Content-Range", "bytes 0-4/11"),
            ],
        );
        let result = validate_connection(Some(&initial), &validating, 10);
        assert!(result.has_failed(Validation::ContentDispositionName));
        assert!(result.has_failed(Validation::ContentType));
        assert!(result.has_failed(Validation::VerifiedSize));
        assert!(!result.has_ok(Validation::ContentDispositionName));
    }

    #[test]
    fn missing_validating_content_length_fails_when_initial_has_length() {
        let initial = head(200, &[("Content-Length", "10")]);
        let validating = head(206, &[("Content-Type", "application/octet-stream")]);
        let result = validate_connection(Some(&initial), &validating, 10);
        assert!(result.has_failed(Validation::ContentLength));
        assert!(!result.has_ok(Validation::VerifiedSize));
    }

    #[test]
    fn file_bytes_map_view_and_completion_checks_match_upstream() {
        let mut map = FileBytesMap::new();
        assert!(!validate_file_bytes_map_view(None, 10));
        assert!(!validate_file_bytes_map_view(Some(&map), 10));
        map.set_final_size(10);
        map.mark(0, 4).unwrap();
        assert!(validate_file_bytes_map_view(Some(&map), 10));
        assert!(!is_file_complete(Some(&map), 10));
        map.mark(4, 6).unwrap();
        assert!(is_file_complete(Some(&map), 10));
        assert!(is_file_complete(Some(&map), -1));
        let mut unknown = FileBytesMap::new();
        unknown.mark(0, 3).unwrap();
        assert!(validate_file_bytes_map_view(Some(&unknown), 10));
        assert!(is_file_complete(Some(&unknown), 3));
        assert!(!validate_file_bytes_map_view(Some(&unknown), -1));
        assert!(is_download_complete(true, true, true));
        assert!(is_download_complete(false, false, false));
        assert!(!is_download_complete(false, true, false));
        assert!(!is_download_complete(false, false, true));
    }
    #[test]
    fn chunk_validation_outcome_matches_upstream_acceptance_rule() {
        let mut ok = ValidationResult::new();
        assert_eq!(chunk_validation_outcome(&ok), ChunkValidationOutcome::Ok);
        ok.set_failed(Validation::ContentLength);
        assert_eq!(
            chunk_validation_outcome(&ok),
            ChunkValidationOutcome::Failed
        );
        ok.set_ok(Validation::ContentDisposition);
        assert_eq!(
            chunk_validation_outcome(&ok),
            ChunkValidationOutcome::OnlyContentLengthFailed
        );
        ok.set_failed(Validation::ContentType);
        assert_eq!(
            chunk_validation_outcome(&ok),
            ChunkValidationOutcome::Failed
        );
    }
}
