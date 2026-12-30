//! 逐行移植自 Motrix `src/core/engine/aria2/aria2-rpc-client.ts` 与
//! `src/core/engine/aria2/aria2-network-dns.ts`（MIT License，
//! Copyright (c) 2018-present Dr_rOot）。

use crate::engines::motrix::aria2_pause_state::Aria2PauseState;
use crate::engines::motrix::json_rpc_protocol::{
    JsonRpcCall, JsonRpcCallOptions, JsonRpcError, JsonRpcErrorKind, JsonRpcProtocol, SettledResult,
};
use crate::engines::motrix::task_cookies::DownloadCookie;
use crate::engines::motrix::task_file_metadata::TaskFileMetadataRpc;
use crate::engines::motrix::types::*;
use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};
use std::collections::HashMap;
use std::future::Future;
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, Weak};
use std::time::{Duration, Instant};
use tokio::sync::Notify;

pub const BASE_RPC_STARTUP_MS: u64 = crate::engines::motrix::startup::BASE_RPC_STARTUP_MS as u64;
pub const ADD_TORRENT_TIMEOUT_MS: u64 = 60_000;

const SECRET_EXEMPT_METHODS: &[&str] = &["system.listMethods", "system.listNotifications"];

const DNS_REFRESH_METHODS: &[&str] = &[
    "aria2.addUri",
    "aria2.addUriWithCookies",
    "aria2.addTorrent",
    "aria2.addMetalink",
    "aria2.retryHttpDownloadV1",
    "aria2.requeueDownloadResult",
    "aria2.unpause",
    "aria2.unpauseAll",
    "aria2.getVersion",
];

pub type RpcBoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct TransportError {
    /// 对应 Node `err.code`（例如 `ECONNREFUSED` / `ECONNRESET` / `ETIMEDOUT`）。
    pub code: Option<String>,
    pub message: String,
}

impl TransportError {
    pub fn new(code: Option<&str>, message: impl Into<String>) -> Self {
        Self {
            code: code.map(str::to_string),
            message: message.into(),
        }
    }
}

pub trait Aria2Transport: Send + Sync {
    fn connect<'a>(&'a self, url: &'a str) -> RpcBoxFuture<'a, Result<(), TransportError>>;
    fn disconnect(&self);
    fn is_connected(&self) -> bool;
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct Aria2Event {
    #[serde(default)]
    pub gid: String,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct EngineConnectionSnapshot {
    pub transport: String,
    pub connected: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ChangePositionHow {
    PosSet,
    PosCur,
    PosEnd,
}

impl ChangePositionHow {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::PosSet => "POS_SET",
            Self::PosCur => "POS_CUR",
            Self::PosEnd => "POS_END",
        }
    }
}

pub type EventHandler = Arc<dyn Fn(Aria2Event) + Send + Sync>;
pub type MetadataListener = Arc<dyn Fn(Option<String>) + Send + Sync>;
pub type ReadDnsNetworkFn = Arc<dyn Fn() -> Option<String> + Send + Sync>;

pub struct Aria2RpcClient {
    transport: Arc<dyn Aria2Transport>,
    protocol: Arc<JsonRpcProtocol>,
    secret: Mutex<String>,
    read_dns_network: Option<ReadDnsNetworkFn>,
    dns_network: Mutex<Option<String>>,
    dns_refresh_lock: tokio::sync::Mutex<()>,
    dns_revision: AtomicU64,
    dns_generation: AtomicU64,
    dns_connected: AtomicBool,
    notification_handlers: Mutex<HashMap<String, HashMap<u64, EventHandler>>>,
    next_handler_id: AtomicU64,
    pause_state: Mutex<Aria2PauseState>,
    request_sequence: AtomicU64,
    metadata_listeners: Mutex<HashMap<u64, MetadataListener>>,
    next_listener_id: AtomicU64,
    connecting: AtomicBool,
    cancelled: AtomicBool,
    cancel: Notify,
}

impl Aria2RpcClient {
    pub fn new(
        transport: Arc<dyn Aria2Transport>,
        protocol: Arc<JsonRpcProtocol>,
        secret: impl Into<String>,
        read_dns_network: Option<ReadDnsNetworkFn>,
    ) -> Arc<Self> {
        let initial_network = read_dns_network.as_ref().and_then(|reader| reader());
        let client = Arc::new(Self {
            transport,
            protocol: Arc::clone(&protocol),
            secret: Mutex::new(secret.into()),
            read_dns_network,
            dns_network: Mutex::new(initial_network),
            dns_refresh_lock: tokio::sync::Mutex::new(()),
            dns_revision: AtomicU64::new(0),
            dns_generation: AtomicU64::new(0),
            dns_connected: AtomicBool::new(true),
            notification_handlers: Mutex::new(HashMap::new()),
            next_handler_id: AtomicU64::new(1),
            pause_state: Mutex::new(Aria2PauseState::new()),
            request_sequence: AtomicU64::new(0),
            metadata_listeners: Mutex::new(HashMap::new()),
            next_listener_id: AtomicU64::new(1),
            connecting: AtomicBool::new(false),
            cancelled: AtomicBool::new(false),
            cancel: Notify::new(),
        });
        let weak: Weak<Self> = Arc::downgrade(&client);
        protocol.on_notification(Arc::new(move |method, params| {
            if let Some(client) = weak.upgrade() {
                client.handle_notification(method, params);
            }
        }));
        client
    }

    // ─── Metadata listeners ─────────────────────────────────────

    pub fn add_metadata_listener(&self, handler: MetadataListener) -> u64 {
        let id = self.next_listener_id.fetch_add(1, Ordering::SeqCst);
        self.metadata_listeners.lock().unwrap().insert(id, handler);
        id
    }

    pub fn remove_metadata_listener(&self, id: u64) {
        self.metadata_listeners.lock().unwrap().remove(&id);
    }

    /// 对应上游 `onTaskMetadataChanged(handler): Unsubscribe`。
    pub fn on_task_metadata_changed(&self, handler: MetadataListener) -> u64 {
        self.add_metadata_listener(handler)
    }

    fn invalidate_task_metadata(&self, gid: Option<String>) {
        let listeners: Vec<MetadataListener> = self
            .metadata_listeners
            .lock()
            .unwrap()
            .values()
            .cloned()
            .collect();
        for listener in listeners {
            listener(gid.clone());
        }
    }

    // ─── Connection ──────────────────────────────────────────────

