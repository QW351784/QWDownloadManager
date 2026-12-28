//! 逐行移植自 Motrix `src/core/engine/aria2/json-rpc-protocol.ts`（MIT License，
//! Copyright (c) 2018-present Dr_rOot）。

use serde::Serialize;
use serde_json::{json, Value};
use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::sync::oneshot;

/// 与上游 `MAX_TORRENT_RPC_BODY_LIMIT_BYTES` 一致（64 MiB）。
pub const MAX_TORRENT_RPC_BODY_LIMIT_BYTES: usize = 64 * 1024 * 1024;

pub trait JsonRpcTransport: Send + Sync {
    fn send(&self, data: String) -> Result<(), String>;
}

#[derive(Clone, Debug, Default)]
pub struct JsonRpcProtocolOptions {
    pub timeout_ms: Option<u64>,
    pub max_request_bytes: Option<usize>,
}

#[derive(Clone, Copy, Debug, Default)]
pub struct JsonRpcCallOptions {
    pub timeout_ms: Option<u64>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum JsonRpcErrorKind {
    Protocol,
    Timeout,
    RequestTooLarge,
    Transport,
    Uncorrelated,
    Remote,
    InvalidOptions,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct JsonRpcError {
    pub kind: JsonRpcErrorKind,
    pub message: String,
}

impl JsonRpcError {
    fn new(kind: JsonRpcErrorKind, message: impl Into<String>) -> Self {
        Self {
            kind,
            message: message.into(),
        }
    }
}

impl std::fmt::Display for JsonRpcError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.message)
    }
}

impl std::error::Error for JsonRpcError {}

/// 对应上游 `JsonRpcRequestTooLargeError`。
pub fn request_too_large_message(
    method: &str,
    request_bytes: usize,
    max_request_bytes: usize,
) -> String {
    format!(
        "JSON-RPC request \"{method}\" is {request_bytes} bytes, exceeding the configured {max_request_bytes}-byte limit (including metadata and options)"
    )
}

#[derive(Serialize)]
struct JsonRpcRequest<'a> {
    jsonrpc: &'static str,
    id: String,
    method: &'a str,
    params: &'a [Value],
}

#[derive(Serialize)]
struct MulticallEntry<'a> {
    #[serde(rename = "methodName")]
    method_name: &'a str,
    params: &'a [Value],
}

#[derive(Clone, Debug)]
pub struct JsonRpcCall {
    pub method: String,
    pub params: Vec<Value>,
}

#[derive(Clone, Debug, PartialEq)]
pub enum SettledResult {
    Fulfilled(Value),
    Rejected { reason: String },
}

struct PendingRequest {
    sender: oneshot::Sender<Result<Value, JsonRpcError>>,
    uncorrelated_error: Arc<Mutex<Option<JsonRpcError>>>,
}

type NotificationHandler = Arc<dyn Fn(&str, Vec<Value>) + Send + Sync>;

/// 基于异步传输的 JSON-RPC 2.0 协议层，含请求体积上限、超时与
/// 未关联错误诊断。
pub struct JsonRpcProtocol {
    transport: Arc<dyn JsonRpcTransport>,
    next_id: Mutex<u64>,
    pending: Mutex<HashMap<String, PendingRequest>>,
    notification_handler: Mutex<Option<NotificationHandler>>,
    timeout_ms: u64,
    max_request_bytes: usize,
}

impl JsonRpcProtocol {
    pub fn new(
        transport: Arc<dyn JsonRpcTransport>,
        options: JsonRpcProtocolOptions,
    ) -> Result<Self, JsonRpcError> {
        let timeout_ms = options.timeout_ms.unwrap_or(10_000);
        let max_request_bytes = options
            .max_request_bytes
            .unwrap_or(MAX_TORRENT_RPC_BODY_LIMIT_BYTES);
        if max_request_bytes == 0 {
            return Err(JsonRpcError::new(
                JsonRpcErrorKind::InvalidOptions,
                "maxRequestBytes must be a positive safe integer",
            ));
        }
        Ok(Self {
            transport,
            next_id: Mutex::new(1),
            pending: Mutex::new(HashMap::new()),
            notification_handler: Mutex::new(None),
            timeout_ms,
            max_request_bytes,
        })
    }

