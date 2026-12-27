//! 逐行移植自 Ghost Downloader 3 `app/services/browser_service.py` 的协议与数据模型层：
//! WebSocket 协议 v2 消息（hello/hello_ack/pair_request/pair_result/subscribe_tasks/
//! task_snapshot/create_task/create_task_result/task_action/task_action_result/reload/error）、
//! 配对会话状态机、`toResourceTaskOptions`/`toTaskOptions`/`toTaskSummary`、CRX 扩展解包。
//!
//! 传输层（WebSocket 监听）由宿主应用提供：本模块只输出 `BrowserEvent::Send/Close`
//! 与 `BrowserCommand`，不绑定具体网络实现，便于单元测试与 FFI 复用。
//!
//! 上游：https://github.com/XiaoYouChR/Ghost-Downloader-3 （GPL-3.0）
//! 与本体一致按 AGPL-3.0-or-later 兼容方式移植，保留上游版权。

use std::collections::{BTreeMap, HashMap};
use std::io::{Cursor, Read};
use std::path::{Path, PathBuf};

use base64::Engine as _;
use serde_json::{json, Map, Value};

use super::task::TaskStatus;

pub const PROTOCOL_VERSION: i64 = 2;
pub const CANDIDATE_PORTS: &[u16] = &[14370, 24370, 34370, 44370, 38370];
pub const VERSION: &str = "4.6.6";
pub const LATEST_EXTENSION_VERSION: &str = "2.4.1";

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BrowserClientSession {
    pub session_id: u64,
    pub peer_address: String,
    pub is_authenticated: bool,
    pub is_subscribed_to_tasks: bool,
    pub last_snapshot: Option<String>,
    pub extension_version: String,
    pub install_type: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PairRequest {
    pub request_id: String,
    pub peer_address: String,
    pub extension_version: String,
    pub client_kind: String,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MessageType {
    Error,
    Hello,
    HelloAck,
    PairRequest,
    PairResult,
    SubscribeTasks,
    TaskSnapshot,
    CreateTask,
    CreateTaskResult,
    TaskAction,
    TaskActionResult,
    Reload,
}

impl MessageType {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Error => "error",
            Self::Hello => "hello",
            Self::HelloAck => "hello_ack",
            Self::PairRequest => "pair_request",
            Self::PairResult => "pair_result",
            Self::SubscribeTasks => "subscribe_tasks",
            Self::TaskSnapshot => "task_snapshot",
            Self::CreateTask => "create_task",
            Self::CreateTaskResult => "create_task_result",
            Self::TaskAction => "task_action",
            Self::TaskActionResult => "task_action_result",
            Self::Reload => "reload",
        }
    }

    pub fn parse(value: &str) -> Option<Self> {
        Some(match value {
            "error" => Self::Error,
            "hello" => Self::Hello,
            "hello_ack" => Self::HelloAck,
            "pair_request" => Self::PairRequest,
            "pair_result" => Self::PairResult,
            "subscribe_tasks" => Self::SubscribeTasks,
            "task_snapshot" => Self::TaskSnapshot,
            "create_task" => Self::CreateTask,
            "create_task_result" => Self::CreateTaskResult,
            "task_action" => Self::TaskAction,
            "task_action_result" => Self::TaskActionResult,
            "reload" => Self::Reload,
            _ => return None,
        })
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ErrorCode {
    BadRequest,
    ProtocolMismatch,
    Unauthorized,
}

impl ErrorCode {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::BadRequest => "bad_request",
            Self::ProtocolMismatch => "protocol_mismatch",
            Self::Unauthorized => "unauthorized",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TaskAction {
    TogglePause,
    Cancel,
    Remove,
    Redownload,
    OpenFile,
    OpenFolder,
}

impl TaskAction {
    pub const ALL: &'static [TaskAction] = &[
        Self::TogglePause,
        Self::Cancel,
        Self::Remove,
        Self::Redownload,
        Self::OpenFile,
        Self::OpenFolder,
    ];

    pub fn as_str(self) -> &'static str {
        match self {
            Self::TogglePause => "toggle_pause",
            Self::Cancel => "cancel",
            Self::Remove => "remove",
            Self::Redownload => "redownload",
            Self::OpenFile => "open_file",
            Self::OpenFolder => "open_folder",
        }
    }

    pub fn parse(value: &str) -> Option<Self> {
        Some(match value {
            "toggle_pause" => Self::TogglePause,
            "cancel" => Self::Cancel,
            "remove" => Self::Remove,
            "redownload" => Self::Redownload,
            "open_file" => Self::OpenFile,
            "open_folder" => Self::OpenFolder,
            _ => return None,
        })
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TaskSource {
    Download,
    Resource,
    ResourceMerge,
    PageMedia,
}

impl TaskSource {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Download => "download",
            Self::Resource => "resource",
            Self::ResourceMerge => "resource_merge",
            Self::PageMedia => "page_media",
        }
    }

    pub fn parse(value: &str) -> Option<Self> {
        Some(match value {
            "download" => Self::Download,
            "resource" => Self::Resource,
            "resource_merge" => Self::ResourceMerge,
            "page_media" => Self::PageMedia,
            _ => return None,
        })
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CreateTaskStatus {
    Created,
    Drafted,
    Rejected,
}

impl CreateTaskStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Created => "created",
            Self::Drafted => "drafted",
            Self::Rejected => "rejected",
        }
    }
}

/// 对应 `browser_service.py::toStr`。
pub fn to_str(data: &Map<String, Value>, key: &str, default: &str) -> String {
    data.get(key)
        .and_then(Value::as_str)
        .map(str::to_string)
        .unwrap_or_else(|| default.to_string())
}

/// 对应 `browser_service.py::toInt`：只接受正整数（`bool` 不是 int）。
pub fn to_int(data: &Map<String, Value>, key: &str, default: i64) -> i64 {
    data.get(key)
        .and_then(Value::as_i64)
        .filter(|value| *value > 0)
        .unwrap_or(default)
}

fn headers_object(resource: &Map<String, Value>) -> HashMap<String, String> {
    resource
        .get("headers")
        .and_then(Value::as_object)
        .map(|map| {
            map.iter()
                .filter_map(|(key, value)| {
                    value.as_str().map(|text| (key.clone(), text.to_string()))
                })
                .collect()
        })
        .unwrap_or_default()
}

/// 对应 `ResourceTaskOptions`。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ResourceTaskOptions {
    pub url: String,
    pub name: String,
    pub size: i64,
    pub can_use_range_requests: bool,
    pub headers: HashMap<String, String>,
    pub source_user_agent: String,
}

/// 对应 `toResourceTaskOptions(resource)`。
pub fn to_resource_task_options(resource: &Map<String, Value>) -> ResourceTaskOptions {
    let headers = headers_object(resource);
    ResourceTaskOptions {
        url: to_str(resource, "url", ""),
        name: to_str(resource, "filename", ""),
        size: to_int(resource, "size", 0),
        can_use_range_requests: resource
            .get("supportsRange")
            .map(|value| match value {
                Value::Bool(flag) => *flag,
                Value::Null => false,
                Value::Number(number) => number.as_f64().map(|n| n != 0.0).unwrap_or(false),
                Value::String(text) => !text.is_empty(),
                Value::Array(items) => !items.is_empty(),
                Value::Object(map) => !map.is_empty(),
            })
            .unwrap_or(false),
        source_user_agent: headers
            .iter()
            .find(|(key, _)| key.eq_ignore_ascii_case("user-agent"))
            .map(|(_, value)| value.clone())
            .unwrap_or_default(),
        headers,
    }
}