    pub async fn connect(&self, port: u16) -> Result<(), JsonRpcError> {
        self.connect_with_timeout(port, BASE_RPC_STARTUP_MS).await
    }

    pub async fn connect_with_timeout(
        &self,
        port: u16,
        timeout_ms: u64,
    ) -> Result<(), JsonRpcError> {
        if self.connecting.swap(true, Ordering::SeqCst) {
            return Err(JsonRpcError {
                kind: JsonRpcErrorKind::Transport,
                message: "RPC connection already in progress".into(),
            });
        }
        self.cancelled.store(false, Ordering::SeqCst);
        self.pause_state.lock().unwrap().clear();
        self.invalidate_task_metadata(None);
        self.dns_connected.store(true, Ordering::SeqCst);
        let url = format!("ws://127.0.0.1:{port}/jsonrpc");
        let deadline = Instant::now() + Duration::from_millis(timeout_ms);
        let timeout_error = || JsonRpcError {
            kind: JsonRpcErrorKind::Timeout,
            message: format!("aria2 RPC startup timed out after {timeout_ms}ms"),
        };
        let cancelled = || JsonRpcError {
            kind: JsonRpcErrorKind::Transport,
            message: "RPC connection cancelled".into(),
        };
        let result: Result<(), JsonRpcError> = async {
            loop {
                if self.cancelled.load(Ordering::SeqCst) {
                    return Err(cancelled());
                }
                let now = Instant::now();
                if now >= deadline {
                    return Err(timeout_error());
                }
                let remaining = deadline - now;
                let attempt = tokio::select! {
                    _ = tokio::time::sleep(remaining) => Err(timeout_error()),
                    _ = self.cancel.notified() => Err(cancelled()),
                    result = self.transport.connect(&url) => result.map_err(|err| JsonRpcError {
                        kind: JsonRpcErrorKind::Transport,
                        message: if let Some(code) = &err.code {
                            format!("{}: {}", code, err.message)
                        } else {
                            err.message.clone()
                        },
                    }),
                };
                match attempt {
                    Ok(()) => break,
                    Err(error) => {
                        let retryable_code = {
                            // 原始错误码需单独获取：尝试从 message 前缀识别。
                            error.kind == JsonRpcErrorKind::Transport
                                && ["ECONNREFUSED", "ECONNRESET", "ETIMEDOUT"]
                                    .iter()
                                    .any(|code| error.message.starts_with(&format!("{code}:")))
                        };
                        if error.kind == JsonRpcErrorKind::Timeout {
                            return Err(timeout_error());
                        }
                        if !retryable_code {
                            return Err(error);
                        }
                        let now = Instant::now();
                        if now >= deadline {
                            return Err(timeout_error());
                        }
                        let wait = (deadline - now).min(Duration::from_millis(500));
                        tokio::select! {
                            _ = tokio::time::sleep(wait) => {}
                            _ = self.cancel.notified() => return Err(cancelled()),
                        }
                    }
                }
            }
            if self.cancelled.load(Ordering::SeqCst) {
                self.transport.disconnect();
                return Err(cancelled());
            }
            *self.dns_network.lock().unwrap() =
                self.read_dns_network.as_ref().and_then(|reader| reader());
            self.dns_connected.store(true, Ordering::SeqCst);
            Ok(())
        }
        .await;
        self.connecting.store(false, Ordering::SeqCst);
        result
    }

    pub fn disconnect(&self) {
        self.cancelled.store(true, Ordering::SeqCst);
        self.cancel.notify_waiters();
        self.dns_connected.store(false, Ordering::SeqCst);
        self.dns_generation.fetch_add(1, Ordering::SeqCst);
        self.dns_network.lock().unwrap().take();
        self.pause_state.lock().unwrap().clear();
        self.invalidate_task_metadata(None);
        self.transport.disconnect();
    }

    pub fn is_connected(&self) -> bool {
        self.transport.is_connected()
    }

    pub fn get_connection_status(&self) -> EngineConnectionSnapshot {
        EngineConnectionSnapshot {
            transport: "websocket".into(),
            connected: self.transport.is_connected(),
        }
    }

    // ─── Secret injection ────────────────────────────────────────

    pub fn set_secret(&self, secret: impl Into<String>) {
        *self.secret.lock().unwrap() = secret.into();
    }

    fn secret(&self) -> String {
        self.secret.lock().unwrap().clone()
    }

    fn with_secret(&self, params: Vec<Value>) -> Vec<Value> {
        let secret = self.secret();
        if secret.is_empty() {
            return params;
        }
        let mut out = Vec::with_capacity(params.len() + 1);
        out.push(Value::String(format!("token:{secret}")));
        out.extend(params);
        out
    }

    fn params_with_secret_if_needed(&self, method: &str, params: Vec<Value>) -> Vec<Value> {
        if SECRET_EXEMPT_METHODS.contains(&method) {
            params
        } else {
            self.with_secret(params)
        }
    }

    async fn refresh_network_dns(&self) -> Result<(), JsonRpcError> {
        let Some(reader) = &self.read_dns_network else {
            return Ok(());
        };
        let Some(network) = reader() else {
            return Ok(());
        };
        if self.dns_network.lock().unwrap().as_deref() == Some(network.as_str()) {
            return Ok(());
        }
        let _guard = self.dns_refresh_lock.lock().await;
        let generation = self.dns_generation.load(Ordering::SeqCst);
        if !self.dns_connected.load(Ordering::SeqCst) {
            return Ok(());
        }
        if self.dns_network.lock().unwrap().as_deref() == Some(network.as_str()) {
            return Ok(());
        }
        let revision = self.dns_revision.load(Ordering::SeqCst);
        let options = match self
            .call_internal("aria2.getGlobalOption", vec![], false)
            .await
        {
            Ok(Value::Object(map)) => map,
            _ => return Ok(()),
        };
        if !self.dns_connected.load(Ordering::SeqCst)
            || generation != self.dns_generation.load(Ordering::SeqCst)
        {
            return Err(JsonRpcError {
                kind: JsonRpcErrorKind::Transport,
                message: "aria2 disconnected during DNS refresh".into(),
            });
        }
        if revision != self.dns_revision.load(Ordering::SeqCst) {
            return Ok(());
        }
        let value = options
            .get("async-dns")
            .and_then(|v| v.as_str())
            .filter(|v| *v == "true" || *v == "false")
            .map(str::to_string);
        if let Some(value) = value {
            let _ = self
                .call_internal(
                    "aria2.changeGlobalOption",
                    vec![json!({"async-dns": value})],
                    false,
                )
                .await;
        }
        if revision == self.dns_revision.load(Ordering::SeqCst) {
            *self.dns_network.lock().unwrap() = Some(network);
        }
        Ok(())
    }

