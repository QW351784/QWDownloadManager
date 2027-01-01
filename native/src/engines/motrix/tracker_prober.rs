//! 逐行移植自 Motrix `src/core/tracker/tracker-prober.ts`（v2.7.3）。
//!
//! 上游：<https://github.com/agalwood/Motrix>，MIT License，
//! Copyright (c) 2018-present Dr_rOot。保留上游版权与模块对应关系。

use crate::engines::motrix::tracker_selector::{ProxyConfig, TrackerHealth};
use crate::engines::motrix::tracker_syncer::build_tracker_http_client;
use futures_util::stream::{self, StreamExt};
use std::collections::BTreeMap;
use std::net::IpAddr;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use tokio::net::UdpSocket;
use url::Url;

#[derive(Clone, Debug, Default)]
pub struct ProbeOptions {
    pub timeout_ms: u64,
    pub proxy: Option<ProxyConfig>,
    pub healthy_threshold_ms: Option<u64>,
    pub route_key: Option<String>,
}

pub struct TrackerProber;

impl TrackerProber {
    /// 对应上游 `TrackerProber.probe`：按 hostname 分组、最多 8 组并发、
    /// ws/wss 与代理下的 udp 记为 unknown（不绕过代理直连）。
    pub async fn probe(
        &self,
        urls: &[String],
        opts: &ProbeOptions,
    ) -> Result<Vec<TrackerHealth>, String> {
        if urls.is_empty() {
            return Ok(Vec::new());
        }
        let client = build_tracker_http_client(opts.proxy.as_ref())?;
        let mut groups: BTreeMap<String, Vec<(String, usize)>> = BTreeMap::new();
        for (index, url) in urls.iter().enumerate() {
            let host = Url::parse(url)
                .ok()
                .and_then(|parsed| parsed.host_str().map(str::to_string))
                .unwrap_or_else(|| url.clone());
            groups.entry(host).or_default().push((url.clone(), index));
        }
        let grouped: Vec<Vec<(String, usize)>> = groups.into_values().collect();
        let collected: Vec<Vec<(usize, TrackerHealth)>> = stream::iter(grouped)
            .map(|group| {
                let client = client.clone();
                let opts = opts.clone();
                async move {
                    let mut out = Vec::new();
                    for (url, index) in group {
                        let protocol = url.split(':').next().unwrap_or_default().to_string();
                        let mut record = TrackerHealth {
                            url: url.clone(),
                            protocol: protocol.clone(),
                            status: "unknown".into(),
                            last_probe_ms: None,
                            last_probe_at: Some(now_ms()),
                            success_count: 0,
                            fail_count: 0,
                            success_rate: 0.0,
                            samples: None,
                            route_key: opts.route_key.clone(),
                            evidence: Some("none".into()),
                        };
                        // HTTP 代理无法承载 UDP announce；ws/wss 当前不探测。
                        let probeable = protocol != "ws"
                            && protocol != "wss"
                            && !(protocol == "udp" && opts.proxy.is_some());
                        if probeable {
                            match probe_one(&url, &opts, &client).await {
                                Ok(ms) => {
                                    let threshold = opts.healthy_threshold_ms.unwrap_or(3000);
                                    record.status = if ms <= threshold as f64 {
                                        "healthy".into()
                                    } else {
                                        "slow".into()
                                    };
                                    record.last_probe_ms = Some(ms);
                                    record.success_count = 1;
                                    record.success_rate = 1.0;
                                    record.evidence = Some(
                                        if protocol == "udp" { "udp" } else { "http" }.into(),
                                    );
                                }
                                Err(_) => {
                                    record.status = "unreachable".into();
                                    record.fail_count = 1;
                                }
                            }
                        }
                        out.push((index, record));
                    }
                    out
                }
            })
            .buffer_unordered(8)
            .collect()
            .await;
        let mut results: Vec<Option<TrackerHealth>> = vec![None; urls.len()];
        for (index, record) in collected.into_iter().flatten() {
            results[index] = Some(record);
        }
        Ok(results
            .into_iter()
            .enumerate()
            .map(|(index, record)| {
                record.unwrap_or_else(|| TrackerHealth {
                    url: urls[index].clone(),
                    protocol: urls[index].split(':').next().unwrap_or_default().to_string(),
                    status: "unknown".into(),
                    last_probe_at: Some(now_ms()),
                    route_key: opts.route_key.clone(),
                    evidence: Some("none".into()),
                    ..Default::default()
                })
            })
            .collect())
    }
}

