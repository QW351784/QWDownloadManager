//! 逐行移植自 Ghost Downloader 3 `features/huggingface_pack/{config.py,pack.py,task.py}`。
//!
//! 保留镜像站/自定义站点校验与延迟探测、仓库链接解析（含 datasets/spaces、revision、
//! 目录过滤）、鉴权错误映射、固定 commit 的文件下载步骤与运行前刷新 Token/站点的语义。

use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use once_cell::sync::Lazy;
use regex::Regex;
use reqwest::blocking::Client;
use reqwest::redirect::Policy;
use reqwest::Url;
use serde::{Deserialize, Serialize};

use super::filesystem::{delete_path, to_safe_filename};
use super::http::HttpTaskStep;
use super::runner::{RunHooks, RunOutcome};
use super::task::{to_task_error, Task, TaskError, TaskFile, TaskOptions, TaskStatus};

pub const MIRROR_SITES: &[&str] = &["https://hf-mirror.com"];
pub const CUSTOM_SITE_KEY: &str = "__custom__";
pub const PROBE_TARGET: &str = "https://huggingface.co/api/models/gpt2";
pub const TOKEN_URL: &str = "https://huggingface.co/settings/tokens";
pub const API_BASE: &str = "https://huggingface.co";
/// 上游 `cfg.preBlockNum` 默认值。
pub const PRE_BLOCK_NUM: u16 = 8;