    pub fn timeout_ms(&self) -> u64 {
        self.timeout_ms
    }

    pub fn max_request_bytes(&self) -> usize {
        self.max_request_bytes
    }

    fn allocate_id(&self) -> String {
        let mut next = self.next_id.lock().unwrap();
        let id = *next;
        *next += 1;
        id.to_string()
    }

    /// 发送单次 JSON-RPC 调用并等待响应或超时。
    pub async fn call(
        &self,
        method: &str,
        params: Vec<Value>,
        options: JsonRpcCallOptions,
    ) -> Result<Value, JsonRpcError> {
        let id = self.allocate_id();
        let request = JsonRpcRequest {
            jsonrpc: "2.0",
            id: id.clone(),
            method,
            params: &params,
        };
        let serialized = serde_json::to_string(&request)
            .map_err(|e| JsonRpcError::new(JsonRpcErrorKind::Protocol, e.to_string()))?;
        // 测量完整 UTF-8 信封，含 token、index-out 与 select-file。
        let request_bytes = serialized.len();
        if request_bytes > self.max_request_bytes {
            return Err(JsonRpcError::new(
                JsonRpcErrorKind::RequestTooLarge,
                request_too_large_message(method, request_bytes, self.max_request_bytes),
            ));
        }
        let timeout_ms = options.timeout_ms.unwrap_or(self.timeout_ms);
        let uncorrelated_error: Arc<Mutex<Option<JsonRpcError>>> = Arc::new(Mutex::new(None));
        let (tx, rx) = oneshot::channel();
        self.pending.lock().unwrap().insert(
            id.clone(),
            PendingRequest {
                sender: tx,
                uncorrelated_error: Arc::clone(&uncorrelated_error),
            },
        );

        if let Err(error) = self.transport.send(serialized) {
            self.pending.lock().unwrap().remove(&id);
            return Err(JsonRpcError::new(JsonRpcErrorKind::Transport, error));
        }

        match tokio::time::timeout(Duration::from_millis(timeout_ms), rx).await {
            Ok(Ok(result)) => result,
            Ok(Err(_)) => Err(JsonRpcError::new(
                JsonRpcErrorKind::Protocol,
                format!("JSON-RPC call \"{method}\" channel closed"),
            )),
            Err(_) => {
                self.pending.lock().unwrap().remove(&id);
                let diagnostic = uncorrelated_error.lock().unwrap().clone();
                let message = match diagnostic {
                    Some(diagnostic) => format!(
                        "No matching JSON-RPC response for \"{method}\" after {timeout_ms}ms; {}; request outcome is unknown",
                        diagnostic.message
                    ),
                    None => format!("JSON-RPC call \"{method}\" timed out after {timeout_ms}ms"),
                };
                Err(JsonRpcError::new(JsonRpcErrorKind::Timeout, message))
            }
        }
    }

    /// 只读轮询三件套使用的批调用：忽略每项 fault 对象。
    pub async fn multicall(&self, calls: Vec<JsonRpcCall>) -> Result<Vec<Value>, JsonRpcError> {
        let entries: Vec<MulticallEntry> = calls
            .iter()
            .map(|call| MulticallEntry {
                method_name: &call.method,
                params: &call.params,
            })
            .collect();
        let entries_value = serde_json::to_value(&entries)
            .map_err(|e| JsonRpcError::new(JsonRpcErrorKind::Protocol, e.to_string()))?;
        let results = self
            .call(
                "system.multicall",
                vec![entries_value],
                JsonRpcCallOptions::default(),
            )
            .await?;
        let Value::Array(items) = results else {
            return Err(JsonRpcError::new(
                JsonRpcErrorKind::Protocol,
                "system.multicall response is not an array",
            ));
        };
        Ok(items
            .into_iter()
            .map(|item| match item {
                Value::Array(values) => values.into_iter().next().unwrap_or(Value::Null),
                _ => Value::Null,
            })
            .collect())
    }