/// 对应 `MergeTaskOptions` 中浏览器侧构造的部分。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MergeTaskOptions {
    pub url: String,
    pub output_folder: PathBuf,
    pub video: Option<ResourceTaskOptions>,
    pub audio: Option<ResourceTaskOptions>,
}

/// 对应 `PageTaskOptions`。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PageTaskOptions {
    pub url: String,
    pub output_folder: PathBuf,
    pub page_url: String,
    pub page_title: String,
    pub headers: HashMap<String, String>,
    pub source_user_agent: String,
}

/// 对应普通 `ResourceTaskOptions` 带输出目录/分块数（`replace(...)` 的结果）。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ResourceDownloadOptions {
    pub resource: ResourceTaskOptions,
    pub output_folder: PathBuf,
    pub subworker_count: i64,
}

/// 对应 `toTaskOptions` 的返回类型。
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum BrowserTaskOptions {
    Resource(ResourceDownloadOptions),
    Merge(MergeTaskOptions),
    PageMedia(PageTaskOptions),
    Download(ResourceDownloadOptions),
}

/// 对应 `toTaskOptions(source, payload)`。
pub fn to_task_options(
    source: TaskSource,
    payload: &Map<String, Value>,
    default_output_folder: &Path,
    default_pre_block_num: i64,
) -> Result<BrowserTaskOptions, String> {
    let raw_path = payload
        .get("path")
        .and_then(Value::as_str)
        .filter(|value| !value.is_empty());
    let output_folder = raw_path
        .map(PathBuf::from)
        .unwrap_or_else(|| default_output_folder.to_path_buf());
    match source {
        TaskSource::ResourceMerge => {
            let resources = payload
                .get("resources")
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default();
            let to_resource = |index: usize| -> Option<ResourceTaskOptions> {
                resources
                    .get(index)
                    .and_then(Value::as_object)
                    .map(to_resource_task_options)
            };
            let video = to_resource(0);
            let audio = to_resource(1);
            Ok(BrowserTaskOptions::Merge(MergeTaskOptions {
                url: video
                    .as_ref()
                    .map(|item| item.url.clone())
                    .unwrap_or_default(),
                output_folder,
                video,
                audio,
            }))
        }
        TaskSource::PageMedia => {
            let headers = headers_object(payload);
            let source_user_agent = headers
                .iter()
                .find(|(key, _)| key.eq_ignore_ascii_case("user-agent"))
                .map(|(_, value)| value.clone())
                .unwrap_or_default();
            Ok(BrowserTaskOptions::PageMedia(PageTaskOptions {
                url: to_str(payload, "url", ""),
                output_folder,
                page_url: to_str(payload, "pageUrl", ""),
                page_title: to_str(payload, "pageTitle", ""),
                headers,
                source_user_agent,
            }))
        }
        TaskSource::Resource | TaskSource::Download => {
            let options = ResourceDownloadOptions {
                resource: to_resource_task_options(payload),
                output_folder,
                subworker_count: to_int(payload, "preBlockNum", default_pre_block_num),
            };
            Ok(if source == TaskSource::Resource {
                BrowserTaskOptions::Resource(options)
            } else {
                BrowserTaskOptions::Download(options)
            })
        }
    }
}

/// 对应 `toTaskSummary` 的输入。
#[derive(Clone, Debug, PartialEq)]
pub struct TaskSummaryInput {
    pub task_id: String,
    pub name: String,
    pub status: TaskStatus,
    pub progress: f64,
    pub speed: u64,
    pub received_bytes: u64,
    pub file_size: u64,
    pub created_at: i64,
    pub can_pause: bool,
    pub output_path: PathBuf,
    pub pack_id: String,
}

fn status_name(status: TaskStatus) -> &'static str {
    match status {
        TaskStatus::Waiting => "waiting",
        TaskStatus::Running => "running",
        TaskStatus::Paused => "paused",
        TaskStatus::Completed => "completed",
        TaskStatus::Failed => "failed",
    }
}

/// 对应 `round(progress, 2)`（Python 银行家舍入；这里按 `format!("{:.2}")` 的
/// 最近偶数舍入语义实现，避免常见值的 2.675 边界偏差）。
fn round2(value: f64) -> f64 {
    format!("{value:.2}").parse::<f64>().unwrap_or(value)
}

/// 对应 `toTaskSummary(task)`。
pub fn to_task_summary(task: &TaskSummaryInput) -> Value {
    let can_open_file =
        task.output_path.exists() || std::fs::symlink_metadata(&task.output_path).is_ok();
    let can_open_folder = task
        .output_path
        .parent()
        .map(|parent| parent.exists() || std::fs::symlink_metadata(parent).is_ok())
        .unwrap_or(false);
    let file_ext = task
        .output_path
        .extension()
        .map(|ext| ext.to_string_lossy().to_lowercase())
        .unwrap_or_default();
    json!({
        "taskId": task.task_id,
        "name": task.name,
        "status": status_name(task.status),
        "progress": round2(task.progress),
        "receivedBytes": task.received_bytes,
        "fileSize": task.file_size,
        "speed": task.speed,
        "createdAt": task.created_at,
        "canPause": task.can_pause,
        "canOpenFile": can_open_file,
        "canOpenFolder": can_open_folder,
        "fileExt": file_ext,
        "packName": task.pack_id,
    })
}

/// 生成 `token_urlsafe(16)` 等价令牌（16 随机字节 → base64url 无填充 22 字符）。
pub fn generate_pair_token() -> String {
    let mut bytes = [0u8; 16];
    let _ = getrandom::getrandom(&mut bytes);
    base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(bytes)
}

/// 协议核心向外发出的动作（由宿主写入对应 WebSocket 连接）。
#[derive(Clone, Debug, PartialEq)]
pub enum BrowserEvent {
    Send { session_id: u64, payload: Value },
    Close { session_id: u64 },
    ProtocolMismatched,
    ConnectionChanged,
    PairRequestChanged(Option<PairRequest>),
    ExtensionReloadRequested { session_id: u64 },
    ExtensionUpdated(String),
}

/// 宿主需要执行的业务动作（解析任务 / 任务操作）。
#[derive(Clone, Debug, PartialEq)]
pub enum BrowserCommand {
    ParseTask {
        session_id: u64,
        request_id: String,
        source: TaskSource,
        options: BrowserTaskOptions,
        title: String,
        draft: Option<bool>,
        decryption_keys: Vec<Value>,
    },
    TaskAction {
        session_id: u64,
        request_id: String,
        task_id: String,
        action: TaskAction,
    },
}

/// `handle_message` 的返回值。
#[derive(Clone, Debug, Default, PartialEq)]
pub struct BrowserHandleResult {
    pub events: Vec<BrowserEvent>,
    pub command: Option<BrowserCommand>,
}

/// 浏览器扩展配对服务协议核心状态机。
#[derive(Clone, Debug)]
pub struct BrowserService {
    pub pair_token: String,
    pub pair_request: Option<PairRequest>,
    pub pair_session_id: Option<u64>,
    pub is_snapshot_pending: bool,
    pub is_updating_extension: bool,
    sessions: BTreeMap<u64, BrowserClientSession>,
    next_session_id: u64,
    issued_token: bool,
}

