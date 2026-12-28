//! 逐行移植自 Motrix `src/core/engine/aria2/aria2-pause-state.ts`（MIT License，
//! Copyright (c) 2018-present Dr_rOot）。

use serde_json::{Map, Value};
use std::collections::HashMap;
use std::sync::OnceLock;
use std::time::Instant;

/// 优雅 BT 关闭可能跨多轮轮询等待 tracker 请求排空；对已接受的 pause
/// 做乐观状态收敛，但给出 30 秒上限。
pub const PAUSE_SETTLE_TIMEOUT_MS: u64 = 30_000;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PendingPause {
    pub expires_at: u64,
    pub confirmed_by: Option<u64>,
}

/// 在单次查询与轮询 multicall 之间统一对账已接受的 pause。
#[derive(Clone, Debug, Default)]
pub struct Aria2PauseState {
    pending: HashMap<String, PendingPause>,
}

fn monotonic_ms() -> u64 {
    static START: OnceLock<Instant> = OnceLock::new();
    START.get_or_init(Instant::now).elapsed().as_millis() as u64
}

impl Aria2PauseState {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn clear(&mut self) {
        self.pending.clear();
    }

    pub fn get_pending_pause(&self, gid: &str) -> Option<&PendingPause> {
        self.get_pending_pause_at(gid, monotonic_ms())
    }

    pub fn get_pending_pause_at(&self, gid: &str, now_ms: u64) -> Option<&PendingPause> {
        self.pending
            .get(gid)
            .filter(|pause| now_ms < pause.expires_at)
    }

    /// 对应上游 `reconcile(method, params, result, sequence)`，内部取单调时钟。
    pub fn reconcile(
        &mut self,
        method: &str,
        params: &[Value],
        result: Value,
        sequence: u64,
    ) -> Value {
        self.reconcile_at(method, params, result, sequence, monotonic_ms())
    }

    pub fn reconcile_at(
        &mut self,
        method: &str,
        params: &[Value],
        result: Value,
        sequence: u64,
        now_ms: u64,
    ) -> Value {
        let gid = params
            .first()
            .and_then(|value| value.as_str())
            .map(str::to_string);
        match method {
            "aria2.pause" | "aria2.forcePause" => {
                if let (Some(gid), Some(result_gid)) = (gid, result.as_str()) {
                    if result_gid == gid {
                        self.pending.insert(
                            gid,
                            PendingPause {
                                expires_at: now_ms + PAUSE_SETTLE_TIMEOUT_MS,
                                confirmed_by: None,
                            },
                        );
                    }
                }
                result
            }
            "aria2.unpause"
            | "aria2.remove"
            | "aria2.forceRemove"
            | "aria2.removeDownloadResult" => {
                if let Some(gid) = gid {
                    self.pending.remove(&gid);
                }
                result
            }
            "aria2.unpauseAll" => {
                self.clear();
                result
            }
            "aria2.tellStatus" => self.reconcile_status(result, sequence, gid.as_deref(), now_ms),
            "aria2.tellActive" | "aria2.tellWaiting" | "aria2.tellStopped" => {
                if let Value::Array(items) = result {
                    let mapped = items
                        .into_iter()
                        .map(|task| self.reconcile_status(task, sequence, None, now_ms))
                        .collect();
                    Value::Array(mapped)
                } else {
                    result
                }
            }
            _ => result,
        }
    }

    fn reconcile_status(
        &mut self,
        result: Value,
        sequence: u64,
        requested_gid: Option<&str>,
        now_ms: u64,
    ) -> Value {
        let Value::Object(mut task) = result else {
            return result;
        };
        let gid = task
            .get("gid")
            .and_then(|value| value.as_str())
            .or(requested_gid)
            .map(str::to_string);
        let status = task
            .get("status")
            .and_then(|value| value.as_str())
            .map(str::to_string);
        let (Some(gid), Some(status)) = (gid, status) else {
            return Value::Object(task);
        };
        let Some(pause) = self.pending.get(&gid).cloned() else {
            return Value::Object(task);
        };
        let terminal = matches!(status.as_str(), "error" | "complete" | "removed");
        if now_ms >= pause.expires_at || terminal {
            self.pending.remove(&gid);
            return Value::Object(task);
        }
        if status == "paused" {
            // 保留确认序号，供仍在途的更早请求继续对账。
            if let Some(pending) = self.pending.get_mut(&gid) {
                pending.confirmed_by = Some(pending.confirmed_by.unwrap_or(0).max(sequence));
            }
            return Value::Object(task);
        }
        if let Some(confirmed_by) = pause.confirmed_by {
            if sequence > confirmed_by {
                // 比确认查询更新的查询观察到外部 resume。
                self.pending.remove(&gid);
                return Value::Object(task);
            }
        }

        task.insert("status".into(), Value::String("paused".into()));
        for key in ["downloadSpeed", "uploadSpeed", "connections"] {
            if task.contains_key(key) {
                task.insert(key.into(), Value::String("0".into()));
            }
        }
        Value::Object(task)
    }
}