    /// 通用调用：DNS 刷新 → 秘密注入 → 超时 → 结果对账。
    pub async fn call(&self, method: &str, params: Vec<Value>) -> Result<Value, JsonRpcError> {
        if DNS_REFRESH_METHODS.contains(&method) {
            self.refresh_network_dns().await?;
        }
        self.call_internal(method, params, true).await
    }

    async fn call_internal(
        &self,
        method: &str,
        params: Vec<Value>,
        _allow_dns: bool,
    ) -> Result<Value, JsonRpcError> {
        let sequence = self.request_sequence.fetch_add(1, Ordering::SeqCst) + 1;
        let final_params = self.params_with_secret_if_needed(method, params.clone());
        // 大文件映射初始化可能较慢（即便请求仍在线上预算内）。
        let options = if method == "aria2.addTorrent" {
            JsonRpcCallOptions {
                timeout_ms: Some(ADD_TORRENT_TIMEOUT_MS),
            }
        } else {
            JsonRpcCallOptions::default()
        };
        let result = self.protocol.call(method, final_params, options).await?;
        Ok(self.reconcile_result(method, &params, result, sequence))
    }

    fn reconcile_result(
        &self,
        method: &str,
        params: &[Value],
        result: Value,
        sequence: u64,
    ) -> Value {
        if method == "aria2.changeOption" && result == json!("OK") {
            if let Some(gid) = params.first().and_then(|v| v.as_str()) {
                // 含选择、输出路径与影响 URI 的任务选项。
                self.invalidate_task_metadata(Some(gid.to_string()));
            }
        }
        self.pause_state
            .lock()
            .unwrap()
            .reconcile(method, params, result, sequence)
    }

    // ─── Download management ─────────────────────────────────────

    pub async fn add_uri(
        &self,
        uris: Vec<String>,
        options: Option<Map<String, Value>>,
        position: Option<i64>,
    ) -> Result<String, JsonRpcError> {
        let mut params = vec![json!(uris)];
        if let Some(options) = options {
            params.push(Value::Object(options));
        }
        if let Some(position) = position {
            params.push(json!(position));
        }
        let value = self.call("aria2.addUri", params).await?;
        Ok(value.as_str().unwrap_or("").to_string())
    }

    pub async fn add_uri_with_cookies(
        &self,
        uris: Vec<String>,
        cookies: &[DownloadCookie],
        options: Option<Map<String, Value>>,
        position: Option<i64>,
    ) -> Result<String, JsonRpcError> {
        let cookie_values = serde_json::to_value(cookies).unwrap_or_else(|_| json!([]));
        let mut params = vec![json!(uris), cookie_values];
        if options.is_some() || position.is_some() {
            params.push(Value::Object(options.unwrap_or_default()));
        }
        if let Some(position) = position {
            params.push(json!(position));
        }
        let value = self.call("aria2.addUriWithCookies", params).await?;
        Ok(value.as_str().unwrap_or("").to_string())
    }

    pub async fn add_torrent(
        &self,
        torrent_base64: &str,
        uris: Option<Vec<String>>,
        options: Option<Map<String, Value>>,
    ) -> Result<String, JsonRpcError> {
        let mut params = vec![json!(torrent_base64)];
        if let Some(uris) = uris {
            params.push(json!(uris));
        }
        if let Some(options) = options {
            params.push(Value::Object(options));
        }
        let value = self.call("aria2.addTorrent", params).await?;
        Ok(value.as_str().unwrap_or("").to_string())
    }

    pub async fn add_metalink(
        &self,
        metalink_base64: &str,
        options: Option<Map<String, Value>>,
    ) -> Result<Vec<String>, JsonRpcError> {
        let mut params = vec![json!(metalink_base64)];
        if let Some(options) = options {
            params.push(Value::Object(options));
        }
        let value = self.call("aria2.addMetalink", params).await?;
        Ok(serde_json::from_value(value).unwrap_or_default())
    }

    // ─── Task control ────────────────────────────────────────────

    pub async fn remove(&self, gid: &str) -> Result<String, JsonRpcError> {
        string_result(self.call("aria2.remove", vec![json!(gid)]).await?)
    }

    pub async fn force_remove(&self, gid: &str) -> Result<String, JsonRpcError> {
        string_result(self.call("aria2.forceRemove", vec![json!(gid)]).await?)
    }

    pub async fn pause(&self, gid: &str) -> Result<String, JsonRpcError> {
        string_result(self.call("aria2.pause", vec![json!(gid)]).await?)
    }

    pub async fn force_pause(&self, gid: &str) -> Result<String, JsonRpcError> {
        string_result(self.call("aria2.forcePause", vec![json!(gid)]).await?)
    }

    /// 优雅 BT 暂停会在 tracker 请求排空后才确认；对该已接受的暂停在
    /// 原 settle 截止期内每 100ms 重试一次 unpause。
    pub async fn unpause(&self, gid: &str) -> Result<String, JsonRpcError> {
        let pause = self
            .pause_state
            .lock()
            .unwrap()
            .get_pending_pause(gid)
            .cloned();
        let was_unconfirmed = pause
            .as_ref()
            .map(|p| p.confirmed_by.is_none())
            .unwrap_or(false);
        loop {
            match self.call("aria2.unpause", vec![json!(gid)]).await {
                Ok(value) => return string_result(value),
                Err(error) => {
                    let same_pending =
                        |state: &Aria2PauseState| state.get_pending_pause(gid).cloned() == pause;
                    if pause.is_none()
                        || !was_unconfirmed
                        || error.kind != JsonRpcErrorKind::Remote
                        || error.message != format!("GID#{gid} cannot be unpaused now")
                        || !same_pending(&self.pause_state.lock().unwrap())
                    {
                        return Err(error);
                    }
                    tokio::time::sleep(Duration::from_millis(100)).await;
                    // 断连、过期或更新的暂停让恢复意图失效。
                    if !same_pending(&self.pause_state.lock().unwrap()) {
                        return Err(error);
                    }
                }
            }
        }
    }