impl BrowserService {
    pub fn new(pair_token: impl Into<String>) -> Self {
        let token = pair_token.into();
        let mut service = Self {
            pair_token: token.clone(),
            pair_request: None,
            pair_session_id: None,
            is_snapshot_pending: false,
            is_updating_extension: false,
            sessions: BTreeMap::new(),
            next_session_id: 1,
            issued_token: !token.is_empty(),
        };
        if service.pair_token.is_empty() {
            service.pair_token = generate_pair_token();
        }
        service
    }

    /// 对应 `__init__` 中 `if not cfg.browserExtensionPairToken.value: token_urlsafe(16)`：
    /// 首次未持久化时由调用方写回配置。
    pub fn take_issued_token(&mut self) -> Option<String> {
        if self.issued_token {
            None
        } else {
            self.issued_token = true;
            Some(self.pair_token.clone())
        }
    }

    pub fn on_connected(&mut self, peer_address: impl Into<String>) -> u64 {
        let session_id = self.next_session_id;
        self.next_session_id += 1;
        self.sessions.insert(
            session_id,
            BrowserClientSession {
                session_id,
                peer_address: peer_address.into(),
                is_authenticated: false,
                is_subscribed_to_tasks: false,
                last_snapshot: None,
                extension_version: String::new(),
                install_type: String::new(),
            },
        );
        session_id
    }

    /// 对应 `_onDisconnected`。
    pub fn on_disconnected(&mut self, session_id: u64) -> Vec<BrowserEvent> {
        let mut events = Vec::new();
        let Some(session) = self.sessions.remove(&session_id) else {
            return events;
        };
        if self.pair_session_id == Some(session_id) {
            self.set_pair_request(None, None, &mut events);
        }
        if session.is_authenticated {
            events.push(BrowserEvent::ConnectionChanged);
        }
        events
    }

    pub fn connection_summary(&self) -> (String, String) {
        for session in self.sessions.values() {
            if session.is_authenticated {
                return (
                    session.install_type.clone(),
                    session.extension_version.clone(),
                );
            }
        }
        (String::new(), String::new())
    }

    fn send(&self, session_id: u64, payload: Value, events: &mut Vec<BrowserEvent>) {
        events.push(BrowserEvent::Send {
            session_id,
            payload,
        });
    }

    fn close(&self, session_id: u64, events: &mut Vec<BrowserEvent>) {
        events.push(BrowserEvent::Close { session_id });
    }

    fn set_pair_request(
        &mut self,
        request: Option<PairRequest>,
        session_id: Option<u64>,
        events: &mut Vec<BrowserEvent>,
    ) {
        self.pair_request = request.clone();
        self.pair_session_id = session_id;
        events.push(BrowserEvent::PairRequestChanged(request));
    }

    /// 对应 `_sendError`。
    pub fn send_error(
        &self,
        session_id: u64,
        message: &str,
        request_id: Option<&str>,
        code: ErrorCode,
        events: &mut Vec<BrowserEvent>,
    ) {
        let mut payload = Map::new();
        payload.insert("type".into(), json!(MessageType::Error.as_str()));
        payload.insert("message".into(), json!(message));
        payload.insert("code".into(), json!(code.as_str()));
        if let Some(request_id) = request_id.filter(|value| !value.is_empty()) {
            payload.insert("requestId".into(), json!(request_id));
        }
        self.send(session_id, Value::Object(payload), events);
    }

    /// 对应 `_sendResult`。
    pub fn send_result(
        &self,
        session_id: u64,
        message_type: MessageType,
        request_id: &str,
        ok: bool,
        message: &str,
        task_id: &str,
        events: &mut Vec<BrowserEvent>,
    ) {
        let mut payload = Map::new();
        payload.insert("type".into(), json!(message_type.as_str()));
        payload.insert("requestId".into(), json!(request_id));
        payload.insert("ok".into(), json!(ok));
        if !message.is_empty() {
            payload.insert("message".into(), json!(message));
        }
        if !task_id.is_empty() {
            payload.insert("taskId".into(), json!(task_id));
        }
        self.send(session_id, Value::Object(payload), events);
    }

    /// 对应 `_sendCreateTaskResult`。
    pub fn send_create_task_result(
        &self,
        session_id: u64,
        request_id: &str,
        status: CreateTaskStatus,
        task_id: &str,
        message: &str,
        events: &mut Vec<BrowserEvent>,
    ) {
        let mut payload = Map::new();
        payload.insert("type".into(), json!(MessageType::CreateTaskResult.as_str()));
        payload.insert("requestId".into(), json!(request_id));
        payload.insert("status".into(), json!(status.as_str()));
        if !task_id.is_empty() {
            payload.insert("taskId".into(), json!(task_id));
        }
        if !message.is_empty() {
            payload.insert("message".into(), json!(message));
        }
        self.send(session_id, Value::Object(payload), events);
    }

    /// 对应 `regenerateToken`。
    pub fn regenerate_token(&mut self) -> (String, Vec<BrowserEvent>) {
        let token = generate_pair_token();
        self.pair_token = token.clone();
        let had_authenticated = self
            .sessions
            .values()
            .any(|session| session.is_authenticated);
        let mut events = Vec::new();
        for session in self.sessions.values_mut() {
            session.is_authenticated = false;
            events.push(BrowserEvent::Close {
                session_id: session.session_id,
            });
        }
        if had_authenticated {
            events.push(BrowserEvent::ConnectionChanged);
        }
        (token, events)
    }

    /// 对应 `approvePair`。
    pub fn approve_pair(&mut self, request_id: &str) -> Vec<BrowserEvent> {
        let mut events = Vec::new();
        let Some(session_id) = self.take_pair_session(request_id, &mut events) else {
            return events;
        };
        self.send(
            session_id,
            json!({
                "type": MessageType::PairResult.as_str(),
                "requestId": request_id,
                "ok": true,
                "token": self.pair_token,
                "message": "配对成功",
            }),
            &mut events,
        );
        events
    }

    /// 对应 `rejectPair`。
    pub fn reject_pair(&mut self, request_id: &str) -> Vec<BrowserEvent> {
        let mut events = Vec::new();
        let Some(session_id) = self.take_pair_session(request_id, &mut events) else {
            return events;
        };
        self.send(
            session_id,
            json!({
                "type": MessageType::PairResult.as_str(),
                "requestId": request_id,
                "ok": false,
                "message": "已拒绝配对请求",
            }),
            &mut events,
        );
        events
    }

    fn take_pair_session(
        &mut self,
        request_id: &str,
        events: &mut Vec<BrowserEvent>,
    ) -> Option<u64> {
        let pending = self.pair_request.as_ref()?;
        if pending.request_id != request_id {
            return None;
        }
        let session_id = self.pair_session_id;
        self.set_pair_request(None, None, events);
        session_id
    }

    /// 对应 `_onPairRequested`。
    pub fn handle_pair_request(
        &mut self,
        session_id: u64,
        data: &Map<String, Value>,
    ) -> Vec<BrowserEvent> {
        let mut events = Vec::new();
        let Some(session) = self.sessions.get(&session_id).cloned() else {
            return events;
        };
        let request_id = to_str(data, "requestId", "");
        if self.pair_request.is_some() && self.pair_session_id != Some(session_id) {
            self.send(
                session_id,
                json!({
                    "type": MessageType::PairResult.as_str(),
                    "requestId": request_id,
                    "ok": false,
                    "message": "已有配对请求待处理",
                }),
                &mut events,
            );
            return events;
        }
        let request = PairRequest {
            request_id: request_id.clone(),
            peer_address: session.peer_address.clone(),
            extension_version: to_str(data, "extensionVersion", ""),
            client_kind: to_str(data, "clientKind", ""),
        };
        self.set_pair_request(Some(request), Some(session_id), &mut events);
        events
    }