fn value_obj(pairs: Vec<(&str, Value)>) -> Value {
    Value::Object(
        pairs
            .into_iter()
            .map(|(k, v)| (k.to_string(), v))
            .collect::<Map<_, _>>(),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn status(gid: &str, status: &str) -> Value {
        json!({"gid": gid, "status": status, "downloadSpeed": "100", "uploadSpeed": "5", "connections": "4"})
    }

    #[test]
    fn accepted_pause_patches_status_until_confirming_query() {
        let mut state = Aria2PauseState::new();
        let result = state.reconcile_at(
            "aria2.pause",
            &[Value::String("g1".into())],
            Value::String("g1".into()),
            1,
            1000,
        );
        assert_eq!(result, json!("g1"));
        let patched = state.reconcile_at(
            "aria2.tellStatus",
            &[Value::String("g1".into())],
            status("g1", "active"),
            2,
            2000,
        );
        assert_eq!(patched["status"], "paused");
        assert_eq!(patched["downloadSpeed"], "0");
        assert_eq!(patched["uploadSpeed"], "0");
        assert_eq!(patched["connections"], "0");

        let paused = state.reconcile_at(
            "aria2.tellStatus",
            &[Value::String("g1".into())],
            status("g1", "paused"),
            3,
            2500,
        );
        assert_eq!(paused["status"], "paused");
        assert_eq!(
            state.get_pending_pause_at("g1", 2600).unwrap().confirmed_by,
            Some(3)
        );

        // 更早的在途请求仍被修正
        let older = state.reconcile_at(
            "aria2.tellStatus",
            &[Value::String("g1".into())],
            status("g1", "active"),
            2,
            2600,
        );
        assert_eq!(older["status"], "paused");
        // 更新的查询观察外部 resume 时清除 pending
        let resumed = state.reconcile_at(
            "aria2.tellStatus",
            &[Value::String("g1".into())],
            status("g1", "active"),
            4,
            2700,
        );
        assert_eq!(resumed["status"], "active");
        assert!(state.get_pending_pause_at("g1", 2700).is_none());
    }

    #[test]
    fn expires_and_terminal_statuses_clear_pending() {
        let mut state = Aria2PauseState::new();
        state.reconcile_at(
            "aria2.pause",
            &[Value::String("g".into())],
            Value::String("g".into()),
            1,
            0,
        );
        let expired = state.reconcile_at(
            "aria2.tellStatus",
            &[Value::String("g".into())],
            status("g", "active"),
            2,
            PAUSE_SETTLE_TIMEOUT_MS,
        );
        assert_eq!(expired["status"], "active");
        assert!(state.pending.is_empty());

        state.reconcile_at(
            "aria2.pause",
            &[Value::String("h".into())],
            Value::String("h".into()),
            1,
            0,
        );
        let complete = state.reconcile_at(
            "aria2.tellStatus",
            &[Value::String("h".into())],
            status("h", "complete"),
            2,
            1,
        );
        assert_eq!(complete["status"], "complete");
        assert!(state.pending.is_empty());
    }

    #[test]
    fn unpause_all_and_remove_clear_pending() {
        let mut state = Aria2PauseState::new();
        state.pending.insert(
            "a".into(),
            PendingPause {
                expires_at: 10_000,
                confirmed_by: None,
            },
        );
        state.reconcile_at("aria2.unpauseAll", &[], Value::String("OK".into()), 1, 0);
        assert!(state.pending.is_empty());
        state.pending.insert(
            "b".into(),
            PendingPause {
                expires_at: 10_000,
                confirmed_by: None,
            },
        );
        state.reconcile_at(
            "aria2.remove",
            &[Value::String("b".into())],
            Value::String("b".into()),
            2,
            0,
        );
        assert!(state.pending.is_empty());
    }

    #[test]
    fn tell_active_maps_all_entries_without_requested_gid() {
        let mut state = Aria2PauseState::new();
        state.reconcile_at(
            "aria2.pause",
            &[Value::String("a".into())],
            Value::String("a".into()),
            1,
            0,
        );
        let list = Value::Array(vec![status("a", "active"), status("b", "active")]);
        let out = state.reconcile_at("aria2.tellActive", &[], list, 2, 10);
        assert_eq!(out[0]["status"], "paused");
        assert_eq!(out[1]["status"], "active");
    }

    #[test]
    fn unused_helper_keeps_json_shape() {
        let v = value_obj(vec![("a", json!(1))]);
        assert_eq!(v["a"], 1);
    }
}
