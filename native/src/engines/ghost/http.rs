//! 逐行移植自 Ghost Downloader 3 `features/http_pack/task.py` 的核心部分。
//!
//! 本批保留：Range 校验、subworker 初始拆分、慢分片再拆分、右侧空分片并入、
//! 24 字节 `.ghd` 断点记录、Range/单流两种模式的文件布局。
//! 网络读循环随后接入统一调度器，避免把 Python 的 asyncio TaskGroup 原样硬搬。

use std::collections::HashMap;
use std::fmt;
use std::fs::{self, File, OpenOptions};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicBool;
use std::sync::Arc;

use super::task::{Task, TaskError, TaskStatus, TaskStep};

/// Ghost 的 `SpecialFileSize`：-1 表示服务器不支持 Range，0 表示长度未知。
pub const NOT_SUPPORTED: i64 = -1;
pub const UNKNOWN: i64 = 0;

/// 默认的慢分片再拆分阈值，对应 Ghost 的 `maxReassignSize` 默认 512KB。
pub const MAX_REASSIGN_SIZE_KB: i64 = 512;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PermanentDownloadError {
    pub status: u16,
}

impl fmt::Display for PermanentDownloadError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "HTTP {}", self.status)
    }
}

impl std::error::Error for PermanentDownloadError {}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RangeNotSupportedError;

impl fmt::Display for RangeNotSupportedError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "RangeNotSupported")
    }
}

impl std::error::Error for RangeNotSupportedError {}

