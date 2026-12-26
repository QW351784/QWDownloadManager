//! Gopeed BT Tracker 订阅运行时（对应上游 `internal/protocol/bt/trackers.go`）。
//!
//! 保留 Gopeed 上游版权（GPL-3.0，按 GPL/AGPL 兼容方式并入）：
//! - `effective_trackers`：`CustomTrackers` + 各订阅源缓存按顺序去重；
//! - `parse_trackers` 已在 `bt.rs` 按上游逐行移植，这里复用；
//! - `update_trackers_with`：按 4 并发抓取订阅（2 MiB 上限），失败也写入
//!   `TrackerSubscriptionStatus`，全部成功时更新 `LastTrackerUpdateTime`；
//! - 定时任务语义：`scheduled && !autoUpdateTrackers` 或订阅为空时跳过；
//! - `fetch_subscription_blocking`：阻塞 HTTP 抓取入口（reqwest）。

use std::collections::HashMap;
use std::io::Read;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use super::bt::{parse_trackers, unique_trackers, BtConfig, TrackerSubscriptionStatus};

pub const TRACKER_FETCH_LIMIT: usize = 2 * 1024 * 1024;
pub const TRACKER_UPDATE_INTERVAL: Duration = Duration::from_secs(24 * 60 * 60);
pub const TRACKER_FETCH_CONCURRENCY: usize = 4;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TrackerUpdateOutcome {
    Skipped,
    Updated {
        succeeded: usize,
        failed: usize,
        failures: Vec<String>,
    },
}

/// 上游 `config.effectiveTrackers`：自定义 Tracker 在前，各订阅缓存依次去重。
pub fn effective_trackers(config: &BtConfig) -> Vec<String> {
    let mut groups: Vec<&[String]> = vec![config.custom_trackers.as_slice()];
    let sources: Vec<&[String]> = config
        .tracker_subscribe_urls
        .iter()
        .filter_map(|source| config.state.tracker_sources.get(source))
        .map(|v| v.as_slice())
        .collect();
    groups.extend(sources);
    unique_trackers(&groups)
}

/// 当前 UTC 时间的 RFC3339 秒精度格式（对应 Go `time.Time` JSON）。
pub fn now_rfc3339() -> String {
    unix_to_rfc3339(
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0),
    )
}

fn unix_to_rfc3339(secs: u64) -> String {
    let days = (secs / 86_400) as i64;
    let rem = secs % 86_400;
    let (h, m, s) = (rem / 3600, (rem % 3600) / 60, rem % 60);
    // Howard Hinnant civil_from_days
    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe as i64 + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = if month <= 2 { y + 1 } else { y };
    format!("{year:04}-{month:02}-{d:02}T{h:02}:{m:02}:{s:02}Z")
}

/// 阻塞抓取单个 Tracker 订阅原始字节（2 MiB 上限）。
pub fn fetch_subscription_bytes_blocking(
    client: &reqwest::blocking::Client,
    url: &str,
) -> Result<Vec<u8>, String> {
    let response = client
        .get(url)
        .send()
        .map_err(|e| e.to_string())?
        .error_for_status()
        .map_err(|e| e.to_string())?;
    let mut body = Vec::new();
    response
        .take((TRACKER_FETCH_LIMIT + 1) as u64)
        .read_to_end(&mut body)
        .map_err(|e| e.to_string())?;
    if body.len() > TRACKER_FETCH_LIMIT {
        return Err("subscription exceeds 2 MiB".to_string());
    }
    Ok(body)
}

/// 阻塞抓取单个 Tracker 订阅：2 MiB 上限 + 上游 `parseTrackers` 校验。
pub fn fetch_subscription_blocking(
    client: &reqwest::blocking::Client,
    url: &str,
) -> Result<Vec<String>, String> {
    parse_trackers(&fetch_subscription_bytes_blocking(client, url)?)
}

