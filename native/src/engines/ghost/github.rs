//! 逐行移植自 Ghost Downloader 3 `features/github_pack/{pack.py,probe.py,config.py}`。
//!
//! 保留：GitHub 文件链接判定（github.com 的 archive/raw/releases 路径与
//! GITHUB_HOSTS 列表）、代理站列表与自定义站点归一化/校验、`toProxyHeaders`
//! 去除 Authorization/Cookie、`matchFile`（codeload / archive 路径要求非文本，
//! 其余要求 Range 且大小已知）、`probeUrls` 并发探测首个成功并保留未试候选、
//! `probeProxyLatencies`（5 秒超时/不可用/毫秒延迟）、`GitHubParser` 的已选站点
//! 优先与自动回退、`GitHubHttpTaskStep` 失败后按候选顺序切换 URL（非致命 IO、
//! 非流式已有字节时）并重试。
//!
//! 差异：Python 用 asyncio 并发，这里用阻塞线程 + 5 秒通道超时；`probe`
//! 本身 30 秒总超时，但 `probeUrls` 会先按 5 秒截止返回，等价上游 `wait_for`
//! 取消未完成探测（遗留线程自行结束）；`build_task` 已探测直构，无 Qt 卡片。

use std::collections::{HashMap, HashSet};
use std::sync::mpsc::{self, RecvTimeoutError};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use url::Url;

use super::http::HttpTaskStep;
use super::pack::{build_task, probe};
use super::runner::{RunHooks, RunOutcome};
use super::task::{RemoteFile, Task, TaskError, TaskOptions};

pub const PROBE_TARGET: &str =
    "https://github.com/cli/cli/releases/download/v2.62.0/gh_2.62.0_linux_amd64.tar.gz";
pub const PROBE_UNAVAILABLE: i32 = -1;
pub const PROBE_TIMEOUT: i32 = -2;

pub const AUTO_SITE_KEY: &str = "__auto__";
pub const CUSTOM_SITE_KEY: &str = "__custom__";

/// 上游 `GITHUB_PROXY_SITES`。
pub const GITHUB_PROXY_SITES: &[&str] = &[
    "https://gh-proxy.com",
    "https://gh-proxy.org",
    "https://cdn.gh-proxy.org",
    "https://edgeone.gh-proxy.org",
    "https://hk.gh-proxy.org",
    "https://ghfast.top",
    "https://ghfile.geekertao.top",
    "https://gh.chjina.com",
    "https://gh.monlor.com",
    "https://gh.jasonzeng.dev",
    "https://ghproxy.monkeyray.net",
    "https://github.ednovas.xyz",
    "https://gh.nxnow.top",
    "https://ghproxy.cxkpro.top",
    "https://fastgit.cc",
    "https://gh.zwy.one",
    "https://gitproxy.mrhjx.cn",
    "https://github.boki.moe",
    "https://gh.xxooo.cf",
    "https://gh.llkk.cc",
    "https://wget.la",
];

const GITHUB_HOSTS: &[&str] = &[
    "api.github.com",
    "codeload.github.com",
    "gist.github.com",
    "gist.githubusercontent.com",
    "github-releases.githubusercontent.com",
    "media.githubusercontent.com",
    "objects.githubusercontent.com",
    "raw.githubusercontent.com",
    "raw.github.com",
    "release-assets.githubusercontent.com",
];

/// 上游 `toProxySite`：去空白、补 `https://`、去末尾斜杠。
pub fn to_proxy_site(site: &str) -> String {
    let value = site.trim();
    if value.is_empty() {
        return String::new();
    }
    let value = if value.contains("://") {
        value.to_string()
    } else {
        format!("https://{value}")
    };
    value.trim_end_matches('/').to_string()
}

/// 上游 `GitHubProxySiteValidator`：http/https、有主机、无 query/fragment。
pub fn validate_proxy_site(site: &str) -> bool {
    let site = to_proxy_site(site);
    if site.is_empty() {
        return false;
    }
    let Ok(parsed) = Url::parse(&site) else {
        return false;
    };
    matches!(parsed.scheme(), "http" | "https")
        && parsed.host_str().is_some()
        && parsed.query().is_none()
        && parsed.fragment().is_none()
}

