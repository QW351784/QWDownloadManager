//! 逐行移植自 Motrix `src/core/engine/aria2/aria2-adapter.ts`
//! （MIT License，Copyright (c) 2018-present Dr_rOot）。
//!
//! 适配层把统一的下载参数翻译为 aria2 RPC 选项、维护连接上限/特性报告、
//! 任务控制、历史查询、Checkpoint 与旧版绑定校验，并转发下载事件。

use crate::engines::motrix::aria2_proxy_routing::{
    extract_aria2_proxy_credentials, normalize_aria2_task_proxy_url,
    strip_aria2_proxy_credentials,
};
use crate::engines::motrix::error_utils::{
    is_connection_limit_range_error, is_not_found_error,
};
use crate::engines::motrix::feature_report::{
    build_feature_report, has_durable_remove_semantics, has_http_retry_proxy_refresh,
    is_motrix_fork, EngineFeatureReport, STANDARD_ARIA2_CONNECTION_LIMIT,
};
use crate::engines::motrix::json_rpc_protocol::{
    JsonRpcError, JsonRpcProtocol, JsonRpcProtocolOptions, SettledResult,
};
use crate::engines::motrix::web_socket_transport::WebSocketTransport;
use crate::engines::motrix::legacy_checkpoint::{
    Aria2LegacyCheckpoint, LegacyCheckpointImportInput, LegacyCheckpointInspection,
    LegacyCheckpointReconcileInput, LegacyCheckpointReconciliation,
};
use crate::engines::motrix::legacy_http::{
    pin_legacy_http_options, verify_legacy_http_binding, LegacyCheckpointActivation,
    LegacyHttpBindingProof, LegacyHttpCreateParams, LegacyHttpOptions,
};
use crate::engines::motrix::legacy_path::legacy_wire_path;
use crate::engines::motrix::rpc_client::{
    Aria2Event, Aria2RpcClient, ChangePositionHow, EventHandler,
};
use crate::engines::motrix::task_cookies::{
    prepare_aria2_task_cookies_typed, DownloadCookie, PreparedDownloadCookies,
};
use crate::engines::motrix::translate::{
    translate_global_stat, translate_peer, translate_raw_file, translate_raw_to_task,
};
use crate::engines::motrix::tuning::recommend;
use crate::engines::motrix::types::*;
use base64::Engine as _;
use regex::Regex;
use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::path::{Component, Path};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, LazyLock, Mutex, RwLock};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

const REMOVE_RESULT_CHUNK_SIZE: usize = 100;
pub const DIRECT_RESOURCE_METADATA_PROFILE: &str = "aria2-http-baseline-v2";
const MAX_SAFE_INTEGER: i64 = 9_007_199_254_740_991;

static GID_HEX_RE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^[0-9a-fA-F]{16}$").unwrap());
static HTTP_URI_RE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^https?://").unwrap());
static MAGNET_RE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^magnet:").unwrap());
static DIGEST_RE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^[a-f0-9]{64}$").unwrap());
static TOKEN_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^[A-Za-z0-9_-]{16,128}$").unwrap());
static HEADER_NAME_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^[!#$%&'*+\-.^_`|~0-9A-Za-z]+$").unwrap());
static WINDOWS_DRIVE_RE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^[A-Za-z]:[\\/]").unwrap());

/// 上游 2.7.3 将 HTTP 代理选项单独列出：刷新全局代理前必须逐项核对任务
/// 保存的路由与当前全局选项，FTP 代理不参与 HTTP 续传判定。
const HTTP_PROXY_OPTIONS: &[&str] = &[
    "all-proxy",
    "all-proxy-user",
    "all-proxy-passwd",
    "http-proxy",
    "http-proxy-user",
    "http-proxy-passwd",
    "https-proxy",
    "https-proxy-user",
    "https-proxy-passwd",
    "no-proxy",
    "proxy-method",
];

const RESERVED_TASK_PROXY_OPTIONS: &[&str] = &[
    "all-proxy",
    "all-proxy-user",
    "all-proxy-passwd",
    "http-proxy",
    "http-proxy-user",
    "http-proxy-passwd",
    "https-proxy",
    "https-proxy-user",
    "https-proxy-passwd",
    "ftp-proxy",
    "ftp-proxy-user",
    "ftp-proxy-passwd",
    "no-proxy",
    "proxy-method",
];

/// 上游 `HttpRetryProxyMode`：直接任务 HTTP 续传时采用的代理路由。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HttpRetryProxyMode {
    Current,
    Saved,
    Blocked,
    Unsupported,
}

impl HttpRetryProxyMode {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Current => "current",
            Self::Saved => "saved",
            Self::Blocked => "blocked",
            Self::Unsupported => "unsupported",
        }
    }
}

const RESERVED_ENGINE_SECURITY_OPTIONS: &[&str] = &[
    "dir",
    "out",
    "index-out",
    "save-session",
    "on-download-complete",
    "on-download-error",
    "on-download-start",
    "on-download-pause",
    "on-download-stop",
    "on-bt-download-complete",
];

const AMBIENT_HTTP_TEXT_OPTIONS: &[&str] = &["referer", "load-cookies", "http-user", "http-passwd"];
const AMBIENT_HTTP_TRUE_OPTIONS: &[&str] = &[
    "conditional-get",
    "dry-run",
    "http-auth-challenge",
    "http-no-cache",
    "use-head",
];

// ─── 参数与结果类型 ─────────────────────────────────────────────

#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[allow(non_snake_case)]
pub struct EngineCapability {
    pub http: bool,
    pub ftp: bool,
    pub bt: bool,
    pub magnet: bool,
    pub metalink: bool,
}