async fn probe_one(
    url: &str,
    opts: &ProbeOptions,
    client: &reqwest::Client,
) -> Result<f64, String> {
    if url.starts_with("udp:") {
        return probe_udp(url, opts.timeout_ms).await;
    }
    let start = Instant::now();
    let response = client
        .head(url)
        .timeout(Duration::from_millis(opts.timeout_ms.max(1)))
        .send()
        .await
        .map_err(|error| error.to_string())?;
    let status = response.status().as_u16();
    drop(response);
    if status >= 500 {
        return Err("HTTP tracker unavailable".into());
    }
    // 401/403/405 仍证明 HTTP 连通，不代表 announce 成功。
    Ok((start.elapsed().as_secs_f64() * 1000.0).round())
}

async fn probe_udp(url: &str, timeout_ms: u64) -> Result<f64, String> {
    let parsed = Url::parse(url).map_err(|error| error.to_string())?;
    let hostname = parsed
        .host_str()
        .ok_or_else(|| "Invalid tracker host".to_string())?
        .trim_start_matches('[')
        .trim_end_matches(']')
        .to_string();
    let port = parsed
        .port()
        .filter(|port| *port != 0)
        .ok_or_else(|| "Invalid tracker port".to_string())?;
    let start = Instant::now();
    let target = match hostname.parse::<IpAddr>() {
        Ok(ip) => std::net::SocketAddr::new(ip, port),
        Err(_) => tokio::net::lookup_host((hostname.as_str(), port))
            .await
            .map_err(|error| error.to_string())?
            .next()
            .ok_or_else(|| "Invalid tracker address".to_string())?,
    };
    let bind_address = if target.is_ipv6() { "[::]:0" } else { "0.0.0.0:0" };
    let socket = UdpSocket::bind(bind_address)
        .await
        .map_err(|error| error.to_string())?;
    // 已 connect 的 UDP socket 只接受来自该端点的数据报。
    socket.connect(target).await.map_err(|error| error.to_string())?;
    let mut random = [0u8; 4];
    if getrandom::getrandom(&mut random).is_err() {
        random = (SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos() as u32)
            .unwrap_or(0))
        .to_be_bytes();
    }
    let transaction = u32::from_be_bytes(random);
    let mut request = [0u8; 16];
    request[..8].copy_from_slice(&0x0417_2710_1980u64.to_be_bytes());
    request[8..12].copy_from_slice(&0u32.to_be_bytes());
    request[12..16].copy_from_slice(&transaction.to_be_bytes());
    socket
        .send(&request)
        .await
        .map_err(|error| error.to_string())?;
    let deadline = tokio::time::Instant::now() + Duration::from_millis(timeout_ms.max(1));
    let mut buffer = [0u8; 2048];
    loop {
        let size = match tokio::time::timeout_at(deadline, socket.recv(&mut buffer)).await {
            Ok(Ok(size)) => size,
            Ok(Err(error)) => return Err(error.to_string()),
            Err(_) => return Err("UDP probe timeout".into()),
        };
        if size < 8 || u32::from_be_bytes(buffer[4..8].try_into().unwrap()) != transaction {
            continue;
        }
        let action = u32::from_be_bytes(buffer[0..4].try_into().unwrap());
        if action == 3 {
            return Err("UDP tracker error".into());
        }
        if action == 0 && size == 16 {
            return Ok((start.elapsed().as_secs_f64() * 1000.0).round());
        }
    }
}