    /// 对应 `_onHello`。
    pub fn handle_hello(
        &mut self,
        session_id: u64,
        data: &Map<String, Value>,
    ) -> Vec<BrowserEvent> {
        let mut events = Vec::new();
        let request_id = to_str(data, "requestId", "");
        let request_id = if request_id.is_empty() {
            None
        } else {
            Some(request_id)
        };
        if to_int(data, "protocolVersion", 0) != PROTOCOL_VERSION {
            self.send_error(
                session_id,
                "协议版本不匹配",
                request_id.as_deref(),
                ErrorCode::ProtocolMismatch,
                &mut events,
            );
            self.close(session_id, &mut events);
            events.push(BrowserEvent::ProtocolMismatched);
            return events;
        }
        if to_str(data, "token", "") != self.pair_token {
            self.send_error(
                session_id,
                "配对令牌无效",
                request_id.as_deref(),
                ErrorCode::Unauthorized,
                &mut events,
            );
            self.close(session_id, &mut events);
            return events;
        }
        let extension_version = to_str(data, "extensionVersion", "");
        let install_type = to_str(data, "installType", "");
        if let Some(session) = self.sessions.get_mut(&session_id) {
            session.is_authenticated = true;
            session.extension_version = extension_version.clone();
            session.install_type = install_type.clone();
        }
        events.push(BrowserEvent::ConnectionChanged);
        let capabilities = json!({
            "taskSnapshots": true,
            "taskActions": TaskAction::ALL.iter().map(|action| action.as_str()).collect::<Vec<_>>(),
        });
        self.send(
            session_id,
            json!({
                "type": MessageType::HelloAck.as_str(),
                "protocolVersion": PROTOCOL_VERSION,
                "appVersion": VERSION,
                "capabilities": capabilities,
            }),
            &mut events,
        );
        if install_type == "development"
            && version_is_newer(&extension_version, LATEST_EXTENSION_VERSION)
            && !self.is_updating_extension
        {
            self.is_updating_extension = true;
            events.push(BrowserEvent::ExtensionReloadRequested { session_id });
        }
        events
    }

    /// 对应 `_onExtensionExtracted`。
    pub fn extension_extracted(&mut self, session_id: u64) -> Vec<BrowserEvent> {
        let mut events = Vec::new();
        if !self.sessions.contains_key(&session_id) {
            return events;
        }
        self.is_updating_extension = false;
        self.send(
            session_id,
            json!({"type": MessageType::Reload.as_str()}),
            &mut events,
        );
        events.push(BrowserEvent::ExtensionUpdated(
            LATEST_EXTENSION_VERSION.to_string(),
        ));
        events
    }

    pub fn extension_extract_failed(&mut self) {
        self.is_updating_extension = false;
    }

    /// 对应 `_onTasksChanged`：返回是否需要 flush 快照。
    pub fn tasks_changed(&mut self) -> bool {
        if self.is_snapshot_pending {
            return false;
        }
        self.is_snapshot_pending = true;
        true
    }

    /// 对应 `_sendSnapshots`：按 `createdAt` 降序、对每个已认证且订阅的会话做快照去重。
    pub fn send_snapshots(&mut self, tasks: &[TaskSummaryInput]) -> Vec<BrowserEvent> {
        self.is_snapshot_pending = false;
        let mut events = Vec::new();
        let subscriber_ids: Vec<u64> = self
            .sessions
            .values()
            .filter(|session| session.is_authenticated && session.is_subscribed_to_tasks)
            .map(|session| session.session_id)
            .collect();
        if subscriber_ids.is_empty() {
            return events;
        }
        let mut sorted = tasks.to_vec();
        sorted.sort_by(|a, b| b.created_at.cmp(&a.created_at));
        let summaries: Vec<Value> = sorted.iter().map(to_task_summary).collect();
        let snapshot = serde_json::to_string(&json!({
            "type": MessageType::TaskSnapshot.as_str(),
            "tasks": summaries,
        }))
        .unwrap_or_else(|_| "{}".to_string());
        for session_id in subscriber_ids {
            let Some(session) = self.sessions.get_mut(&session_id) else {
                continue;
            };
            if session.last_snapshot.as_deref() == Some(snapshot.as_str()) {
                continue;
            }
            session.last_snapshot = Some(snapshot.clone());
            events.push(BrowserEvent::Send {
                session_id,
                payload: json!({
                    "type": MessageType::TaskSnapshot.as_str(),
                    "tasks": sorted.iter().map(to_task_summary).collect::<Vec<_>>(),
                }),
            });
        }
        events
    }

    /// 对应 `_onCreateTask` 的协议校验与命令派发。
    pub fn handle_create_task(
        &mut self,
        session_id: u64,
        data: &Map<String, Value>,
    ) -> BrowserHandleResult {
        let mut events = Vec::new();
        let mut command = None;
        let request_id = to_str(data, "requestId", "");
        let payload = data.get("payload").and_then(Value::as_object);
        let raw_source = to_str(data, "source", TaskSource::Resource.as_str());
        let title = to_str(data, "title", "");
        let draft = data.get("draft").and_then(Value::as_bool);
        if request_id.is_empty() || payload.is_none() {
            self.send_error(
                session_id,
                "无效的请求",
                None,
                ErrorCode::BadRequest,
                &mut events,
            );
            return BrowserHandleResult { events, command };
        }
        let Some(source) = TaskSource::parse(&raw_source) else {
            self.send_error(
                session_id,
                "未知的任务来源",
                None,
                ErrorCode::BadRequest,
                &mut events,
            );
            return BrowserHandleResult { events, command };
        };
        let general = super::general::current_general_config();
        let default_output_folder = {
            let folder = if general.use_last_folder && !general.last_output_folder.trim().is_empty()
            {
                PathBuf::from(&general.last_output_folder)
            } else {
                dirs::download_dir().unwrap_or_else(|| PathBuf::from("."))
            };
            folder
        };
        let payload = payload.unwrap();
        let options = match to_task_options(
            source,
            payload,
            &default_output_folder,
            general.pre_block_num,
        ) {
            Ok(options) => options,
            Err(error) => {
                self.send_create_task_result(
                    session_id,
                    &request_id,
                    CreateTaskStatus::Rejected,
                    "",
                    &error,
                    &mut events,
                );
                return BrowserHandleResult { events, command };
            }
        };
        let decryption_keys = payload
            .get("decryptionKeys")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        command = Some(BrowserCommand::ParseTask {
            session_id,
            request_id,
            source,
            options,
            title,
            draft,
            decryption_keys,
        });
        BrowserHandleResult { events, command }
    }

    /// 对应 `_onTaskAction` 的协议校验与命令派发；不含任务查找，由宿主处理
    /// `BrowserCommand::TaskAction` 后通过 `send_result` 回执。
    pub fn handle_task_action(
        &mut self,
        session_id: u64,
        data: &Map<String, Value>,
    ) -> BrowserHandleResult {
        let mut events = Vec::new();
        let mut command = None;
        let request_id = to_str(data, "requestId", "");
        let task_id = to_str(data, "taskId", "");
        let raw_action = to_str(data, "action", "");
        if request_id.is_empty() {
            self.send_error(
                session_id,
                "缺少 requestId",
                None,
                ErrorCode::BadRequest,
                &mut events,
            );
            return BrowserHandleResult { events, command };
        }
        let Some(action) = TaskAction::parse(&raw_action) else {
            self.send_result(
                session_id,
                MessageType::TaskActionResult,
                &request_id,
                false,
                "不支持的操作",
                "",
                &mut events,
            );
            return BrowserHandleResult { events, command };
        };
        command = Some(BrowserCommand::TaskAction {
            session_id,
            request_id,
            task_id,
            action,
        });
        BrowserHandleResult { events, command }
    }