/// RFC 9110 §14.4：Content-Range 必须精确对上请求的区间和总长度。
pub fn match_range(content_range: &str, start: i64, end: i64, total: Option<i64>) -> bool {
    let trimmed = content_range.trim();
    let (unit, spec) = match trimmed.split_once(' ') {
        Some(value) => value,
        None => return false,
    };
    if !unit.eq_ignore_ascii_case("bytes") {
        return false;
    }
    let (span, size) = match spec.split_once('/') {
        Some(value) => value,
        None => return false,
    };
    let (first, last) = match span.split_once('-') {
        Some(value) => value,
        None => return false,
    };
    if !first.chars().all(|c| c.is_ascii_digit())
        || !last.chars().all(|c| c.is_ascii_digit())
        || !size.chars().all(|c| c.is_ascii_digit())
    {
        return false;
    }
    let Ok(first) = first.parse::<i64>() else {
        return false;
    };
    let Ok(last) = last.parse::<i64>() else {
        return false;
    };
    let Ok(size) = size.parse::<i64>() else {
        return false;
    };
    first == start && start <= last && last <= end && total.map_or(true, |value| value == size)
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HttpSubworker {
    pub index: usize,
    pub start: i64,
    pub end: i64,
    pub received_bytes: i64,
}

impl HttpSubworker {
    pub fn new(index: usize, start: i64, end: i64) -> Self {
        Self {
            index,
            start,
            end,
            received_bytes: 0,
        }
    }

    pub fn position(&self) -> i64 {
        self.start + self.received_bytes
    }

    pub fn remaining(&self) -> i64 {
        // 未知长度流在运行期用 `i64::MAX` 作哨兵（上游 Python 为任意精度整数），
        // 这里饱和运算避免 `end - position + 1` 溢出。
        self.end
            .saturating_sub(self.position())
            .saturating_add(1)
            .max(0)
    }
}

#[derive(Clone, Debug)]
pub struct HttpTaskStep {
    pub base: TaskStep,
    pub url: String,
    pub file_size: i64,
    pub headers: HashMap<String, String>,
    pub client_profile: String,
    pub user_agent: String,
    pub subworker_count: u16,
    pub can_use_range_requests: bool,
    pub http_byte_offset: i64,
    /// 对应上游 `rangeStep` 生成的子区间步骤（所属任务不是 `HttpTask`）。
    pub is_range_step: bool,
    pub last_modified: String,
    pub file_path: String,
    pub is_accelerated: bool,
    pub is_finishing: bool,
    /// 与执行层共享的“收尾”标志；任意线程调用 `finish()` 都会让读循环退出。
    pub finish_flag: Arc<AtomicBool>,
    pub subworkers: Vec<HttpSubworker>,
    /// 所属 Task 的输出路径；Python 里是 `self.task.outputPath`。
    pub task_output_path: PathBuf,
}

impl HttpTaskStep {
    pub fn new(step_index: i32) -> Self {
        Self {
            base: TaskStep::new(step_index),
            url: String::new(),
            file_size: 0,
            headers: HashMap::new(),
            client_profile: String::new(),
            user_agent: String::new(),
            subworker_count: 8,
            can_use_range_requests: false,
            http_byte_offset: 0,
            is_range_step: false,
            last_modified: String::new(),
            file_path: String::new(),
            is_accelerated: false,
            is_finishing: false,
            finish_flag: Arc::new(AtomicBool::new(false)),
            subworkers: Vec::new(),
            task_output_path: PathBuf::new(),
        }
    }

    pub fn with_url(mut self, url: impl Into<String>) -> Self {
        self.url = url.into();
        self
    }

    pub fn output_path(&self) -> PathBuf {
        if self.file_path.is_empty() {
            self.task_output_path.clone()
        } else {
            PathBuf::from(&self.file_path)
        }
    }

    pub fn record_path(&self) -> PathBuf {
        PathBuf::from(format!("{}.ghd", self.output_path().display()))
    }

    pub fn can_pause(&self) -> bool {
        self.can_use_range_requests
    }

    pub fn finish(&mut self) {
        self.is_finishing = true;
        self.finish_flag
            .store(true, std::sync::atomic::Ordering::SeqCst);
    }

    pub fn set_options(
        &mut self,
        headers: Option<HashMap<String, String>>,
        client_profile: Option<String>,
        user_agent: Option<String>,
        subworker_count: Option<u16>,
    ) {
        if let Some(value) = headers {
            self.headers = value;
        }
        if let Some(value) = client_profile {
            self.client_profile = value;
        }
        if let Some(value) = user_agent {
            self.user_agent = value;
        }
        if let Some(value) = subworker_count {
            self.subworker_count = value;
        }
    }

    /// 生成一个只覆盖 start..=end 的子步骤，用于慢分片再拆分。
    pub fn range_step(&self, start: i64, end: i64, path: &Path) -> Self {
        let is_small =
            end - start < crate::engines::ghost::current_general_config().max_reassign_size * 1024;
        let mut step = Self::new(self.base.step_index);
        step.url = self.url.clone();
        step.headers = self.headers.clone();
        step.client_profile = self.client_profile.clone();
        step.user_agent = self.user_agent.clone();
        step.subworker_count = if is_small { 1 } else { self.subworker_count };
        step.can_use_range_requests = true;
        step.http_byte_offset = start;
        step.is_range_step = true;
        step.file_size = end - start;
        step.file_path = path.to_string_lossy().to_string();
        step.task_output_path = self.task_output_path.clone();
        step
    }

    /// 从 `.ghd` 读取 24 字节一条的 start/position/end 记录。
    pub fn load_record(&self) -> Vec<HttpSubworker> {
        let path = self.record_path();
        let mut file = match File::open(&path) {
            Ok(file) => file,
            Err(_) => return Vec::new(),
        };
        let mut result = Vec::new();
        loop {
            let mut buffer = [0u8; 24];
            match file.read_exact(&mut buffer) {
                Ok(()) => {
                    let start = u64::from_le_bytes(buffer[0..8].try_into().unwrap()) as i64;
                    let position = u64::from_le_bytes(buffer[8..16].try_into().unwrap()) as i64;
                    let end = u64::from_le_bytes(buffer[16..24].try_into().unwrap()) as i64;
                    result.push(HttpSubworker {
                        index: result.len(),
                        start,
                        end,
                        received_bytes: position - start,
                    });
                }
                Err(_) => break,
            }
        }
        result
    }

    /// 按 Ghost 的 24 字节格式写回进度。
    pub fn save_record(&self) -> std::io::Result<()> {
        let path = self.record_path();
        if let Some(parent) = path.parent() {
            if !parent.as_os_str().is_empty() {
                fs::create_dir_all(parent)?;
            }
        }
        let mut file = OpenOptions::new()
            .create(true)
            .write(true)
            .truncate(true)
            .open(&path)?;
        for subworker in &self.subworkers {
            file.write_all(&(subworker.start as u64).to_le_bytes())?;
            file.write_all(&(subworker.position() as u64).to_le_bytes())?;
            file.write_all(&(subworker.end as u64).to_le_bytes())?;
        }
        file.flush()
    }

    pub fn delete_record(&self) {
        let path = self.record_path();
        if path.is_file() || path.is_symlink() {
            let _ = fs::remove_file(path);
        }
    }

    /// 与 Ghost 一致：不支持 Range 时单流；长度未知时先单流探测；否则先一个全量分片。
    pub fn build_subworkers(&self) -> Vec<HttpSubworker> {
        if !self.can_use_range_requests {
            return vec![HttpSubworker::new(0, 0, NOT_SUPPORTED)];
        }
        if self.file_size == UNKNOWN {
            return vec![HttpSubworker::new(0, 0, UNKNOWN)];
        }
        if self.file_size <= 0 {
            return vec![HttpSubworker::new(0, 0, UNKNOWN)];
        }
        vec![HttpSubworker::new(0, 0, self.file_size - 1)]
    }

    /// 找出剩余字节最多的分片，把它拆成 count 份；返回新增分片。
    pub fn split_slowest(&mut self, count: usize) -> Vec<HttpSubworker> {
        if self.subworkers.is_empty() {
            return Vec::new();
        }
        let slowest_index = self
            .subworkers
            .iter()
            .enumerate()
            .max_by_key(|(_, subworker)| subworker.remaining())
            .map(|(index, _)| index)
            .unwrap_or(0);
        let slowest = &self.subworkers[slowest_index];
        let remaining = slowest.remaining();
        let count = (count as i64).min(remaining).max(0) as usize;
        if count < 2 {
            return Vec::new();
        }

        let base = remaining / count as i64;
        let remainder = remaining % count as i64;
        let old_end = slowest.end;
        let position = slowest.position();
        let first_end = position + base + remainder - 1;

        {
            let slowest = &mut self.subworkers[slowest_index];
            slowest.end = first_end;
        }

        let mut new_subworkers = Vec::with_capacity(count - 1);
        let mut start = first_end + 1;
        for index in 0..count - 1 {
            let end = if index == count - 2 {
                old_end
            } else {
                start + base - 1
            };
            new_subworkers.push(HttpSubworker::new(
                self.subworkers.len() + index,
                start,
                end,
            ));
            start += base;
        }
        let insert_at = slowest_index + 1;
        self.subworkers
            .splice(insert_at..insert_at, new_subworkers.clone());
        new_subworkers
    }

    /// 右侧分片还没收到任何数据时返回它，供左侧分片直接并入。
    pub fn empty_right_of(&self, subworker: &HttpSubworker) -> Option<HttpSubworker> {
        let index = self.subworkers.iter().position(|item| item == subworker)?;
        let next = self.subworkers.get(index + 1)?;
        if next.received_bytes == 0 {
            Some(next.clone())
        } else {
            None
        }
    }

    /// 可以用在 TaskStep 状态机上的桥接；真正的网络读循环在下一批接。
    pub fn mark_status(&mut self, status: TaskStatus) {
        self.base.set_status(status);
    }

    pub fn to_task_error(&self, error: &TaskError) -> TaskError {
        error.clone()
    }

    pub fn bind_task(&mut self, task: &Task) {
        self.task_output_path = task.output_path();
    }
}

/// `prepare` 的结果：文件是否已建好、是否续传、初始分片是什么。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PreparedHttpStep {
    pub output_path: PathBuf,
    pub is_resuming: bool,
    pub subworkers: Vec<HttpSubworker>,
    pub file_size: i64,
    pub can_use_range_requests: bool,
}

