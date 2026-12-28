//! 逐行移植自 Motrix `src/core/engine/aria2/aria2-process-output.ts` 与
//! `src/shared/lib/log-redact.ts` 的文本脱敏子集（MIT License，
//! Copyright (c) 2018-present Dr_rOot）。

use regex::Regex;
use std::sync::LazyLock;
use url::Url;

const MAX_LINE_LENGTH: usize = 32 * 1024;
const OMITTED_LINE: &str = "[aria2 output line omitted: exceeds 32768 characters]";

static LOG_HEADER: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^(?:\d{2}/\d{2} \d{2}:\d{2}:\d{2}|\d{4}-\d{2}-\d{2} \d{2}:\d{2}:\d{2}(?:\.\d+)?) \[(DEBUG|INFO|NOTICE|WARN|ERROR)\]").unwrap()
});
static EXCEPTION_LINE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^\s*(?:Exception:|->)").unwrap());
static SENSITIVE_HEADER: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)\b((?:Proxy-)?Authorization|(?:Set-)?Cookie|Referer|X-[\w-]+|[\w-]*(?:Token|Secret|Credential|Api-Key))\s*:.*").unwrap()
});
static ANSI: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"\x1b\[[0-?]*[ -/]*[@-~]|\x1b\][^\x07]*(?:\x07|\x1b\\)").unwrap());
static CUID: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\bCUID#(\d{1,20})\b").unwrap());
static ERROR_CODE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"\berrorCode=(\d{1,3})\b").unwrap());
static STATUS_CODE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"\bstatus=([1-5]\d{2})\b").unwrap());
static REQUEST_LINE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^(GET|HEAD|POST|PUT|DELETE|OPTIONS|PATCH|CONNECT) \S+ (HTTP/\d(?:\.\d)?)$")
        .unwrap()
});
static STATUS_LINE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^HTTP/\d(?:\.\d)? \d{3}\b").unwrap());
static HEADER_LINE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^\s*([!#$%&'*+.^_`|~\w-]+):").unwrap());
static URL_IN_TEXT: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r#"(?i)\b(?:https?|ftp|sftp|wss?)://[^\s<>"`]+"#).unwrap());
static BEARER: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?i)\bBearer\s+[^\s,;]+").unwrap());
static HEADER_CONTINUATION: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^\s+\S").unwrap());

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum OutputLevel {
    Debug,
    Info,
    Warn,
    Error,
}

impl OutputLevel {
    fn as_str(self) -> &'static str {
        match self {
            Self::Debug => "debug",
            Self::Info => "info",
            Self::Warn => "warn",
            Self::Error => "error",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum OutputStream {
    Stdout,
    Stderr,
}

impl OutputStream {
    fn as_str(self) -> &'static str {
        match self {
            Self::Stdout => "stdout",
            Self::Stderr => "stderr",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Aria2OutputFields {
    pub stream: OutputStream,
    pub data: String,
    pub cuid: Option<String>,
    pub aria2_error_code: Option<u32>,
    pub http_status: Option<u16>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Aria2OutputRecord {
    pub level: OutputLevel,
    pub message: String,
    pub fields: Aria2OutputFields,
}

#[derive(Clone)]
struct ExceptionContext {
    level: OutputLevel,
    cuid: Option<String>,
    aria2_error_code: Option<u32>,
}

/// 将消息内嵌的 URL 脱敏到协议+主机，Bearer 令牌替换为 `[redacted]`。
pub fn redact_log_text(value: &str, strict: bool) -> String {
    let replaced = URL_IN_TEXT.replace_all(value, |caps: &regex::Captures| {
        let raw = &caps[0];
        match Url::parse(raw) {
            Ok(url) => {
                if strict && url.scheme() == "file:" {
                    let name = url
                        .path_segments()
                        .and_then(|mut segments| segments.next_back())
                        .unwrap_or("")
                        .to_string();
                    format!("file:{name}")
                } else {
                    let host = url.host_str().unwrap_or("");
                    format!("{}://{host}/[redacted]", url.scheme())
                }
            }
            Err(_) => "[redacted-url]".into(),
        }
    });
    BEARER
        .replace_all(&replaced, "Bearer [redacted]")
        .into_owned()
}

struct Utf8Decoder {
    pending: Vec<u8>,
}

impl Utf8Decoder {
    fn new() -> Self {
        Self {
            pending: Vec::new(),
        }
    }

    fn write(&mut self, chunk: &[u8]) -> String {
        self.pending.extend_from_slice(chunk);
        self.drain(false)
    }

    fn end(&mut self) -> String {
        self.drain(true)
    }

    fn drain(&mut self, final_chunk: bool) -> String {
        let mut out = String::new();
        loop {
            match std::str::from_utf8(&self.pending) {
                Ok(text) => {
                    out.push_str(text);
                    self.pending.clear();
                    break;
                }
                Err(error) => {
                    let valid = error.valid_up_to();
                    if valid > 0 {
                        out.push_str(std::str::from_utf8(&self.pending[..valid]).unwrap());
                    }
                    if final_chunk || error.error_len().is_some() {
                        let skip = if error.error_len().is_some() {
                            valid + error.error_len().unwrap()
                        } else {
                            valid
                        };
                        if valid < self.pending.len() && error.error_len().is_some() {
                            out.push('\u{FFFD}');
                        }
                        self.pending.drain(..skip);
                        if final_chunk && self.pending.is_empty() {
                            break;
                        }
                        if !final_chunk || error.error_len().is_some() {
                            continue;
                        }
                        break;
                    }
                    self.pending.drain(..valid);
                    break;
                }
            }
        }
        out
    }
}

pub struct Aria2ProcessOutput {
    stream: OutputStream,
    emit: Box<dyn FnMut(Aria2OutputRecord) + Send>,
    redact_known_secrets: Box<dyn FnMut(&str) -> String + Send>,
    decoder: Utf8Decoder,
    pending: String,
    dropping_line: bool,
    previous_was_cr: bool,
    ended: bool,
    context: Option<ExceptionContext>,
    redacted_header: bool,
    http_headers: bool,
}

impl Aria2ProcessOutput {
    pub fn new(
        stream: OutputStream,
        emit: impl FnMut(Aria2OutputRecord) + Send + 'static,
        redact_known_secrets: impl FnMut(&str) -> String + Send + 'static,
    ) -> Self {
        Self {
            stream,
            emit: Box::new(emit),
            redact_known_secrets: Box::new(redact_known_secrets),
            decoder: Utf8Decoder::new(),
            pending: String::new(),
            dropping_line: false,
            previous_was_cr: false,
            ended: false,
            context: None,
            redacted_header: false,
            http_headers: false,
        }
    }

    pub fn write(&mut self, chunk: &[u8]) {
        if !self.ended {
            let text = self.decoder.write(chunk);
            self.consume(&text);
        }
    }

    pub fn end(&mut self) {
        if self.ended {
            return;
        }
        self.ended = true;
        let text = self.decoder.end();
        self.consume(&text);
        if self.dropping_line {
            self.emit_omitted_line();
        } else if !self.pending.is_empty() {
            let line = std::mem::take(&mut self.pending);
            self.emit_line(&line);
        }
        self.pending.clear();
        self.context = None;
    }

    fn consume(&mut self, text: &str) {
        let chars: Vec<char> = text.chars().collect();
        let mut start = 0;
        for index in 0..chars.len() {
            let ch = chars[index];
            if ch == '\n' && self.previous_was_cr {
                self.previous_was_cr = false;
                start = index + 1;
                continue;
            }
            self.previous_was_cr = ch == '\r';
            if ch != '\n' && ch != '\r' {
                continue;
            }
            let slice: String = chars[start..index].iter().collect();
            self.append(&slice);
            if self.dropping_line {
                self.emit_omitted_line();
            } else {
                let line = std::mem::take(&mut self.pending);
                self.emit_line(&line);
            }
            self.pending.clear();
            self.dropping_line = false;
            start = index + 1;
        }
        if start < chars.len() {
            let slice: String = chars[start..].iter().collect();
            self.append(&slice);
        }
    }

    fn append(&mut self, text: &str) {
        if self.dropping_line {
            return;
        }
        // 按 UTF-16 字符长度近似上限；不得输出可能截断凭据的前缀/后缀。
        if self.pending.chars().count() + text.chars().count() > MAX_LINE_LENGTH {
            self.pending.clear();
            self.dropping_line = true;
            return;
        }
        self.pending.push_str(text);
    }

    fn emit_omitted_line(&mut self) {
        let level = self
            .context
            .as_ref()
            .map(|c| c.level)
            .unwrap_or(OutputLevel::Warn);
        let record = Aria2OutputRecord {
            level,
            message: "aria2 output truncated".into(),
            fields: Aria2OutputFields {
                stream: self.stream,
                data: OMITTED_LINE.into(),
                cuid: None,
                aria2_error_code: None,
                http_status: None,
            },
        };
        (self.emit)(record);
        self.context = None;
        self.redacted_header = false;
        self.http_headers = false;
    }

    fn emit_line(&mut self, raw: &str) {
        let line = ANSI.replace_all(raw, "").into_owned();
        if line.trim().is_empty() {
            self.context = None;
            self.redacted_header = false;
            self.http_headers = false;
            return;
        }
        let data = self.sanitize(&line);
        let header_level = LOG_HEADER
            .captures(&data)
            .and_then(|c| c.get(1).map(|m| m.as_str().to_string()));
        let continuation = EXCEPTION_LINE.is_match(&data);
        if !continuation {
            self.context = None;
        }
        let mut level = if self.stream == OutputStream::Stderr {
            OutputLevel::Warn
        } else {
            OutputLevel::Debug
        };
        match header_level.as_deref() {
            Some("ERROR") => level = OutputLevel::Error,
            Some("WARN") => level = OutputLevel::Warn,
            _ if continuation => {
                level = self
                    .context
                    .as_ref()
                    .map(|c| c.level)
                    .unwrap_or(OutputLevel::Error);
            }
            _ => {}
        }
        let cuid = CUID
            .captures(&data)
            .and_then(|c| c.get(1).map(|m| m.as_str().to_string()))
            .or_else(|| self.context.as_ref().and_then(|c| c.cuid.clone()));
        let code = if continuation {
            ERROR_CODE
                .captures(&data)
                .and_then(|c| c.get(1))
                .and_then(|m| m.as_str().parse::<u32>().ok())
        } else {
            None
        };
        let aria2_error_code =
            code.or_else(|| self.context.as_ref().and_then(|c| c.aria2_error_code));
        let http_status = if continuation {
            STATUS_CODE
                .captures(&data)
                .and_then(|c| c.get(1))
                .and_then(|m| m.as_str().parse::<u16>().ok())
        } else {
            None
        };
        if header_level.is_some() || continuation {
            self.context = Some(ExceptionContext {
                level,
                cuid: cuid.clone(),
                aria2_error_code,
            });
        }
        let rpc_diagnostic = data.contains("RPC-DIAG");
        let emitted_level = if rpc_diagnostic && level == OutputLevel::Debug {
            OutputLevel::Info
        } else {
            level
        };
        let message = if rpc_diagnostic {
            "aria2 RPC diagnostic".to_string()
        } else if emitted_level == OutputLevel::Error || emitted_level == OutputLevel::Warn {
            "aria2 engine diagnostic".to_string()
        } else {
            format!("aria2 {}", self.stream.as_str())
        };
        let record = Aria2OutputRecord {
            level: emitted_level,
            message,
            fields: Aria2OutputFields {
                stream: self.stream,
                data,
                cuid,
                aria2_error_code,
                http_status,
            },
        };
        (self.emit)(record);
    }

    fn sanitize(&mut self, line: &str) -> String {
        if self.redacted_header
            && HEADER_CONTINUATION.is_match(line)
            && !EXCEPTION_LINE.is_match(line)
        {
            return "[redacted header continuation]".into();
        }
        if let Some(caps) = REQUEST_LINE.captures(line) {
            self.http_headers = true;
            self.redacted_header = false;
            return format!("{} [redacted] {}", &caps[1], &caps[2]);
        }
        if STATUS_LINE.is_match(line) {
            self.http_headers = true;
            self.redacted_header = false;
            return line.to_string();
        }
        if self.http_headers {
            if let Some(caps) = HEADER_LINE.captures(line) {
                self.redacted_header = true;
                return format!("{}: [redacted]", &caps[1]);
            }
        }
        self.http_headers = false;
        self.redacted_header = SENSITIVE_HEADER.is_match(line);
        let known = (self.redact_known_secrets)(line);
        let text = SENSITIVE_HEADER
            .replace_all(&known, "$1: [redacted]")
            .into_owned();
        let replaced = URL_IN_TEXT.replace_all(&text, |caps: &regex::Captures| {
            let raw = &caps[0];
            match Url::parse(raw) {
                Ok(url) => {
                    let host = url.host_str().unwrap_or("");
                    format!("{}://{host}/[redacted]", url.scheme())
                }
                Err(_) => "[redacted-url]".into(),
            }
        });
        redact_log_text(&replaced, true)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{Arc, Mutex};

    fn make(stream: OutputStream) -> (Arc<Mutex<Vec<Aria2OutputRecord>>>, Aria2ProcessOutput) {
        let records = Arc::new(Mutex::new(Vec::new()));
        let sink = Arc::clone(&records);
        let output = Aria2ProcessOutput::new(
            stream,
            move |record| sink.lock().unwrap().push(record),
            |text| text.replace("s3cret", "[redacted]"),
        );
        (records, output)
    }

    #[test]
    fn classifies_header_exception_and_http_redaction() {
        let (records, mut output) = make(OutputStream::Stdout);
        output.write(b"12/28 10:00:00 [ERROR] CUID#7 - exception\n");
        output.write(b"Exception: errorCode=3 status=404\n");
        output.write(b"GET /private?sig=abc HTTP/1.1\n");
        output.write(b"Authorization: Bearer abc\n");
        output.write(b" continuation\n");
        output.write(b"Download https://user:pw@example.com/file?token=1 s3cret\n");
        output.end();
        let records = records.lock().unwrap();
        assert_eq!(records.len(), 6);
        assert_eq!(records[0].level, OutputLevel::Error);
        assert_eq!(records[0].fields.cuid.as_deref(), Some("7"));
        assert_eq!(records[1].level, OutputLevel::Error);
        assert_eq!(records[1].fields.aria2_error_code, Some(3));
        assert_eq!(records[1].fields.http_status, Some(404));
        assert_eq!(records[2].fields.data, "GET [redacted] HTTP/1.1");
        assert_eq!(records[3].fields.data, "Authorization: [redacted]");
        assert_eq!(records[4].fields.data, "[redacted header continuation]");
        assert_eq!(
            records[5].fields.data,
            "Download https://example.com/[redacted] [redacted]"
        );
    }

    #[test]
    fn truncates_overlong_lines_and_handles_split_utf8_and_crlf() {
        let (records, mut output) = make(OutputStream::Stderr);
        let long = vec![b'a'; MAX_LINE_LENGTH + 1];
        output.write(&long);
        output.write(b"\nnext\r\nline\rprogress\n");
        let bytes = "中文".as_bytes();
        output.write(&bytes[..2]);
        output.write(&bytes[2..]);
        output.end();
        let records = records.lock().unwrap();
        assert_eq!(records[0].message, "aria2 output truncated");
        assert_eq!(records[0].fields.data, OMITTED_LINE);
        assert_eq!(records[1].fields.data, "next");
        assert_eq!(records[2].fields.data, "line");
        assert_eq!(records[3].fields.data, "progress");
        assert_eq!(records[4].fields.data, "中文");
    }

    #[test]
    fn redacts_urls_and_bearer_tokens() {
        assert_eq!(
            redact_log_text("open https://example.com/a?token=1 failed Bearer abc", true),
            "open https://example.com/[redacted] failed Bearer [redacted]"
        );
    }
}