/// 对应 `config.py::toMirrorSite`。
pub fn to_mirror_site(site: &str) -> String {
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

/// 对应 `config.py::HuggingFaceMirrorSiteValidator.validate`。
pub fn validate_mirror_site(value: &str) -> bool {
    let trimmed = value.trim();
    if let Some((scheme, _)) = trimmed.split_once("://") {
        if !matches!(scheme.to_ascii_lowercase().as_str(), "http" | "https") {
            return false;
        }
    }
    let site = to_mirror_site(value);
    if site.is_empty() {
        return false;
    }
    let Some((_, rest)) = site.split_once("://") else {
        return false;
    };
    let authority = rest.split('/').next().unwrap_or("");
    if authority.is_empty() || authority.ends_with(':') {
        return false;
    }
    let Ok(parsed) = Url::parse(&site) else {
        return false;
    };
    matches!(parsed.scheme(), "http" | "https")
        && parsed
            .host_str()
            .map(|host| !host.is_empty())
            .unwrap_or(false)
        && parsed.query().is_none()
        && parsed.fragment().is_none()
        && !parsed.path().contains(';')
}

/// 对应 `config.py::HuggingFaceMirrorSiteValidator.correct`。
pub fn correct_mirror_site(value: &str) -> String {
    let site = to_mirror_site(value);
    if validate_mirror_site(value) && validate_mirror_site(&site) {
        site
    } else {
        String::new()
    }
}

/// 对应 `config.py::HuggingFaceConfig`（去掉了 Qt 设置卡片）。
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct HuggingFaceConfig {
    pub is_enabled: bool,
    pub selected_site: String,
    pub custom_site: String,
    pub access_token: String,
}

impl Default for HuggingFaceConfig {
    fn default() -> Self {
        Self {
            is_enabled: true,
            selected_site: MIRROR_SITES[0].to_string(),
            custom_site: String::new(),
            access_token: String::new(),
        }
    }
}

impl HuggingFaceConfig {
    pub fn selected_mirror_site(&self) -> String {
        if self.selected_site == CUSTOM_SITE_KEY {
            self.custom_site.clone()
        } else {
            self.selected_site.clone()
        }
    }

    /// 对应 `config.py::probeMirrorLatencies`：返回站点到毫秒/不可用 -1 的映射。
    pub fn probe_mirror_latencies(&self) -> HashMap<String, i32> {
        let mut sites: Vec<String> = MIRROR_SITES.iter().map(|site| site.to_string()).collect();
        if !self.custom_site.is_empty() {
            sites.push(self.custom_site.clone());
        }
        let mut results = HashMap::new();
        for site in sites {
            let url = format!("{}/{}", site.trim_end_matches('/'), PROBE_TARGET);
            let value = crate::engines::ghost::configure_ghost_client(Client::builder())
                .connect_timeout(Duration::from_secs(10))
                .timeout(Duration::from_secs(10))
                .build()
                .ok()
                .and_then(|client| {
                    let start = Instant::now();
                    client.get(url).send().ok().map(|response| {
                        if response.status().as_u16() < 400 {
                            start.elapsed().as_millis() as i32
                        } else {
                            -1
                        }
                    })
                })
                .unwrap_or(-1);
            results.insert(site, value);
        }
        results
    }
}

/// 对应 `task.py::buildAuthHeaders`。
pub fn build_auth_headers(token: &str) -> HashMap<String, String> {
    let mut headers = HashMap::new();
    if !token.is_empty() {
        headers.insert("authorization".to_string(), format!("Bearer {token}"));
    }
    headers
}

/// 对应 `task.py::buildRepoUrl`。
pub fn build_repo_url(repo_type: &str, repo_id: &str) -> String {
    let prefix = match repo_type {
        "dataset" => "datasets/",
        "space" => "spaces/",
        _ => "",
    };
    format!("{API_BASE}/{prefix}{repo_id}")
}

/// 对应 `task.py::toAuthError`。
pub fn to_auth_error(status: Option<u16>, has_token: bool, repo_url: &str) -> Option<TaskError> {
    if !matches!(status, Some(401) | Some(403)) {
        return None;
    }
    if !has_token {
        return Some(TaskError::new(
            "该仓库需要授权，请在设置中填写 HuggingFace Access Token",
        ));
    }
    if status == Some(401) {
        return Some(TaskError::new(
            "HuggingFace Access Token 无效或已过期，请在设置中更新",
        ));
    }
    Some(
        TaskError::new(
            "尚未获得该仓库的访问权限，请先在 {url} 申请；若已获批，请确认 Access Token 有读取 Gated Repo 的权限",
        )
        .with_param("url", repo_url),
    )
}

/// 对应 `task.py::toSiteUrl`（urllib.parse.urlsplit 只取 path/query）。
pub fn to_site_url(url: &str, site: &str) -> String {
    let Ok(parsed) = Url::parse(url) else {
        return url.to_string();
    };
    let path = parsed.path();
    match parsed.query() {
        Some(query) => format!("{site}{path}?{query}"),
        None => format!("{site}{path}"),
    }
}

fn build_client(headers: &HashMap<String, String>, redirect: Policy) -> Result<Client, TaskError> {
    let mut builder = crate::engines::ghost::configure_ghost_client(Client::builder())
        .connect_timeout(Duration::from_secs(30))
        .timeout(Duration::from_secs(60))
        .redirect(redirect);
    let mut merged = reqwest::header::HeaderMap::new();
    for (key, value) in headers {
        if let (Ok(name), Ok(value)) = (
            reqwest::header::HeaderName::from_bytes(key.as_bytes()),
            reqwest::header::HeaderValue::from_str(value),
        ) {
            merged.insert(name, value);
        }
    }
    if !merged.is_empty() {
        builder = builder.default_headers(merged);
    }
    builder.build().map_err(|error| to_task_error(&error))
}

/// 对应 `task.py::probeSite`：返回这次应请求的站点。
pub fn probe_site(url: &str, token: &str, config: &HuggingFaceConfig) -> Result<String, TaskError> {
    let site = config.selected_mirror_site();
    if site.is_empty() {
        return Ok(API_BASE.to_string());
    }
    if token.is_empty() {
        return Ok(site);
    }
    let headers = build_auth_headers(token);
    let client = build_client(&headers, Policy::none())?;
    let response = client
        .head(to_site_url(url, &site))
        .send()
        .map_err(|error| to_task_error(&error))?;
    let location = response
        .headers()
        .get("location")
        .and_then(|value| value.to_str().ok())
        .unwrap_or("")
        .to_string();
    if location.starts_with(&format!("{API_BASE}/")) {
        Ok(API_BASE.to_string())
    } else {
        Ok(site)
    }
}

/// Python `urllib.parse.quote(value, safe='/')` 或 `safe=''`。
pub fn quote(value: &str, safe_slash: bool) -> String {
    let mut out = String::with_capacity(value.len());
    for byte in value.as_bytes() {
        let ch = *byte as char;
        let safe = ch.is_ascii_alphanumeric()
            || matches!(ch, '_' | '.' | '-' | '~')
            || (safe_slash && *byte == b'/');
        if safe {
            out.push(ch);
        } else {
            out.push_str(&format!("%{byte:02X}"));
        }
    }
    out
}

fn percent_decode(value: &str) -> String {
    percent_encoding::percent_decode_str(value)
        .decode_utf8_lossy()
        .into_owned()
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ParsedHuggingFaceUrl {
    pub org: String,
    pub repo: String,
    pub repo_type: String,
    pub revision: String,
    pub file_path: String,
}

static REPO_PATTERN: Lazy<Regex> = Lazy::new(|| {
    Regex::new(
        r"^/(?:(datasets|spaces)/)?([^/]+)/([^/]+)(?:/(?:resolve|blob|tree)/([^/]+)(?:/(.+))?)?$",
    )
    .unwrap()
});

/// 对应 `pack.py::parseHuggingFaceUrl`。
pub fn parse_huggingface_url(
    url: &str,
    config: &HuggingFaceConfig,
) -> Option<ParsedHuggingFaceUrl> {
    let parsed = Url::parse(url).ok()?;
    let host = parsed
        .host_str()
        .unwrap_or("")
        .to_lowercase()
        .trim_start_matches("www.")
        .to_string();
    if host != "huggingface.co" {
        let mirror = config.selected_mirror_site();
        if mirror.is_empty() {
            return None;
        }
        let mirror_host = Url::parse(&mirror)
            .ok()
            .and_then(|url| url.host_str().map(|host| host.to_lowercase()))
            .unwrap_or_default();
        if host != mirror_host {
            return None;
        }
    }
    let captures = REPO_PATTERN.captures(parsed.path())?;
    let type_prefix = captures.get(1).map(|m| m.as_str()).unwrap_or("");
    let repo_type = if type_prefix.starts_with("datasets") {
        "dataset"
    } else if type_prefix.starts_with("spaces") {
        "space"
    } else {
        "model"
    };
    let revision = captures
        .get(4)
        .map(|m| percent_decode(m.as_str()))
        .unwrap_or_else(|| "main".to_string());
    let file_path = captures
        .get(5)
        .map(|m| percent_decode(m.as_str()))
        .unwrap_or_default();
    Some(ParsedHuggingFaceUrl {
        org: captures.get(2)?.as_str().to_string(),
        repo: captures.get(3)?.as_str().to_string(),
        repo_type: repo_type.to_string(),
        revision,
        file_path,
    })
}

fn json_truthy(value: &serde_json::Value) -> bool {
    match value {
        serde_json::Value::Null => false,
        serde_json::Value::Bool(flag) => *flag,
        serde_json::Value::Number(number) => number.as_f64().map(|n| n != 0.0).unwrap_or(true),
        serde_json::Value::String(text) => !text.is_empty(),
        serde_json::Value::Array(items) => !items.is_empty(),
        serde_json::Value::Object(map) => !map.is_empty(),
    }
}

/// 对应 `task.py::HuggingFaceFile`。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HuggingFaceFile {
    pub index: i32,
    pub relative_path: String,
    pub size: u64,
    pub selected: bool,
    pub downloaded_bytes: u64,
    pub completed: bool,
    pub download_url: String,
}

impl HuggingFaceFile {
    pub fn to_task_file(&self) -> TaskFile {
        TaskFile {
            index: self.index,
            relative_path: self.relative_path.clone(),
            size: self.size,
            selected: self.selected,
            downloaded_bytes: self.downloaded_bytes,
            completed: self.completed,
        }
    }
}

/// 对应 `task.py::HuggingFaceStep`：继承 HttpTaskStep，额外保存鉴权错误映射所需仓库信息。
#[derive(Clone, Debug)]
pub struct HuggingFaceStep {
    pub base: HttpTaskStep,
    pub repo_id: String,
    pub repo_type: String,
}

impl HuggingFaceStep {
    /// 对应 `HuggingFaceStep.fromFile`。
    pub fn from_file(file: &HuggingFaceFile, repo_id: &str, repo_type: &str) -> Self {
        let mut step = HttpTaskStep::new(file.index + 1);
        step.base.file_index = Some(file.index);
        step.url = file.download_url.clone();
        step.file_size = file.size as i64;
        step.subworker_count = PRE_BLOCK_NUM;
        step.can_use_range_requests = file.size > 0;
        Self {
            base: step,
            repo_id: repo_id.to_string(),
            repo_type: repo_type.to_string(),
        }
    }

    /// 对应 `HuggingFaceStep.run`：把底层 401/403 换成上游鉴权提示。
    pub fn run(&mut self, hooks: RunHooks) -> Result<RunOutcome, TaskError> {
        match self.base.run(hooks) {
            Ok(outcome) => Ok(outcome),
            Err(error) => {
                let status = error
                    .params
                    .get("status")
                    .and_then(|value| value.parse::<u16>().ok());
                let has_token = self
                    .base
                    .headers
                    .keys()
                    .any(|key| key.eq_ignore_ascii_case("authorization"));
                let repo_url = build_repo_url(&self.repo_type, &self.repo_id);
                if let Some(auth) = to_auth_error(status, has_token, &repo_url) {
                    Err(auth)
                } else {
                    Err(error)
                }
            }
        }
    }
}

/// 对应 `task.py::HuggingFaceTask`。
#[derive(Clone, Debug)]
pub struct HuggingFaceTask {
    pub task: Task,
    pub repo_id: String,
    pub repo_type: String,
    pub revision: String,
    pub files: Vec<HuggingFaceFile>,
    pub steps: Vec<HuggingFaceStep>,
}

impl HuggingFaceTask {
    pub fn new(
        name: impl Into<String>,
        url: impl Into<String>,
        output_folder: PathBuf,
        repo_id: impl Into<String>,
        repo_type: impl Into<String>,
        revision: impl Into<String>,
        files: Vec<HuggingFaceFile>,
    ) -> Self {
        let repo_id = repo_id.into();
        let repo_type = repo_type.into();
        let mut task = Task::new(name, url, "huggingface");
        task.output_folder = output_folder;
        task.file_size = files.iter().map(|file| file.size).sum();
        let steps = files
            .iter()
            .map(|file| HuggingFaceStep::from_file(file, &repo_id, &repo_type))
            .collect();
        let mut model = Self {
            task,
            repo_id,
            repo_type,
            revision: revision.into(),
            files,
            steps,
        };
        model.sync_base();
        model.update_status();
        model
    }

    pub fn count_selected(&self) -> usize {
        self.files.iter().filter(|file| file.selected).count()
    }

    pub fn selected_indexes(&self) -> HashSet<i32> {
        self.files
            .iter()
            .filter(|file| file.selected)
            .map(|file| file.index)
            .collect()
    }

    pub fn is_step_selected(&self, step: &HuggingFaceStep, selected: &HashSet<i32>) -> bool {
        step.base
            .base
            .file_index
            .map(|index| selected.contains(&index))
            .unwrap_or(true)
    }

    fn sync_base(&mut self) {
        self.task.files = Some(
            self.files
                .iter()
                .map(HuggingFaceFile::to_task_file)
                .collect(),
        );
        let output_paths: Vec<(Option<i32>, PathBuf)> = self
            .steps
            .iter()
            .map(|step| {
                let file_index = step.base.base.file_index;
                (file_index, self.task.to_file_path(file_index))
            })
            .collect();
        for (step, (_, path)) in self.steps.iter_mut().zip(output_paths) {
            step.base.task_output_path = path.clone();
            step.base.base.output_path = path.to_string_lossy().to_string();
        }
        self.task.steps = self
            .steps
            .iter()
            .map(|step| step.base.base.clone())
            .collect();
    }

    pub fn update_status(&mut self) -> TaskStatus {
        self.sync_base();
        let status = self.task.update_status();
        if let Some(files) = self.task.files.as_ref() {
            for (file, task_file) in self.files.iter_mut().zip(files.iter()) {
                file.selected = task_file.selected;
                file.downloaded_bytes = task_file.downloaded_bytes;
                file.completed = task_file.completed;
            }
        }
        status
    }

    pub fn set_selection(&mut self, selected_indexes: &[i32]) -> TaskStatus {
        let selected: HashSet<i32> = selected_indexes.iter().copied().collect();
        let mut total = 0u64;
        for file in &mut self.files {
            file.selected = selected.contains(&file.index);
            if file.selected {
                total += file.size;
            }
        }
        self.task.file_size = total;
        self.update_status()
    }

    pub fn set_status(&mut self, status: TaskStatus) -> TaskStatus {
        let selected = self.selected_indexes();
        for step in &mut self.steps {
            let is_selected = step
                .base
                .base
                .file_index
                .map(|index| selected.contains(&index))
                .unwrap_or(true);
            let base = &mut step.base.base;
            if !is_selected {
                continue;
            }
            if base.status == TaskStatus::Completed {
                continue;
            }
            if matches!(status, TaskStatus::Waiting | TaskStatus::Running)
                && base.status == TaskStatus::Failed
            {
                base.status = TaskStatus::Waiting;
                base.progress = 0.0;
                base.received_bytes = 0;
                base.speed = 0;
                base.error = None;
            }
            base.status = status;
            base.speed = 0;
            if status == TaskStatus::Completed {
                base.progress = 100.0;
                base.error = None;
            } else if matches!(status, TaskStatus::Waiting | TaskStatus::Paused) {
                base.error = None;
            }
        }
        self.update_status()
    }

    pub fn reset(&mut self) -> TaskStatus {
        self.task.completed_at = 0;
        self.task.should_seed = true;
        self.task.checksums.clear();
        for file in &mut self.files {
            file.downloaded_bytes = 0;
            file.completed = false;
        }
        for step in &mut self.steps {
            step.base.base.status = TaskStatus::Waiting;
            step.base.base.progress = 0.0;
            step.base.base.received_bytes = 0;
            step.base.base.speed = 0;
            step.base.base.error = None;
        }
        self.update_status()
    }

    /// 任务名覆盖（应用侧新建任务时填写的文件名）：同步各文件输出路径。
    pub fn set_name(&mut self, name: &str) {
        self.task.set_name(name);
        self.sync_base();
        self.update_status();
    }

    pub fn pending_steps(&self) -> Vec<usize> {
        if self.task.status != TaskStatus::Running {
            return Vec::new();
        }
        let selected = self.selected_indexes();
        let mut indexes: Vec<usize> = self
            .steps
            .iter()
            .enumerate()
            .filter(|(_, step)| self.is_step_selected(step, &selected))
            .filter(|(_, step)| step.base.base.status != TaskStatus::Completed)
            .map(|(index, _)| index)
            .collect();
        indexes.sort_by_key(|index| self.steps[*index].base.base.step_index);
        indexes
    }

    /// 对应 `HuggingFaceTask.run`：按当前配置刷新 Token 与镜像站点，再执行待处理步骤。
    pub fn run(
        &mut self,
        hooks: RunHooks,
        config: &HuggingFaceConfig,
    ) -> Result<RunOutcome, TaskError> {
        let pending = self.pending_steps();
        if !pending.is_empty() {
            let token = config.access_token.clone();
            let first_url = self.steps[pending[0]].base.url.clone();
            let site = probe_site(&first_url, &token, config)?;
            for &index in &pending {
                let step = &mut self.steps[index];
                step.base.url = to_site_url(&step.base.url, &site);
                step.base.headers = build_auth_headers(&token);
            }
        }
        self.sync_base();

        for index in pending {
            {
                let step = &self.steps[index];
                let output_path = step.base.output_path();
                if let Some(parent) = output_path.parent() {
                    if !parent.as_os_str().is_empty() {
                        if let Err(error) = fs::create_dir_all(parent) {
                            let task_error = to_task_error(&error);
                            self.steps[index].base.base.set_error(task_error.clone());
                            self.update_status();
                            return Err(task_error);
                        }
                    }
                }
            }
            let outcome = self.steps[index].run(hooks.clone());
            match outcome {
                Ok(RunOutcome::Completed) => {
                    self.steps[index]
                        .base
                        .base
                        .set_status(TaskStatus::Completed);
                    self.update_status();
                }
                Ok(RunOutcome::Cancelled) => {
                    self.update_status();
                    return Ok(RunOutcome::Cancelled);
                }
                Err(error) => {
                    self.steps[index].base.base.set_error(error.clone());
                    self.update_status();
                    return Err(error);
                }
            }
        }
        let status = self.update_status();
        if status == TaskStatus::Completed {
            delete_path(&self.task.part_path());
        }
        Ok(RunOutcome::Completed)
    }

    pub fn to_file_path(&self, file_index: Option<i32>) -> PathBuf {
        self.task.to_file_path(file_index)
    }

    pub fn is_output_folder(&self) -> bool {
        self.task.is_output_folder()
    }
}

/// 对应 `pack.py::HuggingFaceParser`，priority = 85。
#[derive(Clone, Debug, Default)]
pub struct HuggingFaceParser {
    pub config: HuggingFaceConfig,
}

impl HuggingFaceParser {
    pub const PRIORITY: i32 = 85;

    pub fn new(config: HuggingFaceConfig) -> Self {
        Self { config }
    }

    pub fn match_options(&self, options: &TaskOptions) -> bool {
        parse_huggingface_url(&options.url, &self.config).is_some()
    }

    pub fn parse(&self, options: &TaskOptions) -> Result<HuggingFaceTask, TaskError> {
        let info = parse_huggingface_url(&options.url, &self.config)
            .ok_or_else(|| TaskError::new("无法解析 HuggingFace 链接"))?;
        let repo_id = format!("{}/{}", info.org, info.repo);
        let repo_type = info.repo_type.clone();
        let revision = info.revision.clone();
        let file_path = info.file_path.trim_matches('/').to_string();
        let repo_url = build_repo_url(&repo_type, &repo_id);
        let token = self.config.access_token.clone();

        let api_prefix = match repo_type.as_str() {
            "dataset" => "datasets",
            "space" => "spaces",
            _ => "models",
        };
        let api_url = format!(
            "{API_BASE}/api/{api_prefix}/{repo_id}/revision/{}?blobs=true",
            quote(&revision, false)
        );
        let site = probe_site(&api_url, &token, &self.config)?;
        let headers = build_auth_headers(&token);
        let client = build_client(&headers, Policy::limited(10))?;
        let response = client
            .get(to_site_url(&api_url, &site))
            .send()
            .map_err(|error| to_task_error(&error))?;
        let status = response.status().as_u16();
        if let Some(auth_error) = to_auth_error(Some(status), !token.is_empty(), &repo_url) {
            return Err(auth_error);
        }
        if status >= 400 {
            return Err(TaskError::new("无法访问仓库 {repo}（{status}）")
                .with_param("repo", &repo_id)
                .with_param("status", status));
        }
        let repo: serde_json::Value = response.json().map_err(|error| to_task_error(&error))?;
        let commit = repo
            .get("sha")
            .and_then(|value| value.as_str())
            .ok_or_else(|| TaskError::new("HuggingFace 仓库响应缺少提交哈希"))?
            .to_string();
        let siblings = repo
            .get("siblings")
            .and_then(|value| value.as_array())
            .cloned()
            .unwrap_or_default();
        let selected: Vec<(String, u64, bool)> = siblings
            .iter()
            .filter_map(|sibling| {
                let name = sibling.get("rfilename")?.as_str()?.to_string();
                let size = sibling.get("size").and_then(|v| v.as_u64()).unwrap_or(0);
                let has_lfs = sibling.get("lfs").map(json_truthy).unwrap_or(false);
                let matches = file_path.is_empty()
                    || name == file_path
                    || name.starts_with(&format!("{file_path}/"));
                if matches {
                    Some((name, size, has_lfs))
                } else {
                    None
                }
            })
            .collect();
        if selected.is_empty() {
            return Err(TaskError::new("仓库 {repo} 中没有 {path}")
                .with_param("repo", &repo_id)
                .with_param(
                    "path",
                    if file_path.is_empty() {
                        "/"
                    } else {
                        &file_path
                    },
                ));
        }
        let files: Vec<HuggingFaceFile> = selected
            .iter()
            .enumerate()
            .map(|(index, (name, size, _))| HuggingFaceFile {
                index: index as i32,
                relative_path: name.clone(),
                size: *size,
                selected: true,
                downloaded_bytes: 0,
                completed: false,
                download_url: format!("{repo_url}/resolve/{commit}/{}", quote(name, true)),
            })
            .collect();

        // Gated Repo 的列表公开，下载时才鉴权，所以添加时先试一个 LFS 文件。
        let gated = repo.get("gated").map(json_truthy).unwrap_or(false);
        if gated {
            if let Some(file) = files.iter().find(|file| {
                selected
                    .get(file.index as usize)
                    .map(|(_, _, has_lfs)| *has_lfs)
                    .unwrap_or(false)
            }) {
                let probe_client = build_client(&headers, Policy::limited(10))?;
                let head = probe_client
                    .head(to_site_url(&file.download_url, &site))
                    .send()
                    .map_err(|error| to_task_error(&error))?;
                let head_status = head.status().as_u16();
                if let Some(auth_error) =
                    to_auth_error(Some(head_status), !token.is_empty(), &repo_url)
                {
                    return Err(auth_error);
                }
            }
        }

        let name = if files.len() == 1 {
            let base = file_path_basename(&files[0].relative_path);
            to_safe_filename(&base, "huggingface", 0)
        } else {
            to_safe_filename(&repo_id.replace('/', "_"), "huggingface", 0)
        };
        Ok(HuggingFaceTask::new(
            name,
            options.url.clone(),
            options.output_folder.clone(),
            repo_id,
            repo_type,
            revision,
            files,
        ))
    }
}

fn file_path_basename(path: &str) -> String {
    Path::new(path)
        .file_name()
        .map(|name| name.to_string_lossy().to_string())
        .unwrap_or_else(|| path.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::{Arc, Mutex};
    use std::thread;
    use tiny_http::{Header, Response, Server};

    #[derive(Clone)]
    struct HubState {
        commits: HashMap<String, HashMap<String, Vec<u8>>>,
        refs: HashMap<String, String>,
        gated: bool,
        valid_tokens: HashSet<String>,
    }

    struct HubServer {
        port: u16,
        state: Arc<Mutex<HubState>>,
        stop: Arc<AtomicBool>,
    }

    impl Drop for HubServer {
        fn drop(&mut self) {
            self.stop.store(true, Ordering::SeqCst);
        }
    }

    fn percent_decode_path(path: &str) -> String {
        percent_encoding::percent_decode_str(path)
            .decode_utf8_lossy()
            .into_owned()
    }

    fn header_value(request: &tiny_http::Request, name: &str) -> String {
        request
            .headers()
            .iter()
            .find(|header| header.field.as_str().as_str().eq_ignore_ascii_case(name))
            .map(|header| header.value.as_str().to_string())
            .unwrap_or_default()
    }

    fn respond(
        status: u16,
        content_type: &str,
        extra: Vec<(&str, String)>,
        body: Vec<u8>,
    ) -> Response<Cursor<Vec<u8>>> {
        let mut response = Response::from_data(body).with_status_code(status);
        if let Ok(header) = Header::from_bytes("Content-Type", content_type) {
            response = response.with_header(header);
        }
        for (name, value) in extra {
            if let Ok(header) = Header::from_bytes(name.as_bytes(), value.as_bytes()) {
                response = response.with_header(header);
            }
        }
        response
    }

    fn handle_request(
        request: &tiny_http::Request,
        state: Arc<Mutex<HubState>>,
    ) -> Response<Cursor<Vec<u8>>> {
        let method = request.method().as_str().to_ascii_uppercase();
        let full_url = request.url().to_string();
        let (path, _) = full_url.split_once('?').unwrap_or((&full_url, ""));
        let authorization = header_value(request, "Authorization");

        // API: /api/{models,datasets,spaces}/{org}/{repo}/revision/{rev}
        let parts: Vec<&str> = path.split('/').collect();
        if parts.len() >= 7 && parts[1] == "api" && parts[5] == "revision" {
            let repo_id = format!("{}/{}", parts[3], parts[4]);
            let rev = percent_decode_path(parts[6]);
            let state = state.lock().unwrap();
            let commit = state.refs.get(&rev).cloned().unwrap_or_else(|| rev.clone());
            let Some(files) = state.commits.get(&commit) else {
                drop(state);
                return respond(404, "application/json", vec![], b"{}".to_vec());
            };
            let mut entries: Vec<(&String, &Vec<u8>)> = files.iter().collect();
            entries.sort_by(|left, right| left.0.cmp(right.0));
            let siblings: Vec<serde_json::Value> = entries
                .into_iter()
                .map(|(name, content)| {
                    serde_json::json!({
                        "rfilename": name,
                        "size": content.len(),
                        "lfs": {"size": content.len(), "pointerSize": 0},
                    })
                })
                .collect();
            let body = serde_json::json!({
                "sha": commit,
                "gated": if state.gated { serde_json::Value::String("auto".into()) } else { serde_json::Value::Bool(false) },
                "siblings": siblings,
                "id": repo_id,
            });
            drop(state);
            return respond(
                200,
                "application/json",
                vec![],
                serde_json::to_vec(&body).unwrap(),
            );
        }

        // 文件：/…/{type?}/{org}/{repo}/resolve/{commit}/{path}
        if let Some(index) = path.find("/resolve/") {
            let rest = &path[index + "/resolve/".len()..];
            let Some((commit, file_path)) = rest.split_once('/') else {
                return respond(404, "text/plain", vec![], Vec::new());
            };
            let file_path = percent_decode_path(file_path);
            let state = state.lock().unwrap();
            if state.gated {
                let token = authorization.strip_prefix("Bearer ").unwrap_or("");
                if !state.valid_tokens.contains(token) {
                    drop(state);
                    let status = if authorization.is_empty() { 403 } else { 401 };
                    return respond(status, "text/plain", vec![], Vec::new());
                }
            }
            let Some(content) = state
                .commits
                .get(commit)
                .and_then(|files| files.get(&file_path))
                .cloned()
            else {
                drop(state);
                return respond(404, "text/plain", vec![], Vec::new());
            };
            drop(state);
            if method == "HEAD" {
                return respond(
                    200,
                    "application/octet-stream",
                    vec![("Accept-Ranges", "bytes".to_string())],
                    Vec::new(),
                );
            }
            let range = header_value(request, "Range");
            let total = content.len();
            if let Some(spec) = range.strip_prefix("bytes=") {
                if let Some((start, end)) = spec.split_once('-') {
                    let start: usize = start.parse().unwrap_or(0);
                    let end: usize = end
                        .parse()
                        .ok()
                        .map(|value: usize| value.min(total.saturating_sub(1)))
                        .unwrap_or(total.saturating_sub(1));
                    let start = start.min(total);
                    let body = if start <= end && total > 0 {
                        content[start..=end].to_vec()
                    } else {
                        Vec::new()
                    };
                    return respond(
                        206,
                        "application/octet-stream",
                        vec![
                            ("Accept-Ranges", "bytes".to_string()),
                            ("Content-Range", format!("bytes {start}-{end}/{total}")),
                        ],
                        body,
                    );
                }
            }
            return respond(
                200,
                "application/octet-stream",
                vec![("Accept-Ranges", "bytes".to_string())],
                content,
            );
        }
        return respond(404, "text/plain", vec![], Vec::new());
    }

    fn start_hub(state: HubState) -> HubServer {
        let server = Server::http("127.0.0.1:0").unwrap();
        let port = server.server_addr().to_ip().unwrap().port();
        let state = Arc::new(Mutex::new(state));
        let stop = Arc::new(AtomicBool::new(false));
        let thread_state = state.clone();
        let thread_stop = stop.clone();
        thread::spawn(move || loop {
            if thread_stop.load(Ordering::SeqCst) {
                break;
            }
            match server.recv_timeout(Duration::from_millis(50)) {
                Ok(Some(request)) => {
                    let response = handle_request(&request, thread_state.clone());
                    let _ = request.respond(response);
                }
                Ok(None) => {}
                Err(_) => break,
            }
        });
        HubServer { port, state, stop }
    }

    fn hub_with_files(files: &[(&str, &[u8])], gated: bool) -> HubServer {
        let mut commit = HashMap::new();
        for (name, content) in files {
            commit.insert(name.to_string(), content.to_vec());
        }
        let mut commits = HashMap::new();
        commits.insert("c1".to_string(), commit);
        let mut refs = HashMap::new();
        refs.insert("main".to_string(), "c1".to_string());
        start_hub(HubState {
            commits,
            refs,
            gated,
            valid_tokens: HashSet::new(),
        })
    }

    fn config_for(server: &HubServer, token: &str) -> HuggingFaceConfig {
        HuggingFaceConfig {
            is_enabled: true,
            selected_site: CUSTOM_SITE_KEY.to_string(),
            custom_site: format!("http://127.0.0.1:{}", server.port),
            access_token: token.to_string(),
        }
    }

    #[test]
    fn mirror_site_helpers_validate_and_correct() {
        assert_eq!(to_mirror_site("hf-mirror.com/"), "https://hf-mirror.com");
        assert_eq!(
            to_mirror_site(" http://127.0.0.1:8080/ "),
            "http://127.0.0.1:8080"
        );
        assert_eq!(to_mirror_site("   "), "");
        assert!(validate_mirror_site("hf-mirror.com"));
        assert!(!validate_mirror_site("ftp://example.com"));
        assert!(!validate_mirror_site("https://example.com/?a=1"));
        assert!(!validate_mirror_site("https://example.com/#frag"));
        assert_eq!(correct_mirror_site("bad://"), "");
        assert_eq!(
            correct_mirror_site("hf-mirror.com/"),
            "https://hf-mirror.com"
        );
        let default = HuggingFaceConfig::default();
        assert!(default.is_enabled);
        assert_eq!(default.selected_site, MIRROR_SITES[0]);
        assert_eq!(default.selected_mirror_site(), MIRROR_SITES[0]);
        let custom = HuggingFaceConfig {
            selected_site: CUSTOM_SITE_KEY.into(),
            custom_site: "http://127.0.0.1:9".into(),
            ..default
        };
        assert_eq!(custom.selected_mirror_site(), "http://127.0.0.1:9");
        assert_eq!(quote("a b/c+d", true), "a%20b/c%2Bd");
        assert_eq!(quote("rev/1", false), "rev%2F1");
    }

    #[test]
    fn parses_links_for_models_datasets_spaces_and_revisions() {
        let config = HuggingFaceConfig::default();
        let parsed = parse_huggingface_url(
            "https://huggingface.co/datasets/org/repo/tree/main/sub%20dir/a%2Bb.bin",
            &config,
        )
        .unwrap();
        assert_eq!(parsed.org, "org");
        assert_eq!(parsed.repo, "repo");
        assert_eq!(parsed.repo_type, "dataset");
        assert_eq!(parsed.revision, "main");
        assert_eq!(parsed.file_path, "sub dir/a+b.bin");

        let model = parse_huggingface_url("https://www.huggingface.co/org/repo", &config).unwrap();
        assert_eq!(model.repo_type, "model");
        assert_eq!(model.revision, "main");
        assert_eq!(model.file_path, "");

        let space = parse_huggingface_url(
            "https://huggingface.co/spaces/org/repo/blob/v2/app.py",
            &config,
        )
        .unwrap();
        assert_eq!(space.repo_type, "space");
        assert_eq!(space.revision, "v2");
        assert_eq!(space.file_path, "app.py");

        assert!(parse_huggingface_url("https://example.com/org/repo", &config).is_none());
        assert!(parse_huggingface_url("https://huggingface.co/org", &config).is_none());
        let mirror_config = HuggingFaceConfig {
            selected_site: "https://mirror.example.com".into(),
            ..config.clone()
        };
        let mirror =
            parse_huggingface_url("https://mirror.example.com/org/repo", &mirror_config).unwrap();
        assert_eq!(mirror.org, "org");
        assert_eq!(
            to_site_url(
                "https://huggingface.co/api/models/gpt2?blobs=true",
                "http://mirror"
            ),
            "http://mirror/api/models/gpt2?blobs=true"
        );
    }

    #[test]
    fn parse_folder_link_selects_folder_files() {
        let server = hub_with_files(
            &[
                ("a.bin", b"a"),
                ("sub/b.bin", b"b"),
                ("sub/c.bin", b"c"),
                ("subway.bin", b"d"),
            ],
            false,
        );
        let config = config_for(&server, "");
        let parser = HuggingFaceParser::new(config.clone());
        let options = TaskOptions {
            url: "https://huggingface.co/datasets/org/repo/tree/main/sub".into(),
            output_folder: PathBuf::from("/tmp/hf-out"),
            ..TaskOptions::default()
        };
        assert!(parser.match_options(&options));
        let task = parser.parse(&options).unwrap();
        let names: Vec<&str> = task
            .files
            .iter()
            .map(|file| file.relative_path.as_str())
            .collect();
        assert_eq!(names, vec!["sub/b.bin", "sub/c.bin"]);
        assert_eq!(task.task.name, "org_repo");
        assert_eq!(task.repo_id, "org/repo");
        assert_eq!(task.repo_type, "dataset");
        assert_eq!(task.revision, "main");
        assert_eq!(task.task.file_size, 2);
        assert_eq!(task.steps.len(), 2);
        assert_eq!(
            task.to_file_path(Some(task.files[0].index)),
            PathBuf::from("/tmp/hf-out/org_repo/sub/b.bin")
        );
        assert!(task.files.iter().all(|file| {
            file.download_url
                == format!(
                    "https://huggingface.co/datasets/org/repo/resolve/c1/{}",
                    file.relative_path
                )
        }));
    }

    #[test]
    fn single_file_uses_basename_as_output_name() {
        let server = hub_with_files(&[("weights.bin", b"w")], false);
        let config = config_for(&server, "");
        let parser = HuggingFaceParser::new(config);
        let options = TaskOptions {
            url: "https://huggingface.co/org/repo/resolve/main/weights.bin".into(),
            output_folder: PathBuf::from("/tmp/hf-single"),
            ..TaskOptions::default()
        };
        let task = parser.parse(&options).unwrap();
        assert_eq!(task.task.name, "weights.bin");
        assert!(!task.is_output_folder());
        assert_eq!(task.files.len(), 1);
        assert_eq!(
            task.to_file_path(Some(0)),
            PathBuf::from("/tmp/hf-single/weights.bin")
        );
    }

    #[test]
    fn parse_gated_repo_without_token_asks_for_token() {
        let server = hub_with_files(&[("a.bin", b"a")], true);
        let config = config_for(&server, "");
        let parser = HuggingFaceParser::new(config);
        let options = TaskOptions {
            url: "https://huggingface.co/datasets/org/repo".into(),
            output_folder: PathBuf::from("/tmp/hf-gated"),
            ..TaskOptions::default()
        };
        let error = parser.parse(&options).unwrap_err();
        assert!(error
            .to_string()
            .contains("请在设置中填写 HuggingFace Access Token"));
        assert!(to_auth_error(None, false, "x").is_none());
        assert!(to_auth_error(Some(404), false, "x").is_none());
        assert!(to_auth_error(Some(403), true, "x")
            .unwrap()
            .to_string()
            .contains("尚未获得该仓库的访问权限"));
        assert!(to_auth_error(Some(401), true, "x")
            .unwrap()
            .to_string()
            .contains("无效或已过期"));
        assert_eq!(
            build_repo_url("space", "o/r"),
            "https://huggingface.co/spaces/o/r"
        );
        assert_eq!(
            build_repo_url("dataset", "o/r"),
            "https://huggingface.co/datasets/o/r"
        );
        assert_eq!(build_repo_url("model", "o/r"), "https://huggingface.co/o/r");
    }

    #[test]
    fn run_downloads_gated_repo_with_token() {
        let files = [("a.bin", vec![b'a'; 1000]), ("sub/b.bin", vec![b'b'; 500])];
        let slice: Vec<(&str, &[u8])> = files
            .iter()
            .map(|(name, data)| (*name, data.as_slice()))
            .collect();
        let server = hub_with_files(&slice, true);
        server.state.lock().unwrap().valid_tokens.insert("t".into());
        let config = config_for(&server, "t");
        let parser = HuggingFaceParser::new(config.clone());
        let dir = tempfile::tempdir().unwrap();
        let options = TaskOptions {
            url: "https://huggingface.co/datasets/org/repo".into(),
            output_folder: dir.path().to_path_buf(),
            ..TaskOptions::default()
        };
        let mut task = parser.parse(&options).unwrap();
        assert_eq!(task.task.name, "org_repo");
        assert_eq!(task.set_status(TaskStatus::Running), TaskStatus::Running);
        let outcome = task.run(RunHooks::default(), &config).unwrap();
        assert_eq!(outcome, RunOutcome::Completed);
        assert_eq!(task.task.status, TaskStatus::Completed);
        assert_eq!(
            fs::read(dir.path().join("org_repo/a.bin")).unwrap(),
            vec![b'a'; 1000]
        );
        assert_eq!(
            fs::read(dir.path().join("org_repo/sub/b.bin")).unwrap(),
            vec![b'b'; 500]
        );
        assert!(task.files.iter().all(|file| file.completed));
        assert!(!task.task.part_path().exists());
    }

    #[test]
    fn run_uses_token_updated_after_parse() {
        let server = hub_with_files(&[("a.bin", &vec![b'a'; 1000])], true);
        server
            .state
            .lock()
            .unwrap()
            .valid_tokens
            .insert("old".into());
        let mut config = config_for(&server, "old");
        let parser = HuggingFaceParser::new(config.clone());
        let dir = tempfile::tempdir().unwrap();
        let options = TaskOptions {
            url: "https://huggingface.co/datasets/org/repo".into(),
            output_folder: dir.path().to_path_buf(),
            ..TaskOptions::default()
        };
        let mut task = parser.parse(&options).unwrap();
        {
            let mut state = server.state.lock().unwrap();
            state.valid_tokens.clear();
            state.valid_tokens.insert("new".into());
        }
        config.access_token = "new".into();
        task.set_status(TaskStatus::Running);
        assert_eq!(
            task.run(RunHooks::default(), &config).unwrap(),
            RunOutcome::Completed
        );
        assert_eq!(
            fs::read(dir.path().join("a.bin")).unwrap(),
            vec![b'a'; 1000]
        );
    }

    #[test]
    fn run_with_expired_token_asks_to_update_token() {
        let server = hub_with_files(&[("a.bin", vec![b'a'; 1000].as_slice())], true);
        server
            .state
            .lock()
            .unwrap()
            .valid_tokens
            .insert("old".into());
        let config = config_for(&server, "old");
        let parser = HuggingFaceParser::new(config.clone());
        let dir = tempfile::tempdir().unwrap();
        let options = TaskOptions {
            url: "https://huggingface.co/datasets/org/repo".into(),
            output_folder: dir.path().to_path_buf(),
            ..TaskOptions::default()
        };
        let mut task = parser.parse(&options).unwrap();
        server.state.lock().unwrap().valid_tokens.clear();
        task.set_status(TaskStatus::Running);
        let error = task.run(RunHooks::default(), &config).unwrap_err();
        assert!(error.to_string().contains("无效或已过期"));
        assert_eq!(task.task.status, TaskStatus::Failed);
        assert!(task.steps[0]
            .base
            .base
            .error
            .as_ref()
            .unwrap()
            .to_string()
            .contains("无效或已过期"));
    }

    #[test]
    fn run_after_repo_update_downloads_pinned_version() {
        let mut state = HubState {
            commits: HashMap::new(),
            refs: HashMap::new(),
            gated: false,
            valid_tokens: HashSet::new(),
        };
        let mut c1 = HashMap::new();
        c1.insert("a.bin".to_string(), vec![b'1'; 1000]);
        let mut c2 = HashMap::new();
        c2.insert("a.bin".to_string(), vec![b'2'; 1000]);
        state.commits.insert("c1".into(), c1);
        state.commits.insert("c2".into(), c2);
        state.refs.insert("main".into(), "c1".into());
        let server = start_hub(state);
        let config = config_for(&server, "");
        let parser = HuggingFaceParser::new(config.clone());
        let dir = tempfile::tempdir().unwrap();
        let options = TaskOptions {
            url: "https://huggingface.co/datasets/org/repo".into(),
            output_folder: dir.path().to_path_buf(),
            ..TaskOptions::default()
        };
        let mut task = parser.parse(&options).unwrap();
        server
            .state
            .lock()
            .unwrap()
            .refs
            .insert("main".into(), "c2".into());
        task.set_status(TaskStatus::Running);
        assert_eq!(
            task.run(RunHooks::default(), &config).unwrap(),
            RunOutcome::Completed
        );
        assert_eq!(
            fs::read(dir.path().join("a.bin")).unwrap(),
            vec![b'1'; 1000]
        );
    }

    #[test]
    fn selection_reset_and_pending_steps_follow_base_task_semantics() {
        let server = hub_with_files(&[("a.bin", b"a"), ("b.bin", b"bb")], false);
        let config = config_for(&server, "");
        let parser = HuggingFaceParser::new(config.clone());
        let options = TaskOptions {
            url: "https://huggingface.co/datasets/org/repo".into(),
            output_folder: PathBuf::from("/tmp/hf-select"),
            ..TaskOptions::default()
        };
        let mut task = parser.parse(&options).unwrap();
        assert_eq!(task.count_selected(), 2);
        assert_eq!(task.task.file_size, 3);
        task.set_selection(&[1]);
        assert_eq!(task.count_selected(), 1);
        assert_eq!(task.task.file_size, 2);
        task.set_status(TaskStatus::Running);
        let pending = task.pending_steps();
        assert_eq!(pending.len(), 1);
        assert_eq!(task.steps[pending[0]].base.base.file_index, Some(1));
        task.reset();
        assert_eq!(task.task.status, TaskStatus::Waiting);
        assert!(task
            .files
            .iter()
            .all(|file| !file.completed && file.downloaded_bytes == 0));
        assert!(task.task.completed_at == 0);
        assert!(task.task.should_seed);
    }

    #[test]
    fn empty_folder_selection_is_rejected() {
        let server = hub_with_files(&[("a.bin", b"a")], false);
        let config = config_for(&server, "");
        let parser = HuggingFaceParser::new(config);
        let options = TaskOptions {
            url: "https://huggingface.co/datasets/org/repo/tree/main/missing".into(),
            output_folder: PathBuf::from("/tmp/hf-missing"),
            ..TaskOptions::default()
        };
        let error = parser.parse(&options).unwrap_err();
        assert_eq!(error.message, "仓库 {repo} 中没有 {path}");
        assert_eq!(error.params.get("repo").unwrap(), "org/repo");
        assert_eq!(error.params.get("path").unwrap(), "missing");
    }
}