fn now_ms() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as f64)
        .unwrap_or(0.0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Read, Write};
    use std::net::{TcpListener, UdpSocket as StdUdpSocket};

    #[tokio::test]
    async fn probe_http_status_rules_and_ws_skip() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let handle = std::thread::spawn(move || {
            for status in ["401 Unauthorized", "500 Internal Server Error"] {
                let (mut stream, _) = listener.accept().unwrap();
                let mut buffer = [0u8; 2048];
                let _ = stream.read(&mut buffer);
                let response = format!(
                    "HTTP/1.1 {status}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                );
                let _ = stream.write_all(response.as_bytes());
            }
        });
        let urls = vec![
            format!("http://{address}/ok"),
            format!("http://{address}/bad"),
            "wss://tracker.example/ws".to_string(),
        ];
        let prober = TrackerProber;
        let results = prober
            .probe(
                &urls,
                &ProbeOptions {
                    timeout_ms: 2000,
                    healthy_threshold_ms: Some(3000),
                    route_key: Some("route".into()),
                    ..Default::default()
                },
            )
            .await
            .unwrap();
        assert_eq!(results.len(), 3);
        assert_eq!(results[0].status, "healthy");
        assert_eq!(results[0].evidence.as_deref(), Some("http"));
        assert_eq!(results[0].success_rate, 1.0);
        assert_eq!(results[1].status, "unreachable");
        assert_eq!(results[1].fail_count, 1);
        assert_eq!(results[2].status, "unknown");
        assert_eq!(results[2].evidence.as_deref(), Some("none"));
        handle.join().unwrap();
    }

    #[tokio::test]
    async fn probe_udp_connect_handshake() {
        let server = StdUdpSocket::bind("127.0.0.1:0").unwrap();
        let port = server.local_addr().unwrap().port();
        server
            .set_read_timeout(Some(Duration::from_secs(2)))
            .unwrap();
        let handle = std::thread::spawn(move || {
            let mut request = [0u8; 64];
            let (size, peer) = server.recv_from(&mut request).unwrap();
            assert_eq!(size, 16);
            assert_eq!(&request[..8], &0x0417_2710_1980u64.to_be_bytes());
            assert_eq!(&request[8..12], &0u32.to_be_bytes());
            let transaction = &request[12..16];
            let mut response = [0u8; 16];
            response[..4].copy_from_slice(&0u32.to_be_bytes());
            response[4..8].copy_from_slice(transaction);
            server.send_to(&response, peer).unwrap();
        });
        let url = format!("udp://127.0.0.1:{port}/announce");
        let prober = TrackerProber;
        let results = prober
            .probe(
                &[url],
                &ProbeOptions {
                    timeout_ms: 1500,
                    healthy_threshold_ms: Some(3000),
                    ..Default::default()
                },
            )
            .await
            .unwrap();
        assert_eq!(results[0].status, "healthy");
        assert_eq!(results[0].evidence.as_deref(), Some("udp"));
        assert_eq!(results[0].success_count, 1);
        handle.join().unwrap();
    }

    #[tokio::test]
    async fn probe_udp_skipped_when_proxy_configured() {
        let prober = TrackerProber;
        let results = prober
            .probe(
                &["udp://tracker.example:6969/announce".to_string()],
                &ProbeOptions {
                    timeout_ms: 100,
                    proxy: Some(ProxyConfig {
                        server: "http://127.0.0.1:8080".into(),
                        ..Default::default()
                    }),
                    ..Default::default()
                },
            )
            .await
            .unwrap();
        assert_eq!(results[0].status, "unknown");
        assert_eq!(results[0].evidence.as_deref(), Some("none"));
    }

    #[tokio::test]
    async fn probe_udp_timeout_is_unreachable() {
        // 一个只收不回的 UDP socket，确认按时超时而非卡住。
        let server = StdUdpSocket::bind("127.0.0.1:0").unwrap();
        let port = server.local_addr().unwrap().port();
        let handle = std::thread::spawn(move || {
            let mut request = [0u8; 64];
            let _ = server.recv_from(&mut request);
        });
        let url = format!("udp://127.0.0.1:{port}/announce");
        let prober = TrackerProber;
        let results = prober
            .probe(
                &[url],
                &ProbeOptions {
                    timeout_ms: 120,
                    ..Default::default()
                },
            )
            .await
            .unwrap();
        assert_eq!(results[0].status, "unreachable");
        assert_eq!(results[0].fail_count, 1);
        handle.join().unwrap();
    }
}