    pub async fn pause_all(&self) -> Result<String, JsonRpcError> {
        string_result(self.call("aria2.pauseAll", vec![]).await?)
    }

    pub async fn unpause_all(&self) -> Result<String, JsonRpcError> {
        string_result(self.call("aria2.unpauseAll", vec![]).await?)
    }

    pub async fn remove_download_result(&self, gid: &str) -> Result<String, JsonRpcError> {
        string_result(
            self.call("aria2.removeDownloadResult", vec![json!(gid)])
                .await?,
        )
    }

    pub async fn change_position(
        &self,
        gid: &str,
        pos: i64,
        how: ChangePositionHow,
    ) -> Result<i64, JsonRpcError> {
        let value = self
            .call(
                "aria2.changePosition",
                vec![json!(gid), json!(pos), json!(how.as_str())],
            )
            .await?;
        Ok(value
            .as_i64()
            .or_else(|| value.as_str().and_then(|s| s.parse().ok()))
            .unwrap_or(0))
    }

    // ─── Status queries ──────────────────────────────────────────

    pub async fn tell_status(
        &self,
        gid: &str,
        keys: Option<&[String]>,
    ) -> Result<Aria2RawStatus, JsonRpcError> {
        let mut params = vec![json!(gid)];
        if let Some(keys) = keys {
            params.push(json!(keys));
        }
        let value = self.call("aria2.tellStatus", params).await?;
        serde_json::from_value(value).map_err(|e| JsonRpcError::new_protocol(e.to_string()))
    }

    pub async fn tell_active(
        &self,
        keys: Option<&[String]>,
    ) -> Result<Vec<Aria2RawStatus>, JsonRpcError> {
        let mut params = vec![];
        if let Some(keys) = keys {
            params.push(json!(keys));
        }
        let value = self.call("aria2.tellActive", params).await?;
        serde_json::from_value(value).map_err(|e| JsonRpcError::new_protocol(e.to_string()))
    }

    pub async fn tell_waiting(
        &self,
        offset: i64,
        num: i64,
        keys: Option<&[String]>,
    ) -> Result<Vec<Aria2RawStatus>, JsonRpcError> {
        let mut params = vec![json!(offset), json!(num)];
        if let Some(keys) = keys {
            params.push(json!(keys));
        }
        let value = self.call("aria2.tellWaiting", params).await?;
        serde_json::from_value(value).map_err(|e| JsonRpcError::new_protocol(e.to_string()))
    }

    pub async fn tell_stopped(
        &self,
        offset: i64,
        num: i64,
        keys: Option<&[String]>,
    ) -> Result<Vec<Aria2RawStatus>, JsonRpcError> {
        let mut params = vec![json!(offset), json!(num)];
        if let Some(keys) = keys {
            params.push(json!(keys));
        }
        let value = self.call("aria2.tellStopped", params).await?;
        serde_json::from_value(value).map_err(|e| JsonRpcError::new_protocol(e.to_string()))
    }

    pub async fn get_files(&self, gid: &str) -> Result<Vec<Aria2RawFile>, JsonRpcError> {
        let value = self.call("aria2.getFiles", vec![json!(gid)]).await?;
        serde_json::from_value(value).map_err(|e| JsonRpcError::new_protocol(e.to_string()))
    }

    pub async fn get_uris(&self, gid: &str) -> Result<Vec<Aria2RawUri>, JsonRpcError> {
        let value = self.call("aria2.getUris", vec![json!(gid)]).await?;
        serde_json::from_value(value).map_err(|e| JsonRpcError::new_protocol(e.to_string()))
    }

    pub async fn get_peers(&self, gid: &str) -> Result<Vec<Aria2RawPeer>, JsonRpcError> {
        let value = self.call("aria2.getPeers", vec![json!(gid)]).await?;
        serde_json::from_value(value).map_err(|e| JsonRpcError::new_protocol(e.to_string()))
    }

    // ─── Global ──────────────────────────────────────────────────

    pub async fn get_global_stat(&self) -> Result<Aria2RawGlobalStat, JsonRpcError> {
        let value = self.call("aria2.getGlobalStat", vec![]).await?;
        serde_json::from_value(value).map_err(|e| JsonRpcError::new_protocol(e.to_string()))
    }

    pub async fn get_global_option(&self) -> Result<Map<String, Value>, JsonRpcError> {
        let value = self.call("aria2.getGlobalOption", vec![]).await?;
        Ok(value.as_object().cloned().unwrap_or_default())
    }

    pub async fn change_global_option(
        &self,
        options: Map<String, Value>,
    ) -> Result<String, JsonRpcError> {
        if options.contains_key("async-dns") {
            self.dns_revision.fetch_add(1, Ordering::SeqCst);
        }
        string_result(
            self.call("aria2.changeGlobalOption", vec![Value::Object(options)])
                .await?,
        )
    }

    pub async fn get_option(&self, gid: &str) -> Result<Map<String, Value>, JsonRpcError> {
        let value = self.call("aria2.getOption", vec![json!(gid)]).await?;
        Ok(value.as_object().cloned().unwrap_or_default())
    }

    pub async fn change_option(
        &self,
        gid: &str,
        options: Map<String, Value>,
    ) -> Result<String, JsonRpcError> {
        string_result(
            self.call(
                "aria2.changeOption",
                vec![json!(gid), Value::Object(options)],
            )
            .await?,
        )
    }

    // ─── System ──────────────────────────────────────────────────

    pub async fn get_version(&self) -> Result<Aria2Version, JsonRpcError> {
        let value = self.call("aria2.getVersion", vec![]).await?;
        serde_json::from_value(value).map_err(|e| JsonRpcError::new_protocol(e.to_string()))
    }

    pub async fn get_session_info(&self) -> Result<Value, JsonRpcError> {
        self.call("aria2.getSessionInfo", vec![]).await
    }

    pub async fn shutdown(&self) -> Result<String, JsonRpcError> {
        string_result(self.call("aria2.shutdown", vec![]).await?)
    }

    pub async fn force_shutdown(&self) -> Result<String, JsonRpcError> {
        string_result(self.call("aria2.forceShutdown", vec![]).await?)
    }

    pub async fn save_session(&self) -> Result<String, JsonRpcError> {
        string_result(self.call("aria2.saveSession", vec![]).await?)
    }

    pub async fn list_methods(&self) -> Result<Vec<String>, JsonRpcError> {
        let value = self.call("system.listMethods", vec![]).await?;
        Ok(serde_json::from_value(value).unwrap_or_default())
    }

