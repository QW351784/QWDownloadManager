//! 1:1 移植自 Risuko `crates/risuko-engine/src/engine/events.rs`（v1.6，commit 5e2c66c，MIT）。
//!
//! 引擎事件枚举（下载开始/暂停/停止/完成/出错、BT 完成）与 JSON-RPC 通知编码
//! （`risuko.` / `aria2.` 命名空间切换）。
//!
//! 差异：上游 `tokio::sync::broadcast` 改用 `std::sync::mpsc` 订阅者列表等价实现
//! （`subscribe()` 返回独立 `Receiver`，`send()` 逐个克隆投递并清理已关闭订阅者；
//! 不保留广播的滞后丢旧消息语义）。

use serde_json::Value;

#[derive(Debug, Clone)]
pub enum EngineEvent {
    DownloadStart { gid: String },
    DownloadPause { gid: String },
    DownloadStop { gid: String },
    DownloadComplete { gid: String, seeded: bool },
    DownloadError { gid: String },
    BtDownloadComplete { gid: String, seeding: bool },
}

impl EngineEvent {
    pub fn method_name(&self) -> &'static str {
        match self {
            Self::DownloadStart { .. } => "risuko.onDownloadStart",
            Self::DownloadPause { .. } => "risuko.onDownloadPause",
            Self::DownloadStop { .. } => "risuko.onDownloadStop",
            Self::DownloadComplete { .. } => "risuko.onDownloadComplete",
            Self::DownloadError { .. } => "risuko.onDownloadError",
            Self::BtDownloadComplete { .. } => "risuko.onBtDownloadComplete",
        }
    }

    pub fn gid(&self) -> &str {
        match self {
            Self::DownloadStart { gid }
            | Self::DownloadPause { gid }
            | Self::DownloadStop { gid }
            | Self::DownloadComplete { gid, .. }
            | Self::DownloadError { gid }
            | Self::BtDownloadComplete { gid, .. } => gid,
        }
    }

    pub fn params(&self) -> Value {
        match self {
            Self::DownloadComplete { gid, seeded } => {
                serde_json::json!({ "gid": gid, "seeded": seeded })
            }
            Self::BtDownloadComplete { gid, seeding } => {
                serde_json::json!({ "gid": gid, "seeding": seeding })
            }
            _ => serde_json::json!({ "gid": self.gid() }),
        }
    }

    pub fn to_notification(&self, aria2_namespace: bool) -> Value {
        let method = self.method_name();
        let method = if aria2_namespace {
            method.replacen("risuko.", "aria2.", 1)
        } else {
            method.to_string()
        };
        serde_json::json!({
            "jsonrpc": "2.0",
            "method": method,
            "params": [self.params()]
        })
    }
}

#[derive(Clone)]
pub struct EventBroadcaster {
    subscribers: std::sync::Arc<std::sync::Mutex<Vec<std::sync::mpsc::Sender<EngineEvent>>>>,
    capacity: usize,
}

impl EventBroadcaster {
    pub fn new(capacity: usize) -> Self {
        Self {
            subscribers: std::sync::Arc::new(std::sync::Mutex::new(Vec::new())),
            capacity,
        }
    }

    pub fn send(&self, event: EngineEvent) {
        let mut subs = self
            .subscribers
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        subs.retain(|tx| tx.send(event.clone()).is_ok());
    }

    pub fn subscribe(&self) -> std::sync::mpsc::Receiver<EngineEvent> {
        let (tx, rx) = std::sync::mpsc::channel();
        let mut subs = self
            .subscribers
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        subs.push(tx);
        let _ = self.capacity;
        rx
    }
}

impl Default for EventBroadcaster {
    fn default() -> Self {
        Self::new(4096)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn notifications_carry_the_completion_flags() {
        let params = |event: EngineEvent| event.to_notification(false)["params"][0].clone();
        assert_eq!(
            params(EngineEvent::DownloadComplete {
                gid: "a".into(),
                seeded: true
            }),
            serde_json::json!({ "gid": "a", "seeded": true })
        );
        assert_eq!(
            params(EngineEvent::BtDownloadComplete {
                gid: "b".into(),
                seeding: false
            }),
            serde_json::json!({ "gid": "b", "seeding": false })
        );
        assert_eq!(
            params(EngineEvent::DownloadStart { gid: "c".into() }),
            serde_json::json!({ "gid": "c" })
        );
    }

    #[test]
    fn notifications_follow_the_client_namespace() {
        let event = EngineEvent::DownloadStart { gid: "c".into() };
        assert_eq!(
            event.to_notification(false)["method"],
            "risuko.onDownloadStart"
        );
        assert_eq!(
            event.to_notification(true)["method"],
            "aria2.onDownloadStart"
        );
    }
}