impl Default for EngineCapability {
    fn default() -> Self {
        Self {
            http: true,
            ftp: true,
            bt: false,
            magnet: false,
            metalink: false,
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct TaskPiecesResult {
    pub piece_length: u64,
    pub num_pieces: u64,
    pub bitfield: String,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct LegacyBtBindingFile {
    pub path: String,
    pub length: u64,
}

#[derive(Clone, Debug, Default)]
pub struct LegacyBtBindingProof {
    pub engine_task_id: String,
    pub save_dir: String,
    pub info_hash: String,
    pub files: Vec<LegacyBtBindingFile>,
    pub selected_files: Vec<i64>,
    pub trackers: Vec<String>,
    pub is_private: bool,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct OutputFilePath {
    /// 引擎中立的 0 基文件序号（发送给 aria2 时转换为 1 基）。
    pub file_index: i64,
    /// 相对 `saveDir` 的输出路径。
    pub relative_path: String,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct DurableTorrentMetadata {
    pub path: String,
    pub digest: String,
}

#[derive(Clone, Debug, Default)]
pub struct AddTorrentParams {
    pub legacy_checkpoint_activation: Option<LegacyCheckpointActivation>,
    pub durable_metadata: Option<DurableTorrentMetadata>,
    pub metadata: Vec<u8>,
    pub save_dir: String,
    pub gid: Option<String>,
    pub selected_files: Vec<i64>,
    pub output_file_paths: Vec<OutputFilePath>,
    pub output_root: Option<String>,
    pub seed_time: Option<i64>,
    pub seed_ratio: Option<f64>,
    pub bt_seed_unverified: bool,
    pub pause: bool,
    pub check_integrity: bool,
    pub preserve_existing_files: bool,
    pub is_private: bool,
    pub prioritize_preview_pieces: bool,
    pub dl_limit: Option<i64>,
    pub ul_limit: Option<i64>,
    pub extra_engine_options: Map<String, Value>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ResumePolicy {
    None,
    Checkpoint,
    SequentialPrefix,
}

impl Default for ResumePolicy {
    fn default() -> Self {
        Self::None
    }
}

#[derive(Clone, Debug, Default)]
pub struct CreateDownloadParams {
    pub retain_request_context: bool,
    pub legacy_checkpoint_activation: Option<LegacyCheckpointActivation>,
    pub uris: Vec<String>,
    pub save_dir: String,
    pub gid: Option<String>,
    pub filename: Option<String>,
    pub headers: Vec<(String, String)>,
    pub cookies: Option<Vec<DownloadCookie>>,
    pub user_agent: Option<String>,
    pub direct_resource_metadata_profile: Option<String>,
    pub connections: Option<u32>,
    pub proxy: Option<String>,
    pub no_proxy: Option<String>,
    pub extra_engine_options: Map<String, Value>,
    pub priority: Option<i64>,
    pub category: Option<String>,
    pub dl_limit: Option<i64>,
    pub ul_limit: Option<i64>,
    pub pause: bool,
    pub resume_policy: ResumePolicy,
    pub performance_profile: Option<String>,
    pub total_size_bytes: Option<u64>,
    pub protocol: Option<String>,
    pub is_multi_file: Option<bool>,
    pub file_allocation: Option<String>,
    pub split: Option<u32>,
    pub min_split_size: Option<u64>,
}

#[derive(Clone, Debug, Default)]
pub struct BtTrackerPolicyInput {
    pub engine_gid: Option<String>,
    pub metadata: Option<Vec<u8>>,
    pub manual: Vec<String>,
    pub is_private: Option<bool>,
}

#[derive(Clone, Debug, Default)]
pub struct BtTrackerPolicyOutput {
    pub trackers: Vec<String>,
    pub is_private: bool,
}

pub type BtTrackerPolicy = Arc<dyn Fn(&BtTrackerPolicyInput) -> BtTrackerPolicyOutput + Send + Sync>;

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct RequeueResult {
    pub new_engine_task_id: String,
    pub strategy: Option<Aria2RequeueStrategy>,
}

type TaskEventHandler = Arc<dyn Fn(&str) + Send + Sync>;
type HandlerList = Mutex<Vec<(u64, TaskEventHandler)>>;

/// 对应上游 `Aria2Adapter`。所有方法保持 `async`，与 RPC 客户端及
/// `run_motrix_task` 的 Tokio 调度直接对接。
pub struct Aria2Adapter {
    rpc: Arc<Aria2RpcClient>,
    feature_report: RwLock<EngineFeatureReport>,
    capability: RwLock<EngineCapability>,
    connection_option_limit: RwLock<Option<usize>>,
    http_retry_methods: RwLock<Option<bool>>,
    http_retry_generation: AtomicU64,
    direct_resource_metadata_profile: RwLock<Option<String>>,
    bt_tracker_policy: RwLock<Option<BtTrackerPolicy>>,
    seeding_defaults: RwLock<(Option<i64>, Option<f64>)>,
    bt_complete_handlers: HandlerList,
    download_complete_handlers: HandlerList,
    download_error_handlers: HandlerList,
    next_handler_id: AtomicU64,
    rpc_unsubscribers: Mutex<Vec<(&'static str, u64)>>,
    disposed: RwLock<bool>,
}

impl Aria2Adapter {
    pub fn new(rpc: Arc<Aria2RpcClient>) -> Arc<Self> {
        let adapter = Arc::new(Self {
            rpc: rpc.clone(),
            feature_report: RwLock::new(EngineFeatureReport {
                version: "unknown".into(),
                ..Default::default()
            }),
            capability: RwLock::new(EngineCapability::default()),
            connection_option_limit: RwLock::new(None),
            http_retry_methods: RwLock::new(None),
            http_retry_generation: AtomicU64::new(0),
            direct_resource_metadata_profile: RwLock::new(None),
            bt_tracker_policy: RwLock::new(None),
            seeding_defaults: RwLock::new((None, None)),
            bt_complete_handlers: Mutex::new(Vec::new()),
            download_complete_handlers: Mutex::new(Vec::new()),
            download_error_handlers: Mutex::new(Vec::new()),
            next_handler_id: AtomicU64::new(1),
            rpc_unsubscribers: Mutex::new(Vec::new()),
            disposed: RwLock::new(false),
        });
        let weak = Arc::downgrade(&adapter);
        let bt_id = rpc.on_bt_download_complete(Arc::new(move |event: Aria2Event| {
            if let Some(a) = weak.upgrade() {
                a.fan_out(&a.bt_complete_handlers, &event.gid);
            }
        }));
        let weak = Arc::downgrade(&adapter);
        let complete_id = rpc.on_download_complete(Arc::new(move |event: Aria2Event| {
            if let Some(a) = weak.upgrade() {
                a.fan_out(&a.download_complete_handlers, &event.gid);
            }
        }));
        let weak = Arc::downgrade(&adapter);
        let error_id = rpc.on_download_error(Arc::new(move |event: Aria2Event| {
            if let Some(a) = weak.upgrade() {
                a.fan_out(&a.download_error_handlers, &event.gid);
            }
        }));
        *adapter.rpc_unsubscribers.lock().unwrap() = vec![
            ("aria2.onBtDownloadComplete", bt_id),
            ("aria2.onDownloadComplete", complete_id),
            ("aria2.onDownloadError", error_id),
        ];
        adapter
    }

    pub fn rpc(&self) -> &Arc<Aria2RpcClient> {
        &self.rpc
    }

    pub fn set_seeding_defaults(&self, seed_time: Option<i64>, seed_ratio: Option<f64>) {
        *self.seeding_defaults.write().unwrap() = (seed_time, seed_ratio);
    }

    pub fn configure_bt_tracker_policy(&self, policy: BtTrackerPolicy) {
        *self.bt_tracker_policy.write().unwrap() = Some(policy);
    }

    /// 对应上游 `aria2.changeGlobalOption`：TrackerManager 推送全局 `bt-tracker` 用。
    pub async fn change_global_option(
        &self,
        options: &BTreeMap<String, String>,
    ) -> Result<(), String> {
        let map: Map<String, Value> = options
            .iter()
            .map(|(k, v)| (k.clone(), json!(v)))
            .collect();
        self.rpc
            .change_global_option(map)
            .await
            .map(|_| ())
            .map_err(rpc_error_message)
    }

    /// 对应上游 `aria2.shutdown` RPC：请求引擎在完成当前刷盘后优雅退出。
    pub async fn shutdown(&self) -> Result<(), String> {
        self.rpc.shutdown().await.map(|_| ()).map_err(rpc_error_message)
    }

    /// 对应上游 `aria2.forceShutdown` RPC：立即退出，不等待做种/分片收尾。
    pub async fn force_shutdown(&self) -> Result<(), String> {
        self.rpc
            .force_shutdown()
            .await
            .map(|_| ())
            .map_err(rpc_error_message)
    }

    /// 对应上游 `aria2.saveSession` RPC：退出前落盘当前会话。
    pub async fn save_session(&self) -> Result<(), String> {
        self.rpc
            .save_session()
            .await
            .map(|_| ())
            .map_err(rpc_error_message)
    }

    pub async fn set_task_bt_tracker(
        &self,
        engine_task_id: &str,
        trackers: &[String],
    ) -> Result<(), String> {
        let mut options = Map::new();
        options.insert("bt-tracker".into(), json!(trackers.join(",")));
        self.rpc
            .change_option(engine_task_id, options)
            .await
            .map(|_| ())
            .map_err(rpc_error_message)
    }

    async fn apply_bt_tracker_policy(
        &self,
        options: &mut Map<String, Value>,
        gid: Option<&str>,
        metadata: Option<&[u8]>,
        is_private: Option<bool>,
    ) {
        let policy = self.bt_tracker_policy.read().unwrap().clone();
        let Some(policy) = policy else {
            return;
        };
        let manual = options
            .get("bt-tracker")
            .and_then(value_as_text_list)
            .unwrap_or_default()
            .into_iter()
            .filter(|s| !s.is_empty())
            .collect();
        let output = policy(&BtTrackerPolicyInput {
            engine_gid: gid.map(str::to_string),
            metadata: metadata.map(|m| m.to_vec()),
            manual,
            is_private,
        });
        options.insert("bt-tracker".into(), json!(output.trackers.join(",")));
        // 订阅排除项只选补充 tracker，绝不过滤原生 tracker。
        options.insert("bt-exclude-tracker".into(), json!(""));
        if output.is_private {
            options.insert("enable-peer-exchange".into(), json!("false"));
        }
    }

    pub async fn inspect_direct_resource_metadata_profile(
        &self,
    ) -> Option<String> {
        let options = self.rpc.get_global_option().await.ok()?;
        let map: BTreeMap<String, String> = options
            .into_iter()
            .filter_map(|(k, v)| v.as_str().map(|s| (k, s.to_string())))
            .collect();
        direct_resource_metadata_profile_from_global_options(&map, |path| {
            std::path::Path::new(path).exists()
        })
        .await
    }

    pub fn set_direct_resource_metadata_profile(&self, profile: Option<String>) {
        *self.direct_resource_metadata_profile.write().unwrap() = profile;
    }

    pub fn get_direct_resource_metadata_profile(&self) -> Option<String> {
        self.direct_resource_metadata_profile.read().unwrap().clone()
    }

    /// 取消 RPC 事件订阅并清空本地处理器；重复调用幂等。
    pub fn dispose(&self) -> Result<(), String> {
        if *self.disposed.read().unwrap() {
            return Ok(());
        }
        *self.disposed.write().unwrap() = true;
        self.bt_complete_handlers.lock().unwrap().clear();
        self.download_complete_handlers.lock().unwrap().clear();
        self.download_error_handlers.lock().unwrap().clear();
        let mut first_error = None;
        let unsubs: Vec<_> = self.rpc_unsubscribers.lock().unwrap().drain(..).collect();
        for (method, id) in unsubs {
            // 当前 RPC 的 remove_handler 无失败路径；保留结果以便未来兼容。
            self.rpc.remove_handler(method, id);
        }
        if let Some(error) = first_error.take() {
            return Err(error);
        }
        Ok(())
    }

    fn fan_out(&self, handlers: &HandlerList, gid: &str) {
        let snapshot: Vec<TaskEventHandler> = handlers
            .lock()
            .unwrap()
            .iter()
            .map(|(_, h)| h.clone())
            .collect();
        for handler in snapshot {
            handler(gid);
        }
    }

    pub async fn connect(&self) -> Result<(), String> {
        *self.http_retry_methods.write().unwrap() = None;
        self.http_retry_generation.fetch_add(1, Ordering::SeqCst);
        // RPC 连接生命周期由 EngineSupervisor 管理；connect() 这里只探测能力，
        // 探测失败时保留保守默认值。
        if let Ok(version) = self.rpc.get_version().await {
            let features = version.enabled_features.clone();
            let report = build_feature_report(&version.version, features.clone());
            let has_bt = features.iter().any(|f| f == "BitTorrent");
            let capability = EngineCapability {
                http: true,
                ftp: true,
                bt: has_bt,
                magnet: has_bt,
                metalink: features.iter().any(|f| f == "Metalink"),
            };
            *self.feature_report.write().unwrap() = report;
            *self.capability.write().unwrap() = capability;
        }
        Ok(())
    }

    pub async fn disconnect(&self) -> Result<(), String> {
        *self.http_retry_methods.write().unwrap() = None;
        self.http_retry_generation.fetch_add(1, Ordering::SeqCst);
        Ok(())
    }

    pub fn get_capabilities(&self) -> EngineCapability {
        *self.capability.read().unwrap()
    }

    pub fn get_feature_report(&self) -> EngineFeatureReport {
        self.feature_report.read().unwrap().clone()
    }

    pub fn prepare_download_cookies(
        &self,
        cookies: &[DownloadCookie],
    ) -> Result<PreparedDownloadCookies, String> {
        prepare_aria2_task_cookies_typed(cookies, now_ms()).map_err(|e| e.message)
    }

    /// 注入 EngineSupervisor 已探测到的特性报告。
    pub fn set_feature_report(&self, report: EngineFeatureReport) {
        *self.http_retry_methods.write().unwrap() = None;
        self.http_retry_generation.fetch_add(1, Ordering::SeqCst);
        let limit = if is_motrix_fork(&report) {
            None
        } else {
            Some(STANDARD_ARIA2_CONNECTION_LIMIT)
        };
        *self.connection_option_limit.write().unwrap() = limit;
        *self.feature_report.write().unwrap() = report;
    }

    fn cap_connection_options(
        &self,
        options: &Map<String, Value>,
        limit: usize,
    ) -> Map<String, Value> {
        let mut compatible = options.clone();
        for key in ["split", "max-connection-per-server"] {
            let Some(value) = compatible.get(key).and_then(|v| v.as_str()) else {
                continue;
            };
            if let Ok(parsed) = value.trim().parse::<i64>() {
                if parsed > limit as i64 {
                    compatible.insert(key.into(), json!(limit.to_string()));
                }
            }
        }
        compatible
    }

    async fn add_uri_with_connection_fallback(
        &self,
        uris: Vec<String>,
        options: Map<String, Value>,
        cookies: Option<&[DownloadCookie]>,
    ) -> Result<String, String> {
        let submit = |request_options: Map<String, Value>| {
            let rpc = self.rpc.clone();
            let uris = uris.clone();
            let cookies = cookies.map(|c| c.to_vec());
            async move {
                match cookies {
                    None => rpc
                        .add_uri(uris, Some(request_options), None)
                        .await
                        .map_err(rpc_error_message),
                    Some(cookies) => rpc
                        .add_uri_with_cookies(uris, &cookies, Some(request_options), None)
                        .await
                        .map_err(|error| {
                            let message = error.message.clone();
                            let lowered = message.to_lowercase();
                            if lowered.contains("no such method")
                                && lowered.contains("adduriwithcookies")
                                || lowered.contains("method not found")
                                    && lowered.contains("adduriwithcookies")
                            {
                                format!(
                                    "Task cookies require aria2 1.37.0-motrix.13 or a compatible engine. Update the download engine. ({message})"
                                )
                            } else {
                                message
                            }
                        }),
                }
            }
        };
        let first_options = match *self.connection_option_limit.read().unwrap() {
            None => options.clone(),
            Some(limit) => self.cap_connection_options(&options, limit),
        };
        match submit(first_options.clone()).await {
            Ok(gid) => Ok(gid),
            Err(error) => {
                let fallback_options = self.cap_connection_options(
                    &first_options,
                    STANDARD_ARIA2_CONNECTION_LIMIT,
                );
                let changed = fallback_options != first_options;
                if !changed || !is_connection_limit_range_error(&error) {
                    return Err(error);
                }
                *self.connection_option_limit.write().unwrap() =
                    Some(STANDARD_ARIA2_CONNECTION_LIMIT);
                submit(fallback_options).await
            }
        }
    }

    fn seeding_options(
        &self,
        seed_time: Option<i64>,
        seed_ratio: Option<f64>,
    ) -> Map<String, Value> {
        let (default_time, default_ratio) = *self.seeding_defaults.read().unwrap();
        let time = seed_time.or(default_time);
        let ratio = seed_ratio.or(default_ratio);
        let mut options = Map::new();
        if let Some(time) = time {
            if time > 0 {
                options.insert("seed-time".into(), json!(time.to_string()));
            }
        }
        if let Some(ratio) = ratio {
            options.insert("seed-ratio".into(), json!(ratio.to_string()));
        }
        options
    }

    pub async fn create_download(&self, params: CreateDownloadParams) -> Result<String, String> {
        let mut params = params;
        if let Some(cookies) = params.cookies.as_ref() {
            let prepared = self.prepare_download_cookies(cookies)?;
            if let Some(incompatible) = prepared
                .discarded
                .iter()
                .find(|d| d.reason != "expired" && d.reason != "duplicate")
            {
                return Err(format!("Incompatible task cookie: {:?}", incompatible.reason));
            }
            params.cookies = Some(prepared.cookies);
        }
        if params.legacy_checkpoint_activation.is_some()
            && !self.supports_legacy_http_activation().await?
        {
            return Err("legacyImport.errors.httpRequestUnsupported".into());
        }
        let mut uris = Vec::new();
        for source in params.uris {
            let trimmed = source.trim().to_string();
            if trimmed.is_empty() {
                return Err("Download source must not be empty".into());
            }
            if !uris.contains(&trimmed) {
                uris.push(trimmed);
            }
        }
        params.uris = uris;
        if let Some(extra_gid) = params.extra_engine_options.get("gid") {
            if !extra_gid.is_string() {
                return Err(
                    "aria2 addUri gid must contain exactly 16 hexadecimal characters".into(),
                );
            }
        }
        let requested_gid = params.gid.clone().or_else(|| {
            params
                .extra_engine_options
                .get("gid")
                .and_then(|v| v.as_str())
                .map(str::to_string)
        });
        if let Some(gid) = requested_gid.as_deref() {
            if !GID_HEX_RE.is_match(gid) {
                return Err(
                    "aria2 addUri gid must contain exactly 16 hexadecimal characters".into(),
                );
            }
        }
        if let Some(profile) = params.direct_resource_metadata_profile.as_deref() {
            let has_cookies = params.cookies.as_ref().map(|c| !c.is_empty()).unwrap_or(false);
            if has_cookies || self.get_direct_resource_metadata_profile().as_deref() != Some(profile)
            {
                return Err("aria2 HTTP request profile changed before download dispatch".into());
            }
        }

        let mut options = Map::new();
        if params.uris.iter().any(|uri| MAGNET_RE.is_match(uri)) {
            for (k, v) in self.seeding_options(None, None) {
                options.insert(k, v);
            }
        }
        options.insert("dir".into(), json!(params.save_dir));
        if let Some(filename) = params.filename.as_ref() {
            assert_safe_output_filename(&params.save_dir, filename)?;
            options.insert("out".into(), json!(filename));
        }
        if let Some(limit) = params.dl_limit.filter(|v| *v != 0) {
            options.insert("max-download-limit".into(), json!(limit.to_string()));
        }
        if let Some(limit) = params.ul_limit.filter(|v| *v != 0) {
            options.insert("max-upload-limit".into(), json!(limit.to_string()));
        }
        if params.pause {
            options.insert("pause".into(), json!("true"));
        }

        let metadata_profile = params.direct_resource_metadata_profile.as_deref();
        let mut request_headers: Vec<(String, String)> = params
            .headers
            .iter()
            .map(|(k, v)| (k.clone(), v.clone()))
            .collect();
        if metadata_profile == Some(DIRECT_RESOURCE_METADATA_PROFILE)
            && !has_request_header(&request_headers, "cookie")
        {
            request_headers.push(("Cookie".into(), String::new()));
        }
        if params
            .uris
            .iter()
            .all(|uri| HTTP_URI_RE.is_match(uri))
            && !has_request_header(&request_headers, "accept")
        {
            request_headers.push(("Accept".into(), "*/*".into()));
        }
        if !request_headers.is_empty() {
            let mut lines = Vec::with_capacity(request_headers.len());
            for (key, value) in &request_headers {
                assert_valid_http_header(key, value)?;
                lines.push(format!("{key}: {value}"));
            }
            options.insert("header".into(), json!(lines));
        }
        if let Some(user_agent) = params.user_agent.as_deref() {
            if has_c0_or_del(user_agent) {
                return Err("Task User-Agent must not contain control characters".into());
            }
            options.insert("user-agent".into(), json!(user_agent));
        }
        if let Some(connections) = params.connections {
            options.insert("split".into(), json!(connections.to_string()));
            options.insert(
                "max-connection-per-server".into(),
                json!(connections.to_string()),
            );
        }
        if metadata_profile == Some(DIRECT_RESOURCE_METADATA_PROFILE) {
            for (key, value) in [
                ("referer", ""),
                ("http-no-cache", "false"),
                ("conditional-get", "false"),
                ("use-head", "false"),
                ("no-netrc", "true"),
                ("http-user", ""),
                ("http-passwd", ""),
                ("http-auth-challenge", "false"),
                ("http-accept-gzip", "false"),
                ("no-want-digest-header", "false"),
            ] {
                options.insert(key.into(), json!(value));
            }
        }
        for (key, value) in &params.extra_engine_options {
            assert_safe_extra_engine_option(key, value)?;
            options.insert(key.clone(), value.clone());
        }
        if let Some(task_proxy) = params.proxy.as_deref().map(str::trim).filter(|s| !s.is_empty())
        {
            let normalized = normalize_aria2_task_proxy_url(task_proxy)
                .ok_or_else(|| "Task proxy must use aria2-compatible HTTP or HTTPS syntax".to_string())?;
            let credentials = extract_aria2_proxy_credentials(task_proxy)
                .ok_or_else(|| "Unsupported aria2 proxy credentials".to_string())?;
            let proxy_without_credentials = strip_aria2_proxy_credentials(task_proxy)
                .ok_or_else(|| "Unsupported aria2 proxy credentials".to_string())?;
            let _ = normalized;
            options.insert("all-proxy".into(), json!(proxy_without_credentials));
            options.insert("all-proxy-user".into(), json!(credentials.username));
            options.insert("all-proxy-passwd".into(), json!(credentials.password));
        }

        let automatic_tuning = params
            .performance_profile
            .as_deref()
            .map(|p| p.is_empty() || p == "auto")
            .unwrap_or(true);
        if let Some(file_allocation) = params.file_allocation.as_deref() {
            options.insert("file-allocation".into(), json!(file_allocation));
        } else if automatic_tuning
            && (params.total_size_bytes.is_some() || params.protocol.is_some())
        {
            let probe = probe_quick(&params.save_dir);
            let context = TuningContext {
                download_path: params.save_dir.clone(),
                total_size_bytes: params.total_size_bytes,
                protocol: params
                    .protocol
                    .clone()
                    .unwrap_or_else(|| "http".to_string()),
                is_multi_file: params.is_multi_file.unwrap_or(false),
            };
            let rec = recommend(&probe, Some(&context));
            options.insert("file-allocation".into(), json!(rec.file_allocation.as_str()));
            if !options.contains_key("split") {
                options.insert("split".into(), json!(rec.split.to_string()));
            }
            if !options.contains_key("min-split-size") {
                options.insert("min-split-size".into(), json!(rec.min_split_size.to_string()));
            }
        }
        if let Some(split) = params.split {
            if !options.contains_key("split") {
                options.insert("split".into(), json!(split.to_string()));
            }
        }
        if let Some(min_split) = params.min_split_size {
            if !options.contains_key("min-split-size") {
                options.insert("min-split-size".into(), json!(min_split.to_string()));
            }
        }
        if let Some(gid) = requested_gid.as_deref() {
            options.insert("gid".into(), json!(gid));
        }

        // 恢复控制是产品安全不变量，必须最后应用。
        if !matches!(params.resume_policy, ResumePolicy::None) {
            options.insert("always-resume".into(), json!("true"));
        }
        options.insert(
            "continue".into(),
            json!(if params.resume_policy == ResumePolicy::SequentialPrefix {
                "true"
            } else {
                "false"
            }),
        );

        if let Some(activation) = params.legacy_checkpoint_activation.as_ref() {
            let mut legacy_options = options_to_legacy(&options);
            let checkpoint = Aria2LegacyCheckpoint::new(self.rpc.clone());
            let legacy_params = LegacyHttpCreateParams {
                legacy_checkpoint_activation: Some(activation.clone()),
                gid: params.gid.clone(),
                uris: params.uris.clone(),
                filename: params.filename.clone(),
                save_dir: params.save_dir.clone(),
                resume_policy: resume_policy_name(params.resume_policy).into(),
                pause: params.pause,
                cookies_len: params.cookies.as_ref().map(|c| c.len()).unwrap_or(0),
                no_proxy: params.no_proxy.clone(),
                proxy: params.proxy.clone(),
            };
            pin_legacy_http_options(&legacy_params, &mut legacy_options, &checkpoint)
                .await
                .map_err(|e| e)?;
            options = legacy_options_to_map(&legacy_options);
        }

        if params.uris.iter().any(|uri| MAGNET_RE.is_match(uri)) {
            options.insert("max-file-not-found".into(), json!("0"));
            self.apply_bt_tracker_policy(
                &mut options,
                requested_gid.as_deref(),
                None,
                None,
            )
            .await;
        }
        if params.retain_request_context {
            if !self.supports_direct_task_retry().await? {
                return Err("Engine request retention is unavailable".into());
            }
            options.insert("http-resume-context".into(), json!("true"));
        }
        let actual_gid = self
            .add_uri_with_connection_fallback(
                params.uris.clone(),
                options,
                params.cookies.as_deref(),
            )
            .await?;
        if let Some(requested) = requested_gid.as_deref() {
            if actual_gid.to_lowercase() != requested.to_lowercase() {
                return Err(format!(
                    "aria2 returned gid {actual_gid} instead of reserved gid {requested}"
                ));
            }
        }
        Ok(requested_gid.unwrap_or(actual_gid))
    }

    pub async fn pause_task(&self, engine_task_id: &str) -> Result<(), String> {
        self.rpc
            .pause(engine_task_id)
            .await
            .map(|_| ())
            .map_err(rpc_error_message)
    }

    pub async fn resume_task(&self, engine_task_id: &str) -> Result<(), String> {
        self.rpc
            .unpause(engine_task_id)
            .await
            .map(|_| ())
            .map_err(rpc_error_message)
    }

    pub async fn remove_task(&self, engine_task_id: &str) -> Result<(), String> {
        self.rpc
            .remove(engine_task_id)
            .await
            .map(|_| ())
            .map_err(rpc_error_message)
    }

    pub async fn force_remove_task(&self, engine_task_id: &str) -> Result<(), String> {
        match self.rpc.force_remove(engine_task_id).await {
            Ok(_) => Ok(()),
            Err(err) if is_not_found_error(&err.message) => Ok(()),
            Err(err) => Err(rpc_error_message(err)),
        }
    }

    pub async fn get_engine_task_options(
        &self,
        engine_task_id: &str,
    ) -> Result<Option<Map<String, Value>>, String> {
        match self.rpc.get_option(engine_task_id).await {
            Ok(options) => Ok(Some(options)),
            Err(err) if is_not_found_error(&err.message) => Ok(None),
            Err(err) => Err(rpc_error_message(err)),
        }
    }

    pub async fn pause_all(&self) -> Result<(), String> {
        self.rpc
            .pause_all()
            .await
            .map(|_| ())
            .map_err(rpc_error_message)
    }

    pub async fn resume_all(&self) -> Result<(), String> {
        self.rpc
            .unpause_all()
            .await
            .map(|_| ())
            .map_err(rpc_error_message)
    }

    pub async fn change_position(
        &self,
        engine_task_id: &str,
        pos: i64,
        how: ChangePositionHow,
    ) -> Result<i64, String> {
        self.rpc
            .change_position(engine_task_id, pos, how)
            .await
            .map_err(rpc_error_message)
    }

    pub async fn get_task_status(
        &self,
        engine_task_id: &str,
    ) -> Result<Option<DownloadTask>, String> {
        match self.rpc.tell_status(engine_task_id, None).await {
            Ok(raw) => Ok(Some(translate_raw_to_task(&Aria2TaskStatus::raw(raw)))),
            Err(err) if is_not_found_error(&err.message) => Ok(None),
            Err(err) => Err(rpc_error_message(err)),
        }
    }

    /// 保留 aria2 原始 `tellStatus` 行（含 `followedBy` / `following` / `belongsTo`），
    /// 供磁力元数据 → 真实 BT GID 接力逻辑使用。等价上游 `rpcClient.tellStatus`。
    pub async fn get_raw_task_status(
        &self,
        engine_task_id: &str,
    ) -> Result<Option<Aria2RawStatus>, String> {
        match self.rpc.tell_status(engine_task_id, None).await {
            Ok(raw) => Ok(Some(raw)),
            Err(err) if is_not_found_error(&err.message) => Ok(None),
            Err(err) => Err(rpc_error_message(err)),
        }
    }

    /// 上游 `MagnetTracker` 元数据提交：以 metadata-only 模式向 aria2 添加磁力 URI，
    /// 不启动真实 BT 下载，解析完成后由调用方通过 `followedBy` 或 saved .torrent 接手。
    pub async fn add_magnet_metadata(
        &self,
        magnet_uri: &str,
        metadata_dir: &str,
        gid: Option<&str>,
    ) -> Result<String, String> {
        let options = crate::engines::motrix::magnet_tracker::metadata_submit_options(
            metadata_dir,
            gid,
        );
        let actual_gid = self
            .rpc
            .add_uri(vec![magnet_uri.to_string()], Some(options), None)
            .await
            .map_err(rpc_error_message)?;
        if let Some(requested) = gid {
            if actual_gid.to_lowercase() != requested.to_lowercase() {
                return Err(format!(
                    "aria2 returned gid {actual_gid} instead of reserved gid {requested}"
                ));
            }
        }
        Ok(gid.map(str::to_string).unwrap_or(actual_gid))
    }

    pub async fn get_task_files(&self, engine_task_id: &str) -> Result<Vec<TaskFile>, String> {
        self.rpc
            .get_files(engine_task_id)
            .await
            .map(|files| files.iter().map(translate_raw_file).collect())
            .map_err(rpc_error_message)
    }

    pub async fn change_option(
        &self,
        engine_task_id: &str,
        options: &BTreeMap<String, String>,
    ) -> Result<(), String> {
        let map: Map<String, Value> = options
            .iter()
            .map(|(k, v)| (k.clone(), json!(v)))
            .collect();
        self.rpc
            .change_option(engine_task_id, map)
            .await
            .map(|_| ())
            .map_err(rpc_error_message)
    }

    pub async fn get_task_peers(&self, engine_task_id: &str) -> Vec<TaskPeer> {
        match self.rpc.get_peers(engine_task_id).await {
            Ok(peers) => peers.iter().map(translate_peer).collect(),
            Err(_) => Vec::new(),
        }
    }

    pub async fn get_task_pieces(
        &self,
        engine_task_id: &str,
    ) -> Option<TaskPiecesResult> {
        let keys = vec![
            "pieceLength".to_string(),
            "numPieces".to_string(),
            "bitfield".to_string(),
        ];
        let raw = self
            .rpc
            .tell_status(engine_task_id, Some(&keys))
            .await
            .ok()?;
        // tell_status 反序列化会忽略 bitfield，另走原始 RPC 调用以保留字段。
        let value = self
            .rpc
            .call("aria2.tellStatus", vec![json!(engine_task_id), json!(keys)])
            .await
            .ok()?;
        let piece_length = value
            .get("pieceLength")
            .and_then(|v| v.as_str())
            .and_then(|s| s.parse::<u64>().ok())
            .unwrap_or(0);
        let num_pieces = value
            .get("numPieces")
            .and_then(|v| v.as_str())
            .and_then(|s| s.parse::<u64>().ok())
            .unwrap_or(0);
        let bitfield = value
            .get("bitfield")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string();
        let _ = raw;
        Some(TaskPiecesResult {
            piece_length,
            num_pieces,
            bitfield,
        })
    }

    pub async fn get_task_bt_tracker(&self, engine_task_id: &str) -> Result<Vec<String>, String> {
        let opts = match self.rpc.get_option(engine_task_id).await {
            Ok(opts) => opts,
            Err(err) if err.message.to_lowercase().contains("is not found") => {
                return Ok(Vec::new())
            }
            Err(err) => return Err(rpc_error_message(err)),
        };
        let raw = opts
            .get("bt-tracker")
            .and_then(|v| v.as_str())
            .unwrap_or("");
        if raw.is_empty() {
            return Ok(Vec::new());
        }
        Ok(raw
            .split(',')
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .collect())
    }

    pub async fn get_global_stats(&self) -> Result<GlobalStats, String> {
        self.rpc
            .get_global_stat()
            .await
            .map(|raw| translate_global_stat(&raw))
            .map_err(rpc_error_message)
    }

    pub async fn supports_legacy_bt_activation(&self) -> Result<bool, String> {
        let report = self.rpc.get_version().await.map_err(rpc_error_message)?;
        Ok(report
            .enabled_features
            .iter()
            .any(|f| f == "LegacyTorrentMetadataV1")
            && self.supports_legacy_checkpoint_import().await?)
    }

    pub async fn verify_legacy_bt_binding(&self, input: &LegacyBtBindingProof) -> bool {
        let Some(task) = self
            .get_task_status(&input.engine_task_id)
            .await
            .ok()
            .flatten()
        else {
            return false;
        };
        if task.engine_task_id != input.engine_task_id
            || task
                .info_hash
                .as_deref()
                .map(str::to_lowercase)
                .as_deref()
                != Some(input.info_hash.as_str())
        {
            return false;
        }
        let (files, options, trackers) = tokio::join!(
            self.get_task_files(&input.engine_task_id),
            self.get_engine_task_options(&input.engine_task_id),
            self.get_task_bt_tracker(&input.engine_task_id)
        );
        let (Ok(files), Ok(Some(options)), Ok(trackers)) = (files, options, trackers) else {
            return false;
        };
        let selected: BTreeSet<i64> = input.selected_files.iter().copied().collect();
        let platform = platform_name();
        let files_ok = files.len() == input.files.len()
            && files.iter().enumerate().all(|(index, file)| {
                let expected_path =
                    legacy_wire_path(&input.files[index].path, platform).unwrap_or_default();
                file.index == index
                    && file.path == expected_path
                    && file.size == input.files[index].length
                    && file.selected == selected.contains(&(index as i64))
            });
        let dir_ok = options
            .get("dir")
            .and_then(|v| v.as_str())
            .and_then(|v| legacy_wire_path(v, platform).ok())
            .as_deref()
            == legacy_wire_path(&input.save_dir, platform).ok().as_deref();
        let option_str = |key: &str| options.get(key).and_then(|v| v.as_str()).unwrap_or("");
        let number_eq = |key: &str, expected: f64| {
            option_str(key)
                .parse::<f64>()
                .map(|v| (v - expected).abs() < f64::EPSILON)
                .unwrap_or(false)
        };
        files_ok
            && dir_ok
            && option_str("bt-seed-unverified") == "false"
            && option_str("bt-hash-check-seed") == "false"
            && number_eq("seed-time", 0.0)
            && number_eq("seed-ratio", 0.0)
            && option_str("bt-remove-unselected-file") == "false"
            && option_str("allow-overwrite") == "false"
            && option_str("auto-file-renaming") == "false"
            && option_str("remove-control-file") == "false"
            && option_str("check-integrity") == "true"
            && trackers.join(",") == input.trackers.join(",")
    }

    pub async fn verify_legacy_http_binding(&self, input: &LegacyHttpBindingProof) -> bool {
        if !self
            .supports_legacy_http_activation()
            .await
            .unwrap_or(false)
        {
            return false;
        }
        verify_legacy_http_binding(&self.rpc, input).await
    }

    pub async fn supports_legacy_http_activation(&self) -> Result<bool, String> {
        if !self.supports_legacy_checkpoint_import().await? {
            return Ok(false);
        }
        if !self
            .rpc
            .get_version()
            .await
            .map_err(rpc_error_message)?
            .enabled_features
            .iter()
            .any(|f| f == "HttpRedirectPolicyV1")
        {
            return Ok(false);
        }
        let options = self.rpc.get_global_option().await.map_err(rpc_error_message)?;
        let header = options.get("header");
        Ok(match header {
            None | Some(Value::Null) => true,
            Some(Value::String(s)) => s.is_empty(),
            Some(Value::Array(lines)) => lines
                .iter()
                .all(|line| line.as_str().map(|s| s.trim().is_empty()).unwrap_or(false)),
            Some(_) => false,
        })
    }

    pub async fn add_torrent(&self, params: AddTorrentParams) -> Result<String, String> {
        let mut params = params;
        let legacy_metadata = if params.legacy_checkpoint_activation.is_some() {
            Some(params.metadata.clone())
        } else {
            None
        };
        if let Some(extra_gid) = params.extra_engine_options.get("gid") {
            if !extra_gid.is_string() {
                return Err(
                    "aria2 addTorrent gid must contain exactly 16 hexadecimal characters".into(),
                );
            }
        }
        let requested_gid = params.gid.clone().or_else(|| {
            params
                .extra_engine_options
                .get("gid")
                .and_then(|v| v.as_str())
                .map(str::to_string)
        });
        if let Some(gid) = requested_gid.as_deref() {
            if !GID_HEX_RE.is_match(gid) {
                return Err(
                    "aria2 addTorrent gid must contain exactly 16 hexadecimal characters".into(),
                );
            }
        }
        let mut opts = Map::new();
        opts.insert("dir".into(), json!(params.save_dir));
        opts.insert("pause".into(), json!(if params.pause { "true" } else { "false" }));
        if !params.selected_files.is_empty() {
            opts.insert(
                "select-file".into(),
                json!(format_file_selection(&params.selected_files, 1)),
            );
        }
        if let Some(root) = params.output_root.as_deref() {
            if !Path::new(root).is_absolute() {
                return Err("Torrent output root must be absolute".into());
            }
        }
        if !params.output_file_paths.is_empty() {
            let mut seen = BTreeSet::new();
            let mut mappings = Vec::with_capacity(params.output_file_paths.len());
            for mapping in &params.output_file_paths {
                if !(0..=MAX_SAFE_INTEGER).contains(&mapping.file_index)
                    || !seen.insert(mapping.file_index)
                    || mapping.relative_path.is_empty()
                    || mapping.relative_path.contains('\0')
                    || Path::new(&mapping.relative_path).is_absolute()
                    || WINDOWS_DRIVE_RE.is_match(&mapping.relative_path)
                {
                    return Err("Invalid torrent output file mapping".into());
                }
                let normalized = mapping.relative_path.replace('\\', "/");
                if normalized.split('/').any(|component| {
                    component.is_empty() || component == "." || component == ".."
                }) {
                    return Err("Invalid torrent output file mapping".into());
                }
                let output_path = match params.output_root.as_deref() {
                    Some(root) => Path::new(root).join(&mapping.relative_path),
                    None => Path::new(&mapping.relative_path).to_path_buf(),
                };
                mappings.push(format!(
                    "{}={}",
                    mapping.file_index + 1,
                    output_path.to_string_lossy()
                ));
            }
            opts.insert("index-out".into(), json!(mappings));
        }
        for (k, v) in self.seeding_options(params.seed_time, params.seed_ratio) {
            opts.insert(k, v);
        }
        if params.bt_seed_unverified {
            opts.insert("bt-seed-unverified".into(), json!("true"));
        }
        if params.check_integrity {
            opts.insert("check-integrity".into(), json!("true"));
        }
        if params.prioritize_preview_pieces {
            opts.insert("bt-prioritize-piece".into(), json!("head=10M,tail=10M"));
        }
        if let Some(limit) = params.dl_limit {
            opts.insert("max-download-limit".into(), json!(limit.to_string()));
        }
        if let Some(limit) = params.ul_limit {
            opts.insert("max-upload-limit".into(), json!(limit.to_string()));
        }
        for (key, value) in &params.extra_engine_options {
            assert_safe_extra_engine_option(key, value)?;
            opts.insert(key.clone(), value.clone());
        }
        if params.preserve_existing_files {
            for (key, value) in [
                ("allow-overwrite", "false"),
                ("auto-file-renaming", "false"),
                ("check-integrity", "true"),
                ("bt-seed-unverified", "false"),
                ("bt-remove-unselected-file", "false"),
            ] {
                opts.insert(key.into(), json!(value));
            }
        }
        if let Some(activation) = params.legacy_checkpoint_activation.as_ref() {
            if !params.pause
                || requested_gid.is_none()
                || params.selected_files.is_empty()
                || params.output_root.is_some()
                || !params.output_file_paths.is_empty()
            {
                return Err("Invalid legacy torrent activation".into());
            }
            if params
                .extra_engine_options
                .keys()
                .any(|key| key != "bt-tracker")
            {
                return Err("Unexpected legacy torrent options".into());
            }
            for (key, value) in [
                ("dir", params.save_dir.as_str()),
                ("pause", "true"),
                (
                    "select-file",
                    &format_file_selection(&params.selected_files, 1),
                ),
                ("allow-overwrite", "false"),
                ("auto-file-renaming", "false"),
                ("remove-control-file", "false"),
                ("check-integrity", "true"),
                ("bt-seed-unverified", "false"),
                ("bt-hash-check-seed", "false"),
                ("seed-time", "0"),
                ("seed-ratio", "0.0"),
                ("bt-remove-unselected-file", "false"),
                ("file-allocation", "none"),
                ("rpc-save-upload-metadata", "false"),
                ("bt-save-metadata", "false"),
                ("bt-exclude-tracker", ""),
                ("enable-peer-exchange", "false"),
                ("bt-enable-lpd", "false"),
            ] {
                opts.insert(key.into(), json!(value));
            }
            let _ = activation;
        } else {
            self.apply_bt_tracker_policy(
                &mut opts,
                requested_gid.as_deref(),
                Some(&params.metadata),
                Some(params.is_private),
            )
            .await;
        }
        if params.is_private && params.legacy_checkpoint_activation.is_none() {
            if self.bt_tracker_policy.read().unwrap().is_none() {
                opts.insert("bt-tracker".into(), json!(""));
            }
            opts.insert("bt-exclude-tracker".into(), json!(""));
            opts.insert("enable-peer-exchange".into(), json!("false"));
        }
        if let Some(gid) = requested_gid.as_deref() {
            opts.insert("gid".into(), json!(gid));
        }
        opts.insert("max-file-not-found".into(), json!("0"));
        if let Some(root) = params.output_root.as_deref() {
            if root == params.save_dir {
                let _ = std::fs::create_dir_all(&params.save_dir);
            }
        }
        let b64 = base64::engine::general_purpose::STANDARD
            .encode(legacy_metadata.as_deref().unwrap_or(&params.metadata));
        let actual_gid = if let Some(context) = params.legacy_checkpoint_activation.as_ref() {
            let reference = params
                .durable_metadata
                .as_ref()
                .ok_or_else(|| "Invalid durable torrent reference".to_string())?;
            let metadata = legacy_metadata.as_deref().unwrap();
            let digest = hex_lower(&Sha256::digest(metadata));
            if !DIGEST_RE.is_match(&reference.digest)
                || digest != reference.digest
                || !TOKEN_RE.is_match(&context.token)
                || ![&reference.path, &context.target_path, &params.save_dir]
                    .iter()
                    .all(|value| valid_wire_path_value(value))
            {
                return Err("Invalid durable torrent reference".into());
            }
            if !self.supports_legacy_bt_activation().await? {
                return Err("legacyImport.errors.checkpointUnavailable".into());
            }
            let wire_dir = legacy_wire_path(&params.save_dir, platform_name())
                .map_err(|_| "Invalid durable torrent reference".to_string())?;
            let wire_target = legacy_wire_path(&context.target_path, platform_name())
                .map_err(|_| "Invalid durable torrent reference".to_string())?;
            let wire_metadata = legacy_wire_path(&reference.path, platform_name())
                .map_err(|_| "Invalid durable torrent reference".to_string())?;
            opts.insert("dir".into(), json!(wire_dir));
            let input = json!({
                "token": context.token,
                "targetPath": wire_target,
                "metadataFile": wire_metadata,
                "metadataDigest": reference.digest,
                "metadata": b64,
                "options": opts,
            });
            if serde_json::to_vec(&input).map(|v| v.len()).unwrap_or(usize::MAX)
                > 2 * 1024 * 1024 - 4096
            {
                return Err("legacyImport.errors.tooLarge".into());
            }
            self.rpc
                .add_legacy_torrent_v1(input)
                .await
                .map_err(rpc_error_message)?
        } else {
            if params.durable_metadata.is_some() {
                return Err("Durable torrent reference requires legacy activation".into());
            }
            self.rpc
                .add_torrent(&b64, Some(Vec::new()), Some(opts))
                .await
                .map_err(rpc_error_message)?
        };
        if let Some(requested) = requested_gid.as_deref() {
            if actual_gid.to_lowercase() != requested.to_lowercase() {
                return Err(format!(
                    "aria2 returned gid {actual_gid} instead of reserved gid {requested}"
                ));
            }
        }
        Ok(params.gid.unwrap_or(actual_gid))
    }

    fn trusts_not_found(&self) -> bool {
        let report = self.feature_report.read().unwrap();
        !report.has_sqlite_persistence || has_durable_remove_semantics(&report.version)
    }

    pub async fn supports_direct_task_retry(&self) -> Result<bool, String> {
        let report = self.feature_report.read().unwrap().clone();
        if !report.has_sqlite_persistence {
            return Ok(false);
        }
        if let Some(cached) = *self.http_retry_methods.read().unwrap() {
            return Ok(cached);
        }
        let generation = self.http_retry_generation.load(Ordering::SeqCst);
        let methods = self.rpc.list_methods().await.map_err(rpc_error_message)?;
        if generation != self.http_retry_generation.load(Ordering::SeqCst) {
            return Err("Engine changed during HTTP retry capability discovery".into());
        }
        let supported = methods.iter().any(|m| m == "aria2.getHttpRetryStatusV1")
            && methods.iter().any(|m| m == "aria2.retryHttpDownloadV1");
        *self.http_retry_methods.write().unwrap() = Some(supported);
        Ok(supported)
    }

    pub async fn can_retry_direct_task(
        &self,
        engine_task_id: &str,
        uri: &str,
        output_path: &str,
    ) -> Result<bool, String> {
        if !self.supports_direct_task_retry().await? {
            return Ok(false);
        }
        let result = self
            .rpc
            .get_http_retry_status_v1(engine_task_id, uri, output_path)
            .await
            .map_err(rpc_error_message)?;
        Ok(result.get("available").and_then(|v| v.as_str()) == Some("true"))
    }

    /// 上游 2.7.3 `getHttpRetryProxyMode`：判断续传时应刷新到当前全局代理
    /// （`current`）、保持任务保存的旧路由（`saved`），或因为版本不足、
    /// 请求头含代理凭据、选项不可读/被并发修改而拒绝（`blocked`/`unsupported`）。
    pub async fn get_http_retry_proxy_mode(
        &self,
        gid: &str,
        has_request_headers: bool,
    ) -> HttpRetryProxyMode {
        let refresh = {
            let report = self.feature_report.read().unwrap();
            has_http_retry_proxy_refresh(&report.version)
        };
        if refresh && !has_request_headers {
            return HttpRetryProxyMode::Current;
        }
        let generation = self.http_retry_generation.load(Ordering::SeqCst);
        // 与上游一样永不把 RPC 错误或选项值写进诊断。
        let saved = match self.rpc.get_option(gid).await {
            Ok(saved) => saved,
            Err(_) => return HttpRetryProxyMode::Blocked,
        };
        if generation != self.http_retry_generation.load(Ordering::SeqCst) {
            return HttpRetryProxyMode::Blocked;
        }
        let mut lines: Vec<String> = Vec::new();
        let mut invalid_header_line = false;
        match saved.get("header") {
            Some(Value::String(line)) => lines.push(line.clone()),
            Some(Value::Array(items)) => {
                for item in items {
                    match item.as_str() {
                        Some(line) => lines.push(line.to_string()),
                        None => invalid_header_line = true,
                    }
                }
            }
            Some(Value::Null) | None => {}
            Some(_) => invalid_header_line = true,
        }
        if has_request_headers
            && (invalid_header_line
                || lines.is_empty()
                || lines.iter().any(|line| line.trim().is_empty()))
        {
            return HttpRetryProxyMode::Blocked;
        }
        let proxy_authorization_re =
            Regex::new(r"(?im)^\s*proxy-authorization\s*:").unwrap();
        if refresh && !lines.iter().any(|line| proxy_authorization_re.is_match(line)) {
            return HttpRetryProxyMode::Current;
        }
        let active = match self.rpc.get_global_option().await {
            Ok(active) => active,
            Err(_) => return HttpRetryProxyMode::Blocked,
        };
        if generation != self.http_retry_generation.load(Ordering::SeqCst) {
            return HttpRetryProxyMode::Blocked;
        }
        let same_route = HTTP_PROXY_OPTIONS.iter().all(|key| {
            matches!(
                (saved.get(*key), active.get(*key)),
                (Some(Value::String(saved_value)), Some(Value::String(active_value)))
                    if saved_value == active_value
            )
        });
        if same_route {
            HttpRetryProxyMode::Saved
        } else if refresh {
            HttpRetryProxyMode::Blocked
        } else {
            HttpRetryProxyMode::Unsupported
        }
    }

    pub async fn retry_direct_task(
        &self,
        engine_task_id: &str,
        uri: &str,
        output_path: &str,
        use_global_proxy: bool,
    ) -> Result<(), String> {
        let generation = self.http_retry_generation.load(Ordering::SeqCst);
        let refresh_supported = {
            let report = self.feature_report.read().unwrap();
            has_http_retry_proxy_refresh(&report.version)
        };
        if !self.supports_direct_task_retry().await?
            || generation != self.http_retry_generation.load(Ordering::SeqCst)
            || (use_global_proxy && !refresh_supported)
        {
            return Err("HTTP continuation is unavailable".into());
        }
        let gid = self
            .rpc
            .retry_http_download_v1(engine_task_id, uri, output_path, use_global_proxy)
            .await
            .map_err(rpc_error_message)?;
        if gid != engine_task_id {
            return Err("HTTP continuation changed the engine task identity".into());
        }
        Ok(())
    }

    pub async fn get_checkpoint_status(&self, output_path: &str) -> Result<Option<String>, String> {
        match self.rpc.get_checkpoint_status(output_path).await {
            Ok(status) => Ok(Some(
                if status.exists == "true" { "present" } else { "absent" }.to_string(),
            )),
            Err(err) => {
                let lowered = err.message.to_lowercase();
                if (lowered.contains("no such method") || lowered.contains("method not found"))
                    && lowered.contains("getcheckpointstatus")
                {
                    Ok(None)
                } else {
                    Err(rpc_error_message(err))
                }
            }
        }
    }

    pub async fn supports_legacy_checkpoint_import(&self) -> Result<bool, String> {
        Aria2LegacyCheckpoint::new(self.rpc.clone())
            .supported()
            .await
            .map_err(|e| e.to_string())
    }

    pub async fn inspect_legacy_checkpoint(
        &self,
        bytes: &[u8],
    ) -> Result<LegacyCheckpointInspection, String> {
        Aria2LegacyCheckpoint::new(self.rpc.clone())
            .inspect(bytes)
            .await
            .map_err(|e| e.to_string())
    }

    pub async fn import_legacy_checkpoint(
        &self,
        input: &LegacyCheckpointImportInput,
    ) -> Result<crate::engines::motrix::legacy_http::LegacyCheckpointReceipt, String> {
        Aria2LegacyCheckpoint::new(self.rpc.clone())
            .import(input)
            .await
            .map_err(|e| e.to_string())
    }

    pub async fn reconcile_legacy_checkpoint(
        &self,
        input: &LegacyCheckpointReconcileInput,
    ) -> Result<LegacyCheckpointReconciliation, String> {
        Aria2LegacyCheckpoint::new(self.rpc.clone())
            .reconcile(input)
            .await
            .map_err(|e| e.to_string())
    }

    pub async fn remove_download_result(&self, engine_task_id: &str) -> Result<(), String> {
        for attempt in 0..=6 {
            match self.rpc.remove_download_result(engine_task_id).await {
                Ok(_) => return Ok(()),
                Err(err) => {
                    if is_not_found_error(&err.message) && self.trusts_not_found() {
                        return Ok(());
                    }
                    let pending_stop = err.message
                        == format!("Could not remove download result of GID#{engine_task_id}");
                    if !pending_stop || attempt >= 6 {
                        return Err(rpc_error_message(err));
                    }
                    let delay = (100u64 * (1u64 << attempt)).min(1000);
                    tokio::time::sleep(Duration::from_millis(delay)).await;
                }
            }
        }
        Ok(())
    }

    pub async fn remove_download_results(
        &self,
        engine_task_ids: Vec<String>,
    ) -> Vec<Result<(), String>> {
        let mut settled = Vec::new();
        let trust_not_found = self.trusts_not_found();
        for chunk in engine_task_ids.chunks(REMOVE_RESULT_CHUNK_SIZE) {
            let calls = chunk
                .iter()
                .map(|gid| Aria2MethodCall {
                    method: "aria2.removeDownloadResult".into(),
                    params: vec![json!(gid)],
                })
                .collect::<Vec<_>>();
            let chunk_settled = match self.rpc.multicall_settled(calls).await {
                Ok(entries) => entries,
                Err(err) => {
                    let reason = rpc_error_message(err);
                    for _ in 0..(engine_task_ids.len()
                        - settled.len())
                    {
                        settled.push(Err(reason.clone()));
                    }
                    return settled;
                }
            };
            if chunk_settled.len() != chunk.len() {
                let reason = format!(
                    "multicall returned {} entries for {} calls",
                    chunk_settled.len(),
                    chunk.len()
                );
                for _ in 0..chunk.len() {
                    settled.push(Err(reason.clone()));
                }
                continue;
            }
            for entry in chunk_settled {
                match entry {
                    SettledResult::Fulfilled(_) => settled.push(Ok(())),
                    SettledResult::Rejected { reason } => {
                        if trust_not_found && is_not_found_error(&reason) {
                            settled.push(Ok(()));
                        } else {
                            settled.push(Err(reason));
                        }
                    }
                }
            }
        }
        settled
    }

    pub async fn get_upload_length(&self, engine_task_id: &str) -> u64 {
        let keys = vec!["uploadLength".to_string()];
        match self.rpc.tell_status(engine_task_id, Some(&keys)).await {
            Ok(raw) => raw.upload_length.trim().parse::<u64>().unwrap_or(0),
            Err(_) => 0,
        }
    }

    pub async fn list_waiting_task_ids(&self) -> Result<Vec<String>, String> {
        let mut ids = Vec::new();
        let page_size = 1000;
        let keys = vec!["gid".to_string()];
        let mut offset = 0;
        loop {
            let page = self
                .rpc
                .tell_waiting(offset, page_size, Some(&keys))
                .await
                .map_err(rpc_error_message)?;
            ids.extend(page.iter().map(|t| t.gid.clone()));
            if page.len() < page_size as usize {
                let mut seen = BTreeSet::new();
                ids.retain(|id| seen.insert(id.clone()));
                return Ok(ids);
            }
            offset += page_size;
            if offset > 10_000_000 {
                return Err("aria2 tellWaiting pagination did not terminate".into());
            }
        }
    }

    pub async fn list_active_and_waiting(&self) -> Result<Vec<(String, Option<String>)>, String> {
        let keys = vec!["gid".to_string(), "infoHash".to_string()];
        let (active, waiting) = tokio::join!(
            self.rpc.tell_active(Some(&keys)),
            self.rpc.tell_waiting(0, 1000, Some(&keys))
        );
        let active = active.map_err(rpc_error_message)?;
        let waiting = waiting.map_err(rpc_error_message)?;
        Ok(active
            .into_iter()
            .chain(waiting)
            .map(|t| (t.gid, t.info_hash.filter(|s| !s.is_empty())))
            .collect())
    }

    pub async fn list_stopped(&self) -> Result<Vec<(String, Option<String>)>, String> {
        let keys = vec!["gid".to_string(), "infoHash".to_string()];
        let stopped = self
            .rpc
            .tell_stopped(0, 1000, Some(&keys))
            .await
            .map_err(rpc_error_message)?;
        Ok(stopped
            .into_iter()
            .map(|t| (t.gid, t.info_hash.filter(|s| !s.is_empty())))
            .collect())
    }

    pub async fn get_history_count(
        &self,
        filter: Option<Aria2HistoryFilter>,
    ) -> Result<i64, String> {
        let result = self
            .rpc
            .get_download_result_count(filter)
            .await
            .map_err(rpc_error_message)?;
        result
            .count
            .trim()
            .parse::<i64>()
            .map_err(|_| format!("Engine returned non-numeric history count: {}", result.count))
    }

    pub async fn search_history(
        &self,
        query: Aria2SearchQuery,
        offset: i64,
        num: i64,
    ) -> Result<Vec<DownloadTask>, String> {
        let rows = self
            .rpc
            .search_download_result(query, offset, num, None)
            .await
            .map_err(rpc_error_message)?;
        Ok(rows
            .iter()
            .map(|raw| translate_raw_to_task(&Aria2TaskStatus::raw(raw.clone())))
            .collect())
    }

    pub async fn export_session(&self, file_path: &str) -> Result<(), String> {
        self.rpc
            .export_session(file_path)
            .await
            .map(|_| ())
            .map_err(rpc_error_message)
    }

    pub async fn requeue_from_history(
        &self,
        engine_task_id: &str,
        overrides: Option<Map<String, Value>>,
    ) -> Result<RequeueResult, String> {
        let result = self
            .rpc
            .requeue_download_result(engine_task_id, overrides)
            .await
            .map_err(rpc_error_message)?;
        Ok(RequeueResult {
            new_engine_task_id: result.gid,
            strategy: result.strategy,
        })
    }

    fn add_handler(&self, handlers: &HandlerList, handler: TaskEventHandler) -> u64 {
        let id = self.next_handler_id.fetch_add(1, Ordering::SeqCst);
        handlers.lock().unwrap().push((id, handler));
        id
    }

    fn remove_handler(handlers: &HandlerList, id: u64) {
        handlers.lock().unwrap().retain(|(handler_id, _)| *handler_id != id);
    }

    pub fn on_bt_download_complete(&self, handler: TaskEventHandler) -> u64 {
        self.add_handler(&self.bt_complete_handlers, handler)
    }

    pub fn remove_bt_download_complete_handler(&self, id: u64) {
        Self::remove_handler(&self.bt_complete_handlers, id);
    }

    pub fn on_download_complete(&self, handler: TaskEventHandler) -> u64 {
        self.add_handler(&self.download_complete_handlers, handler)
    }

    pub fn remove_download_complete_handler(&self, id: u64) {
        Self::remove_handler(&self.download_complete_handlers, id);
    }

    pub fn on_download_error(&self, handler: TaskEventHandler) -> u64 {
        self.add_handler(&self.download_error_handlers, handler)
    }

    pub fn remove_download_error_handler(&self, id: u64) {
        Self::remove_handler(&self.download_error_handlers, id);
    }
}

// ─── 辅助函数（逐行对应上游模块级函数） ─────────────────────────

pub async fn direct_resource_metadata_profile_from_global_options<F>(
    options: &BTreeMap<String, String>,
    access_file: F,
) -> Option<String>
where
    F: Fn(&str) -> bool,
{
    if options
        .get("header")
        .map(|value| value.split('\n').any(|line| !line.trim().is_empty()))
        .unwrap_or(false)
        || AMBIENT_HTTP_TEXT_OPTIONS
            .iter()
            .any(|name| options.get(*name).map(|v| !v.is_empty()).unwrap_or(false))
        || AMBIENT_HTTP_TRUE_OPTIONS
            .iter()
            .any(|name| is_aria2_true(options.get(*name).map(String::as_str)))
        || options.get("http-accept-gzip").map(String::as_str) != Some("false")
        || options.get("no-want-digest-header").map(String::as_str) != Some("false")
    {
        return None;
    }
    if !is_aria2_true(options.get("no-netrc").map(String::as_str)) {
        let netrc_path = options
            .get("netrc-path")
            .map(|value| value.trim())
            .unwrap_or("");
        if netrc_path.is_empty() || access_file(netrc_path) {
            return None;
        }
    }
    Some(DIRECT_RESOURCE_METADATA_PROFILE.to_string())
}

fn assert_safe_extra_engine_option(key: &str, value: &Value) -> Result<(), String> {
    let lower = key.to_lowercase();
    if RESERVED_TASK_PROXY_OPTIONS.contains(&lower.as_str()) {
        return Err(format!("Reserved aria2 proxy option: {key}"));
    }
    if RESERVED_ENGINE_SECURITY_OPTIONS.contains(&lower.as_str()) {
        return Err(format!("Reserved aria2 security option: {key}"));
    }
    if lower == "header" {
        let lines: Vec<&str> = match value {
            Value::String(s) => vec![s.as_str()],
            Value::Array(items) => items.iter().filter_map(|v| v.as_str()).collect(),
            _ => return Err("Invalid aria2 header option".into()),
        };
        for line in lines {
            assert_valid_http_header_line(line)?;
        }
    } else if lower == "referer" || lower == "user-agent" {
        match value {
            Value::String(s) if is_valid_http_header_value(s) => {}
            _ => return Err(format!("Invalid aria2 HTTP option value: {key}")),
        }
    }
    Ok(())
}

fn assert_safe_output_filename(save_dir: &str, filename: &str) -> Result<(), String> {
    if !is_download_filename(filename) {
        return Err("Task output filename must be a single safe filename".into());
    }
    let resolved_dir = resolve_path(save_dir);
    let resolved_target = resolve_path(&Path::new(&resolved_dir).join(filename).to_string_lossy());
    if Path::new(&resolved_target).parent() != Some(Path::new(&resolved_dir)) {
        return Err("Task output filename escapes save directory".into());
    }
    Ok(())
}

fn is_download_filename(name: &str) -> bool {
    if name.is_empty() || name == "." || name == ".." || name.contains('\0') {
        return false;
    }
    let path = Path::new(name);
    let mut components = path.components();
    matches!(components.next(), Some(Component::Normal(_))) && components.next().is_none()
}

fn resolve_path(value: &str) -> String {
    let path = Path::new(value);
    if path.is_absolute() {
        path.to_string_lossy().into_owned()
    } else {
        std::env::current_dir()
            .map(|cwd| cwd.join(path).to_string_lossy().into_owned())
            .unwrap_or_else(|_| value.to_string())
    }
}

fn assert_valid_http_header(name: &str, value: &str) -> Result<(), String> {
    if !HEADER_NAME_RE.is_match(name) {
        return Err(format!("Invalid HTTP header name: {name}"));
    }
    if !is_valid_http_header_value(value) {
        return Err(format!("Invalid HTTP header value for {name}"));
    }
    Ok(())
}

fn assert_valid_http_header_line(line: &str) -> Result<(), String> {
    let Some((name, value)) = line.split_once(':') else {
        return Err("Invalid HTTP header line".into());
    };
    assert_valid_http_header(name.trim(), value.trim())
}

fn is_valid_http_header_value(value: &str) -> bool {
    !value.chars().any(|c| c == '\r' || c == '\n' || c == '\0')
}

fn has_c0_or_del(value: &str) -> bool {
    value
        .chars()
        .any(|c| (c as u32) <= 0x1f || (c as u32) == 0x7f)
}

fn has_request_header(headers: &[(String, String)], expected_name: &str) -> bool {
    headers
        .iter()
        .any(|(name, _)| name.to_lowercase() == expected_name)
}

fn is_aria2_true(value: Option<&str>) -> bool {
    value.map(|v| v.to_lowercase() == "true").unwrap_or(false)
}

fn value_as_text_list(value: &Value) -> Option<Vec<String>> {
    match value {
        Value::String(s) => Some(s.split(',').map(|part| part.trim().to_string()).collect()),
        Value::Array(items) => Some(
            items
                .iter()
                .filter_map(|v| v.as_str().map(str::to_string))
                .collect(),
        ),
        _ => None,
    }
}

fn format_file_selection(indices: &[i64], base: i64) -> String {
    let mut values: Vec<i64> = indices.iter().map(|i| i + base).collect();
    values.sort_unstable();
    values.dedup();
    let mut parts = Vec::new();
    let mut start = 0;
    while start < values.len() {
        let mut end = start;
        while end + 1 < values.len() && values[end + 1] == values[end] + 1 {
            end += 1;
        }
        if start == end {
            parts.push(values[start].to_string());
        } else {
            parts.push(format!("{}-{}", values[start], values[end]));
        }
        start = end + 1;
    }
    parts.join(",")
}

fn valid_wire_path_value(value: &str) -> bool {
    let path = Path::new(value);
    path.is_absolute()
        && path.to_string_lossy() == value
        && value.len() <= 4096
        && !has_c0_or_del(value)
}

fn resume_policy_name(policy: ResumePolicy) -> &'static str {
    match policy {
        ResumePolicy::None => "none",
        ResumePolicy::Checkpoint => "checkpoint",
        ResumePolicy::SequentialPrefix => "sequential-prefix",
    }
}

fn options_to_legacy(options: &Map<String, Value>) -> LegacyHttpOptions {
    let mut legacy = LegacyHttpOptions::default();
    for (key, value) in options {
        if key == "header" {
            legacy.header = match value {
                Value::String(s) => vec![s.clone()],
                Value::Array(items) => items
                    .iter()
                    .filter_map(|v| v.as_str().map(str::to_string))
                    .collect(),
                _ => Vec::new(),
            };
        } else if let Some(value) = value.as_str() {
            legacy.set(key, value);
        }
    }
    legacy
}

fn legacy_options_to_map(options: &LegacyHttpOptions) -> Map<String, Value> {
    let mut map = Map::new();
    for (key, value) in &options.map {
        map.insert(key.clone(), json!(value));
    }
    if !options.header.is_empty() {
        map.insert("header".into(), json!(options.header));
    }
    map
}

fn probe_quick(save_dir: &str) -> DiskProbeResult {
    let platform = if cfg!(target_os = "macos") {
        DiskPlatform::Darwin
    } else if cfg!(windows) {
        DiskPlatform::Win32
    } else if cfg!(target_os = "linux") {
        DiskPlatform::Linux
    } else {
        DiskPlatform::Unknown
    };
    DiskProbeResult {
        platform,
        mount_point: save_dir.to_string(),
        fs_type: None,
        disk_type: DiskType::Unknown,
        is_internal: None,
        is_network_fs: false,
        free_bytes: None,
        confidence: ProbeConfidence::Low,
    }
}

fn platform_name() -> &'static str {
    if cfg!(windows) {
        "win32"
    } else {
        "linux"
    }
}

fn rpc_error_message(error: JsonRpcError) -> String {
    error.message
}

/// 为 QW 宿主建立到本地 aria2 的 WebSocket RPC 适配器。
pub async fn connect_motrix_adapter(
    port: u16,
    secret: &str,
) -> Result<Arc<Aria2Adapter>, String> {
    let transport = Arc::new(WebSocketTransport::new());
    let protocol = Arc::new(
        JsonRpcProtocol::new(
            transport.clone(),
            JsonRpcProtocolOptions {
                timeout_ms: Some(10_000),
                max_request_bytes: None,
            },
        )
        .map_err(|error| error.message)?,
    );
    let protocol_for_messages = Arc::clone(&protocol);
    transport.on_message(Arc::new(move |text| {
        protocol_for_messages.handle_message(&text);
    }));
    let rpc = Aria2RpcClient::new(transport.clone(), protocol, secret.to_string(), None);
    rpc.connect(port)
        .await
        .map_err(|error| format!("Motrix RPC connect failed: {}", error.message))?;
    let adapter = Aria2Adapter::new(rpc);
    adapter.connect().await?;
    Ok(adapter)
}

fn hex_lower(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn options(values: &[(&str, &str)]) -> BTreeMap<String, String> {
        values
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect()
    }

    #[test]
    fn direct_profile_requires_clean_global_options() {
        let clean = options(&[
            ("header", ""),
            ("referer", ""),
            ("http-accept-gzip", "false"),
            ("no-want-digest-header", "false"),
            ("no-netrc", "true"),
        ]);
        let profile = tokio_test_block_on(direct_resource_metadata_profile_from_global_options(
            &clean,
            |_| false,
        ));
        assert_eq!(profile.as_deref(), Some(DIRECT_RESOURCE_METADATA_PROFILE));
        let mut dirty = clean.clone();
        dirty.insert("conditional-get".into(), "true".into());
        assert!(tokio_test_block_on(
            direct_resource_metadata_profile_from_global_options(&dirty, |_| false)
        )
        .is_none());
        let mut missing_netrc = clean.clone();
        missing_netrc.remove("no-netrc");
        missing_netrc.insert("netrc-path".into(), "/tmp/.netrc".into());
        assert!(tokio_test_block_on(
            direct_resource_metadata_profile_from_global_options(&missing_netrc, |_| false)
        )
        .is_some());
        assert!(tokio_test_block_on(
            direct_resource_metadata_profile_from_global_options(&missing_netrc, |_| true)
        )
        .is_none());
    }

    #[test]
    fn extra_options_reject_reserved_and_invalid_headers() {
        assert!(assert_safe_extra_engine_option("all-proxy", &json!("http://x")).is_err());
        assert!(assert_safe_extra_engine_option("dir", &json!("/tmp")).is_err());
        assert!(assert_safe_extra_engine_option("header", &json!(["Bad\r\nLine"])).is_err());
        assert!(assert_safe_extra_engine_option("referer", &json!(1)).is_err());
        assert!(assert_safe_extra_engine_option("referer", &json!("https://a")).is_ok());
    }

    #[test]
    fn filenames_and_file_selection_match_upstream() {
        assert!(assert_safe_output_filename("/tmp", "a.bin").is_ok());
        assert!(assert_safe_output_filename("/tmp", "../a.bin").is_err());
        assert!(assert_safe_output_filename("/tmp", "a/b").is_err());
        assert_eq!(format_file_selection(&[2, 0, 1, 4], 1), "1-3,5");
    }

    fn start_mock_aria2_rpc() -> (u16, Arc<std::sync::atomic::AtomicBool>, std::thread::JoinHandle<()>) {
        use std::io::{Read, Write};
        use std::net::TcpListener;
        fn read_frame(stream: &mut std::net::TcpStream) -> Option<Vec<u8>> {
            let mut head = [0u8; 2];
            stream.read_exact(&mut head).ok()?;
            let opcode = head[0] & 0x0f;
            let masked = head[1] & 0x80 != 0;
            let mut len = (head[1] & 0x7f) as usize;
            if len == 126 {
                let mut ext = [0u8; 2];
                stream.read_exact(&mut ext).ok()?;
                len = u16::from_be_bytes(ext) as usize;
            } else if len == 127 {
                let mut ext = [0u8; 8];
                stream.read_exact(&mut ext).ok()?;
                len = u64::from_be_bytes(ext) as usize;
            }
            let mut mask = [0u8; 4];
            if masked {
                stream.read_exact(&mut mask).ok()?;
            }
            let mut payload = vec![0u8; len];
            stream.read_exact(&mut payload).ok()?;
            if masked {
                for (i, b) in payload.iter_mut().enumerate() {
                    *b ^= mask[i % 4];
                }
            }
            if opcode == 0x8 {
                return None;
            }
            Some(payload)
        }
        fn write_text(stream: &mut std::net::TcpStream, text: &str) {
            let bytes = text.as_bytes();
            let mut frame = vec![0x81u8];
            if bytes.len() < 126 {
                frame.push(bytes.len() as u8);
            } else if bytes.len() <= 0xffff {
                frame.push(126);
                frame.extend_from_slice(&(bytes.len() as u16).to_be_bytes());
            } else {
                frame.push(127);
                frame.extend_from_slice(&(bytes.len() as u64).to_be_bytes());
            }
            frame.extend_from_slice(bytes);
            let _ = stream.write_all(&frame);
        }
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let stop2 = Arc::clone(&stop);
        let handle = std::thread::spawn(move || {
            let Ok((mut stream, _)) = listener.accept() else { return };
            let mut handshake = Vec::new();
            let mut byte = [0u8; 1];
            while !handshake.ends_with(b"\r\n\r\n") {
                if stream.read_exact(&mut byte).is_err() {
                    return;
                }
                handshake.push(byte[0]);
                if handshake.len() > 8192 {
                    return;
                }
            }
            let head = String::from_utf8_lossy(&handshake);
            let key = head
                .lines()
                .find_map(|line| {
                    let lower = line.to_ascii_lowercase();
                    lower
                        .strip_prefix("sec-websocket-key:")
                        .map(|_| line["sec-websocket-key:".len()..].trim().to_string())
                })
                .unwrap_or_default();
            let mut hasher = <sha1::Sha1 as sha1::Digest>::new();
            sha1::Digest::update(
                &mut hasher,
                format!("{key}258EAFA5-E914-47DA-95CA-C5AB0DC85B11").as_bytes(),
            );
            let accept = base64::engine::general_purpose::STANDARD
                .encode(sha1::Digest::finalize(hasher));
            let response = format!(
                "HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Accept: {accept}\r\n\r\n"
            );
            let _ = stream.write_all(response.as_bytes());
            while !stop2.load(Ordering::Relaxed) {
                let Some(payload) = read_frame(&mut stream) else { break };
                let Ok(value) = serde_json::from_slice::<Value>(&payload) else { continue };
                let method = value.get("method").and_then(Value::as_str).unwrap_or("");
                let result = match method {
                    "aria2.getVersion" => json!({
                        "version": "1.37.0-motrix.3",
                        "enabledFeatures": ["BitTorrent", "SQLite3-Persistence"]
                    }),
                    "system.listMethods" => json!([
                        "aria2.getHttpRetryStatusV1",
                        "aria2.retryHttpDownloadV1"
                    ]),
                    "aria2.addUri" => json!("0123456789abcdef"),
                    "aria2.tellStatus" => json!({
                        "gid": "0123456789abcdef",
                        "status": "active",
                        "totalLength": "4096",
                        "completedLength": "2048",
                        "downloadSpeed": "1024",
                        "uploadSpeed": "0",
                        "connections": "4",
                        "files": [{
                            "index": "1",
                            "path": "mock.bin",
                            "length": "4096",
                            "completedLength": "2048",
                            "selected": "true",
                            "uris": [{"uri": "http://example.com/mock.bin", "status": "used"}]
                        }]
                    }),
                    _ => json!("ok"),
                };
                let reply = json!({"jsonrpc": "2.0", "id": value.get("id").cloned().unwrap_or(Value::Null), "result": result});
                write_text(&mut stream, &reply.to_string());
            }
        });
        (port, stop, handle)
    }

    #[test]
    fn connect_helper_create_download_and_status_roundtrip() {
        let (port, stop, handle) = start_mock_aria2_rpc();
        let save_dir = std::env::temp_dir().join(format!(
            "qw-motrix-adapter-e2e-{}-{}",
            std::process::id(),
            now_ms()
        ));
        std::fs::create_dir_all(&save_dir).unwrap();
        let mut params = CreateDownloadParams::default();
        params.retain_request_context = true;
        params.uris = vec!["http://example.com/mock.bin".into()];
        params.save_dir = save_dir.to_string_lossy().into_owned();
        params.filename = Some("mock.bin".into());
        params.connections = Some(4);
        params.user_agent = Some("aria2/1.37.0".into());
        let (gid, status) = tokio_test_block_on(async {
            let adapter = connect_motrix_adapter(port, "secret")
                .await
                .expect("mock RPC adapter should connect");
            let gid = adapter
                .create_download(params)
                .await
                .expect("create_download should succeed");
            let status = adapter
                .get_task_status(&gid)
                .await
                .expect("tellStatus should succeed")
                .expect("task should exist");
            (gid, status)
        });
        assert_eq!(gid, "0123456789abcdef");
        assert_eq!(status.total_bytes, 4096);
        assert_eq!(status.downloaded_bytes, 2048);
        assert_eq!(status.download_speed, 1024);
        assert_eq!(status.status, TaskStatus::Downloading);
        stop.store(true, Ordering::Relaxed);
        // 仅一次连接的 mock 线程可能仍阻塞在 read_frame；不 join，随测试进程回收。
        drop(handle);
        let _ = std::fs::remove_dir_all(&save_dir);
    }

    fn tokio_test_block_on<F: std::future::Future>(future: F) -> F::Output {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap()
            .block_on(future)
    }
}