    pub async fn list_notifications(&self) -> Result<Vec<String>, JsonRpcError> {
        let value = self.call("system.listNotifications", vec![]).await?;
        Ok(serde_json::from_value(value).unwrap_or_default())
    }

    // ─── Batch (performance) ─────────────────────────────────────

    fn prepare_batch_dns(&self, calls: &[Aria2MethodCall]) -> bool {
        for call in calls {
            if call.method == "aria2.changeGlobalOption" {
                if let Some(options) = call.params.first().and_then(|v| v.as_object()) {
                    if options.contains_key("async-dns") {
                        self.dns_revision.fetch_add(1, Ordering::SeqCst);
                    }
                }
            }
        }
        calls
            .iter()
            .any(|call| DNS_REFRESH_METHODS.contains(&call.method.as_str()))
    }

    fn multicall_params(&self, calls: &[Aria2MethodCall]) -> Vec<JsonRpcCall> {
        calls
            .iter()
            .map(|call| JsonRpcCall {
                method: call.method.clone(),
                params: self.params_with_secret_if_needed(&call.method, call.params.clone()),
            })
            .collect()
    }

    pub async fn multicall(&self, calls: Vec<Aria2MethodCall>) -> Result<Vec<Value>, JsonRpcError> {
        if self.prepare_batch_dns(&calls) {
            self.refresh_network_dns().await?;
        }
        let sequence = self.request_sequence.fetch_add(1, Ordering::SeqCst) + 1;
        let protocol_calls = self.multicall_params(&calls);
        let results = self.protocol.multicall(protocol_calls).await?;
        Ok(results
            .into_iter()
            .enumerate()
            .map(|(index, result)| {
                self.reconcile_result(&calls[index].method, &calls[index].params, result, sequence)
            })
            .collect())
    }

    /// 感知每项故障的批调用（变更类批处理的必备形态）。
    pub async fn multicall_settled(
        &self,
        calls: Vec<Aria2MethodCall>,
    ) -> Result<Vec<SettledResult>, JsonRpcError> {
        if self.prepare_batch_dns(&calls) {
            self.refresh_network_dns().await?;
        }
        let sequence = self.request_sequence.fetch_add(1, Ordering::SeqCst) + 1;
        let protocol_calls = self.multicall_params(&calls);
        let results = self.protocol.multicall_settled(protocol_calls).await?;
        Ok(results
            .into_iter()
            .enumerate()
            .map(|(index, result)| match result {
                SettledResult::Fulfilled(value) => SettledResult::Fulfilled(self.reconcile_result(
                    &calls[index].method,
                    &calls[index].params,
                    value,
                    sequence,
                )),
                rejected => rejected,
            })
            .collect())
    }

    // ─── SQLite3-Persistence RPCs (aria2_motrix fork) ────────────

    pub async fn get_download_result_count(
        &self,
        filter: Option<Aria2HistoryFilter>,
    ) -> Result<Aria2HistoryCount, JsonRpcError> {
        let mut params = vec![];
        if let Some(filter) = filter {
            params.push(serde_json::to_value(filter).unwrap_or(Value::Null));
        }
        let value = self.call("aria2.getDownloadResultCount", params).await?;
        serde_json::from_value(value).map_err(|e| JsonRpcError::new_protocol(e.to_string()))
    }

    pub async fn search_download_result(
        &self,
        query: Aria2SearchQuery,
        offset: i64,
        num: i64,
        keys: Option<&[String]>,
    ) -> Result<Vec<Aria2RawStatus>, JsonRpcError> {
        let mut params = vec![
            serde_json::to_value(query).unwrap_or(Value::Null),
            json!(offset),
            json!(num),
        ];
        if let Some(keys) = keys {
            params.push(json!(keys));
        }
        let value = self.call("aria2.searchDownloadResult", params).await?;
        Ok(serde_json::from_value(value).unwrap_or_default())
    }

    pub async fn get_checkpoint_status(
        &self,
        output_path: &str,
    ) -> Result<Aria2CheckpointStatus, JsonRpcError> {
        let value = self
            .call("aria2.getCheckpointStatus", vec![json!(output_path)])
            .await?;
        serde_json::from_value(value).map_err(|e| JsonRpcError::new_protocol(e.to_string()))
    }

    pub async fn get_http_retry_status_v1(
        &self,
        gid: &str,
        uri: &str,
        output_path: &str,
    ) -> Result<Value, JsonRpcError> {
        self.call(
            "aria2.getHttpRetryStatusV1",
            vec![json!(gid), json!(uri), json!(output_path)],
        )
        .await
    }

    pub async fn retry_http_download_v1(
        &self,
        gid: &str,
        uri: &str,
        output_path: &str,
        use_global_proxy: bool,
    ) -> Result<String, JsonRpcError> {
        // 上游 2.7.3：motrix.30 起第四参数 `current-global-proxy` 让继承全局
        // 代理的 HTTP 任务按当前代理（含切回直连）重启；任务级代理不传该参数。
        let mut params = vec![json!(gid), json!(uri), json!(output_path)];
        if use_global_proxy {
            params.push(json!("current-global-proxy"));
        }
        string_result(self.call("aria2.retryHttpDownloadV1", params).await?)
    }

    pub async fn inspect_legacy_checkpoint_v1(&self, input: Value) -> Result<Value, JsonRpcError> {
        self.call("aria2.inspectLegacyCheckpointV1", vec![input])
            .await
    }

    pub async fn add_legacy_torrent_v1(&self, input: Value) -> Result<String, JsonRpcError> {
        string_result(self.call("aria2.addLegacyTorrentV1", vec![input]).await?)
    }

    pub async fn import_legacy_checkpoint_v1(&self, input: Value) -> Result<Value, JsonRpcError> {
        self.call("aria2.importLegacyCheckpointV1", vec![input])
            .await
    }

    pub async fn reconcile_legacy_checkpoint_v1(
        &self,
        input: Value,
    ) -> Result<Value, JsonRpcError> {
        self.call("aria2.reconcileLegacyCheckpointV1", vec![input])
            .await
    }

    pub async fn export_session(&self, file_path: &str) -> Result<String, JsonRpcError> {
        string_result(
            self.call("aria2.exportSession", vec![json!(file_path)])
                .await?,
        )
    }