impl HttpTaskStep {
    /// 对应 Ghost `run()` 的前半段：读 `.ghd`、决定续传/重新分片、打开并预分配文件。
    pub fn prepare(&mut self) -> std::io::Result<PreparedHttpStep> {
        let mut subworkers = if self.can_use_range_requests {
            self.load_record()
        } else {
            Vec::new()
        };
        let is_resuming = !subworkers.is_empty();
        if !is_resuming {
            self.delete_record();
            subworkers = self.build_subworkers();
        }
        self.subworkers = subworkers;

        let output_path = self.output_path();
        if let Some(parent) = output_path.parent() {
            if !parent.as_os_str().is_empty() {
                fs::create_dir_all(parent)?;
            }
        }
        let mut options = OpenOptions::new();
        options.create(true).read(true).write(true);
        if !self.can_use_range_requests {
            options.truncate(true);
        }
        let file = options.open(&output_path)?;
        if !is_resuming && self.file_size > 0 {
            // Ghost 预分配失败只记日志、不中断；Rust 这里同样吞掉错误。
            let _ = file.set_len(self.file_size as u64);
        }
        drop(file);

        Ok(PreparedHttpStep {
            output_path,
            is_resuming,
            subworkers: self.subworkers.clone(),
            file_size: self.file_size,
            can_use_range_requests: self.can_use_range_requests,
        })
    }