/// 上游 `selectedProxySite`。
pub fn selected_proxy_site(selected_site: &str, custom_site: &str) -> String {
    if selected_site == AUTO_SITE_KEY {
        String::new()
    } else if selected_site == CUSTOM_SITE_KEY {
        to_proxy_site(custom_site)
    } else {
        selected_site.to_string()
    }
}

/// 上游 `toProxyHeaders`：去掉 Authorization/Cookie（不区分大小写）。
pub fn to_proxy_headers(headers: &HashMap<String, String>) -> HashMap<String, String> {
    headers
        .iter()
        .filter(|(key, _)| {
            let lower = key.to_ascii_lowercase();
            lower != "authorization" && lower != "cookie"
        })
        .map(|(key, value)| (key.clone(), value.clone()))
        .collect()
}

/// 上游 `matchFile`：codeload 或 archive 路径拒绝 text/*，其余要求 Range+已知大小。
pub fn match_file(original_url: &str, file: &RemoteFile) -> bool {
    let parsed = Url::parse(original_url).ok();
    let host = parsed
        .as_ref()
        .and_then(|url| url.host_str())
        .unwrap_or("")
        .to_ascii_lowercase();
    let path = parsed.as_ref().map(|url| url.path()).unwrap_or("");
    if host == "codeload.github.com" || path.contains("/archive/") {
        return !file.content_type.starts_with("text/");
    }
    file.can_use_range_requests && file.file_size > 0
}

/// 上游 `isGitHubFileUrl`。
pub fn is_github_file_url(url: &str) -> bool {
    let Ok(parsed) = Url::parse(url) else {
        return false;
    };
    let scheme = parsed.scheme().to_ascii_lowercase();
    let mut host = parsed.host_str().unwrap_or("").to_ascii_lowercase();
    if let Some(stripped) = host.strip_prefix("www.") {
        host = stripped.to_string();
    }
    let path = parsed.path().to_ascii_lowercase();
    if (scheme != "http" && scheme != "https") || host.is_empty() {
        return false;
    }
    if GITHUB_HOSTS.contains(&host.as_str()) {
        return true;
    }
    if host != "github.com" {
        return false;
    }
    path.contains("/archive/")
        || path.contains("/raw/")
        || path.contains("/releases/download/")
        || path.contains("/releases/latest/download/")
}

/// 上游 `probeUrls`：并发探测候选 URL，首个成功且 `matchFile` 的胜出，
/// 返回 `(winner, file, remaining_fallback_urls)`。
pub fn probe_urls(
    options: &TaskOptions,
    urls: &[String],
) -> Result<(String, RemoteFile, Vec<String>), TaskError> {
    let original_url = options.url.clone();
    let (tx, rx) = mpsc::channel::<(String, Result<RemoteFile, TaskError>)>();
    for url in urls {
        let mut candidate = options.clone();
        candidate.url = url.clone();
        candidate.file = None;
        if url != &original_url {
            candidate.headers = to_proxy_headers(&options.headers);
        }
        let url_owned = url.clone();
        let original_owned = original_url.clone();
        let tx = tx.clone();
        std::thread::spawn(move || {
            let result = probe(&candidate).and_then(|file| {
                if match_file(&original_owned, &file) {
                    Ok(file)
                } else {
                    Err(TaskError::new("代理站响应不合格"))
                }
            });
            let _ = tx.send((url_owned, result));
        });
    }
    drop(tx);

    let deadline = Instant::now() + Duration::from_secs(5);
    let mut unmatched: HashSet<String> = HashSet::new();
    let mut last_error: Option<TaskError> = None;
    loop {
        let now = Instant::now();
        if now >= deadline {
            break;
        }
        match rx.recv_timeout(deadline - now) {
            Ok((url, Ok(file))) => {
                let remaining = urls
                    .iter()
                    .filter(|candidate| **candidate != url && !unmatched.contains(*candidate))
                    .cloned()
                    .collect();
                return Ok((url, file, remaining));
            }
            Ok((url, Err(error))) => {
                unmatched.insert(url);
                last_error = Some(error);
            }
            Err(RecvTimeoutError::Timeout) | Err(RecvTimeoutError::Disconnected) => break,
        }
    }
    Err(last_error.unwrap_or_else(|| TaskError::new("GitHub 候选探测超时")))
}

