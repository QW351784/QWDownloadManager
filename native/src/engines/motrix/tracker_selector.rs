//! 逐行移植自 Motrix `src/core/tracker/tracker-selector.ts`（v2.7.3）
//! 与 `src/shared/schemas/tracker-settings.ts` / `tracker-state.ts`。
//!
//! 上游：<https://github.com/agalwood/Motrix>，MIT License，
//! Copyright (c) 2018-present Dr_rOot。保留上游版权与模块对应关系。
//!
//! 2.7.3 变化：黑名单默认开启，并在 selector 层叠加内置规则，
//! 过滤 exact hostname `track3r.site`（跨端口、跨协议，DNS 末尾根点同样匹配），
//! 即使远端黑名单同步失败也生效；已有任务和种子内嵌 tracker 不受影响。

use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashSet};
use url::Url;

/// 对应 `@shared/schemas/tracker-state.ts` 常量。
pub const BUILTIN_TRACKER_BLACKLIST_ID: &str = "motrix-blacklist";
pub const TRACKER_SOURCE_MAX_AGE_MS: f64 = 7.0 * 86_400_000.0;
pub const TRACKER_PROBE_FRESH_MS: f64 = 12.0 * 3_600_000.0;
pub const TRACKER_MAX_CANDIDATES: usize = 10_000;
pub const TRACKER_MAX_SOURCE_URLS: usize = 5_000;
pub const TRACKER_MAX_SOURCE_BYTES: usize = 2 * 1024 * 1024;
pub const TRACKER_HEALTH_MAX_AGE_MS: f64 = 7.0 * 86_400_000.0;
pub const TRACKER_HISTORY_MAX_AGE_MS: f64 = 30.0 * 86_400_000.0;

/// 上游 2.7.3 内置黑名单规则：精确 hostname，不匹配子域。
const BUILTIN_BLACKLIST_HOSTNAMES: &[&str] = &["track3r.site"];

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct TrackerSource {
    pub id: String,
    pub label: String,
    pub url: String,
    #[serde(default)]
    pub builtin: bool,
    #[serde(default = "default_true")]
    pub enabled: bool,
    #[serde(default)]
    pub cdn: bool,
}