    /// 感知每项故障的批调用，形态对应 `Promise.allSettled`。
    pub async fn multicall_settled(
        &self,
        calls: Vec<JsonRpcCall>,
    ) -> Result<Vec<SettledResult>, JsonRpcError> {
        let entries: Vec<MulticallEntry> = calls
            .iter()
            .map(|call| MulticallEntry {
                method_name: &call.method,
                params: &call.params,
            })
            .collect();
        let entries_value = serde_json::to_value(&entries)
            .map_err(|e| JsonRpcError::new(JsonRpcErrorKind::Protocol, e.to_string()))?;
        let results = self
            .call(
                "system.multicall",
                vec![entries_value],
                JsonRpcCallOptions::default(),
            )
            .await?;
        let Value::Array(items) = results else {
            return Err(JsonRpcError::new(
                JsonRpcErrorKind::Protocol,
                "system.multicall response is not an array",
            ));
        };
        Ok(items
            .into_iter()
            .map(|item| match item {
                Value::Array(values) => {
                    SettledResult::Fulfilled(values.into_iter().next().unwrap_or(Value::Null))
                }
                Value::Object(obj) => {
                    let message = obj
                        .get("message")
                        .and_then(|v| v.as_str())
                        .unwrap_or("")
                        .to_string();
                    SettledResult::Rejected { reason: message }
                }
                other => SettledResult::Rejected {
                    reason: other.to_string(),
                },
            })
            .collect())
    }

    pub fn on_notification(&self, handler: NotificationHandler) {
        *self.notification_handler.lock().unwrap() = Some(handler);
    }

    /// 由传输层在收到一条文本消息时调用。
    pub fn handle_message(&self, data: &str) {
        let Ok(msg) = serde_json::from_str::<Value>(data) else {
            return;
        };
        let Some(obj) = msg.as_object() else {
            return;
        };
        let error_obj = obj.get("error").and_then(|e| e.as_object());
        if obj.get("id") == Some(&Value::Null) && error_obj.is_some() {
            let error = error_obj.unwrap();
            let code = error.get("code").and_then(|v| v.as_i64()).unwrap_or(0);
            let message = error
                .get("message")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string();
            let diagnostic = JsonRpcError::new(
                JsonRpcErrorKind::Uncorrelated,
                format!("JSON-RPC peer reported {code}: {message} without a request id"),
            );
            let mut pending = self.pending.lock().unwrap();
            if pending.len() == 1 {
                let id = pending.keys().next().cloned().unwrap();
                if let Some(entry) = pending.remove(&id) {
                    let _ = entry.sender.send(Err(diagnostic));
                }
            } else {
                // 不猜测哪个并发变更失败，也不拒绝无关的成功调用。
                for entry in pending.values() {
                    *entry.uncorrelated_error.lock().unwrap() = Some(diagnostic.clone());
                }
            }
            return;
        }

        if let Some(id) = obj.get("id").and_then(|v| v.as_str()) {
            let entry = self.pending.lock().unwrap().remove(id);
            let Some(entry) = entry else {
                return;
            };
            if let Some(error) = error_obj {
                let message = error
                    .get("message")
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .to_string();
                let _ = entry
                    .sender
                    .send(Err(JsonRpcError::new(JsonRpcErrorKind::Remote, message)));
            } else {
                let _ = entry
                    .sender
                    .send(Ok(obj.get("result").cloned().unwrap_or(Value::Null)));
            }
            return;
        }

        if let Some(method) = obj.get("method").and_then(|v| v.as_str()) {
            if let Some(handler) = self.notification_handler.lock().unwrap().clone() {
                let params = match obj.get("params") {
                    Some(Value::Array(items)) => items.clone(),
                    _ => Vec::new(),
                };
                handler(method, params);
            }
        }
    }