    /// 对应 `_onMessageReceived`：认证前仅允许 `pair_request`/`hello`。
    pub fn handle_message(&mut self, session_id: u64, message: &str) -> BrowserHandleResult {
        let mut events = Vec::new();
        let mut command = None;
        if !self.sessions.contains_key(&session_id) {
            return BrowserHandleResult { events, command };
        }
        let parsed: Value = match serde_json::from_str(message) {
            Ok(value) => value,
            Err(_) => {
                self.send_error(
                    session_id,
                    "无效的消息格式",
                    None,
                    ErrorCode::BadRequest,
                    &mut events,
                );
                return BrowserHandleResult { events, command };
            }
        };
        let Value::Object(data) = parsed else {
            self.send_error(
                session_id,
                "无效的消息结构",
                None,
                ErrorCode::BadRequest,
                &mut events,
            );
            return BrowserHandleResult { events, command };
        };
        let raw_type = to_str(&data, "type", "");
        let Some(message_type) = MessageType::parse(&raw_type) else {
            self.send_error(
                session_id,
                "未知的消息类型",
                None,
                ErrorCode::BadRequest,
                &mut events,
            );
            return BrowserHandleResult { events, command };
        };
        if message_type == MessageType::PairRequest {
            events.extend(self.handle_pair_request(session_id, &data));
            return BrowserHandleResult { events, command };
        }
        if message_type == MessageType::Hello {
            events.extend(self.handle_hello(session_id, &data));
            return BrowserHandleResult { events, command };
        }
        let authenticated = self
            .sessions
            .get(&session_id)
            .map(|session| session.is_authenticated)
            .unwrap_or(false);
        if !authenticated {
            self.send_error(
                session_id,
                "请先完成握手认证",
                None,
                ErrorCode::Unauthorized,
                &mut events,
            );
            self.close(session_id, &mut events);
            return BrowserHandleResult { events, command };
        }
        match message_type {
            MessageType::SubscribeTasks => {
                if let Some(session) = self.sessions.get_mut(&session_id) {
                    session.is_subscribed_to_tasks = true;
                    session.last_snapshot = None;
                }
                let snapshots = self.send_snapshots(&[]);
                // 上游 `_sendSnapshots` 会读取当前任务列表；宿主应随后调用
                // `send_snapshots(tasks)`。这里保持 pending 语义：直接转发空即时快照，
                // 与上游一致地依赖调用方注入 tasks。
                events.extend(snapshots);
            }
            MessageType::CreateTask => {
                let result = self.handle_create_task(session_id, &data);
                events.extend(result.events);
                command = result.command;
            }
            MessageType::TaskAction => {
                let result = self.handle_task_action(session_id, &data);
                events.extend(result.events);
                command = result.command;
            }
            _ => {}
        }
        BrowserHandleResult { events, command }
    }
}

/// 对应上游 `_onTaskParsed` 中对标题/后缀与解密密钥的处理：
/// 返回 `(新任务名, 需写回的选项 JSON 补丁)`。
pub fn apply_parsed_task_fields(
    task_name: &str,
    title: &str,
    decryption_keys: &[Value],
) -> (String, Option<Value>) {
    let options_patch = if decryption_keys.is_empty() {
        None
    } else {
        Some(json!({"decryptionKeys": decryption_keys}))
    };
    if title.is_empty() {
        return (task_name.to_string(), options_patch);
    }
    let existing_suffix = Path::new(task_name)
        .extension()
        .map(|ext| format!(".{}", ext.to_string_lossy()))
        .unwrap_or_default();
    let new_name = if !existing_suffix.is_empty()
        && !title
            .to_lowercase()
            .ends_with(&existing_suffix.to_lowercase())
    {
        format!("{title}{existing_suffix}")
    } else {
        title.to_string()
    };
    (new_name, options_patch)
}

/// 对应 `_onTaskParseFailed`。
pub fn parse_failed_events(
    service: &BrowserService,
    session_id: u64,
    request_id: &str,
    error: &str,
) -> Vec<BrowserEvent> {
    let mut events = Vec::new();
    service.send_create_task_result(
        session_id,
        request_id,
        CreateTaskStatus::Rejected,
        "",
        error,
        &mut events,
    );
    events
}

/// 对应 `shouldDraftTakenDownload` 分支：决定是草稿还是创建。
pub fn create_task_status_for_parse(
    should_draft: bool,
    default_should_draft: bool,
    added_ok: bool,
) -> CreateTaskStatus {
    let draft = if should_draft {
        true
    } else {
        default_should_draft
    };
    if draft {
        return CreateTaskStatus::Drafted;
    }
    if added_ok {
        CreateTaskStatus::Created
    } else {
        CreateTaskStatus::Drafted
    }
}

/// 对应 `app/update.py::isNewer` 的语义（点分数字版本比较）。
pub fn version_is_newer(candidate: &str, latest: &str) -> bool {
    let parse = |text: &str| -> Vec<i64> {
        text.trim_start_matches('v')
            .split(['.', '-', '+'])
            .map(|part| {
                part.chars()
                    .take_while(|ch| ch.is_ascii_digit())
                    .collect::<String>()
                    .parse::<i64>()
                    .unwrap_or(0)
            })
            .collect()
    };
    let left = parse(candidate);
    let right = parse(latest);
    let length = left.len().max(right.len());
    for index in 0..length {
        let a = left.get(index).copied().unwrap_or(0);
        let b = right.get(index).copied().unwrap_or(0);
        if a != b {
            return a > b;
        }
    }
    false
}