    pub async fn requeue_download_result(
        &self,
        gid: &str,
        options: Option<Map<String, Value>>,
    ) -> Result<Aria2RequeueResult, JsonRpcError> {
        let mut params = vec![json!(gid)];
        if let Some(options) = options {
            params.push(Value::Object(options));
        }
        let value = self.call("aria2.requeueDownloadResult", params).await?;
        serde_json::from_value(value).map_err(|e| JsonRpcError::new_protocol(e.to_string()))
    }

    // ─── Event subscriptions (WebSocket push) ────────────────────

    pub fn add_handler(&self, method: &str, handler: EventHandler) -> u64 {
        let id = self.next_handler_id.fetch_add(1, Ordering::SeqCst);
        self.notification_handlers
            .lock()
            .unwrap()
            .entry(method.to_string())
            .or_default()
            .insert(id, handler);
        id
    }

    pub fn remove_handler(&self, method: &str, id: u64) {
        let mut handlers = self.notification_handlers.lock().unwrap();
        if let Some(map) = handlers.get_mut(method) {
            map.remove(&id);
            if map.is_empty() {
                handlers.remove(method);
            }
        }
    }

    pub fn on_download_start(&self, handler: EventHandler) -> u64 {
        self.add_handler("aria2.onDownloadStart", handler)
    }
    pub fn on_download_pause(&self, handler: EventHandler) -> u64 {
        self.add_handler("aria2.onDownloadPause", handler)
    }
    pub fn on_download_stop(&self, handler: EventHandler) -> u64 {
        self.add_handler("aria2.onDownloadStop", handler)
    }
    pub fn on_download_complete(&self, handler: EventHandler) -> u64 {
        self.add_handler("aria2.onDownloadComplete", handler)
    }
    pub fn on_download_error(&self, handler: EventHandler) -> u64 {
        self.add_handler("aria2.onDownloadError", handler)
    }
    pub fn on_bt_download_complete(&self, handler: EventHandler) -> u64 {
        self.add_handler("aria2.onBtDownloadComplete", handler)
    }

    fn handle_notification(&self, method: &str, params: Vec<Value>) {
        if params.is_empty() {
            return;
        }
        let Ok(event) = serde_json::from_value::<Aria2Event>(params[0].clone()) else {
            return;
        };
        let handlers: Vec<EventHandler> = self
            .notification_handlers
            .lock()
            .unwrap()
            .get(method)
            .map(|map| map.values().cloned().collect())
            .unwrap_or_default();
        for handler in handlers {
            handler(event.clone());
        }
    }
}

fn string_result(value: Value) -> Result<String, JsonRpcError> {
    match value {
        Value::String(text) => Ok(text),
        Value::Null => Ok(String::new()),
        other => Ok(other.to_string()),
    }
}

impl JsonRpcError {
    pub fn new_protocol(message: impl Into<String>) -> Self {
        Self {
            kind: JsonRpcErrorKind::Protocol,
            message: message.into(),
        }
    }
}

// ─── Adapter impls used by TaskFileMetadata / PollingScheduler ──

impl TaskFileMetadataRpc for Aria2RpcClient {
    fn get_files(
        &self,
        gid: String,
    ) -> crate::engines::motrix::task_file_metadata::BoxFuture<'_, Result<Vec<Aria2RawFile>, String>>
    {
        Box::pin(async move {
            Aria2RpcClient::get_files(self, &gid)
                .await
                .map_err(|e| e.message)
        })
    }
}

impl crate::engines::motrix::polling_scheduler::PollingRpc for Aria2RpcClient {
    fn multicall(
        &self,
        calls: Vec<JsonRpcCall>,
    ) -> crate::engines::motrix::polling_scheduler::BoxFuture<'_, Result<Vec<Value>, String>> {
        Box::pin(async move {
            let calls = calls
                .into_iter()
                .map(|c| Aria2MethodCall {
                    method: c.method,
                    params: c.params,
                })
                .collect();
            Aria2RpcClient::multicall(self, calls)
                .await
                .map_err(|e| e.message)
        })
    }

    fn tell_status(
        &self,
        gid: String,
        fields: Vec<String>,
    ) -> crate::engines::motrix::polling_scheduler::BoxFuture<'_, Result<Aria2RawStatus, String>>
    {
        Box::pin(async move {
            Aria2RpcClient::tell_status(self, &gid, Some(&fields))
                .await
                .map_err(|e| e.message)
        })
    }

    fn get_global_stat(
        &self,
    ) -> crate::engines::motrix::polling_scheduler::BoxFuture<'_, Result<Aria2RawGlobalStat, String>>
    {
        Box::pin(async move {
            Aria2RpcClient::get_global_stat(self)
                .await
                .map_err(|e| e.message)
        })
    }

    fn get_files(
        &self,
        gid: String,
    ) -> crate::engines::motrix::polling_scheduler::BoxFuture<'_, Result<Vec<Aria2RawFile>, String>>
    {
        Box::pin(async move {
            Aria2RpcClient::get_files(self, &gid)
                .await
                .map_err(|e| e.message)
        })
    }