    /// 对应上游 1.2.6 `buildClient` 的身份与请求头过滤：
    /// 显式 userAgent 优先并移除浏览器 UA/`sec-ch-ua`；`auto`/`raw` 且未指定
    /// userAgent 时保留来源请求头里的浏览器 UA；指定了具体指纹时不透传浏览器 UA。
    pub fn client_identity(&self) -> (HashMap<String, String>, String) {
        let profile = if self.client_profile.is_empty() {
            "auto".to_string()
        } else {
            self.client_profile.to_ascii_lowercase()
        };
        let explicit = self.user_agent.trim().to_string();
        let browser_ua = self
            .headers
            .iter()
            .find(|(key, _)| key.eq_ignore_ascii_case("user-agent"))
            .map(|(_, value)| value.clone())
            .unwrap_or_default();

        if explicit.is_empty() && (profile == "auto" || profile == "raw") {
            return (self.headers.clone(), browser_ua);
        }

        let mut headers = self.headers.clone();
        headers.retain(|key, _| {
            !key.eq_ignore_ascii_case("user-agent")
                && !key.to_ascii_lowercase().starts_with("sec-ch-ua")
        });
        let user_agent = if explicit.is_empty() {
            String::new()
        } else {
            explicit
        };
        (headers, user_agent)
    }

    /// 生成每次请求附加的头：identity 与 Range；单流模式不带 Range。
    /// 对应上游 1.2.6 起 `probe`/`HttpTaskStep` 只额外传这两类头，身份头交给客户端。
    pub fn request_headers(&self, subworker: &HttpSubworker) -> HashMap<String, String> {
        let mut headers = HashMap::new();
        headers.insert("accept-encoding".to_string(), "identity".to_string());
        if self.can_use_range_requests && subworker.end != NOT_SUPPORTED {
            let position = self.http_byte_offset + subworker.position();
            if subworker.end == UNKNOWN {
                headers.insert("range".to_string(), format!("bytes={position}-"));
            } else {
                let end = self.http_byte_offset + self.file_size - 1;
                headers.insert("range".to_string(), format!("bytes={position}-{end}"));
            }
        }
        headers
    }
}