/// 上游 `probeProxyLatencies`：返回 `(site, 毫秒)`；
/// 超时 `-2`（PROBE_TIMEOUT），不可用/响应不合格 `-1`（PROBE_UNAVAILABLE）。
pub fn probe_proxy_latencies(custom_site: Option<&str>) -> Vec<(String, i32)> {
    let mut sites: Vec<String> = GITHUB_PROXY_SITES.iter().map(|s| s.to_string()).collect();
    if let Some(custom) = custom_site {
        if !custom.is_empty() {
            sites.push(custom.to_string());
        }
    }
    let (tx, rx) = mpsc::channel::<(String, i32)>();
    for site in &sites {
        let site_owned = site.clone();
        let tx = tx.clone();
        std::thread::spawn(move || {
            let start = Instant::now();
            let mut options = TaskOptions::new(format!("{site_owned}/{PROBE_TARGET}"));
            options.headers.clear();
            let code = match probe(&options) {
                Ok(file) if match_file(PROBE_TARGET, &file) => {
                    start.elapsed().as_millis().min(i32::MAX as u128) as i32
                }
                _ => PROBE_UNAVAILABLE,
            };
            let _ = tx.send((site_owned, code));
        });
    }
    drop(tx);

    let deadline = Instant::now() + Duration::from_secs(5);
    let mut results: HashMap<String, i32> = HashMap::new();
    loop {
        let now = Instant::now();
        if now >= deadline {
            break;
        }
        match rx.recv_timeout(deadline - now) {
            Ok((site, code)) => {
                results.insert(site, code);
            }
            Err(RecvTimeoutError::Timeout) | Err(RecvTimeoutError::Disconnected) => break,
        }
    }
    sites
        .into_iter()
        .map(|site| {
            let code = results.get(&site).copied().unwrap_or(PROBE_TIMEOUT);
            (site, code)
        })
        .collect()
}

/// 上游 `isFatalIo`：本地 `TaskError` 已把 IO 错误转成文本，这里按常见致命
/// 磁盘错误文案判定（ENOSPC/EDQUOT/EROFS/EIO）。
pub fn is_fatal_io_error(error: &TaskError) -> bool {
    let mut text = error.message.to_ascii_lowercase();
    for value in error.params.values() {
        text.push(' ');
        text.push_str(&value.to_ascii_lowercase());
    }
    [
        "no space left",
        "disk full",
        "quota exceeded",
        "read-only file system",
        "input/output error",
    ]
    .iter()
    .any(|needle| text.contains(needle))
}

/// 上游 `GitHubHttpTaskStep`：携带候选 URL，失败时切换并重跑。
#[derive(Clone, Debug)]
pub struct GitHubHttpTaskStep {
    pub step: HttpTaskStep,
    pub fallback_urls: Vec<String>,
}

impl GitHubHttpTaskStep {
    pub fn new(step: HttpTaskStep, fallback_urls: Vec<String>) -> Self {
        Self {
            step,
            fallback_urls,
        }
    }

    /// 对应上游 `run`：普通异常切换下一个候选；取消直接返回；致命 IO、
    /// 无候选或非 Range 流已收到部分字节时不切换。
    pub fn run(&mut self, hooks: RunHooks) -> Result<RunOutcome, TaskError> {
        loop {
            match self.step.run(hooks.clone()) {
                Ok(outcome) => return Ok(outcome),
                Err(error) => {
                    if self.fallback_urls.is_empty()
                        || is_fatal_io_error(&error)
                        || (!self.step.can_use_range_requests && self.step.base.received_bytes > 0)
                    {
                        return Err(error);
                    }
                    let next_url = self.fallback_urls.remove(0);
                    eprintln!("GitHub 下载 fallback: {} -> {}", self.step.url, next_url);
                    self.step.url = next_url;
                    self.step.headers = to_proxy_headers(&self.step.headers);
                    self.step.subworkers.clear();
                    self.step.base.speed = 0;
                    self.step.base.error = None;
                    self.step.is_accelerated = false;
                    if !self.step.can_use_range_requests {
                        self.step.base.received_bytes = 0;
                        self.step.base.progress = 0.0;
                        self.step.can_use_range_requests = true;
                        let _ = std::fs::remove_file(self.step.record_path());
                    }
                }
            }
        }
    }
}