/// 对应 `BrowserService.install` 的 CRX 解包：headerSize 位于 offset 8（u32 LE），
/// ZIP 从 `12 + headerSize` 开始，安全解压到目标目录（拒绝 `..` 与绝对路径）。
pub fn extract_crx(crx: &[u8], extension_folder: &Path) -> Result<PathBuf, String> {
    if crx.len() < 12 {
        return Err("CRX 文件过短".to_string());
    }
    let header_size = u32::from_le_bytes([crx[8], crx[9], crx[10], crx[11]]) as usize;
    let start = 12usize
        .checked_add(header_size)
        .ok_or_else(|| "CRX 头长度溢出".to_string())?;
    if start > crx.len() {
        return Err("CRX 头长度超出文件".to_string());
    }
    let mut archive = zip::ZipArchive::new(Cursor::new(&crx[start..]))
        .map_err(|error| format!("CRX ZIP 解析失败：{error}"))?;
    std::fs::create_dir_all(extension_folder)
        .map_err(|error| format!("无法创建扩展目录：{error}"))?;
    for index in 0..archive.len() {
        let mut entry = archive
            .by_index(index)
            .map_err(|error| format!("读取扩展条目失败：{error}"))?;
        let Some(relative) = entry.enclosed_name().map(|path| path.to_path_buf()) else {
            return Err("扩展条目路径非法".to_string());
        };
        let target = extension_folder.join(&relative);
        if entry.is_dir() {
            std::fs::create_dir_all(&target)
                .map_err(|error| format!("创建扩展子目录失败：{error}"))?;
            continue;
        }
        if let Some(parent) = target.parent() {
            std::fs::create_dir_all(parent)
                .map_err(|error| format!("创建扩展子目录失败：{error}"))?;
        }
        let mut data = Vec::new();
        entry
            .read_to_end(&mut data)
            .map_err(|error| format!("读取扩展条目失败：{error}"))?;
        std::fs::write(&target, data).map_err(|error| format!("写入扩展文件失败：{error}"))?;
    }
    Ok(extension_folder.to_path_buf())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn object(value: Value) -> Map<String, Value> {
        value.as_object().cloned().unwrap()
    }

    #[test]
    fn enums_and_protocol_constants_match_upstream() {
        assert_eq!(PROTOCOL_VERSION, 2);
        assert_eq!(CANDIDATE_PORTS, &[14370, 24370, 34370, 44370, 38370]);
        for message_type in [
            MessageType::Error,
            MessageType::Hello,
            MessageType::HelloAck,
            MessageType::PairRequest,
            MessageType::PairResult,
            MessageType::SubscribeTasks,
            MessageType::TaskSnapshot,
            MessageType::CreateTask,
            MessageType::CreateTaskResult,
            MessageType::TaskAction,
            MessageType::TaskActionResult,
            MessageType::Reload,
        ] {
            assert_eq!(
                MessageType::parse(message_type.as_str()),
                Some(message_type)
            );
        }
        for action in TaskAction::ALL {
            assert_eq!(TaskAction::parse(action.as_str()), Some(*action));
        }
        for source in [
            TaskSource::Download,
            TaskSource::Resource,
            TaskSource::ResourceMerge,
            TaskSource::PageMedia,
        ] {
            assert_eq!(TaskSource::parse(source.as_str()), Some(source));
        }
        assert_eq!(TaskSource::parse("bad"), None);
        assert_eq!(generate_pair_token().len(), 22);
    }

    #[test]
    fn resource_task_options_and_to_task_options_match_upstream() {
        let resource = object(json!({
            "url": "https://cdn.example/v.mp4",
            "filename": "v.mp4",
            "size": 1234,
            "supportsRange": true,
            "headers": {"user-agent": "UA/1", "referer": "https://example.com"}
        }));
        let options = to_resource_task_options(&resource);
        assert_eq!(options.url, "https://cdn.example/v.mp4");
        assert_eq!(options.name, "v.mp4");
        assert_eq!(options.size, 1234);
        assert!(options.can_use_range_requests);
        assert_eq!(options.source_user_agent, "UA/1");
        assert_eq!(options.headers.len(), 2);

        let payload = object(json!({
            "url": "https://cdn.example/v.mp4",
            "filename": "v.mp4",
            "size": 1234,
            "supportsRange": true,
            "preBlockNum": 16,
            "path": "/tmp/out",
            "headers": {"user-agent": "UA/1"}
        }));
        let BrowserTaskOptions::Resource(download) =
            to_task_options(TaskSource::Resource, &payload, Path::new("/fallback"), 8).unwrap()
        else {
            panic!("unexpected variant");
        };
        assert_eq!(download.output_folder, PathBuf::from("/tmp/out"));
        assert_eq!(download.subworker_count, 16);
        let BrowserTaskOptions::Download(download) =
            to_task_options(TaskSource::Download, &payload, Path::new("/fallback"), 8).unwrap()
        else {
            panic!("unexpected variant");
        };
        assert_eq!(download.resource.name, "v.mp4");
        let mut no_pre_block = payload.clone();
        no_pre_block.remove("preBlockNum");
        let BrowserTaskOptions::Resource(default) = to_task_options(
            TaskSource::Resource,
            &no_pre_block,
            Path::new("/fallback"),
            8,
        )
        .unwrap() else {
            panic!("unexpected variant");
        };
        assert_eq!(default.output_folder, PathBuf::from("/tmp/out"));
        assert_eq!(default.subworker_count, 8);

        let merge = object(json!({
            "resources": [
                {"url": "https://a/v", "filename": "v.mp4", "size": 10, "supportsRange": true, "headers": {"user-agent": "V"}},
                {"url": "https://a/a", "filename": "a.m4a", "size": 5, "supportsRange": false, "headers": {"user-agent": "A"}}
            ]
        }));
        let BrowserTaskOptions::Merge(merged) =
            to_task_options(TaskSource::ResourceMerge, &merge, Path::new("/tmp"), 8).unwrap()
        else {
            panic!("unexpected variant");
        };
        assert_eq!(merged.url, "https://a/v");
        assert_eq!(merged.video.unwrap().name, "v.mp4");
        assert_eq!(merged.audio.unwrap().source_user_agent, "A");

        let page = object(json!({
            "url": "https://media.example/v.mp4",
            "pageUrl": "https://example.com/watch",
            "pageTitle": "标题",
            "headers": {"user-agent": "UA"}
        }));
        let BrowserTaskOptions::PageMedia(page) =
            to_task_options(TaskSource::PageMedia, &page, Path::new("/tmp"), 8).unwrap()
        else {
            panic!("unexpected variant");
        };
        assert_eq!(page.page_url, "https://example.com/watch");
        assert_eq!(page.page_title, "标题");
        assert_eq!(page.source_user_agent, "UA");
    }

    #[test]
    fn to_int_rejects_bool_and_non_positive() {
        let data = object(json!({"a": true, "b": 0, "c": -1, "d": 5}));
        assert_eq!(to_int(&data, "a", 8), 8);
        assert_eq!(to_int(&data, "b", 8), 8);
        assert_eq!(to_int(&data, "c", 8), 8);
        assert_eq!(to_int(&data, "d", 8), 5);
        assert_eq!(to_int(&data, "missing", 8), 8);
    }

    #[test]
    fn summary_rounding_and_existence_fields() {
        let dir = std::env::temp_dir().join(format!("ghost-browser-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("Movie.MP4");
        std::fs::write(&file, b"x").unwrap();
        let input = TaskSummaryInput {
            task_id: "t1".into(),
            name: "Movie".into(),
            status: TaskStatus::Completed,
            progress: 99.999,
            speed: 0,
            received_bytes: 1,
            file_size: 1,
            created_at: 42,
            can_pause: false,
            output_path: file.clone(),
            pack_id: "http".into(),
        };
        let summary = to_task_summary(&input);
        assert_eq!(summary["taskId"], "t1");
        assert_eq!(summary["status"], "completed");
        assert_eq!(summary["progress"], 100.0);
        assert_eq!(summary["canOpenFile"], true);
        assert_eq!(summary["canOpenFolder"], true);
        assert_eq!(summary["fileExt"], "mp4");
        assert_eq!(summary["packName"], "http");
        let missing = TaskSummaryInput {
            output_path: dir.join("none.bin"),
            ..input
        };
        let summary = to_task_summary(&missing);
        assert_eq!(summary["canOpenFile"], false);
        assert_eq!(summary["canOpenFolder"], true);
        assert_eq!(summary["fileExt"], "bin");
        assert_eq!(round2(2.675), 2.67);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn pair_request_and_approval_flow() {
        let mut service = BrowserService::new("token-1");
        let s1 = service.on_connected("127.0.0.1:1000");
        let s2 = service.on_connected("127.0.0.1:1001");
        let events = service.handle_message(
            s1,
            &json!({"type":"pair_request","requestId":"r1","extensionVersion":"2.4.1","clientKind":"chrome"}).to_string(),
        );
        assert!(matches!(
            events.events.last(),
            Some(BrowserEvent::PairRequestChanged(Some(request))) if request.request_id == "r1" && request.peer_address == "127.0.0.1:1000"
        ));
        let rejected = service.handle_pair_request(s2, &object(json!({"requestId":"r2"})));
        assert!(matches!(
            &rejected[0],
            BrowserEvent::Send { session_id, payload }
                if *session_id == s2 && payload["ok"] == false && payload["message"] == "已有配对请求待处理"
        ));
        let events = service.approve_pair("r1");
        assert!(matches!(
            &events[1],
            BrowserEvent::Send { payload, .. }
                if payload["type"] == "pair_result" && payload["ok"] == true && payload["token"] == "token-1"
        ));
        assert!(service.pair_request.is_none());
        assert!(service.approve_pair("r1").is_empty());

        let s3 = service.on_connected("p");
        service.handle_message(
            s3,
            &json!({"type":"pair_request","requestId":"r3"}).to_string(),
        );
        let events = service.reject_pair("r3");
        assert!(matches!(
            &events[1],
            BrowserEvent::Send { payload, .. }
                if payload["ok"] == false && payload["message"] == "已拒绝配对请求"
        ));
    }

    #[test]
    fn hello_auth_protocol_mismatch_and_reload() {
        let mut service = BrowserService::new("token-1");
        let s1 = service.on_connected("p");
        let events = service.handle_message(
            s1,
            &json!({"type":"hello","protocolVersion":1,"token":"token-1"}).to_string(),
        );
        assert!(events
            .events
            .iter()
            .any(|event| matches!(event, BrowserEvent::ProtocolMismatched)));
        assert!(events
            .events
            .iter()
            .any(|event| matches!(event, BrowserEvent::Close { session_id } if *session_id == s1)));
        assert!(matches!(
            &events.events[0],
            BrowserEvent::Send { payload, .. } if payload["code"] == "protocol_mismatch" && payload["message"] == "协议版本不匹配"
        ));

        let s2 = service.on_connected("p2");
        let events = service.handle_message(
            s2,
            &json!({"type":"hello","protocolVersion":2,"token":"bad","requestId":"h1"}).to_string(),
        );
        assert!(matches!(
            &events.events[0],
            BrowserEvent::Send { payload, .. } if payload["code"] == "unauthorized" && payload["requestId"] == "h1" && payload["message"] == "配对令牌无效"
        ));
        assert!(events
            .events
            .iter()
            .any(|event| matches!(event, BrowserEvent::Close { .. })));

        let s3 = service.on_connected("p3");
        let events = service.handle_message(
            s3,
            &json!({"type":"hello","protocolVersion":2,"token":"token-1","extensionVersion":"2.5.0","installType":"development"}).to_string(),
        );
        assert!(matches!(
            &events.events[1],
            BrowserEvent::Send { payload, .. } if payload["type"] == "hello_ack"
                && payload["protocolVersion"] == 2
                && payload["appVersion"] == "4.6.6"
                && payload["capabilities"]["taskSnapshots"] == true
                && payload["capabilities"]["taskActions"].as_array().unwrap().len() == 6
        ));
        assert!(events
            .events
            .iter()
            .any(|event| matches!(event, BrowserEvent::ExtensionReloadRequested { .. })));
        assert_eq!(
            service.connection_summary(),
            ("development".to_string(), "2.5.0".to_string())
        );

        let s4 = service.on_connected("p4");
        service.handle_message(
            s4,
            &json!({"type":"hello","protocolVersion":2,"token":"token-1","extensionVersion":"9.0.0","installType":"development"}).to_string(),
        );
        let events = service.extension_extracted(s4);
        assert!(matches!(
            &events[0],
            BrowserEvent::Send { payload, .. } if payload["type"] == "reload"
        ));
        assert_eq!(events[1], BrowserEvent::ExtensionUpdated("2.4.1".into()));
        assert!(!service.is_updating_extension);
    }

    #[test]
    fn unauthenticated_message_is_closed_and_bad_json_handled() {
        let mut service = BrowserService::new("token");
        let s = service.on_connected("p");
        let result = service.handle_message(s, "not json");
        assert!(matches!(
            &result.events[0],
            BrowserEvent::Send { payload, .. } if payload["message"] == "无效的消息格式"
        ));
        let result = service.handle_message(s, "[1,2]");
        assert!(matches!(
            &result.events[0],
            BrowserEvent::Send { payload, .. } if payload["message"] == "无效的消息结构"
        ));
        let result = service.handle_message(s, &json!({"type":"nope"}).to_string());
        assert!(matches!(
            &result.events[0],
            BrowserEvent::Send { payload, .. } if payload["message"] == "未知的消息类型"
        ));
        let result = service.handle_message(s, &json!({"type":"subscribe_tasks"}).to_string());
        assert!(result
            .events
            .iter()
            .any(|event| matches!(event, BrowserEvent::Close { .. })));
        assert!(matches!(
            &result.events[0],
            BrowserEvent::Send { payload, .. } if payload["code"] == "unauthorized" && payload["message"] == "请先完成握手认证"
        ));
    }

    #[test]
    fn snapshot_dedupe_and_sort_desc_by_created_at() {
        let mut service = BrowserService::new("token");
        let s1 = service.on_connected("p1");
        let s2 = service.on_connected("p2");
        let s3 = service.on_connected("p3");
        for s in [s1, s2, s3] {
            service.handle_hello(
                s,
                &object(json!({
                    "protocolVersion": 2, "token": "token", "extensionVersion": "2.4.1"
                })),
            );
        }
        service.handle_message(s1, &json!({"type":"subscribe_tasks"}).to_string());
        service.handle_message(s2, &json!({"type":"subscribe_tasks"}).to_string());
        // s3 未订阅，不接收快照。
        let tasks = vec![
            TaskSummaryInput {
                task_id: "old".into(),
                name: "a".into(),
                status: TaskStatus::Waiting,
                progress: 0.0,
                speed: 0,
                received_bytes: 0,
                file_size: 10,
                created_at: 10,
                can_pause: true,
                output_path: PathBuf::from("/nonexistent/a.bin"),
                pack_id: "http".into(),
            },
            TaskSummaryInput {
                task_id: "new".into(),
                name: "b".into(),
                status: TaskStatus::Running,
                progress: 50.0,
                speed: 12,
                received_bytes: 5,
                file_size: 10,
                created_at: 20,
                can_pause: true,
                output_path: PathBuf::from("/nonexistent/b.bin"),
                pack_id: "http".into(),
            },
        ];
        assert!(service.tasks_changed());
        assert!(!service.tasks_changed());
        let events = service.send_snapshots(&tasks);
        assert_eq!(events.len(), 2);
        let (
            Some(BrowserEvent::Send {
                session_id: first,
                payload: first_payload,
            }),
            Some(BrowserEvent::Send {
                session_id: second,
                payload: second_payload,
            }),
        ) = (events.get(0), events.get(1))
        else {
            panic!("unexpected events");
        };
        assert_eq!((*first, *second), (s1, s2));
        assert_eq!(first_payload["type"], "task_snapshot");
        assert_eq!(first_payload["tasks"][0]["taskId"], "new");
        assert_eq!(first_payload["tasks"][1]["taskId"], "old");
        assert_eq!(first_payload, second_payload);
        // 内容未变化：快照去重，不再发送。
        assert!(service.send_snapshots(&tasks).is_empty());
        // 内容变化：重新发送。
        let mut changed = tasks.clone();
        changed[0].progress = 10.0;
        assert_eq!(service.send_snapshots(&changed).len(), 2);
    }

    #[test]
    fn create_task_validation_and_command_dispatch() {
        let mut service = BrowserService::new("token");
        let s = service.on_connected("p");
        service.handle_hello(
            s,
            &object(json!({"protocolVersion":2,"token":"token","extensionVersion":"2.4.1"})),
        );
        let result = service.handle_message(
            s,
            &json!({"type":"create_task","requestId":"r1","source":"bad","payload":{}}).to_string(),
        );
        assert!(matches!(
            &result.events[0],
            BrowserEvent::Send { payload, .. } if payload["message"] == "未知的任务来源"
        ));
        let result = service.handle_message(
            s,
            &json!({"type":"create_task","requestId":"r2","source":"resource"}).to_string(),
        );
        assert!(matches!(
            &result.events[0],
            BrowserEvent::Send { payload, .. } if payload["message"] == "无效的请求"
        ));
        let result = service.handle_message(
            s,
            &json!({
                "type":"create_task","requestId":"r3","source":"resource","title":"T","draft":true,
                "payload":{"url":"https://example.com/a.mp4","filename":"a.mp4","size":5,"supportsRange":true,"preBlockNum":4,"decryptionKeys":["k1"]}
            })
            .to_string(),
        );
        assert!(result.events.is_empty());
        let Some(BrowserCommand::ParseTask {
            session_id,
            request_id,
            source,
            options,
            title,
            draft,
            decryption_keys,
        }) = result.command
        else {
            panic!("expected ParseTask");
        };
        assert_eq!(session_id, s);
        assert_eq!(request_id, "r3");
        assert_eq!(source, TaskSource::Resource);
        assert_eq!(title, "T");
        assert_eq!(draft, Some(true));
        assert_eq!(decryption_keys, vec![json!("k1")]);
        let BrowserTaskOptions::Resource(options) = options else {
            panic!("expected resource");
        };
        assert_eq!(options.subworker_count, 4);
        assert_eq!(options.resource.name, "a.mp4");
    }

    #[test]
    fn task_action_validation_and_command_dispatch() {
        let mut service = BrowserService::new("token");
        let s = service.on_connected("p");
        service.handle_hello(s, &object(json!({"protocolVersion":2,"token":"token"})));
        let result = service.handle_message(
            s,
            &json!({"type":"task_action","requestId":"","taskId":"t","action":"cancel"})
                .to_string(),
        );
        assert!(matches!(
            &result.events[0],
            BrowserEvent::Send { payload, .. } if payload["message"] == "缺少 requestId"
        ));
        let result = service.handle_message(
            s,
            &json!({"type":"task_action","requestId":"r1","taskId":"t","action":"explode"})
                .to_string(),
        );
        assert!(matches!(
            &result.events[0],
            BrowserEvent::Send { payload, .. } if payload["type"] == "task_action_result"
                && payload["ok"] == false
                && payload["message"] == "不支持的操作"
        ));
        let result = service.handle_message(
            s,
            &json!({"type":"task_action","requestId":"r2","taskId":"t","action":"toggle_pause"})
                .to_string(),
        );
        assert!(matches!(
            result.command,
            Some(BrowserCommand::TaskAction {
                action: TaskAction::TogglePause,
                ..
            })
        ));
        let mut events = Vec::new();
        service.send_result(
            s,
            MessageType::TaskActionResult,
            "r2",
            true,
            "",
            "",
            &mut events,
        );
        assert!(matches!(
            &events[0],
            BrowserEvent::Send { payload, .. } if payload["ok"] == true && !payload.as_object().unwrap().contains_key("message")
        ));
    }

    #[test]
    fn regenerate_token_and_disconnect_semantics() {
        let mut service = BrowserService::new("token");
        let s = service.on_connected("p");
        service.handle_hello(s, &object(json!({"protocolVersion":2,"token":"token"})));
        let (new_token, events) = service.regenerate_token();
        assert_ne!(new_token, "token");
        assert_eq!(new_token.len(), 22);
        assert!(events
            .iter()
            .any(|event| matches!(event, BrowserEvent::Close { session_id } if *session_id == s)));
        assert!(events.contains(&BrowserEvent::ConnectionChanged));
        let events = service.on_disconnected(s);
        assert!(service.sessions.is_empty());
        assert!(events.is_empty());

        let mut service = BrowserService::new("");
        assert_eq!(service.pair_token.len(), 22);
        assert!(service.take_issued_token().is_some());
        assert!(service.take_issued_token().is_none());
    }

    #[test]
    fn parsed_task_title_suffix_and_decryption_keys() {
        let (name, patch) = apply_parsed_task_fields("video.webm", "新标题", &[]);
        assert_eq!(name, "新标题.webm");
        assert!(patch.is_none());
        let (name, _) = apply_parsed_task_fields("video.webm", "新标题.WEBM", &[]);
        assert_eq!(name, "新标题.WEBM");
        let (name, _) = apply_parsed_task_fields("noext", "标题", &[]);
        assert_eq!(name, "标题");
        let (_, patch) = apply_parsed_task_fields("a.bin", "", &[json!("k")]);
        assert_eq!(patch.unwrap(), json!({"decryptionKeys": ["k"]}));
        assert_eq!(
            create_task_status_for_parse(true, false, true),
            CreateTaskStatus::Drafted
        );
        assert_eq!(
            create_task_status_for_parse(false, true, true),
            CreateTaskStatus::Drafted
        );
        assert_eq!(
            create_task_status_for_parse(false, false, true),
            CreateTaskStatus::Created
        );
        assert_eq!(
            create_task_status_for_parse(false, false, false),
            CreateTaskStatus::Drafted
        );
        assert!(version_is_newer("2.5.0", "2.4.1"));
        assert!(!version_is_newer("2.4.1", "2.4.1"));
        assert!(!version_is_newer("2.4.0", "2.4.1"));
    }

    #[test]
    fn extract_crx_unpacks_zip_after_header() {
        use std::io::Write;
        let dir = std::env::temp_dir().join(format!("ghost-crx-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let mut cursor = Cursor::new(Vec::<u8>::new());
        {
            let mut writer = zip::ZipWriter::new(&mut cursor);
            let options = zip::write::SimpleFileOptions::default();
            writer.start_file("manifest.json", options).unwrap();
            writer.write_all(br#"{"manifest_version":3}"#).unwrap();
            writer.start_file("assets/a.txt", options).unwrap();
            writer.write_all(b"hello").unwrap();
            writer.finish().unwrap();
        }
        let zip_bytes = cursor.into_inner();
        let mut crx = vec![b'C', b'r', b'2', b'4'];
        crx.extend_from_slice(&3u32.to_le_bytes());
        crx.extend_from_slice(&4u32.to_le_bytes());
        crx.extend_from_slice(&[0u8; 4]);
        let header_size = 6u32;
        crx.extend_from_slice(&header_size.to_le_bytes());
        crx.extend_from_slice(&zip_bytes);
        let out = extract_crx(&crx, &dir).unwrap();
        assert_eq!(
            std::fs::read_to_string(out.join("manifest.json")).unwrap(),
            r#"{"manifest_version":3}"#
        );
        assert_eq!(std::fs::read(out.join("assets/a.txt")).unwrap(), b"hello");
        assert!(extract_crx(b"short", &dir).is_err());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