    fn on_task_metadata_changed(&self, handler: Arc<dyn Fn(Option<String>) + Send + Sync>) {
        self.add_metadata_listener(handler);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engines::motrix::json_rpc_protocol::JsonRpcTransport;
    use std::sync::atomic::AtomicUsize;

    #[derive(Default)]
    struct FakeProtocolTransport {
        sent: Mutex<Vec<String>>,
    }

    impl JsonRpcTransport for FakeProtocolTransport {
        fn send(&self, data: String) -> Result<(), String> {
            self.sent.lock().unwrap().push(data);
            Ok(())
        }
    }

    #[derive(Default)]
    struct FakeWsTransport {
        connected: AtomicBool,
        connects: AtomicUsize,
        connect_results: Mutex<Vec<Result<(), TransportError>>>,
        urls: Mutex<Vec<String>>,
    }

    impl Aria2Transport for FakeWsTransport {
        fn connect<'a>(&'a self, url: &'a str) -> RpcBoxFuture<'a, Result<(), TransportError>> {
            self.urls.lock().unwrap().push(url.to_string());
            let result = {
                let mut queue = self.connect_results.lock().unwrap();
                if queue.is_empty() {
                    Ok(())
                } else {
                    queue.remove(0)
                }
            };
            Box::pin(async move {
                match result {
                    Ok(()) => {
                        self.connected.store(true, Ordering::SeqCst);
                        Ok(())
                    }
                    Err(err) => Err(err),
                }
            })
        }
        fn disconnect(&self) {
            self.connected.store(false, Ordering::SeqCst);
        }
        fn is_connected(&self) -> bool {
            self.connected.load(Ordering::SeqCst)
        }
    }

    struct Harness {
        client: Arc<Aria2RpcClient>,
        json_transport: Arc<FakeProtocolTransport>,
        ws: Arc<FakeWsTransport>,
    }

    fn harness_with_dns(secret: &str, reader: Option<ReadDnsNetworkFn>) -> Harness {
        let json_transport = Arc::new(FakeProtocolTransport::default());
        let protocol =
            Arc::new(JsonRpcProtocol::new(json_transport.clone(), Default::default()).unwrap());
        let ws = Arc::new(FakeWsTransport::default());
        let client = Aria2RpcClient::new(ws.clone(), protocol, secret, reader);
        Harness {
            client,
            json_transport,
            ws,
        }
    }

    fn harness(secret: &str) -> Harness {
        harness_with_dns(secret, None)
    }

    fn sent_requests(h: &Harness) -> Vec<Value> {
        h.json_transport
            .sent
            .lock()
            .unwrap()
            .iter()
            .map(|s| serde_json::from_str(s).unwrap())
            .collect()
    }

    async fn answer_next(h: &Harness, result: Value) {
        let request = sent_requests(h).last().cloned().unwrap();
        let data = json!({"jsonrpc":"2.0","id":request["id"],"result":result}).to_string();
        h.answer_raw(&data);
    }

    impl Harness {
        fn client_as_protocol_handle(&self) {}
        fn answer_raw(&self, data: &str) {
            // 我们需要 protocol 引用；在 Harness 构造时保存。
            self.protocol_ref().handle_message(data);
        }
        fn protocol_ref(&self) -> &JsonRpcProtocol {
            self.client.protocol_ref()
        }
    }

    // 测试辅助：从 client 暴露 protocol（仅测试内部使用）。
    impl Aria2RpcClient {
        fn protocol_ref(&self) -> &JsonRpcProtocol {
            &self.protocol
        }
    }

    #[tokio::test]
    async fn injects_secret_and_exempts_system_methods() {
        let h = harness("test-rpc-secret");
        let c = Arc::clone(&h.client);
        let task = tokio::spawn(async move { c.get_version().await });
        tokio::time::sleep(Duration::from_millis(10)).await;
        let request = sent_requests(&h).pop().unwrap();
        assert_eq!(request["method"], "aria2.getVersion");
        assert_eq!(request["params"], json!(["token:test-rpc-secret"]));
        answer_next(&h, json!({"version":"1.37.0","enabledFeatures":[]})).await;
        assert_eq!(task.await.unwrap().unwrap().version, "1.37.0");

        let c = Arc::clone(&h.client);
        let task = tokio::spawn(async move { c.list_methods().await });
        tokio::time::sleep(Duration::from_millis(10)).await;
        let request = sent_requests(&h).pop().unwrap();
        assert_eq!(request["method"], "system.listMethods");
        assert_eq!(request["params"], json!([]));
        answer_next(&h, json!(["aria2.addUri"])).await;
        assert_eq!(task.await.unwrap().unwrap(), vec!["aria2.addUri"]);
    }

    #[tokio::test]
    async fn add_uri_and_cookie_variants_match_upstream_params() {
        let h = harness("s");
        let c = Arc::clone(&h.client);
        let task = tokio::spawn(async move {
            c.add_uri(
                vec!["http://example.com/a".into()],
                Some(Map::from_iter([("dir".to_string(), json!("/tmp"))])),
                Some(1),
            )
            .await
        });
        tokio::time::sleep(Duration::from_millis(10)).await;
        let request = sent_requests(&h).pop().unwrap();
        assert_eq!(request["method"], "aria2.addUri");
        assert_eq!(
            request["params"],
            json!(["token:s", ["http://example.com/a"], {"dir":"/tmp"}, 1])
        );
        answer_next(&h, json!("gid1")).await;
        assert_eq!(task.await.unwrap().unwrap(), "gid1");

        let c = Arc::clone(&h.client);
        let task = tokio::spawn(async move {
            c.add_uri_with_cookies(
                vec!["http://example.com/a".into()],
                &[DownloadCookie {
                    name: "sid".into(),
                    value: "v".into(),
                    domain: ".example.com".into(),
                    path: Some("/".into()),
                    secure: Some(true),
                    ..Default::default()
                }],
                None,
                Some(2),
            )
            .await
        });
        tokio::time::sleep(Duration::from_millis(10)).await;
        let request = sent_requests(&h).pop().unwrap();
        assert_eq!(request["method"], "aria2.addUriWithCookies");
        assert_eq!(request["params"][0], "token:s");
        assert_eq!(request["params"][2][0]["secure"], true);
        assert_eq!(request["params"][3], json!({}));
        assert_eq!(request["params"][4], 2);
        answer_next(&h, json!("gid2")).await;
        assert_eq!(task.await.unwrap().unwrap(), "gid2");
    }

    #[tokio::test]
    async fn change_option_ok_invalidates_metadata() {
        let h = harness("s");
        let seen = Arc::new(Mutex::new(vec![]));
        let seen2 = Arc::clone(&seen);
        h.client.on_task_metadata_changed(Arc::new(move |gid| {
            seen2.lock().unwrap().push(gid);
        }));
        let c = Arc::clone(&h.client);
        let task = tokio::spawn(async move {
            c.change_option(
                "gid1",
                Map::from_iter([("select-file".to_string(), json!("1"))]),
            )
            .await
        });
        tokio::time::sleep(Duration::from_millis(10)).await;
        answer_next(&h, json!("OK")).await;
        assert_eq!(task.await.unwrap().unwrap(), "OK");
        assert_eq!(*seen.lock().unwrap(), vec![Some("gid1".to_string())]);
    }

    #[tokio::test]
    async fn unpause_retries_accepted_graceful_pause_until_drained() {
        let h = harness("s");
        let c = Arc::clone(&h.client);
        // 先 pause 成功进入 pending
        let pause_task = tokio::spawn({
            let c = Arc::clone(&c);
            async move { c.pause("g1").await }
        });
        tokio::time::sleep(Duration::from_millis(10)).await;
        answer_next(&h, json!("g1")).await;
        pause_task.await.unwrap().unwrap();

        let unpause_task = tokio::spawn({
            let c = Arc::clone(&c);
            async move { c.unpause("g1").await }
        });
        tokio::time::sleep(Duration::from_millis(10)).await;
        let request = sent_requests(&h).pop().unwrap();
        let err = json!({"jsonrpc":"2.0","id":request["id"],"error":{"code":1,"message":"GID#g1 cannot be unpaused now"}});
        h.answer_raw(&err.to_string());
        tokio::time::sleep(Duration::from_millis(150)).await;
        // 第二次尝试
        let request2 = sent_requests(&h).pop().unwrap();
        assert_eq!(request2["method"], "aria2.unpause");
        answer_next(&h, json!("g1")).await;
        assert_eq!(unpause_task.await.unwrap().unwrap(), "g1");
    }

    #[tokio::test]
    async fn multicall_injects_secret_per_subcall() {
        let h = harness("s");
        let c = Arc::clone(&h.client);
        let task = tokio::spawn(async move {
            c.multicall(vec![
                Aria2MethodCall {
                    method: "aria2.tellActive".into(),
                    params: vec![json!(["gid"])],
                },
                Aria2MethodCall {
                    method: "system.listMethods".into(),
                    params: vec![],
                },
            ])
            .await
        });
        tokio::time::sleep(Duration::from_millis(10)).await;
        let request = sent_requests(&h).pop().unwrap();
        assert_eq!(request["method"], "system.multicall");
        assert_eq!(
            request["params"][0],
            json!([
                {"methodName":"aria2.tellActive","params":["token:s",["gid"]]},
                {"methodName":"system.listMethods","params":[]}
            ])
        );
        answer_next(&h, json!([[["task1"]], [["aria2.addUri"]]])).await;
        assert_eq!(
            task.await.unwrap().unwrap(),
            vec![json!(["task1"]), json!(["aria2.addUri"])]
        );
    }

    #[tokio::test]
    async fn connect_retries_transient_errors_and_uses_correct_url() {
        let h = harness("s");
        *h.ws.connect_results.lock().unwrap() = vec![
            Err(TransportError::new(Some("ECONNREFUSED"), "refused")),
            Err(TransportError::new(Some("ETIMEDOUT"), "timeout")),
            Ok(()),
        ];
        h.client.connect_with_timeout(16800, 5000).await.unwrap();
        assert_eq!(h.ws.urls.lock().unwrap()[0], "ws://127.0.0.1:16800/jsonrpc");
        assert_eq!(h.ws.connects.load(Ordering::SeqCst), 0);
        assert!(h.client.is_connected());
        h.client.disconnect();
        assert!(!h.client.is_connected());

        let h2 = harness("s");
        *h2.ws.connect_results.lock().unwrap() =
            vec![Err(TransportError::new(Some("EPROTO"), "bad upgrade"))];
        let err = h2
            .client
            .connect_with_timeout(16800, 5000)
            .await
            .unwrap_err();
        assert!(err.message.contains("bad upgrade"));
        assert_eq!(h2.ws.urls.lock().unwrap().len(), 1);
    }

    #[tokio::test]
    async fn connect_times_out_for_silent_peer() {
        struct Silent;
        impl Aria2Transport for Silent {
            fn connect<'a>(
                &'a self,
                _url: &'a str,
            ) -> RpcBoxFuture<'a, Result<(), TransportError>> {
                Box::pin(async {
                    tokio::time::sleep(Duration::from_secs(60)).await;
                    Ok(())
                })
            }
            fn disconnect(&self) {}
            fn is_connected(&self) -> bool {
                false
            }
        }
        let json_transport = Arc::new(FakeProtocolTransport::default());
        let protocol = Arc::new(JsonRpcProtocol::new(json_transport, Default::default()).unwrap());
        let client = Aria2RpcClient::new(Arc::new(Silent), protocol, "s", None);
        let err = client.connect_with_timeout(16800, 30).await.unwrap_err();
        assert_eq!(err.message, "aria2 RPC startup timed out after 30ms");
    }

    #[tokio::test]
    async fn notification_routes_to_registered_handlers() {
        let h = harness("s");
        let seen = Arc::new(Mutex::new(vec![]));
        let seen2 = Arc::clone(&seen);
        let id = h.client.on_download_complete(Arc::new(move |event| {
            seen2.lock().unwrap().push(event.gid);
        }));
        let data = json!({"jsonrpc":"2.0","method":"aria2.onDownloadComplete","params":[{"gid":"abc123"}]})
            .to_string();
        h.answer_raw(&data);
        assert_eq!(*seen.lock().unwrap(), vec!["abc123".to_string()]);
        h.client.remove_handler("aria2.onDownloadComplete", id);
        h.answer_raw(&data);
        assert_eq!(seen.lock().unwrap().len(), 1);
    }

    #[tokio::test]
    async fn dns_refresh_after_network_change_writes_async_dns_option() {
        let network = Arc::new(Mutex::new("net-a".to_string()));
        let net = Arc::clone(&network);
        let h = harness_with_dns(
            "s",
            Some(Arc::new(move || Some(net.lock().unwrap().clone()))),
        );
        // 第一次连接建立 net-a 快照
        h.client.connect_with_timeout(16800, 5000).await.unwrap();
        *network.lock().unwrap() = "net-b".to_string();
        let c = Arc::clone(&h.client);
        let task = tokio::spawn(async move { c.get_version().await });
        tokio::time::sleep(Duration::from_millis(10)).await;
        // 第一次是 getGlobalOption
        let get_request = sent_requests(&h).pop().unwrap();
        assert_eq!(get_request["method"], "aria2.getGlobalOption");
        answer_next(&h, json!({"async-dns":"true"})).await;
        tokio::time::sleep(Duration::from_millis(10)).await;
        let change_request = sent_requests(&h).pop().unwrap();
        assert_eq!(change_request["method"], "aria2.changeGlobalOption");
        assert_eq!(
            change_request["params"],
            json!(["token:s", {"async-dns":"true"}])
        );
        answer_next(&h, json!("OK")).await;
        tokio::time::sleep(Duration::from_millis(10)).await;
        let version_request = sent_requests(&h).pop().unwrap();
        assert_eq!(version_request["method"], "aria2.getVersion");
        answer_next(&h, json!({"version":"1.37.0","enabledFeatures":[]})).await;
        assert_eq!(task.await.unwrap().unwrap().version, "1.37.0");
    }
}