/// Ghost 的永久错误状态码；遇到这些不再重试。
pub fn is_permanent_status(status: u16) -> bool {
    matches!(status, 400 | 401 | 403 | 404 | 405 | 410 | 451)
}

/// Cloudflare 的 `cf-mitigated` 头同样按永久错误处理。
pub fn is_cloudflare_mitigated(headers: &HashMap<String, String>) -> bool {
    headers
        .keys()
        .any(|key| key.eq_ignore_ascii_case("cf-mitigated"))
}

/// 单流模式 200 正常；Range 模式必须是 206。
pub fn status_error(status: u16, range_mode: bool, cloudflare: bool) -> Option<&'static str> {
    if is_permanent_status(status) || cloudflare {
        return Some("permanent");
    }
    if range_mode {
        match status {
            206 => None,
            200 => Some("range-not-supported"),
            _ => Some("unexpected"),
        }
    } else if status == 200 {
        None
    } else {
        Some("unexpected")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn content_range_matches_rfc_examples() {
        assert!(match_range("bytes 0-99/100", 0, 99, Some(100)));
        assert!(match_range("BYTES 10-19/100", 10, 19, None));
        assert!(!match_range("bytes 0-99/101", 0, 99, Some(100)));
        assert!(!match_range("bytes 10-19/100", 0, 99, Some(100)));
        assert!(!match_range("items 0-99/100", 0, 99, Some(100)));
        assert!(!match_range("bytes */100", 0, 99, Some(100)));
    }

    #[test]
    fn initial_subworkers_match_ghost_modes() {
        let mut step = HttpTaskStep::new(0);
        step.can_use_range_requests = false;
        assert_eq!(
            step.build_subworkers(),
            vec![HttpSubworker::new(0, 0, NOT_SUPPORTED)]
        );

        step.can_use_range_requests = true;
        step.file_size = UNKNOWN;
        assert_eq!(
            step.build_subworkers(),
            vec![HttpSubworker::new(0, 0, UNKNOWN)]
        );

        step.file_size = 100;
        assert_eq!(step.build_subworkers(), vec![HttpSubworker::new(0, 0, 99)]);
    }

    #[test]
    fn split_slowest_covers_original_range_without_gaps() {
        let mut step = HttpTaskStep::new(0);
        step.file_size = 1000;
        step.subworkers = vec![HttpSubworker::new(0, 0, 999)];
        let added = step.split_slowest(3);
        assert_eq!(added.len(), 2);
        assert_eq!(step.subworkers[0].start, 0);
        assert_eq!(step.subworkers.last().unwrap().end, 999);
        for pair in step.subworkers.windows(2) {
            assert_eq!(pair[0].end + 1, pair[1].start, "分片不能有空洞");
        }
    }

    #[test]
    fn record_roundtrip_is_24_bytes_per_subworker() {
        let dir = std::env::temp_dir().join(format!("qwget-ghost-record-{}", std::process::id()));
        let _ = fs::create_dir_all(&dir);
        let mut step = HttpTaskStep::new(0);
        step.file_path = dir.join("demo.bin").to_string_lossy().to_string();
        step.subworkers = vec![
            HttpSubworker {
                index: 0,
                start: 0,
                end: 99,
                received_bytes: 40,
            },
            HttpSubworker {
                index: 1,
                start: 100,
                end: 199,
                received_bytes: 0,
            },
        ];
        step.save_record().unwrap();
        let loaded = step.load_record();
        assert_eq!(loaded.len(), 2);
        assert_eq!(loaded[0].start, 0);
        assert_eq!(loaded[0].position(), 40);
        assert_eq!(loaded[1].end, 199);
        let _ = fs::remove_dir_all(&dir);
        assert_eq!(
            fs::metadata(step.record_path())
                .map(|m| m.len())
                .unwrap_or(0),
            0
        );
    }

    #[test]
    fn prepare_preallocates_and_builds_initial_subworkers() {
        let dir = std::env::temp_dir().join(format!("qwget-ghost-prepare-{}", std::process::id()));
        let _ = fs::create_dir_all(&dir);
        let mut step = HttpTaskStep::new(0);
        step.file_path = dir.join("prepare.bin").to_string_lossy().to_string();
        step.can_use_range_requests = true;
        step.file_size = 100;
        let prepared = step.prepare().unwrap();
        assert!(!prepared.is_resuming);
        assert_eq!(prepared.subworkers.len(), 1);
        assert_eq!(prepared.subworkers[0].end, 99);
        assert_eq!(fs::metadata(&prepared.output_path).unwrap().len(), 100);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn prepare_resumes_from_record_without_truncating() {
        let dir = std::env::temp_dir().join(format!("qwget-ghost-resume-{}", std::process::id()));
        let _ = fs::create_dir_all(&dir);
        let mut step = HttpTaskStep::new(0);
        step.file_path = dir.join("resume.bin").to_string_lossy().to_string();
        step.can_use_range_requests = true;
        step.file_size = 200;
        let _ = step.prepare().unwrap();
        step.subworkers = vec![
            HttpSubworker {
                index: 0,
                start: 0,
                end: 99,
                received_bytes: 40,
            },
            HttpSubworker {
                index: 1,
                start: 100,
                end: 199,
                received_bytes: 0,
            },
        ];
        step.save_record().unwrap();
        let prepared = step.prepare().unwrap();
        assert!(prepared.is_resuming);
        assert_eq!(prepared.subworkers.len(), 2);
        assert_eq!(fs::metadata(&prepared.output_path).unwrap().len(), 200);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn request_headers_use_range_and_identity() {
        let mut step = HttpTaskStep::new(0);
        step.can_use_range_requests = true;
        step.file_size = 100;
        step.user_agent = "QW/1.0".into();
        let headers = step.request_headers(&HttpSubworker::new(0, 0, 99));
        assert_eq!(headers.get("range").map(String::as_str), Some("bytes=0-99"));
        assert_eq!(
            headers.get("accept-encoding").map(String::as_str),
            Some("identity")
        );
        assert!(headers.get("user-agent").is_none());
    }

    #[test]
    fn status_classification_matches_ghost() {
        assert!(is_permanent_status(403));
        assert!(!is_permanent_status(206));
        assert_eq!(status_error(200, true, false), Some("range-not-supported"));
        assert_eq!(status_error(206, true, false), None);
        assert_eq!(status_error(200, false, false), None);
        assert_eq!(status_error(500, false, false), Some("unexpected"));
    }

    #[test]
    fn client_identity_prefers_explicit_user_agent() {
        let mut step = HttpTaskStep::new(0);
        step.client_profile = "auto".into();
        step.user_agent = "QW/1.0".into();
        step.headers
            .insert("User-Agent".into(), "Firefox/128".into());
        step.headers.insert("sec-ch-ua".into(), "chromium".into());
        let (headers, user_agent) = step.client_identity();
        assert_eq!(user_agent, "QW/1.0");
        assert!(headers.get("User-Agent").is_none());
        assert!(headers.get("sec-ch-ua").is_none());
    }

    #[test]
    fn client_identity_keeps_source_ua_only_for_auto_or_raw() {
        let mut step = HttpTaskStep::new(0);
        step.headers
            .insert("User-Agent".into(), "Firefox/128".into());
        let (_, user_agent) = step.client_identity();
        assert_eq!(user_agent, "Firefox/128");

        step.client_profile = "chrome".into();
        let (headers, user_agent) = step.client_identity();
        assert!(user_agent.is_empty());
        assert!(headers.get("User-Agent").is_none());

        step.client_profile = "raw".into();
        let (_, user_agent) = step.client_identity();
        assert_eq!(user_agent, "Firefox/128");
    }
}