/// `GitHubParser.parse` 的结果：模型任务 + 带 fallback 的执行步骤。
#[derive(Clone, Debug)]
pub struct GitHubTask {
    pub task: Task,
    pub step: GitHubHttpTaskStep,
}

impl GitHubTask {
    /// 任务名覆盖（应用侧新建任务时填写的文件名）：同步步骤输出路径。
    pub fn set_name(&mut self, name: &str) {
        self.task.set_name(name);
        let output = self.task.output_path();
        self.step.step.task_output_path = output.clone();
        self.step.step.base.output_path = output.to_string_lossy().to_string();
        self.task.steps = vec![self.step.step.base.clone()];
    }
}

/// 对应 `pack.py::GitHubParser`。
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct GitHubParser {
    pub selected_site: String,
    pub custom_site: String,
}

impl Default for GitHubParser {
    fn default() -> Self {
        Self {
            selected_site: AUTO_SITE_KEY.to_string(),
            custom_site: String::new(),
        }
    }
}

impl GitHubParser {
    pub const PRIORITY: i32 = 75;

    pub fn new() -> Self {
        Self::default()
    }

    pub fn match_url(&self, options: &TaskOptions) -> bool {
        is_github_file_url(&options.url) && options.file.is_none()
    }

    pub fn parse(&self, options: &TaskOptions) -> Result<GitHubTask, TaskError> {
        let original_url = options.url.clone();
        let selected = selected_proxy_site(&self.selected_site, &self.custom_site);
        let urls: Vec<String> = GITHUB_PROXY_SITES
            .iter()
            .filter(|site| **site != selected)
            .map(|site| format!("{site}/{original_url}"))
            .chain(std::iter::once(original_url.clone()))
            .collect();

        let mut file: Option<RemoteFile> = None;
        let mut winner = String::new();
        let mut fallback_urls = Vec::new();
        if !selected.is_empty() {
            let selected_url = format!("{selected}/{original_url}");
            match probe_urls(options, std::slice::from_ref(&selected_url)) {
                Ok((selected_winner, selected_file, _)) => {
                    winner = selected_winner;
                    file = Some(selected_file);
                    fallback_urls = urls.clone();
                }
                Err(error) => {
                    eprintln!("所选代理站不可用 {selected}: {}", error);
                }
            }
        }
        if file.is_none() {
            let (probed_winner, probed_file, probed_fallback) = probe_urls(options, &urls)?;
            winner = probed_winner;
            file = Some(probed_file);
            fallback_urls = probed_fallback;
        }
        self.build_from_probe(options, winner, file.expect("probed"), fallback_urls)
    }

    /// 与 `parse` 等价，直接指定候选 URL，供本地测试绕过真实代理站。
    pub(crate) fn parse_with_urls(
        &self,
        options: &TaskOptions,
        urls: &[String],
    ) -> Result<GitHubTask, TaskError> {
        let (winner, file, fallback_urls) = probe_urls(options, urls)?;
        self.build_from_probe(options, winner, file, fallback_urls)
    }

    fn build_from_probe(
        &self,
        options: &TaskOptions,
        winner: String,
        file: RemoteFile,
        fallback_urls: Vec<String>,
    ) -> Result<GitHubTask, TaskError> {
        let original_url = options.url.clone();
        eprintln!("GitHub 选用 {winner}");
        let headers = if winner == original_url {
            options.headers.clone()
        } else {
            to_proxy_headers(&options.headers)
        };
        let mut task_options = options.clone();
        task_options.url = winner;
        task_options.headers = headers;
        task_options.file = Some(file);
        let built = build_task(&task_options)?;
        let mut task = built.task;
        task.pack_id = "github".to_string();
        task.url = original_url;
        Ok(GitHubTask {
            task,
            step: GitHubHttpTaskStep::new(built.step, fallback_urls),
        })
    }
}