/// 按上游 `updateTrackers` 语义更新配置状态；`fetch` 可注入以便测试。
pub fn update_trackers_with<F>(
    config: &mut BtConfig,
    scheduled: bool,
    fetch: F,
) -> Result<TrackerUpdateOutcome, String>
where
    F: Fn(&str) -> Result<Vec<u8>, String> + Sync + Send,
{
    if (scheduled && !config.auto_update_trackers) || config.tracker_subscribe_urls.is_empty() {
        return Ok(TrackerUpdateOutcome::Skipped);
    }
    let urls = unique_trackers(&[config.tracker_subscribe_urls.as_slice()]);
    let results: Arc<Mutex<HashMap<String, Result<Vec<String>, String>>>> =
        Arc::new(Mutex::new(HashMap::new()));
    let next = Arc::new(AtomicUsize::new(0));
    let workers = TRACKER_FETCH_CONCURRENCY.min(urls.len()).max(1);
    std::thread::scope(|scope| {
        for _ in 0..workers {
            let urls = &urls;
            let results = results.clone();
            let next = next.clone();
            let fetch = &fetch;
            scope.spawn(move || loop {
                let index = next.fetch_add(1, Ordering::Relaxed);
                let Some(url) = urls.get(index) else {
                    break;
                };
                let parsed = fetch(url).and_then(|body| {
                    if body.len() > TRACKER_FETCH_LIMIT {
                        return Err("subscription exceeds 2 MiB".to_string());
                    }
                    parse_trackers(&body)
                });
                results.lock().unwrap().insert(url.clone(), parsed);
            });
        }
    });

    let results = results.lock().unwrap().clone();
    let mut succeeded = 0usize;
    let mut failures = Vec::new();
    for url in &urls {
        let outcome = results.get(url);
        let (trackers, error) = match outcome {
            Some(Ok(trackers)) => (trackers.clone(), None),
            Some(Err(error)) => (Vec::new(), Some(error.clone())),
            None => (Vec::new(), Some("subscription fetch skipped".to_string())),
        };
        let success = error.is_none();
        if success {
            succeeded += 1;
            config
                .state
                .tracker_sources
                .insert(url.clone(), trackers.clone());
        } else if let Some(error) = error {
            failures.push(format!("subscription {url}: {error}"));
        }
        // `scheduled && !autoUpdate` 已提前跳过；这里对应上游 Fetch + UpdateState 的所有结果分支。
        config.state.tracker_subscription_statuses.insert(
            url.clone(),
            TrackerSubscriptionStatus {
                success,
                tracker_count: trackers.len(),
                last_fetch_time: now_rfc3339(),
            },
        );
    }
    if failures.is_empty() {
        config.state.last_tracker_update_time = now_rfc3339();
    }
    Ok(TrackerUpdateOutcome::Updated {
        succeeded,
        failed: failures.len(),
        failures,
    })
}

/// 从订阅源抓取并更新配置（使用默认阻塞 HTTP 客户端，30 秒超时）。
pub fn update_trackers_blocking(
    config: &mut BtConfig,
    scheduled: bool,
) -> Result<TrackerUpdateOutcome, String> {
    let client = reqwest::blocking::Client::builder()
        .timeout(Duration::from_secs(30))
        .user_agent("Gopeed/1.0")
        .build()
        .map_err(|e| e.to_string())?;
    update_trackers_with(config, scheduled, |url| {
        fetch_subscription_bytes_blocking(&client, url)
    })
}

/// 把配置状态 JSON 原子写盘/读回（Gopeed 上游由数据库保存，这里用侧车文件）。
pub fn load_config(path: &std::path::Path) -> BtConfig {
    std::fs::read_to_string(path)
        .ok()
        .and_then(|text| serde_json::from_str::<BtConfig>(&text).ok())
        .unwrap_or_default()
}