fn default_true() -> bool {
    true
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TrackerSourceSnapshot {
    pub id: String,
    pub url: String,
    #[serde(default)]
    pub kind: String,
    #[serde(default)]
    pub urls: Vec<String>,
    #[serde(default)]
    pub last_attempt_at: Option<f64>,
    #[serde(default)]
    pub last_success_at: Option<f64>,
    #[serde(default)]
    pub content_changed_at: Option<f64>,
    #[serde(default)]
    pub etag: Option<String>,
    #[serde(default)]
    pub last_modified: Option<String>,
    #[serde(default)]
    pub error: Option<String>,
    #[serde(default)]
    pub failures: u32,
    #[serde(default)]
    pub next_retry_at: Option<f64>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct TrackerSample {
    pub at: f64,
    pub ok: bool,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TrackerHealth {
    pub url: String,
    #[serde(default)]
    pub protocol: String,
    #[serde(default)]
    pub status: String,
    #[serde(default)]
    pub last_probe_ms: Option<f64>,
    #[serde(default)]
    pub last_probe_at: Option<f64>,
    #[serde(default)]
    pub success_count: u32,
    #[serde(default)]
    pub fail_count: u32,
    #[serde(default)]
    pub success_rate: f64,
    #[serde(default)]
    pub samples: Option<Vec<TrackerSample>>,
    #[serde(default)]
    pub route_key: Option<String>,
    #[serde(default)]
    pub evidence: Option<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TrackerSettings {
    #[serde(default = "default_true")]
    pub auto_sync: bool,
    #[serde(default = "default_sync_interval_hours")]
    pub sync_interval_hours: u32,
    #[serde(default = "default_true")]
    pub sources_enabled: bool,
    #[serde(default = "default_true")]
    pub probe_enabled: bool,
    #[serde(default = "default_probe_timeout_ms")]
    pub probe_timeout_ms: u64,
    #[serde(default = "default_healthy_threshold_ms")]
    pub healthy_threshold_ms: u64,
    #[serde(default = "default_min_success_rate")]
    pub min_success_rate: f64,
    #[serde(default = "default_max_tracker_count")]
    pub max_tracker_count: usize,
    #[serde(default = "default_true")]
    pub blacklist_enabled: bool,
    #[serde(default = "default_tracker_sources")]
    pub sources: Vec<TrackerSource>,
    #[serde(default = "default_blacklist_sources")]
    pub blacklist_sources: Vec<TrackerSource>,
}

fn default_sync_interval_hours() -> u32 {
    12
}

fn default_probe_timeout_ms() -> u64 {
    5_000
}

fn default_healthy_threshold_ms() -> u64 {
    3_000
}

fn default_tracker_sources() -> Vec<TrackerSource> {
    builtin_tracker_sources()
}

fn default_blacklist_sources() -> Vec<TrackerSource> {
    builtin_blacklist_sources()
}

/// 上游 `validateTrackerSettings`：把数值夹到 schema 允许区间并补默认值。
pub fn validate_tracker_settings(mut settings: TrackerSettings) -> TrackerSettings {
    settings.sync_interval_hours = settings.sync_interval_hours.clamp(1, 168);
    settings.probe_timeout_ms = settings.probe_timeout_ms.clamp(1_000, 30_000);
    settings.healthy_threshold_ms = settings.healthy_threshold_ms.clamp(500, 10_000);
    settings.max_tracker_count = settings.max_tracker_count.clamp(5, 200);
    settings.min_success_rate = if settings.min_success_rate.is_finite() {
        settings.min_success_rate.clamp(0.0, 1.0)
    } else {
        0.5
    };
    settings
}

fn default_min_success_rate() -> f64 {
    0.5
}

fn default_max_tracker_count() -> usize {
    50
}

impl Default for TrackerSettings {
    fn default() -> Self {
        Self {
            auto_sync: true,
            sync_interval_hours: 12,
            sources_enabled: true,
            probe_enabled: true,
            probe_timeout_ms: 5_000,
            healthy_threshold_ms: 3_000,
            min_success_rate: 0.5,
            max_tracker_count: 50,
            blacklist_enabled: true,
            sources: builtin_tracker_sources(),
            blacklist_sources: builtin_blacklist_sources(),
        }
    }
}

/// 上游 `BUILTIN_SOURCES`。
pub fn builtin_tracker_sources() -> Vec<TrackerSource> {
    let source = |id: &str, label: &str, url: &str, enabled: bool, cdn: bool| TrackerSource {
        id: id.into(),
        label: label.into(),
        url: url.into(),
        builtin: true,
        enabled,
        cdn,
    };
    vec![
        source(
            "ngosang-best",
            "ngosang/trackerslist (best)",
            "https://raw.githubusercontent.com/ngosang/trackerslist/master/trackers_best.txt",
            true,
            false,
        ),
        source(
            "ngosang-best-cdn",
            "ngosang/trackerslist (best, CDN)",
            "https://cdn.jsdelivr.net/gh/ngosang/trackerslist/trackers_best.txt",
            false,
            true,
        ),
        source(
            "xiu2-best",
            "XIU2/TrackersListCollection (best)",
            "https://raw.githubusercontent.com/XIU2/TrackersListCollection/master/best.txt",
            true,
            false,
        ),
        source(
            "xiu2-best-cdn",
            "XIU2/TrackersListCollection (best, CDN)",
            "https://cdn.jsdelivr.net/gh/XIU2/TrackersListCollection/best.txt",
            false,
            true,
        ),
        source(
            "anime-best",
            "DeSireFire/animeTrackerList (best)",
            "https://raw.githubusercontent.com/DeSireFire/animeTrackerList/master/AT_best.txt",
            false,
            false,
        ),
        source(
            "anime-best-cdn",
            "DeSireFire/animeTrackerList (best, CDN)",
            "https://cdn.jsdelivr.net/gh/DeSireFire/animeTrackerList/AT_best.txt",
            false,
            true,
        ),
    ]
}

/// 上游 `BUILTIN_BLACKLIST_SOURCES`。
pub fn builtin_blacklist_sources() -> Vec<TrackerSource> {
    vec![
        TrackerSource {
            id: "xiu2-blacklist".into(),
            label: "XIU2/TrackersListCollection (blacklist)".into(),
            url: "https://cdn.jsdelivr.net/gh/XIU2/TrackersListCollection/blacklist.txt".into(),
            builtin: true,
            enabled: true,
            cdn: true,
        },
        TrackerSource {
            id: "anime-bad".into(),
            label: "DeSireFire/animeTrackerList (bad)".into(),
            url: "https://cdn.jsdelivr.net/gh/DeSireFire/animeTrackerList/AT_bad.txt".into(),
            builtin: true,
            enabled: true,
            cdn: true,
        },
    ]
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct TrackerCandidate {
    pub url: String,
    pub source_ids: Vec<String>,
    pub first_seen_at: f64,
    pub reason: String,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SelectTrackersResult {
    pub effective: Vec<String>,
    pub blacklist: Vec<String>,
    pub source_map: BTreeMap<String, Vec<String>>,
    pub candidates: Vec<TrackerCandidate>,
    pub first_seen: BTreeMap<String, f64>,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct TrackerSyncRun {
    pub id: String,
    pub trigger: String,
    pub started_at: f64,
    pub finished_at: f64,
    pub outcome: String,
    pub successful_sources: u32,
    pub failed_sources: u32,
    pub added: u32,
    pub removed: u32,
    pub selected: u32,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TrackerState {
    #[serde(default)]
    pub version: Option<u32>,
    #[serde(default)]
    pub effective: Vec<String>,
    #[serde(default)]
    pub blacklist: Vec<String>,
    #[serde(default)]
    pub health_map: BTreeMap<String, TrackerHealth>,
    #[serde(default)]
    pub source_map: BTreeMap<String, Vec<String>>,
    #[serde(default)]
    pub last_sync_at: Option<f64>,
    #[serde(default)]
    pub last_probe_at: Option<f64>,
    #[serde(default)]
    pub snapshots: BTreeMap<String, TrackerSourceSnapshot>,
    #[serde(default)]
    pub candidates: Vec<TrackerCandidate>,
    #[serde(default)]
    pub first_seen: BTreeMap<String, f64>,
    #[serde(default)]
    pub history: Vec<TrackerSyncRun>,
    #[serde(default)]
    pub last_attempt_at: Option<f64>,
    #[serde(default)]
    pub next_check_at: Option<f64>,
    #[serde(default)]
    pub revision: u64,
    #[serde(default)]
    pub pending_engine_apply: bool,
}

impl Default for TrackerState {
    fn default() -> Self {
        Self {
            version: None,
            effective: Vec::new(),
            blacklist: Vec::new(),
            health_map: BTreeMap::new(),
            source_map: BTreeMap::new(),
            last_sync_at: None,
            last_probe_at: None,
            snapshots: BTreeMap::new(),
            candidates: Vec::new(),
            first_seen: BTreeMap::new(),
            history: Vec::new(),
            last_attempt_at: None,
            next_check_at: None,
            revision: 0,
            pending_engine_apply: false,
        }
    }
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SourceFetchStatus {
    pub ok: bool,
    pub count: u32,
    pub elapsed_ms: f64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub urls: Option<Vec<String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub not_modified: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub etag: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_modified: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub retry_after_ms: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub failure: Option<String>,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SyncResult {
    pub trackers: Vec<String>,
    pub source_status: BTreeMap<String, SourceFetchStatus>,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct ProxyConfig {
    pub server: String,
    #[serde(default)]
    pub username: Option<String>,
    #[serde(default)]
    pub password: Option<String>,
}

pub struct SelectTrackersInput<'a> {
    pub settings: &'a TrackerSettings,
    pub snapshots: &'a BTreeMap<String, TrackerSourceSnapshot>,
    pub health: &'a BTreeMap<String, TrackerHealth>,
    pub previous: &'a [String],
    pub first_seen: &'a BTreeMap<String, f64>,
    pub now: f64,
    pub route_key: Option<&'a str>,
}

pub fn source_key(kind: &str, id: &str) -> String {
    format!("{kind}:{id}")
}

fn is_builtin_blacklisted(url: &str) -> bool {
    // UDP hostname 保留大小写；末尾 DNS 根点表示同一主机。
    let Ok(parsed) = Url::parse(url) else {
        return false;
    };
    let Some(hostname) = parsed.host_str() else {
        return false;
    };
    let lowered = hostname.to_lowercase();
    // 上游 `replace(/\.$/, '')` 只去掉一个末尾根点。
    let normalized = lowered.strip_suffix('.').unwrap_or(&lowered);
    BUILTIN_BLACKLIST_HOSTNAMES.contains(&normalized)
}

/// 上游 `normalizeTrackerUrl`：仅接受 http/https/udp/ws/wss，
/// 必须有 hostname，udp 必须有端口，去掉 hash，保留路径/查询与认证参数。
pub fn normalize_tracker_url(value: &str) -> Option<String> {
    let mut url = Url::parse(value.trim()).ok()?;
    if !matches!(url.scheme(), "http" | "https" | "udp" | "ws" | "wss") {
        return None;
    }
    let hostname = url.host_str().unwrap_or_default();
    if hostname.is_empty() || (url.scheme() == "udp" && url.port().is_none()) {
        return None;
    }
    url.set_fragment(None);
    Some(url.to_string())
}

fn map_entry_push(entries: &mut Vec<(String, Vec<String>)>, url: String) -> usize {
    if let Some(index) = entries.iter().position(|(existing, _)| existing == &url) {
        index
    } else {
        entries.push((url, Vec::new()));
        entries.len() - 1
    }
}

fn map_ids_push(ids: &mut Vec<String>, id: &str) {
    if !ids.iter().any(|existing| existing == id) {
        ids.push(id.to_string());
    }
}

fn collect_source_urls(
    sources: &[TrackerSource],
    snapshots: &BTreeMap<String, TrackerSourceSnapshot>,
    kind: &str,
    now: f64,
) -> Vec<(String, Vec<String>)> {
    let mut urls: Vec<(String, Vec<String>)> = Vec::new();
    for source in sources {
        if !source.enabled {
            continue;
        }
        let Some(snapshot) = snapshots.get(&source_key(kind, &source.id)) else {
            continue;
        };
        if snapshot.url != source.url {
            continue;
        }
        let Some(last_success_at) = snapshot.last_success_at else {
            continue;
        };
        if now - last_success_at > TRACKER_SOURCE_MAX_AGE_MS {
            continue;
        }
        for raw in &snapshot.urls {
            let Some(url) = normalize_tracker_url(raw) else {
                continue;
            };
            let index = map_entry_push(&mut urls, url);
            map_ids_push(&mut urls[index].1, &source.id);
        }
    }
    urls
}

fn lookup_ids<'a>(entries: &'a [(String, Vec<String>)], url: &str) -> Option<&'a Vec<String>> {
    entries
        .iter()
        .find(|(existing, _)| existing == url)
        .map(|(_, ids)| ids)
}

pub fn select_trackers(input: SelectTrackersInput<'_>) -> SelectTrackersResult {
    let settings = input.settings;
    let now = input.now;
    let source_entries = if settings.sources_enabled {
        collect_source_urls(settings.sources.as_slice(), input.snapshots, "tracker", now)
    } else {
        Vec::new()
    };
    let mut blocked_entries = if settings.blacklist_enabled {
        collect_source_urls(
            settings.blacklist_sources.as_slice(),
            input.snapshots,
            "blacklist",
            now,
        )
    } else {
        Vec::new()
    };
    let previous: HashSet<&str> = input.previous.iter().map(String::as_str).collect();
    let mut first_seen: BTreeMap<String, f64> = input.first_seen.clone();

    struct CandidateState {
        candidate: TrackerCandidate,
    }
    let mut candidates: Vec<CandidateState> = source_entries
        .iter()
        .take(TRACKER_MAX_CANDIDATES)
        .map(|(url, source_ids)| {
            if settings.blacklist_enabled && is_builtin_blacklisted(url) {
                let index = map_entry_push(&mut blocked_entries, url.clone());
                map_ids_push(&mut blocked_entries[index].1, BUILTIN_TRACKER_BLACKLIST_ID);
            }
            let first_seen_at = *first_seen.entry(url.clone()).or_insert(now);
            let sample = input.health.get(url);
            let matching_route = sample
                .and_then(|sample| sample.route_key.as_deref())
                == input.route_key;
            let recent = matching_route
                && sample
                    .and_then(|sample| sample.last_probe_at)
                    .map(|last_probe_at| {
                        now >= last_probe_at && now - last_probe_at < TRACKER_PROBE_FRESH_MS
                    })
                    .unwrap_or(false);
            let consecutive_failures = sample
                .and_then(|sample| {
                    sample.samples.as_ref().map(|samples| {
                        samples
                            .iter()
                            .rev()
                            .take(3)
                            .filter(|sample| !sample.ok)
                            .count()
                    })
                })
                .unwrap_or_else(|| {
                    if sample.map(|sample| sample.status.as_str()) == Some("unreachable") {
                        1
                    } else {
                        0
                    }
                });
            let reason = if lookup_ids(&blocked_entries, url).is_some() {
                "blacklisted"
            } else if url.starts_with("ws:") || url.starts_with("wss:") {
                "unsupported"
            } else if settings.probe_enabled
                && recent
                && consecutive_failures >= 3
                && sample.map(|sample| sample.success_rate).unwrap_or_default()
                    < settings.min_success_rate
            {
                "cooldown"
            } else {
                "capacity"
            };
            CandidateState {
                candidate: TrackerCandidate {
                    url: url.clone(),
                    source_ids: source_ids.clone(),
                    first_seen_at,
                    reason: reason.to_string(),
                },
            }
        })
        .collect();

    let eligible: Vec<usize> = candidates
        .iter()
        .enumerate()
        .filter(|(_, state)| state.candidate.reason == "capacity")
        .map(|(index, _)| index)
        .collect();
    let known = |url: &str| -> bool {
        let Some(health) = input.health.get(url) else {
            return false;
        };
        health.status != "unknown"
            && health.route_key.as_deref() == input.route_key
            && health
                .last_probe_at
                .map(|last_probe_at| {
                    now >= last_probe_at && now - last_probe_at < TRACKER_PROBE_FRESH_MS
                })
                .unwrap_or(false)
    };
    let score = |url: &str| -> f64 {
        if !settings.probe_enabled || !known(url) {
            return if previous.contains(url) { 0.05 } else { 0.0 };
        }
        let Some(health) = input.health.get(url) else {
            return 0.0;
        };
        // 粗粒度延迟分桶，避免毫秒抖动导致 tracker 频繁替换。
        let probe_ms = health.last_probe_ms.unwrap_or(5000.0);
        let latency_penalty = ((probe_ms / 1000.0).floor() as f64).min(5.0);
        health.success_rate * 10.0
            + if health.status == "unreachable" { -4.0 } else { 1.0 }
            + if previous.contains(url) { 0.25 } else { 0.0 }
            - latency_penalty * 0.1
    };
    let mut ranked_eligible = eligible.clone();
    ranked_eligible.sort_by(|&left, &right| {
        let left_url = &candidates[left].candidate.url;
        let right_url = &candidates[right].candidate.url;
        score(right_url)
            .total_cmp(&score(left_url))
            .then_with(|| left_url.cmp(right_url))
    });

    let mut effective: Vec<String> = Vec::new();
    let mut hosts: HashSet<String> = HashSet::new();
    let host_of = |url: &str| -> String {
        Url::parse(url)
            .ok()
            .and_then(|parsed| parsed.host_str().map(|host| host.to_string()))
            .unwrap_or_default()
    };
    let add = |index: usize,
               candidates: &mut Vec<CandidateState>,
               effective: &mut Vec<String>,
               hosts: &mut HashSet<String>| {
        let state = &mut candidates[index];
        effective.push(state.candidate.url.clone());
        hosts.insert(host_of(&state.candidate.url));
        state.candidate.reason = "selected".to_string();
    };

    // 小规模探索配额：让未测速端点也有机会进入。
    let explorers: Vec<usize> = if settings.probe_enabled {
        eligible
            .iter()
            .copied()
            .filter(|&index| !known(&candidates[index].candidate.url))
            .take((settings.max_tracker_count / 10).max(1))
            .collect()
    } else {
        Vec::new()
    };
    let target = settings.max_tracker_count.min(eligible.len());
    let explorer_set: HashSet<usize> = explorers.iter().copied().collect();
    let ranked: Vec<usize> = eligible
        .iter()
        .copied()
        .filter(|index| !explorer_set.contains(index))
        .collect();
    for index in ranked {
        if effective.len() >= target.saturating_sub(explorers.len()) {
            break;
        }
        if !hosts.contains(&host_of(&candidates[index].candidate.url)) {
            add(index, &mut candidates, &mut effective, &mut hosts);
        }
    }
    for index in explorers {
        if effective.len() < target {
            add(index, &mut candidates, &mut effective, &mut hosts);
        }
    }
    for index in eligible {
        if effective.len() >= target {
            break;
        }
        if candidates[index].candidate.reason != "selected" {
            add(index, &mut candidates, &mut effective, &mut hosts);
        }
    }

    let mut union_urls: Vec<String> = Vec::new();
    for (url, _) in blocked_entries.iter().chain(source_entries.iter()) {
        if !union_urls.iter().any(|existing| existing == url) {
            union_urls.push(url.clone());
        }
    }
    let mut result_source_map: BTreeMap<String, Vec<String>> = BTreeMap::new();
    for url in union_urls {
        let mut ids: Vec<String> = Vec::new();
        if let Some(source_ids) = lookup_ids(&source_entries, &url) {
            for id in source_ids {
                map_ids_push(&mut ids, id);
            }
        }
        if let Some(blocked_ids) = lookup_ids(&blocked_entries, &url) {
            for id in blocked_ids {
                map_ids_push(&mut ids, id);
            }
        }
        result_source_map.insert(url, ids);
    }

    SelectTrackersResult {
        effective,
        blacklist: blocked_entries.into_iter().map(|(url, _)| url).collect(),
        source_map: result_source_map,
        candidates: candidates
            .into_iter()
            .map(|state| state.candidate)
            .collect(),
        first_seen,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn snapshot(id: &str, kind: &str, url: &str, urls: &[&str], last_success_at: f64) -> (String, TrackerSourceSnapshot) {
        (
            source_key(kind, id),
            TrackerSourceSnapshot {
                id: id.into(),
                url: url.into(),
                urls: urls.iter().map(|url| url.to_string()).collect(),
                last_success_at: Some(last_success_at),
                ..Default::default()
            },
        )
    }

    #[test]
    fn defaults_enable_blacklist_and_builtin_sources() {
        let settings = TrackerSettings::default();
        assert!(settings.blacklist_enabled);
        assert!(settings.sources_enabled);
        assert!(settings.probe_enabled);
        assert_eq!(settings.max_tracker_count, 50);
        assert_eq!(settings.min_success_rate, 0.5);
        assert!(settings.sources.iter().any(|source| source.id == "ngosang-best"));
        assert!(settings
            .blacklist_sources
            .iter()
            .any(|source| source.id == "xiu2-blacklist"));
    }

    #[test]
    fn builtin_blacklist_matches_exact_hostname_across_ports_and_protocols() {
        assert!(is_builtin_blacklisted("udp://TRACK3R.SITE:6969/announce"));
        assert!(is_builtin_blacklisted("https://track3r.site./announce"));
        assert!(!is_builtin_blacklisted("https://track3r.site../announce"));
        assert!(is_builtin_blacklisted("ws://track3r.site:443/ws"));
        assert!(!is_builtin_blacklisted("https://sub.track3r.site/announce"));
        assert!(!is_builtin_blacklisted("https://track3r.site.example/announce"));
    }

    #[test]
    fn blacklist_applies_even_when_remote_blacklist_sync_failed() {
        let mut settings = TrackerSettings::default();
        settings.probe_enabled = false;
        settings.max_tracker_count = 10;
        let trackers: Vec<String> = vec![
            "udp://tracker.example:6969/announce".into(),
            "udp://track3r.site:6969/announce".into(),
        ];
        let snapshots: BTreeMap<String, TrackerSourceSnapshot> = trackers
            .iter()
            .enumerate()
            .map(|(index, url)| {
                snapshot(
                    &format!("t{index}"),
                    "tracker",
                    &format!("https://example.com/t{index}"),
                    &[url.as_str()],
                    1000.0,
                )
            })
            .collect();
        let mut source_settings = settings.clone();
        source_settings.sources = snapshots
            .values()
            .map(|snap| TrackerSource {
                id: snap.id.clone(),
                label: snap.id.clone(),
                url: snap.url.clone(),
                builtin: false,
                enabled: true,
                cdn: false,
            })
            .collect();
        let health = BTreeMap::new();
        let first_seen = BTreeMap::new();
        let result = select_trackers(SelectTrackersInput {
            settings: &source_settings,
            snapshots: &snapshots,
            health: &health,
            previous: &[],
            first_seen: &first_seen,
            now: 2000.0,
            route_key: None,
        });
        assert_eq!(result.effective, vec!["udp://tracker.example:6969/announce"]);
        assert_eq!(result.blacklist, vec!["udp://track3r.site:6969/announce"]);
        let candidate = result
            .candidates
            .iter()
            .find(|candidate| candidate.url == "udp://track3r.site:6969/announce")
            .unwrap();
        assert_eq!(candidate.reason, "blacklisted");
        assert_eq!(
            result.source_map["udp://track3r.site:6969/announce"],
            vec!["t1".to_string(), BUILTIN_TRACKER_BLACKLIST_ID.to_string()]
        );
    }

    #[test]
    fn blacklist_disabled_allows_builtin_host_and_health_orders_capacity() {
        let mut source_settings = TrackerSettings::default();
        source_settings.blacklist_enabled = false;
        source_settings.probe_enabled = true;
        source_settings.max_tracker_count = 2;
        source_settings.min_success_rate = 0.5;
        let urls = [
            "udp://a.example:6969/announce",
            "udp://b.example:6969/announce",
            "udp://track3r.site:6969/announce",
        ];
        let sources: Vec<TrackerSource> = urls
            .iter()
            .enumerate()
            .map(|(index, _)| TrackerSource {
                id: format!("s{index}"),
                label: format!("s{index}"),
                url: format!("https://example.com/{index}"),
                builtin: false,
                enabled: true,
                cdn: false,
            })
            .collect();
        let snapshots: BTreeMap<String, TrackerSourceSnapshot> = urls
            .iter()
            .enumerate()
            .map(|(index, url)| snapshot(&format!("s{index}"), "tracker", &sources[index].url, &[url], 1000.0))
            .collect();
        source_settings.sources = sources.clone();
        let mut health = BTreeMap::new();
        for (index, url) in urls.iter().enumerate() {
            health.insert(
                url.to_string(),
                TrackerHealth {
                    url: url.to_string(),
                    protocol: "udp".into(),
                    status: "healthy".into(),
                    last_probe_ms: Some(100.0 + index as f64 * 100.0),
                    last_probe_at: Some(1900.0),
                    success_rate: 0.9,
                    samples: Some(vec![]),
                    route_key: None,
                    ..Default::default()
                },
            );
        }
        let result = select_trackers(SelectTrackersInput {
            settings: &source_settings,
            snapshots: &snapshots,
            health: &health,
            previous: &[],
            first_seen: &BTreeMap::new(),
            now: 2000.0,
            route_key: None,
        });
        assert_eq!(
            result.effective,
            vec![
                "udp://a.example:6969/announce",
                "udp://b.example:6969/announce"
            ]
        );
        assert!(result.blacklist.is_empty());
    }
}
