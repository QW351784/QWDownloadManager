//! Risuko BT / eD2k P2P 引擎接线。
//!
//! 上游 `risuko-bt` 与 `risuko-ed2k` 作为 MIT 源码原样 vendored 到
//! `native/vendor/`（保留 YueMiyuki 版权），本模块提供阻塞版解析、
//! 运行入口与状态映射，供调度器/RPC/统一任务入口调用。

use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU32, AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Duration;

use risuko_bt as bt;
use risuko_ed2k as ed2k;

use super::mirror::CancelToken;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BtMagnetSummary {
    pub info_hash: String,
    pub info_hash_v1: Option<String>,
    pub info_hash_v2: Option<String>,
    pub trackers: Vec<String>,
    pub web_seeds: Vec<String>,
    pub display_name: Option<String>,
    pub select_only: Option<Vec<usize>>,
    pub peer_count: usize,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BtFileSummary {
    pub path: String,
    pub path_components: Vec<String>,
    pub length: u64,
    pub padding: bool,
    pub executable: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BtTorrentSummary {
    pub info_hash: String,
    pub info_hash_v2: Option<String>,
    pub name: String,
    pub piece_length: u32,
    pub piece_count: u32,
    pub total_length: u64,
    pub private: bool,
    pub single_file: bool,
    pub files: Vec<BtFileSummary>,
    pub trackers: Vec<String>,
    pub web_seeds: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Ed2kLinkSummary {
    pub file_name: String,
    pub file_size: u64,
    pub file_hash: String,
    pub sources: Vec<(String, u16)>,
}

pub fn parse_magnet(uri: &str) -> Result<BtMagnetSummary, String> {
    let magnet = bt::Magnet::parse(uri).map_err(|e| e.to_string())?;
    Ok(BtMagnetSummary {
        info_hash: magnet.info_hash().to_hex(),
        info_hash_v1: magnet.info_hash_v1().map(|h| h.to_hex()),
        info_hash_v2: magnet.info_hash_v2().map(|h| h.to_hex()),
        trackers: magnet.trackers.clone(),
        web_seeds: magnet.web_seeds.clone(),
        display_name: magnet.display_name.clone(),
        select_only: magnet.select_only.clone(),
        peer_count: magnet.peers.len(),
    })
}

fn torrent_file_summary(file: &bt::TorrentMetaInfo) -> BtFileSummary {
    BtFileSummary {
        path: file.path.join("/"),
        path_components: file.path.clone(),
        length: file.length,
        padding: file.padding,
        executable: file.executable,
    }
}

pub fn parse_torrent(bytes: &[u8]) -> Result<BtTorrentSummary, String> {
    let meta = bt::parse_torrent(bytes).map_err(|e| e.to_string())?;
    let mut trackers = vec![];
    if let Some(announce) = &meta.announce {
        trackers.extend(bt::torrent::split_tracker_list(announce).map(str::to_string));
    }
    for tier in &meta.announce_list {
        for url in tier {
            trackers.extend(bt::torrent::split_tracker_list(url).map(str::to_string));
        }
    }
    let deduped = bt::torrent::split_tracker_lists(trackers);
    let info = &meta.info;
    Ok(BtTorrentSummary {
        info_hash: meta.info_hash.to_hex(),
        info_hash_v2: meta.info_hash_v2.map(|h| h.to_hex()),
        name: info.name.clone(),
        piece_length: info.piece_length,
        piece_count: info.piece_count(),
        total_length: info.total_length(),
        private: info.private,
        single_file: info.single_file_mode,
        files: info.files.iter().map(torrent_file_summary).collect(),
        trackers: deduped,
        web_seeds: meta.url_list.clone(),
    })
}

pub fn parse_ed2k(uri: &str) -> Result<Ed2kLinkSummary, String> {
    let link = ed2k::parse_ed2k_link(uri)?;
    Ok(Ed2kLinkSummary {
        file_name: link.file_name,
        file_size: link.file_size,
        file_hash: link
            .file_hash_bytes
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect(),
        sources: link
            .sources
            .into_iter()
            .map(|s| (s.ip().to_string(), s.port()))
            .collect(),
    })
}

/// 阻塞版 BT 任务参数（对应上游 `AddTorrentOptions` + `BtTuning` 的常用子集）。
#[derive(Debug, Clone)]
pub struct BtRunOptions {
    pub output_dir: PathBuf,
    pub trackers: Vec<String>,
    pub only_files: Option<Vec<usize>>,
    pub create_subfolder: bool,
    pub download_limit: u64,
    pub upload_limit: u64,
    pub disable_dht: bool,
    pub disable_lsd: bool,
    pub listen_port: Option<u16>,
    pub max_connections: Option<usize>,
    pub max_peers_per_torrent: Option<usize>,
    pub initial_peers: Vec<SocketAddr>,
    pub initial_tracker_peers: Vec<SocketAddr>,
    /// 上游 Gopeed `SeedKeep`：下载完成后持续做种直到手动停止。
    pub seed_keep: bool,
    /// 上游 Gopeed `SeedRatio`：上传/下载比达到该值后停止做种（0 表示不按比例）。
    pub seed_ratio: f64,
    /// 上游 Gopeed `SeedTime`：下载完成后的最长做种秒数（0 表示不按时间）。
    pub seed_time_secs: u64,
}

impl Default for BtRunOptions {
    fn default() -> Self {
        Self {
            output_dir: PathBuf::new(),
            trackers: Vec::new(),
            only_files: None,
            create_subfolder: true,
            download_limit: 0,
            upload_limit: 0,
            disable_dht: false,
            disable_lsd: false,
            listen_port: None,
            max_connections: None,
            max_peers_per_torrent: None,
            initial_peers: Vec::new(),
            initial_tracker_peers: Vec::new(),
            seed_keep: false,
            seed_ratio: 0.0,
            seed_time_secs: 0,
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct BtProgress {
    pub total_bytes: u64,
    pub progress_bytes: u64,
    pub left_bytes: u64,
    pub uploaded_bytes: u64,
    pub finished: bool,
    pub peers: usize,
}

#[derive(Debug, Clone)]
pub struct BtRunResult {
    pub info_hash: String,
    pub stats: BtProgress,
    pub files: Vec<BtFileSummary>,
    pub name: String,
}

fn bt_progress(stats: &bt::TorrentStats) -> BtProgress {
    BtProgress {
        total_bytes: stats.total_bytes,
        progress_bytes: stats.progress_bytes,
        left_bytes: stats.left_bytes,
        uploaded_bytes: stats.uploaded_bytes,
        finished: stats.finished,
        peers: stats.peers.len(),
    }
}

/// 上游 Gopeed `fetcher.go` 做种停止判定：`!SeedKeep` 且比例或时间任一达标即停止。
pub fn seeding_complete(
    seed_keep: bool,
    seed_ratio: f64,
    seed_time_secs: u64,
    downloaded_bytes: u64,
    uploaded_bytes: u64,
    seeding_elapsed: Duration,
) -> bool {
    if seed_keep {
        return false;
    }
    if seed_ratio <= 0.0 && seed_time_secs == 0 {
        return true;
    }
    let ratio_done = seed_ratio > 0.0
        && downloaded_bytes > 0
        && uploaded_bytes as f64 / downloaded_bytes as f64 >= seed_ratio;
    let time_done = seed_time_secs > 0 && seeding_elapsed.as_secs() >= seed_time_secs;
    ratio_done || time_done
}

/// 运行一个 BT `.torrent` 任务：创建会话、加入种子、轮询统计直到完成或取消。
///
/// 上游 `Session` 是 Tokio 异步 API；这里用专用多线程运行时桥接到本项目
/// 的阻塞任务线程，取消令牌触发后暂停并关闭会话、保留分片文件。
pub fn run_torrent_blocking<F>(
    torrent_data: Vec<u8>,
    opts: BtRunOptions,
    cancel: CancelToken,
    mut on_progress: F,
) -> Result<BtRunResult, String>
where
    F: FnMut(&BtProgress),
{
    if cancel.is_cancelled() {
        return Err("Download cancelled".to_string());
    }
    let summary = parse_torrent(&torrent_data)?;
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .map_err(|e| format!("BT runtime build failed: {e}"))?;
    runtime.block_on(async move {
        let session_opts = bt::SessionOptions {
            disable_dht: opts.disable_dht,
            listen: Some(bt::ListenerOptions {
                listen_addr: Some(([0u8, 0, 0, 0], opts.listen_port.unwrap_or(0)).into()),
                enable_upnp_port_forwarding: false,
                listen_ipv6: false,
                upnp_lease: None,
            }),
            max_connections: opts.max_connections,
            max_peers_per_torrent: opts.max_peers_per_torrent,
            disable_local_service_discovery: opts.disable_lsd,
            lazy_discovery: true,
            ..Default::default()
        };
        let session = bt::Session::new_with_opts(opts.output_dir.clone(), session_opts)
            .await
            .map_err(|e| format!("BT session init failed: {e}"))?;
        let add_opts = bt::AddTorrentOptions {
            output_folder: Some(opts.output_dir.to_string_lossy().into_owned()),
            trackers: (!opts.trackers.is_empty()).then_some(opts.trackers.clone()),
            only_files: opts.only_files.clone(),
            create_subfolder: opts.create_subfolder,
            download_limit: opts.download_limit,
            upload_limit: opts.upload_limit,
            initial_peers: opts.initial_peers.clone(),
            initial_tracker_peers: opts.initial_tracker_peers.clone(),
            ..Default::default()
        };
        let meta = bt::parse_torrent(&torrent_data)
            .map_err(|e| format!("BT parse torrent failed: {e}"))?;
        let response = session
            .add_from_meta(meta, add_opts)
            .await
            .map_err(|e| format!("BT add torrent failed: {e}"))?;
        let handle = match response {
            bt::AddTorrentResponse::Added(_, h) | bt::AddTorrentResponse::AlreadyManaged(_, h) => h,
        };
        if let Some(files) = opts.only_files {
            if let Err(e) = handle.set_only_files(Some(files)).await {
                session.shutdown().await;
                return Err(format!("BT select files failed: {e}"));
            }
        }
        loop {
            if cancel.is_cancelled() {
                session.pause(&handle).await.ok();
                session.shutdown().await;
                return Err("Download cancelled".to_string());
            }
            let stats = handle.stats();
            let progress = bt_progress(&stats);
            on_progress(&progress);
            if let Some(error) = &stats.error {
                session.pause(&handle).await.ok();
                session.shutdown().await;
                return Err(format!("BT download failed: {error}"));
            }
            if stats.finished {
                // 按上游 Gopeed `SeedKeep`/`SeedRatio`/`SeedTime` 继续做种；
                // 未配置做种时立即结束（与原行为一致）。
                let mut seeding_since: Option<tokio::time::Instant> = None;
                loop {
                    if cancel.is_cancelled() {
                        session.pause(&handle).await.ok();
                        session.shutdown().await;
                        return Err("Download cancelled".to_string());
                    }
                    let elapsed = seeding_since
                        .get_or_insert_with(tokio::time::Instant::now)
                        .elapsed();
                    let stats = handle.stats();
                    if seeding_complete(
                        opts.seed_keep,
                        opts.seed_ratio,
                        opts.seed_time_secs,
                        stats.total_bytes,
                        stats.uploaded_bytes,
                        elapsed,
                    ) {
                        session.shutdown().await;
                        let progress = bt_progress(&stats);
                        on_progress(&progress);
                        let files = handle
                            .meta
                            .info
                            .files
                            .iter()
                            .map(torrent_file_summary)
                            .collect::<Vec<_>>();
                        return Ok(BtRunResult {
                            info_hash: summary.info_hash.clone(),
                            name: summary.name.clone(),
                            stats: progress,
                            files,
                        });
                    }
                    tokio::time::sleep(Duration::from_millis(200)).await;
                }
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    })
}

/// 解析 magnet 元数据（DHT/Tracker 获取 info dict），返回合成 `.torrent` 字节与发现的对等节点。
pub fn resolve_magnet_blocking(
    magnet_uri: &str,
    extra_trackers: &[String],
    listen_port: u16,
    timeout_secs: u64,
    cancel: CancelToken,
) -> Result<(Vec<u8>, Vec<SocketAddr>, Vec<SocketAddr>), String> {
    let parsed = bt::Magnet::parse(magnet_uri).map_err(|e| e.to_string())?;
    let _ = parsed;
    if cancel.is_cancelled() {
        return Err("Download cancelled".to_string());
    }
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .map_err(|e| format!("BT runtime build failed: {e}"))?;
    runtime.block_on(async move {
        let timeout = Duration::from_secs(timeout_secs.max(1));
        let resolve = bt::magnet::resolve(bt::magnet::Lookup {
            magnet: magnet_uri,
            extra_trackers,
            extra_peers: &[],
            listen_port,
            budget: timeout,
            encryption: bt::EncryptionPolicy::Prefer,
            utp: None,
            proxy: None,
            conn_budget: None,
        });
        tokio::pin!(resolve);
        let resolved = loop {
            tokio::select! {
                result = &mut resolve => break result,
                _ = tokio::time::sleep(Duration::from_millis(80)) => {
                    if cancel.is_cancelled() {
                        return Err("Download cancelled".to_string());
                    }
                }
            }
        }
        .map_err(|e| format!("Failed to resolve magnet: {e}"))?;
        let bytes = bt::magnet::synth_torrent_bytes(
            &resolved.info_bytes,
            &resolved.trackers,
            &resolved.web_seeds,
            &resolved.piece_layers,
        );
        Ok((bytes, resolved.peers, resolved.tracker_peers))
    })
}

/// 阻塞版 magnet 任务：先解析元数据，再进入完整 BT 下载会话。
pub fn run_magnet_blocking<F>(
    magnet_uri: &str,
    mut opts: BtRunOptions,
    timeout_secs: u64,
    cancel: CancelToken,
    on_progress: F,
) -> Result<BtRunResult, String>
where
    F: FnMut(&BtProgress),
{
    let listen_port = opts.listen_port.unwrap_or(0);
    let (bytes, peers, tracker_peers) = resolve_magnet_blocking(
        magnet_uri,
        &opts.trackers,
        listen_port,
        timeout_secs,
        cancel.clone(),
    )?;
    opts.initial_peers.extend(peers);
    opts.initial_tracker_peers.extend(tracker_peers);
    run_torrent_blocking(bytes, opts, cancel, on_progress)
}

/// 阻塞版 eD2k 任务参数。
#[derive(Clone)]
pub struct Ed2kRunOptions {
    pub output_dir: PathBuf,
    pub auto_rename: bool,
    pub servers: Vec<String>,
    pub client_port: u16,
    pub cancel: CancelToken,
    pub proxy: Option<risuko_http::ProxyConnector>,
}

/// eD2k 进度计数器（供阻塞任务与宿主进度镜像线程共享）。
#[derive(Default)]
pub struct Ed2kProgress {
    pub total: Arc<AtomicU64>,
    pub completed: Arc<AtomicU64>,
    pub speed: Arc<AtomicU64>,
}

/// 运行 eD2k 文件链接（上游 `run_ed2k_download_with_proxy` 的阻塞桥接）。
pub fn run_ed2k_blocking(uri: &str, opts: Ed2kRunOptions) -> Result<PathBuf, String> {
    run_ed2k_blocking_with_progress(uri, opts, None)
}

/// 带共享进度计数器的 eD2k 阻塞入口。
pub fn run_ed2k_blocking_with_progress(
    uri: &str,
    opts: Ed2kRunOptions,
    progress: Option<Arc<Ed2kProgress>>,
) -> Result<PathBuf, String> {
    if opts.cancel.is_cancelled() {
        return Err("Download cancelled".to_string());
    }
    let file_link = ed2k::parse_ed2k_link(uri)?;
    let mut target = opts.output_dir.join(&file_link.file_name);
    if let Some(parent) = target.parent() {
        std::fs::create_dir_all(parent)
            .map_err(|e| format!("create eD2K output dir failed: {e}"))?;
    }
    if opts.auto_rename && target.exists() {
        let stem = target
            .file_stem()
            .map(|s| s.to_string_lossy().into_owned())
            .unwrap_or_else(|| "download".to_string());
        let ext = target
            .extension()
            .map(|e| format!(".{}", e.to_string_lossy()))
            .unwrap_or_default();
        for n in 1..=9999 {
            target = opts.output_dir.join(format!("{stem}.{n}{ext}"));
            if !target.exists() {
                break;
            }
        }
    }
    let claim = ed2k::partial::PathClaim::acquire(&target)?;
    let total = progress
        .as_ref()
        .map(|p| p.total.clone())
        .unwrap_or_else(|| Arc::new(AtomicU64::new(0)));
    let completed = progress
        .as_ref()
        .map(|p| p.completed.clone())
        .unwrap_or_else(|| Arc::new(AtomicU64::new(0)));
    let speed = progress
        .as_ref()
        .map(|p| p.speed.clone())
        .unwrap_or_else(|| Arc::new(AtomicU64::new(0)));
    total.store(file_link.file_size, Ordering::Relaxed);
    let connections = Arc::new(AtomicU32::new(0));
    let kad_status = Arc::new(risuko_util::sync::Mutex::new(None));
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .map_err(|e| format!("eD2K runtime build failed: {e}"))?;
    let cancel_token = tokio_util::sync::CancellationToken::new();
    let cancel_helper = cancel_token.clone();
    let cancel_flag = opts.cancel.clone();
    let stopper = std::thread::spawn(move || {
        while !cancel_helper.is_cancelled() {
            if cancel_flag.is_cancelled() {
                cancel_helper.cancel();
                break;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
    });
    let result = runtime.block_on(ed2k::run_ed2k_download_with_proxy(
        &file_link,
        claim,
        opts.auto_rename,
        opts.servers,
        opts.client_port,
        None,
        None,
        kad_status,
        total,
        completed,
        speed,
        connections,
        cancel_token,
        opts.proxy
            .unwrap_or_else(risuko_http::ProxyConnector::direct),
        risuko_util::limiter::Throttle::unlimited(),
        None,
    ));
    if opts.cancel.is_cancelled() {
        // 确保阻断线程退出。
    }
    let _ = stopper.join();
    match result {
        Ok(completed) => Ok(completed.path),
        Err(e) => Err(e),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_torrent() -> Vec<u8> {
        let mut pieces = [0u8; 40];
        pieces[0] = 0x11;
        pieces[20] = 0x22;
        let mut raw = Vec::new();
        raw.extend_from_slice(b"d8:announce31:http://tracker.example/announce4:infod");
        raw.extend_from_slice(b"6:lengthi5e4:name5:hello12:piece lengthi4e6:pieces40:");
        raw.extend_from_slice(&pieces);
        raw.extend_from_slice(b"ee");
        raw
    }

    #[test]
    fn parses_magnet_torrent_and_ed2k_with_vendored_engines() {
        let magnet = parse_magnet(
            "magnet:?xt=urn:btih:0123456789abcdef0123456789abcdef01234567&dn=hello&tr=http%3A%2F%2Ftracker.example%2Fa",
        )
        .unwrap();
        assert_eq!(magnet.info_hash, "0123456789abcdef0123456789abcdef01234567");
        assert_eq!(magnet.display_name.as_deref(), Some("hello"));
        assert_eq!(magnet.trackers, vec!["http://tracker.example/a"]);
        assert!(parse_magnet("https://example.com/a").is_err());

        let torrent = parse_torrent(&sample_torrent()).unwrap();
        assert_eq!(torrent.name, "hello");
        assert_eq!(torrent.total_length, 5);
        assert_eq!(torrent.piece_count, 2);
        assert_eq!(torrent.files.len(), 1);
        assert_eq!(torrent.trackers, vec!["http://tracker.example/announce"]);
        assert!(parse_torrent(b"not bencode").is_err());

        let link = parse_ed2k(
            "ed2k://|file|demo%20file.bin|1024|0123456789abcdef0123456789abcdef|sources,127.0.0.1:4661|/",
        )
        .unwrap();
        assert_eq!(link.file_name, "demo file.bin");
        assert_eq!(link.file_size, 1024);
        assert_eq!(link.sources, vec![("127.0.0.1".to_string(), 4661)]);
        assert!(parse_ed2k("magnet:?xt=bad").is_err());
    }

    #[test]
    fn vendor_bt_session_adds_torrent_and_reports_stats() {
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .unwrap();
        runtime.block_on(async {
            let dir = std::env::temp_dir().join(format!(
                "risuko-p2p-bt-{}-{}",
                std::process::id(),
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .unwrap()
                    .as_nanos()
            ));
            std::fs::create_dir_all(&dir).unwrap();
            let session = bt::Session::new_with_opts(
                dir.clone(),
                bt::SessionOptions {
                    disable_dht: true,
                    disable_local_service_discovery: true,
                    lazy_discovery: true,
                    ..Default::default()
                },
            )
            .await
            .unwrap();
            let meta = bt::parse_torrent(&sample_torrent()).unwrap();
            let response = session
                .add_from_meta(
                    meta,
                    bt::AddTorrentOptions {
                        output_folder: Some(dir.to_string_lossy().into_owned()),
                        create_subfolder: false,
                        ..Default::default()
                    },
                )
                .await
                .unwrap();
            let handle = match response {
                bt::AddTorrentResponse::Added(_, h)
                | bt::AddTorrentResponse::AlreadyManaged(_, h) => h,
            };
            let stats = handle.stats();
            assert_eq!(stats.total_bytes, 5);
            assert_eq!(stats.progress_bytes, 0);
            assert!(!stats.finished);
            session.pause(&handle).await.unwrap();
            session
                .delete(bt::TorrentIdOrHash::Hash(handle.info_hash))
                .await
                .unwrap();
            session.shutdown().await;
            let _ = std::fs::remove_dir_all(&dir);
        });
    }

    fn sample_valid_torrent() -> Vec<u8> {
        use sha1::{Digest, Sha1};
        let piece1: [u8; 20] = Sha1::digest(b"hell").into();
        let piece2: [u8; 20] = Sha1::digest(b"o").into();
        let mut pieces = Vec::new();
        pieces.extend_from_slice(&piece1);
        pieces.extend_from_slice(&piece2);
        let mut raw = Vec::new();
        raw.extend_from_slice(b"d8:announce31:http://tracker.example/announce4:infod");
        raw.extend_from_slice(b"6:lengthi5e4:name5:hello12:piece lengthi4e6:pieces40:");
        raw.extend_from_slice(&pieces);
        raw.extend_from_slice(b"ee");
        raw
    }

    #[test]
    fn bt_resumes_existing_data_and_finishes_without_peers() {
        let dir = std::env::temp_dir().join(format!(
            "risuko-p2p-resume-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("hello"), b"hello").unwrap();
        let result = run_torrent_blocking(
            sample_valid_torrent(),
            BtRunOptions {
                output_dir: dir.clone(),
                create_subfolder: false,
                disable_dht: true,
                disable_lsd: true,
                ..Default::default()
            },
            CancelToken::new(),
            |_| {},
        )
        .unwrap();
        assert!(result.stats.finished);
        assert_eq!(result.stats.total_bytes, 5);
        assert_eq!(result.stats.progress_bytes, 5);
        assert_eq!(std::fs::read(dir.join("hello")).unwrap(), b"hello");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn seeding_stop_matches_gopeed_seed_keep_ratio_and_time() {
        let d = Duration::from_secs;
        assert!(!seeding_complete(true, 1.0, 10, 100, 999, d(999)));
        assert!(seeding_complete(false, 1.0, 120, 100, 100, d(0)));
        assert!(!seeding_complete(false, 1.0, 120, 100, 99, d(5)));
        assert!(seeding_complete(false, 0.0, 30, 100, 0, d(30)));
        assert!(!seeding_complete(false, 0.0, 30, 100, 0, d(29)));
        assert!(seeding_complete(false, 0.0, 0, 100, 0, d(0)));
    }

    #[test]
    fn magnet_resolver_rejects_bad_uri_and_respects_cancel() {
        let err =
            resolve_magnet_blocking("not-a-magnet", &[], 0, 1, CancelToken::new()).unwrap_err();
        assert!(err.contains("magnet") || err.contains("Magnet"), "{err}");
        let cancel = CancelToken::new();
        cancel.cancel();
        let err = resolve_magnet_blocking(
            "magnet:?xt=urn:btih:0123456789abcdef0123456789abcdef01234567",
            &[],
            0,
            1,
            cancel,
        )
        .unwrap_err();
        assert!(err.contains("cancelled"), "{err}");
    }

    #[test]
    fn blocking_runners_honor_cancelled_token_before_network() {
        let cancel = CancelToken::new();
        cancel.cancel();
        let err = run_torrent_blocking(
            sample_torrent(),
            BtRunOptions {
                output_dir: std::env::temp_dir(),
                ..Default::default()
            },
            cancel.clone(),
            |_| {},
        )
        .unwrap_err();
        assert!(err.contains("cancelled"), "{err}");
        let err = run_ed2k_blocking(
            "ed2k://|file|demo.bin|1024|0123456789abcdef0123456789abcdef|/",
            Ed2kRunOptions {
                output_dir: std::env::temp_dir(),
                auto_rename: false,
                servers: vec![],
                client_port: 0,
                cancel,
                proxy: None,
            },
        )
        .unwrap_err();
        assert!(err.contains("cancelled"), "{err}");
    }
}
