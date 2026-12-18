//! 逐行移植自 Ghost Downloader 3 `features/arxiv_pack/pack.py` 与 `task.py`。
//!
//! 保留：arXiv 新旧编号解析（裸编号、`arxiv:` 前缀、arxiv.org/alphaxiv.org/
//! huggingface.co/papers 链接）、标题抓取与 HTML 实体还原、文件名拼装（冒号转
//! ` - `）、PDF / TeX 源码 / BibTeX 三个步骤的探测与构建、`ArxivTask` 的源码/
//! BibTeX 勾选、`currentSnapshot` 平均进度与 `setOptions` 关掉未下完侧车文件时
//! 的清理/重置语义。
//!
//! 差异：Python 用 `re`/`html.unescape`/`aiohttp`，这里用 `regex` 与阻塞
//! `reqwest`（与 `ghost::pack::probe` 共用 `client_identity` 头过滤）；
//! `parse_with_origin` 仅作为本地测试注入源站的入口，公开 `parse` 固定使用
//! `https://arxiv.org`。

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::time::Duration;

use once_cell::sync::Lazy;
use regex::Regex;
use serde_json::Value;
use url::Url;

use super::filesystem::{delete_path, split_stem_ext};
use super::http::HttpTaskStep;
use super::pack::{build_step, probe};
use super::task::{to_task_error, Task, TaskError, TaskOptions, TaskStatus, TaskStep};

pub const ARXIV_ORIGIN: &str = "https://arxiv.org";