    /// 仅用于测试与诊断：当前未完成请求数。
    pub fn pending_len(&self) -> usize {
        self.pending.lock().unwrap().len()
    }
}

#[allow(dead_code)]
fn _assert_json_shape() -> Value {
    json!({"jsonrpc": "2.0"})
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::mpsc;
    use tokio::time::sleep;

    #[derive(Default)]
    struct FakeTransport {
        sent: Mutex<Vec<String>>,
        fail_next: Mutex<Option<String>>,
    }

    impl FakeTransport {
        fn sent(&self) -> Vec<String> {
            self.sent.lock().unwrap().clone()
        }
    }

    impl JsonRpcTransport for FakeTransport {
        fn send(&self, data: String) -> Result<(), String> {
            if let Some(err) = self.fail_next.lock().unwrap().take() {
                return Err(err);
            }
            self.sent.lock().unwrap().push(data);
            Ok(())
        }
    }

    fn respond(protocol: &JsonRpcProtocol, id: &str, result: Value) {
        protocol.handle_message(&json!({"jsonrpc": "2.0", "id": id, "result": result}).to_string());
    }

    fn respond_error(protocol: &JsonRpcProtocol, id: &str, code: i64, message: &str) {
        protocol.handle_message(
            &json!({"jsonrpc": "2.0", "id": id, "error": {"code": code, "message": message}})
                .to_string(),
        );
    }

    fn protocol_with(
        transport: Arc<FakeTransport>,
        timeout_ms: u64,
        max: Option<usize>,
    ) -> JsonRpcProtocol {
        JsonRpcProtocol::new(
            transport,
            JsonRpcProtocolOptions {
                timeout_ms: Some(timeout_ms),
                max_request_bytes: max,
            },
        )
        .unwrap()
    }

    #[tokio::test]
    async fn rejects_oversized_utf8_request_before_sending() {
        let transport = Arc::new(FakeTransport::default());
        let params = vec![
            json!("small torrent"),
            json!([]),
            json!({"index-out": [format!("1={}", "目录/文件.bin".repeat(20))]}),
        ];
        let request = JsonRpcRequest {
            jsonrpc: "2.0",
            id: "1".into(),
            method: "aria2.addTorrent",
            params: &params,
        };
        let bytes = serde_json::to_string(&request).unwrap().len();
        let limited = protocol_with(Arc::clone(&transport), 5000, Some(bytes - 1));
        let err = limited
            .call(
                "aria2.addTorrent",
                params.clone(),
                JsonRpcCallOptions::default(),
            )
            .await
            .unwrap_err();
        assert_eq!(err.kind, JsonRpcErrorKind::RequestTooLarge);
        assert!(err.message.contains("exceeding the configured"));
        assert!(transport.sent().is_empty());
        assert_eq!(limited.pending_len(), 0);

        let exact = protocol_with(Arc::clone(&transport), 5000, Some(bytes));
        let task_protocol = Arc::new(exact);
        let caller = Arc::clone(&task_protocol);
        let handle = tokio::spawn(async move {
            caller
                .call("aria2.addTorrent", params, JsonRpcCallOptions::default())
                .await
        });
        sleep(Duration::from_millis(20)).await;
        respond(&task_protocol, "1", json!("gid"));
        assert_eq!(handle.await.unwrap().unwrap(), json!("gid"));
    }

    #[tokio::test]
    async fn reports_uncorrelated_parse_error_with_single_pending() {
        let transport = Arc::new(FakeTransport::default());
        let protocol = Arc::new(protocol_with(Arc::clone(&transport), 5000, None));
        let caller = Arc::clone(&protocol);
        let handle = tokio::spawn(async move {
            caller
                .call(
                    "aria2.addTorrent",
                    vec![json!("torrent")],
                    JsonRpcCallOptions::default(),
                )
                .await
        });
        sleep(Duration::from_millis(20)).await;
        protocol.handle_message(
            &json!({"jsonrpc":"2.0","id":null,"error":{"code":-32700,"message":"Parse error."}})
                .to_string(),
        );
        let err = handle.await.unwrap().unwrap_err();
        assert!(err
            .message
            .contains("JSON-RPC peer reported -32700: Parse error."));
        assert_eq!(protocol.pending_len(), 0);
    }

    #[tokio::test]
    async fn does_not_attribute_null_id_error_to_healthy_concurrent_call() {
        let transport = Arc::new(FakeTransport::default());
        let protocol = Arc::new(protocol_with(Arc::clone(&transport), 200, None));
        let p1 = Arc::clone(&protocol);
        let failed = tokio::spawn(async move {
            p1.call(
                "aria2.addTorrent",
                vec![json!("torrent")],
                JsonRpcCallOptions::default(),
            )
            .await
        });
        let p2 = Arc::clone(&protocol);
        let healthy = tokio::spawn(async move {
            p2.call("aria2.getVersion", vec![], JsonRpcCallOptions::default())
                .await
        });
        sleep(Duration::from_millis(20)).await;
        protocol.handle_message(
            &json!({"jsonrpc":"2.0","id":null,"error":{"code":-32700,"message":"Parse error."}})
                .to_string(),
        );
        respond(&protocol, "2", json!("version"));
        assert_eq!(healthy.await.unwrap().unwrap(), json!("version"));
        let err = failed.await.unwrap().unwrap_err();
        assert!(err.message.contains("Parse error."));
        assert!(err.message.contains("outcome is unknown"));
        assert_eq!(protocol.pending_len(), 0);
    }

    #[tokio::test]
    async fn per_call_deadline_does_not_extend_control_calls() {
        let transport = Arc::new(FakeTransport::default());
        let protocol = Arc::new(protocol_with(Arc::clone(&transport), 100, None));
        let p1 = Arc::clone(&protocol);
        let add = tokio::spawn(async move {
            p1.call(
                "aria2.addTorrent",
                vec![json!("torrent")],
                JsonRpcCallOptions {
                    timeout_ms: Some(500),
                },
            )
            .await
        });
        let p2 = Arc::clone(&protocol);
        let control = tokio::spawn(async move {
            p2.call("aria2.getGlobalStat", vec![], JsonRpcCallOptions::default())
                .await
        });
        let control_err = control.await.unwrap().unwrap_err();
        assert_eq!(control_err.kind, JsonRpcErrorKind::Timeout);
        assert!(control_err.message.contains("timed out after 100ms"));
        respond(&protocol, "1", json!("gid"));
        assert_eq!(add.await.unwrap().unwrap(), json!("gid"));
    }

    #[tokio::test]
    async fn send_failure_cleans_pending() {
        let transport = Arc::new(FakeTransport::default());
        *transport.fail_next.lock().unwrap() = Some("not connected".into());
        let protocol = protocol_with(Arc::clone(&transport), 100, None);
        let err = protocol
            .call("aria2.addTorrent", vec![], JsonRpcCallOptions::default())
            .await
            .unwrap_err();
        assert_eq!(err.kind, JsonRpcErrorKind::Transport);
        assert_eq!(err.message, "not connected");
        assert_eq!(protocol.pending_len(), 0);
    }

    #[tokio::test]
    async fn sends_request_and_resolves_or_rejects() {
        let transport = Arc::new(FakeTransport::default());
        let protocol = Arc::new(protocol_with(Arc::clone(&transport), 500, None));
        let p1 = Arc::clone(&protocol);
        let task = tokio::spawn(async move {
            p1.call("aria2.getVersion", vec![], JsonRpcCallOptions::default())
                .await
        });
        sleep(Duration::from_millis(20)).await;
        let sent = transport.sent();
        let request: Value = serde_json::from_str(&sent[0]).unwrap();
        assert_eq!(request["jsonrpc"], "2.0");
        assert_eq!(request["method"], "aria2.getVersion");
        assert_eq!(request["params"], json!([]));
        respond(
            &protocol,
            request["id"].as_str().unwrap(),
            json!({"version": "1.37.0", "enabledFeatures": ["BitTorrent"]}),
        );
        assert_eq!(
            task.await.unwrap().unwrap(),
            json!({"version": "1.37.0", "enabledFeatures": ["BitTorrent"]})
        );

        let p2 = Arc::clone(&protocol);
        let bad = tokio::spawn(async move {
            p2.call(
                "aria2.addUri",
                vec![json!(["http://bad"])],
                JsonRpcCallOptions::default(),
            )
            .await
        });
        sleep(Duration::from_millis(20)).await;
        let request: Value = serde_json::from_str(&transport.sent()[1]).unwrap();
        respond_error(
            &protocol,
            request["id"].as_str().unwrap(),
            -1,
            "No URI given",
        );
        let err = bad.await.unwrap().unwrap_err();
        assert_eq!(err.kind, JsonRpcErrorKind::Remote);
        assert_eq!(err.message, "No URI given");
    }

    #[tokio::test]
    async fn timeout_report() {
        let transport = Arc::new(FakeTransport::default());
        let protocol = protocol_with(transport, 30, None);
        let err = protocol
            .call(
                "aria2.tellStatus",
                vec![json!("abc")],
                JsonRpcCallOptions::default(),
            )
            .await
            .unwrap_err();
        assert_eq!(
            err.message,
            "JSON-RPC call \"aria2.tellStatus\" timed out after 30ms"
        );
    }

    #[tokio::test]
    async fn request_ids_increment() {
        let transport = Arc::new(FakeTransport::default());
        let protocol = Arc::new(protocol_with(Arc::clone(&transport), 50, None));
        let p1 = Arc::clone(&protocol);
        let t1 = tokio::spawn(async move {
            let _ = p1
                .call("aria2.method1", vec![], JsonRpcCallOptions::default())
                .await;
        });
        let p2 = Arc::clone(&protocol);
        let t2 = tokio::spawn(async move {
            let _ = p2
                .call("aria2.method2", vec![], JsonRpcCallOptions::default())
                .await;
        });
        sleep(Duration::from_millis(10)).await;
        let sent = transport.sent();
        let id1: u64 = serde_json::from_str::<Value>(&sent[0]).unwrap()["id"]
            .as_str()
            .unwrap()
            .parse()
            .unwrap();
        let id2: u64 = serde_json::from_str::<Value>(&sent[1]).unwrap()["id"]
            .as_str()
            .unwrap()
            .parse()
            .unwrap();
        assert!(id2 > id1);
        let _ = (t1.await, t2.await);
    }

    #[tokio::test]
    async fn multicall_and_settled_behavior() {
        let transport = Arc::new(FakeTransport::default());
        let protocol = Arc::new(protocol_with(Arc::clone(&transport), 500, None));
        let p1 = Arc::clone(&protocol);
        let mc = tokio::spawn(async move {
            p1.multicall(vec![
                JsonRpcCall {
                    method: "aria2.tellActive".into(),
                    params: vec![],
                },
                JsonRpcCall {
                    method: "aria2.tellWaiting".into(),
                    params: vec![json!(0), json!(100)],
                },
            ])
            .await
        });
        sleep(Duration::from_millis(20)).await;
        let request: Value = serde_json::from_str(&transport.sent()[0]).unwrap();
        assert_eq!(request["method"], "system.multicall");
        assert_eq!(
            request["params"],
            json!([[
                {"methodName": "aria2.tellActive", "params": []},
                {"methodName": "aria2.tellWaiting", "params": [0, 100]}
            ]])
        );
        respond(
            &protocol,
            request["id"].as_str().unwrap(),
            json!([[["activeTask1"]], [["waitingTask1"]]]),
        );
        assert_eq!(
            mc.await.unwrap().unwrap(),
            vec![json!(["activeTask1"]), json!(["waitingTask1"])]
        );

        let p2 = Arc::clone(&protocol);
        let settled = tokio::spawn(async move {
            p2.multicall_settled(vec![
                JsonRpcCall {
                    method: "aria2.removeDownloadResult".into(),
                    params: vec![json!("gid-ok")],
                },
                JsonRpcCall {
                    method: "aria2.removeDownloadResult".into(),
                    params: vec![json!("gid-gone")],
                },
                JsonRpcCall {
                    method: "aria2.removeDownloadResult".into(),
                    params: vec![json!("gid-ok-2")],
                },
            ])
            .await
        });
        sleep(Duration::from_millis(20)).await;
        let request: Value = serde_json::from_str(&transport.sent()[1]).unwrap();
        respond(
            &protocol,
            request["id"].as_str().unwrap(),
            json!([["OK"], {"code": 1, "message": "GID gid-gone is not found"}, ["OK"]]),
        );
        assert_eq!(
            settled.await.unwrap().unwrap(),
            vec![
                SettledResult::Fulfilled(json!("OK")),
                SettledResult::Rejected {
                    reason: "GID gid-gone is not found".into()
                },
                SettledResult::Fulfilled(json!("OK")),
            ]
        );

        let p3 = Arc::clone(&protocol);
        let batch_err = tokio::spawn(async move {
            p3.multicall_settled(vec![JsonRpcCall {
                method: "aria2.removeDownloadResult".into(),
                params: vec![json!("gid-1")],
            }])
            .await
        });
        sleep(Duration::from_millis(20)).await;
        let request: Value = serde_json::from_str(&transport.sent()[2]).unwrap();
        respond_error(
            &protocol,
            request["id"].as_str().unwrap(),
            1,
            "Unauthorized",
        );
        let err = batch_err.await.unwrap().unwrap_err();
        assert_eq!(err.message, "Unauthorized");
    }

    #[tokio::test]
    async fn notification_routing() {
        let transport = Arc::new(FakeTransport::default());
        let protocol = Arc::new(protocol_with(Arc::clone(&transport), 500, None));
        let (tx, rx) = mpsc::channel();
        protocol.on_notification(Arc::new(move |method, params| {
            let _ = tx.send((method.to_string(), params));
        }));
        protocol.handle_message(
            &json!({"jsonrpc":"2.0","method":"aria2.onDownloadComplete","params":[{"gid":"abc123"}]})
                .to_string(),
        );
        let (method, params) = rx.recv().unwrap();
        assert_eq!(method, "aria2.onDownloadComplete");
        assert_eq!(params, vec![json!({"gid": "abc123"})]);

        let p1 = Arc::clone(&protocol);
        let task = tokio::spawn(async move {
            p1.call("aria2.getVersion", vec![], JsonRpcCallOptions::default())
                .await
        });
        sleep(Duration::from_millis(20)).await;
        let request: Value = serde_json::from_str(&transport.sent()[0]).unwrap();
        respond(
            &protocol,
            request["id"].as_str().unwrap(),
            json!({"version": "1.37.0"}),
        );
        let _ = task.await;
        assert!(rx.try_recv().is_err());
    }

    #[test]
    fn rejects_invalid_max_request_bytes() {
        let transport = Arc::new(FakeTransport::default());
        let err = JsonRpcProtocol::new(
            transport,
            JsonRpcProtocolOptions {
                timeout_ms: None,
                max_request_bytes: Some(0),
            },
        )
        .err()
        .unwrap();
        assert_eq!(
            err.message,
            "maxRequestBytes must be a positive safe integer"
        );
    }
}