/// 上游 `GitHubConfig` 默认值（enabled=false、auto、无自定义站点）。
pub fn default_config() -> Value {
    json!({
        "enabled": false,
        "selectedSite": AUTO_SITE_KEY,
        "customSite": "",
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Read, Write};
    use std::net::TcpListener;
    use std::thread;

    fn serve_once(response: &'static str) -> u16 {
        serve_once_delayed(response, Duration::ZERO)
    }

    fn serve_once_delayed(response: &'static str, delay: Duration) -> u16 {
        let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let port = listener.local_addr().unwrap().port();
        thread::spawn(move || {
            if let Ok((mut stream, _)) = listener.accept() {
                let mut buf = [0u8; 4096];
                let _ = stream.read(&mut buf);
                if !delay.is_zero() {
                    thread::sleep(delay);
                }
                let _ = stream.write_all(response.as_bytes());
                let _ = stream.flush();
            }
        });
        port
    }

    #[test]
    fn github_file_urls_and_proxy_site_helpers() {
        assert!(is_github_file_url(
            "https://github.com/a/b/releases/download/v1/app.zip"
        ));
        assert!(is_github_file_url(
            "https://www.github.com/a/b/archive/refs/heads/main.zip"
        ));
        assert!(is_github_file_url(
            "https://raw.githubusercontent.com/a/b/c.txt"
        ));
        assert!(is_github_file_url(
            "https://release-assets.githubusercontent.com/x"
        ));
        assert!(!is_github_file_url("https://github.com/a/b"));
        assert!(!is_github_file_url("https://example.com/a.zip"));
        assert!(!is_github_file_url("ftp://github.com/a/raw/x"));

        assert_eq!(to_proxy_site(" gh-proxy.com/ "), "https://gh-proxy.com");
        assert_eq!(to_proxy_site("https://a.example///"), "https://a.example");
        assert!(validate_proxy_site("gh-proxy.com"));
        assert!(!validate_proxy_site("https://a.example?x=1"));
        assert!(!validate_proxy_site("ftp://a.example"));
        assert!(!validate_proxy_site(""));
        assert_eq!(selected_proxy_site(AUTO_SITE_KEY, "x"), "");
        assert_eq!(
            selected_proxy_site("https://gh-proxy.com", ""),
            "https://gh-proxy.com"
        );
        assert_eq!(
            selected_proxy_site(CUSTOM_SITE_KEY, "a.example/"),
            "https://a.example"
        );
        assert!(!default_config()["enabled"].as_bool().unwrap());
    }

    #[test]
    fn proxy_headers_strip_credentials_case_insensitively() {
        let mut headers = HashMap::new();
        headers.insert("Authorization".into(), "Bearer x".into());
        headers.insert("COOKIE".into(), "a=b".into());
        headers.insert("X-Test".into(), "1".into());
        let filtered = to_proxy_headers(&headers);
        assert_eq!(filtered.len(), 1);
        assert_eq!(filtered.get("X-Test").unwrap(), "1");
    }

    #[test]
    fn match_file_follows_upstream_rules() {
        let archive_url = "https://github.com/a/b/archive/refs/heads/main.zip";
        let text = RemoteFile::new("x.html", 0, false, "", "text/html");
        let zip = RemoteFile::new("x.zip", 0, false, "", "application/zip");
        assert!(!match_file(archive_url, &text));
        assert!(match_file(archive_url, &zip));
        let release_url = "https://github.com/a/b/releases/download/v1/a.bin";
        let no_range = RemoteFile::new("a.bin", 100, false, "", "application/octet-stream");
        let ranged = RemoteFile::new("a.bin", 100, true, "", "application/octet-stream");
        assert!(!match_file(release_url, &no_range));
        assert!(match_file(release_url, &ranged));
    }

    #[test]
    fn probe_urls_skips_bad_candidate_and_parser_builds_task() {
        let bad =
            serve_once("HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n");
        let good_body = "HTTP/1.1 206 Partial Content\r\nContent-Range: bytes 1-1/321\r\nContent-Disposition: attachment; filename=app.bin\r\nContent-Type: application/octet-stream\r\nConnection: close\r\n\r\n";
        // 让失败候选先返回错误，避免并行探测下成功返回更早导致 fallback 列表非确定性。
        let good = serve_once_delayed(good_body, Duration::from_millis(300));
        let options = TaskOptions::new("https://github.com/a/b/releases/download/v1/app.bin");
        let urls = vec![
            format!("http://127.0.0.1:{bad}/app.bin"),
            format!("http://127.0.0.1:{good}/app.bin"),
        ];
        let parser = GitHubParser::new();
        let built = parser.parse_with_urls(&options, &urls).unwrap();
        assert_eq!(built.task.pack_id, "github");
        assert_eq!(built.task.url, options.url);
        assert_eq!(built.task.name, "app.bin");
        assert_eq!(built.step.step.url, urls[1]);
        assert!(built.step.fallback_urls.is_empty());
        assert_eq!(built.step.step.file_size, 321);
        assert!(built.step.step.can_use_range_requests);
        assert!(parser.match_url(&TaskOptions::new("https://github.com/a/b/raw/main/x.bin")));
    }

    #[test]
    fn github_step_falls_back_to_next_url_after_permanent_error() {
        let bad_port =
            serve_once("HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n");
        // 一个支持 Range 的 5 字节响应服务器，可处理多次连接。
        let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let good_port = listener.local_addr().unwrap().port();
        thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(mut stream) = stream else { break };
                let mut buf = [0u8; 4096];
                let read = stream.read(&mut buf).unwrap_or(0);
                if read == 0 {
                    break;
                }
                let request = String::from_utf8_lossy(&buf[..read]).to_string();
                let range = request.lines().find_map(|line| {
                    let lower = line.to_ascii_lowercase();
                    let spec = lower.strip_prefix("range: bytes=")?;
                    let (start, end) = spec.trim().split_once('-')?;
                    Some((start.parse::<usize>().ok()?, end.parse::<usize>().ok()?))
                });
                let response = if let Some((start, end)) = range {
                    let body = &b"hello"[start.min(5)..=end.min(4)];
                    let head = format!(
                        "HTTP/1.1 206 Partial Content\r\nContent-Range: bytes {start}-{end}/5\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                        body.len()
                    );
                    let mut payload = head.into_bytes();
                    payload.extend_from_slice(body);
                    payload
                } else {
                    b"HTTP/1.1 200 OK\r\nContent-Length: 5\r\nConnection: close\r\n\r\nhello"
                        .to_vec()
                };
                let _ = stream.write_all(&response);
                let _ = stream.flush();
            }
        });
        let dir = tempfile::tempdir().unwrap();
        let mut step = HttpTaskStep::new(1);
        step.url = format!("http://127.0.0.1:{bad_port}/file.bin");
        step.file_size = 5;
        step.can_use_range_requests = true;
        step.subworker_count = 1;
        step.task_output_path = dir.path().join("file.bin");
        let good_url = format!("http://127.0.0.1:{good_port}/file.bin");
        let mut github_step = GitHubHttpTaskStep::new(step, vec![good_url.clone()]);
        let outcome = github_step.run(RunHooks::default()).unwrap();
        assert_eq!(outcome, RunOutcome::Completed);
        assert_eq!(github_step.step.url, good_url);
        assert!(github_step.fallback_urls.is_empty());
        assert_eq!(
            std::fs::read(dir.path().join("file.bin")).unwrap(),
            b"hello"
        );
    }

    #[test]
    fn fatal_io_errors_are_not_retried() {
        assert!(is_fatal_io_error(&TaskError::new(
            "No space left on device (os error 28)"
        )));
        let quota = TaskError::new("write failed").with_param("detail", "Disk quota exceeded");
        assert!(is_fatal_io_error(&quota));
        assert!(!is_fatal_io_error(&TaskError::new(
            "connection reset by peer"
        )));
    }
}
