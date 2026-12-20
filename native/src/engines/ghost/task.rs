//! 逐行移植自 Ghost Downloader 3 `app/models/task.py`。
//!
//! 保留了原版的状态优先级、文件选择、进度快照、占位文件和 `.ghd` 断点路径规则。
//! Python 的 dataclass 继承改成 Rust 的组合结构；异步执行器随后由 HTTP pack 模块补上。

use std::collections::{HashMap, HashSet};
use std::fmt;
use std::fs;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use serde_json::{json, Value};
use uuid::Uuid;

use super::filesystem::{delete_path, delete_placeholder, split_stem_ext, to_safe_filename};

const WEB_PAGE_SUFFIXES: &[&str] = &[".asp", ".aspx", ".cgi", ".jsp", ".php"];

/// 对应 `app/models/task.py::toScheme`：协议头至少两个字符（避免把 Windows 盘符当成协议）。
pub fn to_scheme(url: &str) -> String {
    let text = url.trim();
    let mut chars = text.char_indices();
    let Some((_, first)) = chars.next() else {
        return String::new();
    };
    if !first.is_ascii_alphabetic() {
        return String::new();
    }
    let mut end = first.len_utf8();
    let mut had_second = false;
    for (index, ch) in chars {
        if ch.is_ascii_alphanumeric() || matches!(ch, '+' | '.' | '-') {
            end = index + ch.len_utf8();
            had_second = true;
        } else {
            break;
        }
    }
    if !had_second || text[end..].chars().next() != Some(':') {
        return String::new();
    }
    text[..end].to_ascii_lowercase()
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TaskStatus {
    Waiting,
    Running,
    Paused,
    Completed,
    Failed,
}

impl TaskStatus {
    pub fn as_i32(self) -> i32 {
        match self {
            Self::Waiting => 1,
            Self::Running => 2,
            Self::Paused => 3,
            Self::Completed => 4,
            Self::Failed => 5,
        }
    }

    pub fn from_i32(value: i32) -> Option<Self> {
        match value {
            1 => Some(Self::Waiting),
            2 => Some(Self::Running),
            3 => Some(Self::Paused),
            4 => Some(Self::Completed),
            5 => Some(Self::Failed),
            _ => None,
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct TaskError {
    pub message: String,
    pub params: HashMap<String, String>,
}

impl TaskError {
    pub fn new(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
            params: HashMap::new(),
        }
    }

    pub fn with_param(mut self, key: impl Into<String>, value: impl ToString) -> Self {
        self.params.insert(key.into(), value.to_string());
        self
    }

    pub fn to_dict(&self) -> Value {
        json!({ "message": self.message, "params": self.params })
    }
}

impl fmt::Display for TaskError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let mut text = self.message.clone();
        for (key, value) in &self.params {
            text = text.replace(&format!("{{{key}}}"), value);
        }
        write!(f, "{text}")
    }
}

impl std::error::Error for TaskError {}

pub fn to_task_error(error: &dyn std::error::Error) -> TaskError {
    TaskError::new("发生了意外错误：{detail}").with_param("detail", error)
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RemoteFile {
    pub name: String,
    pub file_size: u64,
    pub can_use_range_requests: bool,
    pub last_modified: String,
    pub content_type: String,
}

impl RemoteFile {
    pub fn new(
        name: impl Into<String>,
        file_size: u64,
        can_use_range_requests: bool,
        last_modified: impl Into<String>,
        content_type: impl Into<String>,
    ) -> Self {
        Self {
            name: name.into(),
            file_size,
            can_use_range_requests,
            last_modified: last_modified.into(),
            content_type: content_type.into(),
        }
    }

    /// 与 Ghost 一样：有后缀且不是网页后缀时按后缀匹配，否则按 Content-Type 匹配。
    pub fn match_type(&self, suffixes: &HashSet<String>, content_types: &HashSet<String>) -> bool {
        let suffix = Path::new(&self.name)
            .extension()
            .map(|ext| format!(".{}", ext.to_string_lossy().to_lowercase()))
            .unwrap_or_default();
        if !suffix.is_empty() && !WEB_PAGE_SUFFIXES.contains(&suffix.as_str()) {
            return suffixes.contains(&suffix);
        }
        content_types.contains(&self.content_type)
    }
}

#[derive(Clone, Debug)]
pub struct TaskOptions {
    pub url: String,
    pub output_folder: PathBuf,
    pub headers: HashMap<String, String>,
    pub client_profile: String,
    pub user_agent: String,
    pub source_user_agent: String,
    pub subworker_count: u16,
    pub file: Option<RemoteFile>,
}

impl Default for TaskOptions {
    fn default() -> Self {
        Self {
            url: String::new(),
            output_folder: PathBuf::from("."),
            headers: HashMap::new(),
            client_profile: String::new(),
            user_agent: String::new(),
            source_user_agent: String::new(),
            subworker_count: 8,
            file: None,
        }
    }
}

impl TaskOptions {
    pub fn new(url: impl Into<String>) -> Self {
        Self {
            url: url.into(),
            ..Self::default()
        }
    }

    pub fn is_probed(&self) -> bool {
        self.file.is_some()
    }
}

/// Python 的 ResourceTaskOptions 继承 TaskOptions；Rust 用组合保留同一组字段。
#[derive(Clone, Debug)]
pub struct ResourceTaskOptions {
    pub base: TaskOptions,
    pub name: String,
    pub size: u64,
    pub can_use_range_requests: bool,
}

impl ResourceTaskOptions {
    pub fn new(base: TaskOptions) -> Self {
        Self {
            base,
            name: String::new(),
            size: 0,
            can_use_range_requests: false,
        }
    }
}

#[derive(Clone, Debug)]
pub struct PageTaskOptions {
    pub base: TaskOptions,
    pub page_url: String,
    pub page_title: String,
}

impl PageTaskOptions {
    pub fn new(base: TaskOptions) -> Self {
        Self {
            base,
            page_url: String::new(),
            page_title: String::new(),
        }
    }
}

#[derive(Clone, Debug)]
pub struct MergeTaskOptions {
    pub base: TaskOptions,
    pub video: Option<ResourceTaskOptions>,
    pub audio: Option<ResourceTaskOptions>,
}

impl MergeTaskOptions {
    pub fn new(base: TaskOptions) -> Self {
        Self {
            base,
            video: None,
            audio: None,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TaskFile {
    pub index: i32,
    pub relative_path: String,
    pub size: u64,
    pub selected: bool,
    pub downloaded_bytes: u64,
    pub completed: bool,
}

impl TaskFile {
    pub fn new(index: i32, relative_path: impl Into<String>, size: u64, selected: bool) -> Self {
        Self {
            index,
            relative_path: relative_path.into(),
            size,
            selected,
            downloaded_bytes: 0,
            completed: false,
        }
    }
}

#[derive(Clone, Debug)]
pub struct TaskStep {
    pub step_index: i32,
    pub file_index: Option<i32>,
    pub step_id: String,
    pub status: TaskStatus,
    pub progress: f64,
    pub received_bytes: u64,
    pub speed: u64,
    pub error: Option<TaskError>,
    pub can_pause: bool,
    pub output_path: String,
}

impl TaskStep {
    pub fn new(step_index: i32) -> Self {
        Self {
            step_index,
            file_index: None,
            step_id: format!("stp_{}", Uuid::new_v4().simple()),
            status: TaskStatus::Waiting,
            progress: 0.0,
            received_bytes: 0,
            speed: 0,
            error: None,
            can_pause: true,
            output_path: String::new(),
        }
    }

    pub fn set_status(&mut self, status: TaskStatus) {
        self.status = status;
        match status {
            TaskStatus::Completed => {
                self.progress = 100.0;
                self.speed = 0;
                self.error = None;
            }
            TaskStatus::Waiting | TaskStatus::Paused => {
                self.speed = 0;
                self.error = None;
            }
            TaskStatus::Failed => {
                self.speed = 0;
            }
            TaskStatus::Running => {}
        }
    }

    pub fn set_error(&mut self, error: TaskError) {
        self.error = Some(error);
        self.status = TaskStatus::Failed;
        self.speed = 0;
    }

    pub fn reset(&mut self) {
        self.status = TaskStatus::Waiting;
        self.progress = 0.0;
        self.received_bytes = 0;
        self.speed = 0;
        self.error = None;
    }

    pub fn output_path(&self) -> PathBuf {
        if self.output_path.is_empty() {
            PathBuf::new()
        } else {
            PathBuf::from(&self.output_path)
        }
    }
}

#[derive(Clone, Debug)]
pub struct Task {
    pub name: String,
    pub url: String,
    pub pack_id: String,
    pub task_id: String,
    pub status: TaskStatus,
    pub steps: Vec<TaskStep>,
    pub created_at: i64,
    pub completed_at: i64,
    pub output_folder: PathBuf,
    pub file_size: u64,
    pub files: Option<Vec<TaskFile>>,
    pub category: Option<String>,
    pub should_seed: bool,
    pub checksums: HashMap<String, String>,
    pub is_seeding: bool,
    pub has_output_file: bool,
}

impl Task {
    pub fn new(
        name: impl Into<String>,
        url: impl Into<String>,
        pack_id: impl Into<String>,
    ) -> Self {
        let mut task = Self {
            name: to_safe_filename(&name.into(), "download", 200),
            url: url.into(),
            pack_id: pack_id.into(),
            task_id: format!("tsk_{}", Uuid::new_v4().simple()),
            status: TaskStatus::Waiting,
            steps: Vec::new(),
            created_at: now_seconds(),
            completed_at: 0,
            output_folder: PathBuf::from("."),
            file_size: 0,
            files: None,
            category: None,
            should_seed: false,
            checksums: HashMap::new(),
            is_seeding: false,
            has_output_file: true,
        };
        task.update_status();
        task
    }

    pub fn output_path(&self) -> PathBuf {
        self.output_folder.join(&self.name)
    }

    pub fn is_output_folder(&self) -> bool {
        self.files
            .as_ref()
            .map(|files| files.len() > 1)
            .unwrap_or(false)
    }

    pub fn to_file_path(&self, file_index: Option<i32>) -> PathBuf {
        if self.is_output_folder() {
            if let (Some(files), Some(index)) = (self.files.as_ref(), file_index) {
                if let Some(file) = files.iter().find(|file| file.index == index) {
                    return PathBuf::from(&self.output_path()).join(&file.relative_path);
                }
            }
        }
        self.output_path()
    }

    pub fn to_display_path(&self, file: &TaskFile) -> String {
        file.relative_path.clone()
    }

    pub fn to_side_path(&self, file_index: Option<i32>, suffix: &str) -> PathBuf {
        let path = self.to_file_path(file_index);
        let is_folder = self.is_output_folder() && path == self.output_path();
        let file_name = path
            .file_name()
            .map(|name| name.to_string_lossy().to_string())
            .unwrap_or_default();
        let stem = if is_folder {
            file_name.clone()
        } else {
            split_stem_ext(&file_name).0
        };
        path.with_file_name(format!("{stem}.{suffix}"))
    }

    pub fn part_path(&self) -> PathBuf {
        PathBuf::from(format!("{}.ghd", self.output_path().display()))
    }

    pub fn placeholder_paths(&self) -> Vec<PathBuf> {
        if !self.has_output_file {
            return Vec::new();
        }
        let output = self.output_path();
        let mut paths = vec![output.clone()];
        for step in &self.steps {
            if self.is_output_folder() && step.file_index.is_some() {
                continue;
            }
            if step.output_path.is_empty() {
                continue;
            }
            let path = PathBuf::from(&step.output_path);
            if path.parent() == Some(self.output_folder.as_path()) && !paths.contains(&path) {
                paths.push(path);
            }
        }
        paths
    }

    pub fn placeholder_paths_at(&self, output_folder: &Path, name: &str) -> Vec<PathBuf> {
        let mut clone = self.clone();
        clone.output_folder = output_folder.to_path_buf();
        clone.name = name.to_string();
        clone.placeholder_paths()
    }

    pub fn can_pause(&self) -> bool {
        for step in &self.steps {
            if step.status == TaskStatus::Running {
                return step.can_pause;
            }
        }
        true
    }

    pub fn last_error(&self) -> Option<&TaskError> {
        self.steps
            .iter()
            .rev()
            .find(|step| step.status == TaskStatus::Failed && step.error.is_some())
            .and_then(|step| step.error.as_ref())
            .or_else(|| self.steps.iter().rev().find_map(|step| step.error.as_ref()))
    }

    pub fn set_name(&mut self, name: &str) {
        self.name = to_safe_filename(name, &self.name.clone(), 200);
    }

    /// Python 版会遍历 steps 调 setOptions；当前步骤还没有额外选项，保留入口。
    pub fn set_options(&mut self, output_folder: Option<&Path>, category: Option<Option<String>>) {
        if let Some(folder) = output_folder {
            self.output_folder = folder.to_path_buf();
        }
        if let Some(value) = category {
            self.category = value;
        }
    }

    pub fn selected_indexes(&self) -> HashSet<i32> {
        self.files
            .as_ref()
            .map(|files| {
                files
                    .iter()
                    .filter(|file| file.selected)
                    .map(|file| file.index)
                    .collect()
            })
            .unwrap_or_default()
    }

    pub fn is_step_selected(&self, step: &TaskStep, selected: &HashSet<i32>) -> bool {
        self.files.is_none()
            || step.file_index.is_none()
            || selected.contains(&step.file_index.unwrap())
    }

    fn update_files_from_steps(&mut self) {
        if self.files.is_none() {
            return;
        }
        let mut received: HashMap<i32, u64> = HashMap::new();
        let mut completed: HashMap<i32, bool> = HashMap::new();
        for step in &self.steps {
            if let Some(index) = step.file_index {
                *received.entry(index).or_default() += step.received_bytes;
                let value = completed.entry(index).or_insert(true);
                *value = *value && step.status == TaskStatus::Completed;
            }
        }
        if let Some(files) = self.files.as_mut() {
            for file in files {
                if let Some(value) = received.get(&file.index) {
                    file.downloaded_bytes = *value;
                    file.completed = *completed.get(&file.index).unwrap_or(&false);
                }
            }
        }
    }

    pub fn current_snapshot(&self) -> (f64, u64, u64) {
        let selected = self.selected_indexes();
        let steps: Vec<&TaskStep> = self
            .steps
            .iter()
            .filter(|step| self.is_step_selected(step, &selected))
            .collect();
        if steps.is_empty() {
            return (0.0, 0, 0);
        }
        let progress: f64 = steps.iter().map(|step| step.progress).sum();
        let speed: u64 = steps.iter().map(|step| step.speed).sum();
        let received: u64 = steps.iter().map(|step| step.received_bytes).sum();
        (progress / steps.len() as f64, speed, received)
    }

    /// 状态优先级与 Ghost 完全一致：失败 > 全部完成 > 有运行 > 全部暂停/完成 > 等待。
    pub fn update_status(&mut self) -> TaskStatus {
        self.update_files_from_steps();
        let selected = self.selected_indexes();
        let statuses: Vec<TaskStatus> = self
            .steps
            .iter()
            .filter(|step| self.is_step_selected(step, &selected))
            .map(|step| step.status)
            .collect();
        if statuses.is_empty() {
            return self.status;
        }
        let next = if statuses.iter().any(|status| *status == TaskStatus::Failed) {
            TaskStatus::Failed
        } else if statuses
            .iter()
            .all(|status| *status == TaskStatus::Completed)
        {
            if self.completed_at == 0 {
                self.completed_at = now_seconds();
            }
            if self.file_size == 0 {
                let (_, _, received) = self.current_snapshot();
                if received > 0 {
                    self.file_size = received;
                }
            }
            TaskStatus::Completed
        } else if statuses.iter().any(|status| *status == TaskStatus::Running) {
            TaskStatus::Running
        } else if statuses
            .iter()
            .all(|status| matches!(status, TaskStatus::Paused | TaskStatus::Completed))
        {
            TaskStatus::Paused
        } else {
            TaskStatus::Waiting
        };
        self.status = next;
        next
    }

    pub fn set_status(&mut self, status: TaskStatus) -> TaskStatus {
        let has_files = self.files.is_some();
        let selected = self.selected_indexes();
        for step in &mut self.steps {
            if has_files
                && step.file_index.is_some()
                && !selected.contains(&step.file_index.unwrap())
            {
                continue;
            }
            if step.status == TaskStatus::Completed {
                continue;
            }
            if matches!(status, TaskStatus::Waiting | TaskStatus::Running)
                && step.status == TaskStatus::Failed
            {
                step.status = TaskStatus::Waiting;
                step.progress = 0.0;
                step.received_bytes = 0;
                step.speed = 0;
                step.error = None;
            }
            step.status = status;
            step.speed = 0;
            if status == TaskStatus::Completed {
                step.progress = 100.0;
                step.error = None;
            } else if matches!(status, TaskStatus::Waiting | TaskStatus::Paused) {
                step.error = None;
            }
        }
        self.update_status()
    }

    pub fn reset(&mut self) -> TaskStatus {
        self.completed_at = 0;
        self.should_seed = true;
        self.checksums.clear();
        for step in &mut self.steps {
            step.status = TaskStatus::Waiting;
            step.progress = 0.0;
            step.received_bytes = 0;
            step.speed = 0;
            step.error = None;
        }
        self.update_status()
    }

    pub fn add_step(&mut self, step: TaskStep) {
        self.steps.push(step);
        self.update_status();
    }

    pub fn remove_step(&mut self, step_id: &str) {
        self.steps.retain(|step| step.step_id != step_id);
        self.update_status();
    }

    pub fn set_selection(&mut self, selected_indexes: &[i32]) {
        let selected: HashSet<i32> = selected_indexes.iter().copied().collect();
        let mut total_size = 0;
        if let Some(files) = self.files.as_mut() {
            for file in files.iter_mut() {
                file.selected = selected.contains(&file.index);
            }
            total_size = files
                .iter()
                .filter(|file| file.selected)
                .map(|file| file.size)
                .sum();
        }
        self.file_size = total_size;
        self.update_status();
    }

    pub fn pending_steps(&self) -> Vec<&TaskStep> {
        if self.status != TaskStatus::Running {
            return Vec::new();
        }
        let selected = self.selected_indexes();
        let mut steps: Vec<&TaskStep> = self.steps.iter().collect();
        steps.sort_by_key(|step| step.step_index);
        steps
            .into_iter()
            .filter(|step| self.is_step_selected(step, &selected))
            .filter(|step| step.status != TaskStatus::Completed)
            .collect()
    }

    pub fn delete_files(&self) {
        for path in self.placeholder_paths() {
            if path.is_dir() {
                if let Ok(entries) = fs::read_dir(&path) {
                    for entry in entries.flatten() {
                        delete_path(&entry.path());
                    }
                }
            } else if path.is_file() {
                let _ = fs::write(&path, []);
            }
            let _ = fs::remove_file(PathBuf::from(format!("{}.ghd", path.display())));
        }
    }

    pub fn delete_placeholders(&self) {
        for step in &self.steps {
            if !step.output_path.is_empty() {
                let _ = fs::remove_file(format!("{}.ghd", step.output_path));
            }
        }
        for path in self.placeholder_paths() {
            delete_placeholder(&path);
            let _ = fs::remove_file(format!("{}.ghd", path.display()));
        }
    }

    /// 模型层 relink；HTTP 执行步骤的完整切换见 `pack.rs::BuiltHttpTask::relink`。
    pub fn relink(&mut self, new_task: &Task) -> Result<(), TaskError> {
        if !matches!(
            new_task.pack_id.as_str(),
            "http" | "github" | "zip" | "ffmpeg"
        ) {
            return Err(TaskError::new("该链接不能用于更换"));
        }
        let old = self
            .steps
            .first()
            .cloned()
            .ok_or_else(|| TaskError::new("该链接不能用于更换"))?;
        let new = new_task
            .steps
            .first()
            .cloned()
            .ok_or_else(|| TaskError::new("该链接不能用于更换"))?;
        if !new.can_pause {
            return Err(TaskError::new("该链接不能用于更换"));
        }
        if self.file_size == 0 || new_task.file_size != self.file_size {
            return Err(TaskError::new("新链接的内容与原任务不同，请重新添加任务"));
        }
        let mut new = new;
        new.status = if matches!(old.status, TaskStatus::Running | TaskStatus::Failed) {
            TaskStatus::Paused
        } else {
            old.status
        };
        new.progress = old.progress;
        new.received_bytes = old.received_bytes;
        new.speed = 0;
        if new.status == TaskStatus::Paused {
            new.error = None;
        }
        self.url = new_task.url.clone();
        self.pack_id = if new_task.pack_id == "github" {
            "github".to_string()
        } else {
            "http".to_string()
        };
        self.steps[0] = new;
        self.update_status();
        Ok(())
    }
}

pub(crate) fn now_seconds() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn step(index: i32, status: TaskStatus) -> TaskStep {
        let mut value = TaskStep::new(index);
        value.status = status;
        value
    }

    #[test]
    fn status_priority_matches_ghost() {
        let mut task = Task::new("demo.bin", "https://example.com/demo.bin", "http");
        task.add_step(step(0, TaskStatus::Running));
        assert_eq!(task.update_status(), TaskStatus::Running);
        task.steps[0].set_status(TaskStatus::Completed);
        assert_eq!(task.update_status(), TaskStatus::Completed);
        task.add_step(step(1, TaskStatus::Completed));
        assert_eq!(task.update_status(), TaskStatus::Completed);
        task.steps[1].set_status(TaskStatus::Failed);
        assert_eq!(task.update_status(), TaskStatus::Failed);
    }

    #[test]
    fn selection_controls_size_and_snapshot() {
        let mut task = Task::new("folder", "https://example.com/", "http");
        task.files = Some(vec![
            TaskFile::new(0, "a.bin", 100, true),
            TaskFile::new(1, "b.bin", 200, false),
        ]);
        task.add_step(step(0, TaskStatus::Waiting));
        assert_eq!(task.file_size, 0);
        task.set_selection(&[0]);
        assert_eq!(task.file_size, 100);
        task.steps[0].progress = 50.0;
        let (progress, _, received) = task.current_snapshot();
        assert_eq!(progress, 50.0);
        assert_eq!(received, 0);
    }

    #[test]
    fn model_relink_updates_url_pack_and_status() {
        let mut task = Task::new("old.bin", "https://old.example/a.bin", "http");
        task.file_size = 1000;
        let mut old_step = step(1, TaskStatus::Failed);
        old_step.progress = 35.0;
        old_step.received_bytes = 350;
        task.add_step(old_step);
        let mut new_task = Task::new("new.bin", "https://new.example/a.bin", "github");
        new_task.file_size = 1000;
        let mut new_step = step(1, TaskStatus::Waiting);
        new_step.can_pause = true;
        new_task.add_step(new_step);
        task.relink(&new_task).unwrap();
        assert_eq!(task.url, "https://new.example/a.bin");
        assert_eq!(task.pack_id, "github");
        assert_eq!(task.steps[0].status, TaskStatus::Paused);
        assert_eq!(task.steps[0].progress, 35.0);
        assert_eq!(task.steps[0].received_bytes, 350);
        assert_eq!(task.status, TaskStatus::Paused);
    }

    #[test]
    fn model_relink_rejects_other_file_and_unsupported_pack() {
        let mut task = Task::new("old.bin", "https://old.example/a.bin", "http");
        task.file_size = 1000;
        task.add_step(step(1, TaskStatus::Waiting));
        let mut other = Task::new("other.bin", "https://new.example/a.bin", "http");
        other.file_size = 999;
        other.add_step(step(1, TaskStatus::Waiting));
        assert_eq!(
            task.relink(&other).unwrap_err().message,
            "新链接的内容与原任务不同，请重新添加任务"
        );
        let mut ftp = Task::new("ftp.bin", "ftp://example.com/a", "ftp");
        ftp.file_size = 1000;
        ftp.add_step(step(1, TaskStatus::Waiting));
        assert_eq!(task.relink(&ftp).unwrap_err().message, "该链接不能用于更换");
    }

    #[test]
    fn side_path_keeps_compound_extension() {
        let mut task = Task::new("movie.tar.gz", "https://example.com/movie.tar.gz", "http");
        task.output_folder = PathBuf::from("/downloads");
        assert_eq!(
            task.part_path(),
            PathBuf::from("/downloads/movie.tar.gz.ghd")
        );
        assert_eq!(
            task.to_side_path(None, "ghd"),
            PathBuf::from("/downloads/movie.ghd")
        );
    }
}