pub fn save_config(path: &std::path::Path, config: &BtConfig) -> Result<(), String> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).map_err(|e| e.to_string())?;
    }
    let tmp = path.with_extension("json.tmp");
    let json = serde_json::to_string_pretty(config).map_err(|e| e.to_string())?;
    std::fs::write(&tmp, json).map_err(|e| e.to_string())?;
    std::fs::rename(&tmp, path).map_err(|e| e.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::TcpListener;

    #[test]
    fn rfc3339_matches_known_epochs() {
        assert_eq!(unix_to_rfc3339(0), "1970-01-01T00:00:00Z");
        assert_eq!(unix_to_rfc3339(1_700_000_000), "2023-11-14T22:13:20Z");
    }

    #[test]
    fn effective_trackers_orders_custom_then_subscription_sources() {
        let mut config = BtConfig::default();
        config.custom_trackers = vec!["udp://custom:80".into(), " udp://custom:80 ".into()];
        config.tracker_subscribe_urls = vec!["https://a/sub".into(), "https://b/sub".into()];
        config.state.tracker_sources.insert(
            "https://a/sub".into(),
            vec!["udp://a:1".into(), "udp://custom:80".into()],
        );
        config.state.tracker_sources.insert(
            "https://b/sub".into(),
            vec!["udp://b:1".into(), "udp://a:1".into()],
        );
        assert_eq!(
            effective_trackers(&config),
            vec!["udp://custom:80", "udp://a:1", "udp://b:1",]
        );
    }

    #[test]
    fn update_trackers_matches_upstream_skip_status_and_partial_failure() {
        let mut config = BtConfig::default();
        config.auto_update_trackers = false;
        config.tracker_subscribe_urls = vec!["https://ok/sub".into()];
        assert_eq!(
            update_trackers_with(&mut config, true, |_| unreachable!()).unwrap(),
            TrackerUpdateOutcome::Skipped
        );

        config.auto_update_trackers = true;
        config.tracker_subscribe_urls = vec!["https://ok/sub".into(), "https://bad/sub".into()];
        let outcome = update_trackers_with(&mut config, false, |url| {
            if url.contains("ok") {
                Ok(b"udp://tracker.one:80\nhttps://tracker.two/announce\ninvalid\n".to_vec())
            } else {
                Err("boom".to_string())
            }
        })
        .unwrap();
        match outcome {
            TrackerUpdateOutcome::Updated {
                succeeded,
                failed,
                failures,
            } => {
                assert_eq!((succeeded, failed), (1, 1));
                assert!(failures[0].contains("https://bad/sub"));
            }
            _ => panic!("expected Updated"),
        }
        let ok = &config.state.tracker_subscription_statuses["https://ok/sub"];
        assert!(ok.success);
        assert_eq!(ok.tracker_count, 2);
        let bad = &config.state.tracker_subscription_statuses["https://bad/sub"];
        assert!(!bad.success);
        assert_eq!(bad.tracker_count, 0);
        assert!(config.state.last_tracker_update_time.is_empty());
        assert_eq!(
            effective_trackers(&config),
            vec!["udp://tracker.one:80", "https://tracker.two/announce"]
        );

        // 全部成功才写 lastTrackerUpdateTime。
        config.tracker_subscribe_urls = vec!["https://ok/sub".into()];
        let outcome =
            update_trackers_with(&mut config, true, |_| Ok(b"udp://only:1\n".to_vec())).unwrap();
        assert!(matches!(
            outcome,
            TrackerUpdateOutcome::Updated {
                succeeded: 1,
                failed: 0,
                ..
            }
        ));
        assert!(!config.state.last_tracker_update_time.is_empty());
    }

    #[test]
    fn fetch_subscription_blocking_reads_local_http_and_rejects_oversize() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let server = std::thread::spawn(move || {
            for _ in 0..2 {
                let (mut stream, _) = listener.accept().unwrap();
                let mut buf = [0u8; 4096];
                let _ = std::io::Read::read(&mut stream, &mut buf);
                let body = if String::from_utf8_lossy(&buf).contains("/big") {
                    "x".repeat(TRACKER_FETCH_LIMIT + 16)
                } else {
                    "udp://tracker.local:6969\nhttp://tracker.local/announce\n".to_string()
                };
                let response = format!(
                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    body.len(),
                    body
                );
                let _ = std::io::Write::write_all(&mut stream, response.as_bytes());
            }
        });
        let client = reqwest::blocking::Client::builder()
            .timeout(Duration::from_secs(5))
            .build()
            .unwrap();
        let ok = fetch_subscription_blocking(&client, &format!("http://{addr}/list")).unwrap();
        assert_eq!(
            ok,
            vec!["udp://tracker.local:6969", "http://tracker.local/announce"]
        );
        let err = fetch_subscription_blocking(&client, &format!("http://{addr}/big")).unwrap_err();
        assert!(err.contains("2 MiB"), "{err}");
        server.join().unwrap();
    }

    #[test]
    fn config_state_round_trips_on_disk() {
        let dir = std::env::temp_dir().join(format!(
            "gopeed-bt-state-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let path = dir.join("gopeed-bt.json");
        let mut config = BtConfig::default();
        config.custom_trackers = vec!["udp://custom:1".into()];
        config.seed_ratio = 0.5;
        save_config(&path, &config).unwrap();
        assert_eq!(load_config(&path), config);
        assert!(!dir.join("gopeed-bt.json.tmp").exists());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