static BARE_RE: Lazy<Regex> = Lazy::new(|| {
    Regex::new(&format!(r"^(?i:arxiv:)?{}", id_pattern())).expect("valid BARE_PATTERN")
});
static ARXIV_PATH_RE: Lazy<Regex> = Lazy::new(|| {
    Regex::new(&format!(
        r"^/(?:abs|pdf|html)/{}(?:\.pdf)?(?:/.*)?$",
        id_pattern()
    ))
    .expect("valid ARXIV_PATH_PATTERN")
});
static ALPHAXIV_PATH_RE: Lazy<Regex> = Lazy::new(|| {
    Regex::new(&format!(r"^(?:.*/)?{}(?:\.pdf)?(?:/.*)?$", id_pattern()))
        .expect("valid ALPHAXIV_PATH_PATTERN")
});
static HF_PAPERS_PATH_RE: Lazy<Regex> = Lazy::new(|| {
    Regex::new(&format!(r"^/papers/{}/?$", id_pattern())).expect("valid HF_PAPERS_PATH_PATTERN")
});
static TITLE_RE: Lazy<Regex> =
    Lazy::new(|| Regex::new(r#"<meta\s+name="citation_title"\s+content="([^"]*)""#).unwrap());
static PDF_VERSION_RE: Lazy<Regex> = Lazy::new(|| Regex::new(r"(v\d+)\.pdf$").unwrap());
static COLON_RE: Lazy<Regex> = Lazy::new(|| Regex::new(r"\s*:\s*").unwrap());

fn id_pattern() -> String {
    // Python: MONTH = r"(?:0[1-9]|1[0-2])"
    let month = r"(?:0[1-9]|1[0-2])";
    format!(
        r"(?:(?P<new>\d\d{month}\.\d{{4,5}})|(?P<archive>[a-z]+(?:-[a-z]+)*)(?:\.[A-Z]{{2}})?/(?P<serial>\d\d{month}\d{{3}}))(?P<version>v\d+)?"
    )
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ArxivId {
    pub number: String,
    pub version: String,
}

impl std::fmt::Display for ArxivId {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}{}", self.number, self.version)
    }
}

fn id_from_captures(captures: &regex::Captures<'_>) -> Option<ArxivId> {
    let number = if let Some(new) = captures.name("new") {
        new.as_str().to_string()
    } else {
        let archive = captures.name("archive")?.as_str();
        let serial = captures.name("serial")?.as_str();
        format!("{archive}/{serial}")
    };
    let version = captures
        .name("version")
        .map(|m| m.as_str().to_string())
        .unwrap_or_default();
    Some(ArxivId { number, version })
}

/// 对应 `pack.py::parseArxivId`。
pub fn parse_arxiv_id(text: &str) -> Option<ArxivId> {
    let trimmed = text.trim();
    let parsed = Url::parse(trimmed);
    let scheme = parsed
        .as_ref()
        .ok()
        .map(|url| url.scheme().to_ascii_lowercase())
        .unwrap_or_default();
    if scheme != "http" && scheme != "https" {
        return BARE_RE.captures(trimmed).and_then(|c| id_from_captures(&c));
    }
    let url = parsed.ok()?;
    let mut host = url.host_str().unwrap_or("").to_ascii_lowercase();
    if let Some(stripped) = host.strip_prefix("www.") {
        host = stripped.to_string();
    }
    let path = url.path();
    let captures = if host == "arxiv.org" || host == "export.arxiv.org" {
        ARXIV_PATH_RE.captures(path)?
    } else if host == "alphaxiv.org" {
        ALPHAXIV_PATH_RE.captures(path)?
    } else if host == "huggingface.co" {
        HF_PAPERS_PATH_RE.captures(path)?
    } else {
        return None;
    };
    id_from_captures(&captures)
}

/// 对应 `pack.py::buildName`。冒号在 Windows 文件名里非法，改成 ` - `。
pub fn build_name(arxiv_id: &ArxivId, version: &str, title: &str) -> String {
    let stem = format!("{}{}", arxiv_id.number.replace('/', ""), version);
    if title.is_empty() {
        return format!("{stem}.pdf");
    }
    let title = COLON_RE.replace_all(title, " - ");
    format!("{stem} {title}.pdf")
}

/// 对应 `html.unescape` 的常用实体集合（命名实体 + 十进制/十六进制数字实体）。
pub fn html_unescape(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(pos) = rest.find('&') {
        out.push_str(&rest[..pos]);
        let tail = &rest[pos..];
        let Some(end) = tail.find(';') else {
            out.push_str(tail);
            return out;
        };
        let entity = &tail[1..end];
        let decoded = match entity {
            "amp" => Some('&'),
            "lt" => Some('<'),
            "gt" => Some('>'),
            "quot" => Some('"'),
            "apos" => Some('\''),
            "nbsp" => Some('\u{a0}'),
            _ => {
                let code = entity
                    .strip_prefix("#x")
                    .or_else(|| entity.strip_prefix("#X"))
                    .and_then(|hex| u32::from_str_radix(hex, 16).ok())
                    .or_else(|| {
                        entity
                            .strip_prefix('#')
                            .and_then(|dec| dec.parse::<u32>().ok())
                    });
                code.and_then(char::from_u32)
            }
        };
        if let Some(ch) = decoded {
            out.push(ch);
            rest = &tail[end + 1..];
        } else {
            out.push('&');
            rest = &tail[1..];
        }
    }
    out.push_str(rest);
    out
}

/// 对应 `pack.py::fetchTitle`：GET abs 页面并读取 `citation_title`。
pub fn fetch_title(options: &TaskOptions) -> Result<String, TaskError> {
    let mut template = HttpTaskStep::new(0);
    template.url = options.url.clone();
    template.headers = options.headers.clone();
    template.client_profile = options.client_profile.clone();
    template.user_agent = options.user_agent.clone();
    template.subworker_count = options.subworker_count;
    let (filtered_headers, identity_ua) = template.client_identity();

    let mut builder = reqwest::blocking::Client::builder()
        .connect_timeout(Duration::from_secs(30))
        .timeout(Duration::from_secs(30))
        .redirect(reqwest::redirect::Policy::limited(10));
    if !identity_ua.is_empty() {
        builder = builder.user_agent(identity_ua);
    }
    let client = builder.build().map_err(|error| to_task_error(&error))?;
    let mut request = client.get(&options.url);
    for (key, value) in &filtered_headers {
        if key.eq_ignore_ascii_case("accept-encoding")
            || key.eq_ignore_ascii_case("range")
            || key.eq_ignore_ascii_case("user-agent")
        {
            continue;
        }
        request = request.header(key.as_str(), value.as_str());
    }
    let response = request.send().map_err(|error| to_task_error(&error))?;
    if !response.status().is_success() {
        return Err(TaskError::new("服务器返回了错误（{status}）")
            .with_param("status", response.status().as_u16()));
    }
    let page = response.text().map_err(|error| to_task_error(&error))?;
    Ok(TITLE_RE
        .captures(&page)
        .map(|captures| {
            html_unescape(&captures[1])
                .split_whitespace()
                .collect::<Vec<_>>()
                .join(" ")
        })
        .unwrap_or_default())
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ArxivStepKind {
    Main,
    Source(String),
    Bibtex,
}

/// 对应 `ArxivTask`（模型与执行步骤在同一结构里，保持本地 `Task` 与
/// `HttpTaskStep` 分离的既有做法）。
#[derive(Clone, Debug)]
pub struct ArxivTask {
    pub task: Task,
    pub is_source_enabled: bool,
    pub is_bibtex_enabled: bool,
    pub kinds: Vec<ArxivStepKind>,
    pub step_sizes: Vec<u64>,
    pub steps: Vec<HttpTaskStep>,
}

impl ArxivTask {
    pub fn has_source(&self) -> bool {
        self.kinds
            .iter()
            .any(|kind| matches!(kind, ArxivStepKind::Source(_)))
    }

    fn step_selected_by_kind(&self, index: usize) -> bool {
        match self.kinds.get(index) {
            Some(ArxivStepKind::Source(_)) => self.is_source_enabled,
            Some(ArxivStepKind::Bibtex) => self.is_bibtex_enabled,
            _ => true,
        }
    }

    pub fn step_output_path(&self, index: usize) -> PathBuf {
        match self.kinds.get(index) {
            Some(ArxivStepKind::Main) => self.task.output_path(),
            Some(ArxivStepKind::Source(suffix)) if self.is_source_enabled => {
                self.task.to_side_path(None, suffix)
            }
            Some(ArxivStepKind::Bibtex) if self.is_bibtex_enabled => {
                self.task.to_side_path(None, "bib")
            }
            _ => PathBuf::new(),
        }
    }

    fn sync_output_paths(&mut self) {
        let output = self.task.output_path();
        for index in 0..self.steps.len() {
            let path = self.step_output_path(index);
            let path_str = if path.as_os_str().is_empty() {
                String::new()
            } else {
                path.to_string_lossy().to_string()
            };
            if let Some(base) = self.task.steps.get_mut(index) {
                base.output_path = path_str.clone();
            }
            if let Some(step) = self.steps.get_mut(index) {
                step.task_output_path = output.clone();
                step.file_path = match self.kinds.get(index) {
                    Some(ArxivStepKind::Main) => String::new(),
                    _ => path_str.clone(),
                };
                step.base.output_path = path_str;
            }
        }
    }

    /// 上游覆写的 `isStepSelected`：源码/BibTeX 看开关，其余步骤恒为 true。
    pub fn is_step_selected(&self, step: &TaskStep, _selected_indexes: &HashSet<i32>) -> bool {
        let index = self
            .task
            .steps
            .iter()
            .position(|candidate| candidate.step_id == step.step_id);
        match index {
            Some(index) => self.step_selected_by_kind(index),
            None => true,
        }
    }

    /// 上游 `ArxivTask.currentSnapshot`：选中步骤的平均进度、速度和已收字节。
    pub fn current_snapshot(&self, selected_indexes: &HashSet<i32>) -> (f64, u64, u64) {
        let mut selected = Vec::new();
        for (index, step) in self.task.steps.iter().enumerate() {
            if self.is_step_selected(step, selected_indexes) {
                selected.push(index);
            }
        }
        if selected.is_empty() {
            return (0.0, 0, 0);
        }
        let progress: f64 = selected
            .iter()
            .filter_map(|index| self.task.steps.get(*index))
            .map(|step| step.progress)
            .sum::<f64>()
            / selected.len() as f64;
        let speed: u64 = selected
            .iter()
            .filter_map(|index| self.task.steps.get(*index))
            .map(|step| step.speed)
            .sum();
        let received: u64 = selected
            .iter()
            .filter_map(|index| self.task.steps.get(*index))
            .map(|step| step.received_bytes)
            .sum();
        (progress, speed, received)
    }

    /// 上游 `ArxivTask.setOptions`。
    pub fn set_options(&mut self, options: &Value) {
        let previous_paths: Vec<PathBuf> = (0..self.steps.len())
            .map(|index| self.step_output_path(index))
            .collect();
        if let Some(value) = options.get("isSourceEnabled").and_then(Value::as_bool) {
            self.is_source_enabled = value;
        }
        if let Some(value) = options.get("isBibtexEnabled").and_then(Value::as_bool) {
            self.is_bibtex_enabled = value;
        }
        for index in 0..self.steps.len() {
            if self
                .task
                .steps
                .get(index)
                .map(|step| step.status == TaskStatus::Completed)
                .unwrap_or(false)
            {
                continue;
            }
            let previous = &previous_paths[index];
            let current = self.step_output_path(index);
            if previous.as_os_str().is_empty() == current.as_os_str().is_empty() {
                continue;
            }
            if !previous.as_os_str().is_empty() {
                // 关掉未下完的 Side File 时不留半截文件。
                if let Some(step) = self.task.steps.get_mut(index) {
                    step.reset();
                }
                delete_path(previous);
                delete_path(Path::new(&format!("{}.ghd", previous.display())));
            } else {
                self.task.completed_at = 0;
            }
        }
        self.sync_output_paths();
        self.task.file_size = self
            .step_sizes
            .iter()
            .enumerate()
            .filter(|(index, size)| **size > 0 && self.step_selected_by_kind(*index))
            .map(|(_, size)| *size)
            .sum();
        self.task.update_status();
    }
}

/// 对应 `pack.py::ArxivParser`。
#[derive(Clone, Copy, Debug, Default)]
pub struct ArxivParser;

impl ArxivParser {
    pub const PRIORITY: i32 = 80;

    pub fn new() -> Self {
        Self
    }

    pub fn match_url(&self, url: &str) -> bool {
        parse_arxiv_id(url).is_some()
    }

    pub fn match_passive(&self, url: &str) -> bool {
        Url::parse(url)
            .map(|parsed| {
                matches!(
                    parsed.scheme().to_ascii_lowercase().as_str(),
                    "http" | "https"
                )
            })
            .unwrap_or(false)
    }

    pub fn parse(&self, options: &TaskOptions) -> Result<ArxivTask, TaskError> {
        self.parse_with_origin(options, ARXIV_ORIGIN)
    }

    /// 与 `parse` 相同，仅把 `https://arxiv.org` 换成给定源站，供本地差分测试用。
    pub(crate) fn parse_with_origin(
        &self,
        options: &TaskOptions,
        origin: &str,
    ) -> Result<ArxivTask, TaskError> {
        let arxiv_id =
            parse_arxiv_id(&options.url).ok_or_else(|| TaskError::new("不是有效的 arXiv 链接"))?;
        let abs_url = format!("{origin}/abs/{arxiv_id}");
        let pdf_url = format!("{origin}/pdf/{arxiv_id}");
        let src_url = format!("{origin}/src/{arxiv_id}");
        let bib_url = format!("{origin}/bibtex/{arxiv_id}");

        let mut title_options = options.clone();
        title_options.url = abs_url.clone();
        title_options.file = None;
        let title = fetch_title(&title_options).unwrap_or_default();

        let mut pdf_options = options.clone();
        pdf_options.url = pdf_url.clone();
        pdf_options.file = None;
        let pdf = probe(&pdf_options)?;

        let mut source_options = options.clone();
        source_options.url = src_url.clone();
        source_options.file = None;
        let source = probe(&source_options).ok();

        let version = if !arxiv_id.version.is_empty() {
            arxiv_id.version.clone()
        } else {
            PDF_VERSION_RE
                .captures(&pdf.name)
                .map(|captures| captures[1].to_string())
                .unwrap_or_default()
        };
        let name = if !version.is_empty() {
            build_name(&arxiv_id, &version, &title)
        } else {
            pdf.name.clone()
        };

        let mut task = Task::new(name, abs_url, "arxiv");
        task.output_folder = options.output_folder.clone();

        let mut kinds = Vec::new();
        let mut step_sizes = Vec::new();
        let mut steps = Vec::new();

        let main_step = build_step(1, &pdf_url, options, Some(&pdf));
        kinds.push(ArxivStepKind::Main);
        step_sizes.push(pdf.file_size);
        steps.push(main_step);

        // 只投了 PDF 的论文，src 返回的就是那份 PDF。
        if let Some(source) = source {
            if source.content_type != "application/pdf" {
                let (_, ext) = split_stem_ext(&source.name);
                let ext = ext.trim_start_matches('.');
                let suffix = if ext.is_empty() {
                    "tar.gz".to_string()
                } else {
                    ext.to_string()
                };
                let source_step = build_step(2, &src_url, options, Some(&source));
                kinds.push(ArxivStepKind::Source(suffix));
                step_sizes.push(source.file_size);
                steps.push(source_step);
            }
        }

        let bibtex_step = build_step(3, &bib_url, options, None);
        kinds.push(ArxivStepKind::Bibtex);
        step_sizes.push(0);
        steps.push(bibtex_step);

        let mut model = ArxivTask {
            task,
            is_source_enabled: false,
            is_bibtex_enabled: false,
            kinds,
            step_sizes,
            steps,
        };
        for index in 0..model.steps.len() {
            model.steps[index].task_output_path = model.task.output_path();
            let base = model.steps[index].base.clone();
            model.task.steps.push(base);
        }
        model.sync_output_paths();
        // 配置默认 shouldDownloadSource=false / shouldDownloadBibtex=false。
        model.set_options(&serde_json::json!({
            "isSourceEnabled": false,
            "isBibtexEnabled": false,
        }));
        Ok(model)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Read, Write};
    use std::net::TcpListener;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::Arc;
    use std::thread;

    #[test]
    fn parses_new_and_old_ids_and_urls() {
        let id = parse_arxiv_id("1706.03762").unwrap();
        assert_eq!(id.number, "1706.03762");
        assert_eq!(id.version, "");
        assert_eq!(id.to_string(), "1706.03762");

        let id = parse_arxiv_id("arXiv:1706.03762v2").unwrap();
        assert_eq!(id.number, "1706.03762");
        assert_eq!(id.version, "v2");

        let id = parse_arxiv_id("https://arxiv.org/abs/1706.03762v5").unwrap();
        assert_eq!(id.number, "1706.03762");
        assert_eq!(id.version, "v5");

        let id = parse_arxiv_id("https://arxiv.org/pdf/1706.03762.pdf").unwrap();
        assert_eq!(id.number, "1706.03762");

        let id = parse_arxiv_id("https://export.arxiv.org/html/1706.03762").unwrap();
        assert_eq!(id.number, "1706.03762");

        let id = parse_arxiv_id("hep-th/9901001v1").unwrap();
        assert_eq!(id.number, "hep-th/9901001");
        assert_eq!(id.version, "v1");

        // math.GT/0309136 的学科子类不属于编号。
        let id = parse_arxiv_id("math.GT/0309136").unwrap();
        assert_eq!(id.number, "math/0309136");

        let id = parse_arxiv_id("https://www.alphaxiv.org/abs/1706.03762").unwrap();
        assert_eq!(id.number, "1706.03762");
        let id = parse_arxiv_id("https://huggingface.co/papers/1706.03762/").unwrap();
        assert_eq!(id.number, "1706.03762");

        assert!(parse_arxiv_id("https://example.com/abs/1706.03762").is_none());
        assert!(parse_arxiv_id("not an arxiv id").is_none());
        assert!(parse_arxiv_id("1713.03762").is_none());
        assert!(parse_arxiv_id("1706.376").is_none());
    }

    #[test]
    fn builds_paper_filename_and_replaces_colon() {
        let id = ArxivId {
            number: "1706.03762".into(),
            version: "v2".into(),
        };
        assert_eq!(build_name(&id, "v2", ""), "1706.03762v2.pdf");
        assert_eq!(
            build_name(&id, "v2", "BERT: Pre-training"),
            "1706.03762v2 BERT - Pre-training.pdf"
        );
        let old = ArxivId {
            number: "hep-th/9901001".into(),
            version: "".into(),
        };
        assert_eq!(build_name(&old, "", "Title"), "hep-th9901001 Title.pdf");
    }

    #[test]
    fn extracts_title_and_unescapes_entities() {
        let page = r#"<html><head><meta name="citation_title" content="A &amp; B: &#x4E2D;&#25991;"></head></html>"#;
        let captures = TITLE_RE.captures(page).unwrap();
        let title = html_unescape(&captures[1]);
        assert_eq!(title, "A & B: 中文");
        assert_eq!(
            html_unescape("&lt;tag&gt; &quot;x&quot; &#39;"),
            "<tag> \"x\" '"
        );
        assert_eq!(html_unescape("a &unknown; b"), "a &unknown; b");
    }

    struct Router {
        port: u16,
        stop: Arc<AtomicBool>,
    }

    impl Drop for Router {
        fn drop(&mut self) {
            self.stop.store(true, Ordering::SeqCst);
            let _ = std::net::TcpStream::connect(("127.0.0.1", self.port));
        }
    }

    fn serve_router(origin_paths: Vec<(&'static str, &'static str)>) -> Router {
        let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let port = listener.local_addr().unwrap().port();
        let stop = Arc::new(AtomicBool::new(false));
        let stop_thread = stop.clone();
        thread::spawn(move || {
            for stream in listener.incoming() {
                if stop_thread.load(Ordering::SeqCst) {
                    break;
                }
                let Ok(mut stream) = stream else { break };
                let mut buf = [0u8; 4096];
                let read = stream.read(&mut buf).unwrap_or(0);
                let request = String::from_utf8_lossy(&buf[..read]);
                let path = request
                    .split_whitespace()
                    .nth(1)
                    .unwrap_or("/")
                    .split('?')
                    .next()
                    .unwrap_or("/");
                let response = origin_paths
                    .iter()
                    .find(|(route, _)| *route == path)
                    .map(|(_, response)| *response)
                    .unwrap_or(
                        "HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                    );
                let _ = stream.write_all(response.as_bytes());
                let _ = stream.flush();
            }
        });
        Router { port, stop }
    }

    #[test]
    fn parser_builds_task_and_set_options_manages_side_files() {
        let pdf = "HTTP/1.1 206 Partial Content\r\nContent-Range: bytes 1-1/1000\r\nContent-Disposition: attachment; filename=1706.03762.pdf\r\nContent-Type: application/pdf\r\nConnection: close\r\n\r\n";
        let source = "HTTP/1.1 206 Partial Content\r\nContent-Range: bytes 1-1/300\r\nContent-Disposition: attachment; filename=source.tar.gz\r\nContent-Type: application/gzip\r\nConnection: close\r\n\r\n";
        let abs = "HTTP/1.1 200 OK\r\nContent-Length: 61\r\nContent-Type: text/html\r\nConnection: close\r\n\r\n<meta name=\"citation_title\" content=\"Test: Paper &amp; More\">";
        let router = serve_router(vec![
            ("/abs/1706.03762v2", abs),
            ("/pdf/1706.03762v2", pdf),
            ("/src/1706.03762v2", source),
        ]);
        let origin = format!("http://127.0.0.1:{}", router.port);
        let dir = tempfile::tempdir().unwrap();
        let mut options = TaskOptions::new("https://arxiv.org/abs/1706.03762v2");
        options.output_folder = dir.path().to_path_buf();
        let parser = ArxivParser::new();
        assert!(parser.match_url(&options.url));
        assert!(parser.match_passive(&options.url));

        let mut built = parser.parse_with_origin(&options, &origin).unwrap();
        assert_eq!(built.task.name, "1706.03762v2 Test - Paper & More.pdf");
        assert_eq!(built.task.pack_id, "arxiv");
        assert_eq!(built.task.url, format!("{origin}/abs/1706.03762v2"));
        assert_eq!(built.task.steps.len(), 3);
        assert_eq!(built.kinds[1], ArxivStepKind::Source("tar.gz".into()));
        assert!(built.has_source());
        assert!(!built.is_source_enabled);
        assert!(!built.is_bibtex_enabled);
        assert_eq!(built.task.file_size, 1000);
        assert_eq!(built.steps[0].can_use_range_requests, true);
        assert_eq!(built.steps[1].file_size, 300);
        assert_eq!(built.steps[2].file_size, 0);
        assert!(built.step_output_path(1).as_os_str().is_empty());

        // 打开源码与 BibTeX 后输出路径和总大小跟着变。
        built.set_options(&serde_json::json!({
            "isSourceEnabled": true,
            "isBibtexEnabled": true,
        }));
        assert_eq!(built.task.file_size, 1300);
        let source_path = dir.path().join("1706.03762v2 Test - Paper & More.tar.gz");
        let bib_path = dir.path().join("1706.03762v2 Test - Paper & More.bib");
        assert_eq!(built.step_output_path(1), source_path);
        assert_eq!(built.step_output_path(2), bib_path);
        assert_eq!(built.steps[1].output_path(), source_path);
        assert_eq!(built.steps[2].output_path(), bib_path);

        // currentSnapshot 按选中步骤求平均。
        built.task.steps[0].progress = 50.0;
        built.task.steps[0].speed = 10;
        built.task.steps[0].received_bytes = 500;
        built.task.steps[1].progress = 100.0;
        built.task.steps[1].speed = 20;
        built.task.steps[1].received_bytes = 300;
        built.task.steps[2].progress = 0.0;
        let snapshot = built.current_snapshot(&HashSet::new());
        assert_eq!(snapshot, (50.0, 30, 800));

        // 写半截源码文件再关掉开关：重置步骤并删文件与 .ghd。
        built.task.steps[1].status = TaskStatus::Running;
        std::fs::write(&source_path, b"partial").unwrap();
        std::fs::write(format!("{}.ghd", source_path.display()), b"record").unwrap();
        built.set_options(&serde_json::json!({"isSourceEnabled": false}));
        assert_eq!(built.task.steps[1].status, TaskStatus::Waiting);
        assert_eq!(built.task.steps[1].received_bytes, 0);
        assert!(!source_path.exists());
        assert!(!Path::new(&format!("{}.ghd", source_path.display())).exists());
        assert_eq!(built.task.file_size, 1000);
    }
}
