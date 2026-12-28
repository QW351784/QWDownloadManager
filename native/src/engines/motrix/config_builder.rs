//! 逐行移植自 Motrix `src/core/engine/aria2/aria2-config-builder.ts` 与
//! `src/shared/schemas/engine-settings.ts`（MIT License，
//! Copyright (c) 2018-present Dr_rOot）。

use crate::engines::motrix::aria2_proxy_routing::{
    extract_aria2_proxy_credentials, strip_aria2_proxy_credentials,
};
use crate::engines::motrix::dns_fallback::{dns_mode_to_async_dns, DnsResolutionMode};
use crate::engines::motrix::json_rpc_protocol::MAX_TORRENT_RPC_BODY_LIMIT_BYTES;
use regex::Regex;
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::LazyLock;
use tokio::fs;

static INPUT_FILE_LINE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?m)^\s*input-file\s*=").unwrap());
static SEED_TIME_LINE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?m)^[\t ]*seed-time[\t ]*=.*(?:\r?\n|$)").unwrap());

pub const MIN_RPC_BODY_LIMIT_BYTES: usize = 2 * 1024 * 1024;
pub const MAX_CONNECTIONS_PER_SERVER: u32 = 64;

fn default_rpc_port() -> u16 {
    16800
}
fn default_listen_port() -> u16 {
    21301
}
fn default_dht_listen_port() -> u16 {
    26701
}
fn default_true() -> bool {
    true
}
fn default_false() -> bool {
    false
}
fn default_performance_profile() -> String {
    "auto".into()
}
fn default_max_concurrent() -> u32 {
    10
}
fn default_max_conn_per_server() -> u32 {
    64
}
fn default_split() -> u32 {
    16
}
fn default_min_split_size() -> u64 {
    4 * 1024 * 1024
}
fn default_user_agent() -> String {
    "Motrix/2.0".into()
}
fn default_connect_timeout() -> u32 {
    30
}
fn default_socket_timeout() -> u32 {
    30
}
fn default_max_tries() -> u32 {
    5
}
fn default_retry_wait() -> u32 {
    10
}
fn default_lowest_speed_limit() -> u64 {
    0
}
fn default_dns_mode() -> DnsResolutionMode {
    DnsResolutionMode::Auto
}
fn default_bt_max_peers() -> u32 {
    128
}
fn default_seed_ratio() -> f64 {
    1.0
}
fn default_seed_time() -> u32 {
    60
}
fn default_file_allocation() -> String {
    "none".into()
}
fn default_disk_cache() -> u64 {
    32 * 1024 * 1024
}
fn default_session_save_interval() -> u32 {
    15
}
fn default_sqlite3_history_limit() -> i64 {
    -1
}
fn default_magnet_resolve_timeout() -> u32 {
    600
}

fn is_false(value: &bool) -> bool {
    !*value
}

/// 对应上游 `EngineSettings`（`src/shared/schemas/engine-settings.ts`）。
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct EngineSettings {
    #[serde(default = "default_rpc_port")]
    pub rpc_port: u16,
    #[serde(default)]
    pub rpc_secret: String,
    #[serde(default = "default_listen_port")]
    pub listen_port: u16,
    #[serde(default = "default_dht_listen_port")]
    pub dht_listen_port: u16,
    #[serde(default = "default_true")]
    pub dht_enabled: bool,
    #[serde(default = "default_performance_profile")]
    pub performance_profile: String,
    #[serde(default = "default_max_concurrent")]
    pub max_concurrent_downloads: u32,
    #[serde(default = "default_max_conn_per_server")]
    pub max_connection_per_server: u32,
    #[serde(default = "default_split")]
    pub split: u32,
    #[serde(default = "default_min_split_size")]
    pub min_split_size: u64,
    #[serde(default = "default_user_agent")]
    pub user_agent: String,
    #[serde(default = "default_connect_timeout")]
    pub connect_timeout: u32,
    #[serde(default = "default_socket_timeout")]
    pub socket_timeout: u32,
    #[serde(default = "default_max_tries")]
    pub max_tries: u32,
    #[serde(default = "default_retry_wait")]
    pub retry_wait: u32,
    #[serde(default = "default_lowest_speed_limit")]
    pub lowest_speed_limit: u64,
    #[serde(default = "default_dns_mode")]
    pub dns_mode: DnsResolutionMode,
    #[serde(default = "default_bt_max_peers")]
    pub bt_max_peers: u32,
    #[serde(default = "default_true")]
    pub bt_enable_lpd: bool,
    #[serde(default = "default_seed_ratio")]
    pub seed_ratio: f64,
    #[serde(default = "default_seed_time")]
    pub seed_time: u32,
    #[serde(default = "default_file_allocation")]
    pub file_allocation: String,
    #[serde(default = "default_false")]
    pub remote_time: bool,
    #[serde(default = "default_disk_cache")]
    pub disk_cache: u64,
    #[serde(default = "default_session_save_interval")]
    pub session_save_interval: u32,
    #[serde(default = "default_true")]
    pub sqlite3_persistence: bool,
    #[serde(default)]
    pub sqlite3_db_path: String,
    #[serde(default = "default_sqlite3_history_limit")]
    pub sqlite3_history_limit: i64,
    #[serde(default = "default_magnet_resolve_timeout")]
    pub magnet_resolve_timeout: u32,
}

impl Default for EngineSettings {
    fn default() -> Self {
        serde_json::from_value(serde_json::json!({})).unwrap()
    }
}

/// 对应上游 `Aria2ProxyOptions`（已解析的 aria2 代理选项）。
#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct Aria2ProxyOptions {
    #[serde(default)]
    pub all_proxy: String,
    #[serde(default)]
    pub no_proxy: String,
}

#[derive(Clone, Copy, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct EffectiveSpeedLimit {
    pub download: u64,
    pub upload: u64,
}

#[derive(Clone, Debug, Default)]
pub struct Aria2ConfigBuilderOptions {
    /// 壳层持久化目录；便携配置迁移时隔离。
    pub persistence_directory: Option<PathBuf>,
    pub rpc_listen_all: Option<bool>,
    pub rpc_max_request_size_bytes: Option<usize>,
    /// aria2 不得比宿主进程活得更久的监督 PID。
    pub supervisor_pid: Option<i64>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct QuarantineResult {
    pub database_path: String,
    pub quarantine_base_path: String,
    pub moved: Vec<String>,
}

pub struct Aria2ConfigBuilder {
    pub startup_timing_path: String,
    user_config_dir: PathBuf,
    template_path: PathBuf,
    user_conf_path: String,
    default_db_path: String,
    save_session_path: String,
    dht_file_path: String,
    dht6_file_path: String,
    rpc_listen_all: bool,
    rpc_max_request_size_bytes: usize,
    supervisor_pid: Option<i64>,
    persistence_directory: Option<PathBuf>,
    configured_input_file: bool,
    runtime_conf_path: String,
}

impl Aria2ConfigBuilder {
    pub fn new(
        template_path: impl AsRef<Path>,
        user_config_dir: impl AsRef<Path>,
        options: Aria2ConfigBuilderOptions,
    ) -> Result<Self, String> {
        let template_path = template_path.as_ref().to_path_buf();
        let user_config_dir = user_config_dir.as_ref().to_path_buf();
        let startup_timing_path = join_str(&user_config_dir, "aria2-startup-ms");
        let user_conf_path = join_str(&user_config_dir, "aria2.conf");
        let persistence = options.persistence_directory.clone();
        let default_db_path = join_str(
            persistence.as_deref().unwrap_or(&user_config_dir),
            "aria2.db",
        );
        let save_session_path = join_str(
            persistence.as_deref().unwrap_or(&user_config_dir),
            "aria2.session",
        );
        let dht_file_path = join_str(&user_config_dir, "dht.dat");
        let dht6_file_path = join_str(&user_config_dir, "dht6.dat");
        let rpc_max_request_size_bytes = options
            .rpc_max_request_size_bytes
            .unwrap_or(MAX_TORRENT_RPC_BODY_LIMIT_BYTES);
        if rpc_max_request_size_bytes < MIN_RPC_BODY_LIMIT_BYTES
            || rpc_max_request_size_bytes > MAX_TORRENT_RPC_BODY_LIMIT_BYTES
            || rpc_max_request_size_bytes % (1024 * 1024) != 0
        {
            return Err("rpcMaxRequestSizeBytes must be a MiB multiple between 2 and 64".into());
        }
        if let Some(pid) = options.supervisor_pid {
            if pid < 1 || pid > 9_007_199_254_740_991 {
                return Err("supervisorPid must be a positive integer".into());
            }
        }
        Ok(Self {
            startup_timing_path,
            user_config_dir,
            template_path,
            runtime_conf_path: user_conf_path.clone(),
            user_conf_path,
            default_db_path,
            save_session_path,
            dht_file_path,
            dht6_file_path,
            rpc_listen_all: options.rpc_listen_all.unwrap_or(false),
            rpc_max_request_size_bytes,
            supervisor_pid: options.supervisor_pid,
            persistence_directory: persistence,
            configured_input_file: false,
        })
    }

    pub fn runtime_conf_path(&self) -> &str {
        &self.runtime_conf_path
    }

    pub fn user_conf_path(&self) -> &str {
        &self.user_conf_path
    }

    pub fn save_session_path(&self) -> &str {
        &self.save_session_path
    }

    /// 对应 `ensureUserConfig`：模板缺失时复制；剔除全局 `seed-time` 行，
    /// 有变更时原子写入 `aria2.runtime.conf`（0600）。
    pub async fn ensure_user_config(&mut self) -> Result<String, String> {
        if fs::metadata(&self.user_conf_path).await.is_err() {
            fs::create_dir_all(&self.user_config_dir)
                .await
                .map_err(|e| e.to_string())?;
            fs::copy(&self.template_path, &self.user_conf_path)
                .await
                .map_err(|e| e.to_string())?;
        }
        let source = fs::read_to_string(&self.user_conf_path)
            .await
            .map_err(|e| e.to_string())?;
        self.configured_input_file = INPUT_FILE_LINE.is_match(&source);
        let filtered = SEED_TIME_LINE.replace_all(&source, "").into_owned();
        if filtered == source {
            self.runtime_conf_path = self.user_conf_path.clone();
        } else {
            let runtime_path = join_str(&self.user_config_dir, "aria2.runtime.conf");
            write_file_atomic(&runtime_path, filtered.as_bytes(), 0o600).await?;
            self.runtime_conf_path = runtime_path;
        }
        Ok(self.runtime_conf_path.clone())
    }

    /// 标准 aria2 文本会话是否可用于启动。
    pub async fn has_saved_session(&self) -> bool {
        fs::metadata(&self.save_session_path).await.is_ok()
    }

    pub fn resolve_sqlite_db_path(&self, sqlite3_db_path: &str) -> String {
        if self.persistence_directory.is_some() {
            self.default_db_path.clone()
        } else {
            let trimmed = sqlite3_db_path.trim();
            if trimmed.is_empty() {
                self.default_db_path.clone()
            } else {
                trimmed.to_string()
            }
        }
    }

    /// 将损坏的 SQLite 持久化库及伴随文件改名隔离（保留可恢复，不覆盖）。
    pub async fn quarantine_sqlite_database(
        &self,
        sqlite3_db_path: &str,
        token: Option<&str>,
    ) -> Result<QuarantineResult, String> {
        let database_path = self.resolve_sqlite_db_path(sqlite3_db_path);
        let token = token
            .map(str::to_string)
            .unwrap_or_else(generate_quarantine_token);
        let quarantine_base_path = format!("{database_path}.corrupt-{token}");
        let mut moved = Vec::new();
        for suffix in ["", "-wal", "-shm", "-journal"] {
            let source = format!("{database_path}{suffix}");
            let destination = format!("{quarantine_base_path}{suffix}");
            match fs::rename(&source, &destination).await {
                Ok(()) => moved.push(destination),
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
                Err(error) => return Err(error.to_string()),
            }
        }
        Ok(QuarantineResult {
            database_path,
            quarantine_base_path,
            moved,
        })
    }

    /// 对应 `buildArgs`：L4 conf → L2 绑定 → L3 可调项 → L2.5 代理 → L1 不变量。
    #[allow(clippy::too_many_arguments)]
    pub fn build_args(
        &self,
        settings: &EngineSettings,
        has_sqlite_persistence: bool,
        proxy: Option<&Aria2ProxyOptions>,
        effective: EffectiveSpeedLimit,
        default_save_dir: &str,
        load_text_session: bool,
    ) -> Result<Vec<String>, String> {
        if self.rpc_listen_all && settings.rpc_secret.trim().is_empty() {
            return Err("External aria2 RPC access requires a non-empty RPC secret".into());
        }
        let (proxy_credentials, proxy_endpoint) = match proxy {
            Some(proxy) => {
                let credentials = extract_aria2_proxy_credentials(&proxy.all_proxy)
                    .ok_or_else(|| "Unsupported aria2 proxy credentials".to_string())?;
                let endpoint = strip_aria2_proxy_credentials(&proxy.all_proxy)
                    .ok_or_else(|| "Unsupported aria2 proxy credentials".to_string())?;
                (credentials, endpoint)
            }
            None => (
                crate::engines::motrix::aria2_proxy_routing::Aria2ProxyCredentials::default(),
                String::new(),
            ),
        };
        let mut args: Vec<String> = Vec::new();

        // ── L4 base conf ──
        args.push(format!("--conf-path={}", self.runtime_conf_path));

        // ── L2 engine binding ──
        args.push("--enable-rpc=true".into());
        args.push(format!(
            "--rpc-allow-origin-all={}",
            if settings.rpc_secret.is_empty() {
                "false"
            } else {
                "true"
            }
        ));
        args.push(format!("--rpc-listen-all={}", self.rpc_listen_all));
        args.push(format!("--rpc-listen-port={}", settings.rpc_port));
        if !settings.rpc_secret.is_empty() {
            args.push(format!("--rpc-secret={}", settings.rpc_secret));
        }
        args.extend([
            format!("--dir={default_save_dir}"),
            format!("--listen-port={}", settings.listen_port),
            format!("--dht-listen-port={}", settings.dht_listen_port),
            format!("--enable-dht={}", settings.dht_enabled),
            format!("--enable-dht6={}", settings.dht_enabled),
            format!("--dht-file-path={}", self.dht_file_path),
            format!("--dht-file-path6={}", self.dht6_file_path),
            format!("--save-session={}", self.save_session_path),
        ]);
        let sqlite_active = has_sqlite_persistence && settings.sqlite3_persistence;
        args.push("--auto-save-interval=10".into());
        if load_text_session && !sqlite_active {
            args.push(format!("--input-file={}", self.save_session_path));
        } else if self.configured_input_file {
            args.push("--input-file=".into());
        }
        if has_sqlite_persistence {
            let db_path = self.resolve_sqlite_db_path(&settings.sqlite3_db_path);
            args.push(format!(
                "--enable-sqlite3-persistence={}",
                settings.sqlite3_persistence
            ));
            args.push(format!("--sqlite3-db-path={db_path}"));
            args.push(format!(
                "--sqlite3-history-limit={}",
                settings.sqlite3_history_limit
            ));
        }

        // ── L3 user-tunable ──
        args.extend([
            format!(
                "--max-concurrent-downloads={}",
                settings.max_concurrent_downloads
            ),
            format!("--max-overall-download-limit={}", effective.download),
            format!("--max-overall-upload-limit={}", effective.upload),
            format!(
                "--max-connection-per-server={}",
                settings.max_connection_per_server
            ),
            format!("--split={}", settings.split),
            format!("--min-split-size={}", settings.min_split_size),
            format!("--user-agent={}", settings.user_agent),
            format!("--connect-timeout={}", settings.connect_timeout),
            format!("--timeout={}", settings.socket_timeout),
            format!("--max-tries={}", settings.max_tries),
            format!("--retry-wait={}", settings.retry_wait),
            format!("--lowest-speed-limit={}", settings.lowest_speed_limit),
            format!("--async-dns={}", dns_mode_to_async_dns(settings.dns_mode)),
            format!("--bt-max-peers={}", settings.bt_max_peers),
            format!("--bt-enable-lpd={}", settings.bt_enable_lpd),
            format!("--seed-ratio={}", settings.seed_ratio),
            format!("--file-allocation={}", settings.file_allocation),
            format!("--remote-time={}", settings.remote_time),
            format!("--disk-cache={}", settings.disk_cache),
            format!("--save-session-interval={}", settings.session_save_interval),
        ]);

        // ── L2.5 proxy ──
        args.extend([
            format!("--all-proxy={proxy_endpoint}"),
            "--http-proxy=".into(),
            "--http-proxy-user=".into(),
            "--http-proxy-passwd=".into(),
            "--https-proxy=".into(),
            "--https-proxy-user=".into(),
            "--https-proxy-passwd=".into(),
            "--ftp-proxy=".into(),
            "--ftp-proxy-user=".into(),
            "--ftp-proxy-passwd=".into(),
            format!("--all-proxy-user={}", proxy_credentials.username),
            format!("--all-proxy-passwd={}", proxy_credentials.password),
            format!(
                "--no-proxy={}",
                proxy.map(|p| p.no_proxy.as_str()).unwrap_or("")
            ),
            "--proxy-method=get".into(),
        ]);

        // ── L1 product-contract invariants ──
        args.push(format!(
            "--rpc-max-request-size={}M",
            self.rpc_max_request_size_bytes / (1024 * 1024)
        ));
        if let Some(pid) = self.supervisor_pid {
            args.push(format!("--stop-with-process={pid}"));
        }
        args.extend([
            "--bt-save-metadata=true".into(),
            "--bt-metadata-only=false".into(),
            "--auto-file-renaming=false".into(),
            "--allow-overwrite=false".into(),
            "--rpc-save-upload-metadata=true".into(),
            "--force-save=true".into(),
            "--continue=false".into(),
            "--pause=false".into(),
            "--pause-metadata=false".into(),
            "--bt-seed-unverified=false".into(),
            "--http-accept-gzip=false".into(),
            "--no-want-digest-header=false".into(),
            "--bt-remove-unselected-file=true".into(),
        ]);

        if args
            .iter()
            .any(|arg| arg.contains('\r') || arg.contains('\n'))
        {
            return Err("aria2 option values must not contain CR or LF".into());
        }
        Ok(args)
    }
}

fn join_str(base: &Path, name: &str) -> String {
    base.join(name).to_string_lossy().into_owned()
}

static QUARANTINE_COUNTER: AtomicU64 = AtomicU64::new(0);

fn generate_quarantine_token() -> String {
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis())
        .unwrap_or(0);
    let seconds = now / 1000;
    let millis = now % 1000;
    // 以 UTC 可读格式近似上游 ISO 时间戳（冒号/点替换为 -）。
    let days = seconds / 86_400;
    let rem = seconds % 86_400;
    let (year, month, day) = civil_from_days(days as i64);
    format!(
        "{year:04}-{month:02}-{day:02}T{:02}-{:02}-{:02}-{millis:03}Z-{:x}-{:x}",
        rem / 3600,
        (rem % 3600) / 60,
        rem % 60,
        std::process::id(),
        QUARANTINE_COUNTER.fetch_add(1, Ordering::Relaxed)
    )
}

fn civil_from_days(days: i64) -> (i64, u32, u32) {
    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe as i64 + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let m = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    (if m <= 2 { y + 1 } else { y }, m, d)
}

async fn write_file_atomic(path: &str, contents: &[u8], mode: u32) -> Result<(), String> {
    let temp = format!(
        "{path}.tmp-{}",
        QUARANTINE_COUNTER.fetch_add(1, Ordering::Relaxed)
    );
    fs::write(&temp, contents)
        .await
        .map_err(|e| e.to_string())?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let permissions = std::fs::Permissions::from_mode(mode);
        if let Err(error) = fs::set_permissions(&temp, permissions).await {
            let _ = fs::remove_file(&temp).await;
            return Err(error.to_string());
        }
    }
    if let Err(error) = fs::rename(&temp, path).await {
        let _ = fs::remove_file(&temp).await;
        return Err(error.to_string());
    }
    Ok(())
}

#[allow(dead_code)]
fn _keep_unused_serde_helper() -> bool {
    is_false(&true)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicU32;

    static DIR_SEQ: AtomicU32 = AtomicU32::new(0);

    fn temp_dir(label: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "qw-motrix-{label}-{}-{}",
            std::process::id(),
            DIR_SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn builder(dir: &Path, options: Aria2ConfigBuilderOptions) -> Aria2ConfigBuilder {
        std::fs::write(dir.join("template.conf"), "bt-detach-seed-only=true\n").unwrap();
        Aria2ConfigBuilder::new(dir.join("template.conf"), dir.join("cfg"), options).unwrap()
    }

    #[test]
    fn defaults_match_schema() {
        let settings = EngineSettings::default();
        assert_eq!(settings.rpc_port, 16800);
        assert_eq!(settings.rpc_secret, "");
        assert_eq!(settings.listen_port, 21301);
        assert_eq!(settings.dht_listen_port, 26701);
        assert!(settings.dht_enabled);
        assert_eq!(settings.performance_profile, "auto");
        assert_eq!(settings.max_concurrent_downloads, 10);
        assert_eq!(settings.max_connection_per_server, 64);
        assert_eq!(settings.split, 16);
        assert_eq!(settings.min_split_size, 4 * 1024 * 1024);
        assert_eq!(settings.user_agent, "Motrix/2.0");
        assert_eq!(settings.dns_mode, DnsResolutionMode::Auto);
        assert_eq!(settings.seed_ratio, 1.0);
        assert_eq!(settings.disk_cache, 32 * 1024 * 1024);
        assert_eq!(settings.sqlite3_history_limit, -1);
        assert_eq!(settings.magnet_resolve_timeout, 600);
    }

    #[test]
    fn constructor_validates_pid_and_budget() {
        let dir = temp_dir("validate");
        assert!(Aria2ConfigBuilder::new(
            dir.join("t"),
            dir.join("c"),
            Aria2ConfigBuilderOptions {
                supervisor_pid: Some(0),
                ..Default::default()
            }
        )
        .is_err());
        assert!(Aria2ConfigBuilder::new(
            dir.join("t"),
            dir.join("c"),
            Aria2ConfigBuilderOptions {
                rpc_max_request_size_bytes: Some(1024 * 1024),
                ..Default::default()
            }
        )
        .is_err());
        assert!(Aria2ConfigBuilder::new(
            dir.join("t"),
            dir.join("c"),
            Aria2ConfigBuilderOptions {
                rpc_max_request_size_bytes: Some(8 * 1024 * 1024),
                supervisor_pid: Some(4242),
                ..Default::default()
            }
        )
        .is_ok());
    }

    #[tokio::test]
    async fn ensure_user_config_strips_seed_time_and_preserves_original() {
        let dir = temp_dir("ensure");
        let mut b = builder(&dir, Aria2ConfigBuilderOptions::default());
        std::fs::create_dir_all(dir.join("cfg")).unwrap();
        std::fs::write(
            dir.join("cfg/aria2.conf"),
            "# seed-time=10\r\nseed-time=0\r\n  seed-time = 60\nseed-ratio=2\n",
        )
        .unwrap();
        let path = b.ensure_user_config().await.unwrap();
        assert_eq!(path, dir.join("cfg/aria2.runtime.conf").to_string_lossy());
        assert_eq!(
            std::fs::read_to_string(&path).unwrap(),
            "# seed-time=10\r\nseed-ratio=2\n"
        );
        assert_eq!(
            std::fs::read_to_string(dir.join("cfg/aria2.conf")).unwrap(),
            "# seed-time=10\r\nseed-time=0\r\n  seed-time = 60\nseed-ratio=2\n"
        );
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600);
        }
        let args = b
            .build_args(
                &EngineSettings::default(),
                true,
                None,
                EffectiveSpeedLimit::default(),
                "/home/user/Downloads",
                false,
            )
            .unwrap();
        assert_eq!(args[0], format!("--conf-path={path}"));

        std::fs::write(dir.join("cfg/aria2.conf"), "# seed-time=10\nseed-ratio=2\n").unwrap();
        let path = b.ensure_user_config().await.unwrap();
        assert_eq!(path, dir.join("cfg/aria2.conf").to_string_lossy());
    }

    #[tokio::test]
    async fn copies_template_and_detects_input_file_each_start() {
        let dir = temp_dir("inputfile");
        let mut b = builder(&dir, Aria2ConfigBuilderOptions::default());
        let path = b.ensure_user_config().await.unwrap();
        assert_eq!(path, dir.join("cfg/aria2.conf").to_string_lossy());
        assert_eq!(
            std::fs::read_to_string(&path).unwrap(),
            "bt-detach-seed-only=true\n"
        );
        std::fs::write(&path, "  input-file=/old/missing.session\n").unwrap();
        b.ensure_user_config().await.unwrap();
        for sqlite in [true, false] {
            let mut settings = EngineSettings::default();
            settings.sqlite3_persistence = sqlite;
            let args = b
                .build_args(
                    &settings,
                    true,
                    None,
                    EffectiveSpeedLimit::default(),
                    "/home/user/Downloads",
                    false,
                )
                .unwrap();
            assert!(args.contains(&"--input-file=".into()));
            assert_eq!(
                args.iter()
                    .filter(|a| a.starts_with("--input-file="))
                    .count(),
                1
            );
        }
        let mut settings = EngineSettings::default();
        settings.sqlite3_persistence = false;
        let args = b
            .build_args(
                &settings,
                true,
                None,
                EffectiveSpeedLimit::default(),
                "/home/user/Downloads",
                true,
            )
            .unwrap();
        assert!(args.contains(&format!("--input-file={}", b.save_session_path())));

        std::fs::write(&path, "# input-file=/commented/session\n").unwrap();
        b.ensure_user_config().await.unwrap();
        let args = b
            .build_args(
                &EngineSettings::default(),
                true,
                None,
                EffectiveSpeedLimit::default(),
                "/home/user/Downloads",
                false,
            )
            .unwrap();
        assert!(!args.iter().any(|a| a.starts_with("--input-file=")));
    }

    #[test]
    fn build_args_layers_and_invariants() {
        let dir = temp_dir("args");
        let b = builder(
            &dir,
            Aria2ConfigBuilderOptions {
                supervisor_pid: Some(4242),
                rpc_max_request_size_bytes: Some(8 * 1024 * 1024),
                ..Default::default()
            },
        );
        let mut settings = EngineSettings::default();
        settings.rpc_secret = "test-rpc-secret".into();
        let args = b
            .build_args(
                &settings,
                true,
                Some(&Aria2ProxyOptions {
                    all_proxy: "http://user:p%40ss@127.0.0.1:7890".into(),
                    no_proxy: "localhost,127.0.0.1".into(),
                }),
                EffectiveSpeedLimit {
                    download: 1000,
                    upload: 200,
                },
                "/home/user/Downloads",
                false,
            )
            .unwrap();
        assert_eq!(args[0], format!("--conf-path={}", b.user_conf_path()));
        assert!(args.contains(&"--enable-rpc=true".into()));
        assert!(args.contains(&"--rpc-allow-origin-all=true".into()));
        assert!(args.contains(&"--rpc-listen-all=false".into()));
        assert!(args.contains(&"--rpc-secret=test-rpc-secret".into()));
        assert!(args.contains(&"--dir=/home/user/Downloads".into()));
        assert!(args.contains(&"--max-overall-download-limit=1000".into()));
        assert!(args.contains(&"--max-overall-upload-limit=200".into()));
        assert!(args.contains(&"--async-dns=true".into()));
        assert!(args.contains(&"--all-proxy=http://127.0.0.1:7890".into()));
        assert!(args.contains(&"--all-proxy-user=user".into()));
        assert!(args.contains(&"--all-proxy-passwd=p@ss".into()));
        assert!(args.contains(&"--no-proxy=localhost,127.0.0.1".into()));
        assert!(args.contains(&"--rpc-max-request-size=8M".into()));
        assert!(args.contains(&"--stop-with-process=4242".into()));
        assert!(args.contains(&"--http-accept-gzip=false".into()));
        assert!(args.contains(&"--bt-remove-unselected-file=true".into()));

        // L1 不变量位于末尾
        let tail = &args[args.len() - 13..];
        assert_eq!(tail[0], "--bt-save-metadata=true");
        assert_eq!(tail[12], "--bt-remove-unselected-file=true");
        // 代理层清空各协议代理源
        assert!(args.contains(&"--http-proxy=".into()));
        assert!(args.contains(&"--https-proxy-passwd=".into()));
        assert!(args.contains(&"--ftp-proxy-user=".into()));
        assert!(args.contains(&"--proxy-method=get".into()));
    }

    #[test]
    fn build_args_rejects_missing_secret_bad_proxy_and_newlines() {
        let dir = temp_dir("reject");
        let b = builder(
            &dir,
            Aria2ConfigBuilderOptions {
                rpc_listen_all: Some(true),
                ..Default::default()
            },
        );
        let err = b
            .build_args(
                &EngineSettings::default(),
                true,
                None,
                EffectiveSpeedLimit::default(),
                "/d",
                false,
            )
            .unwrap_err();
        assert_eq!(
            err,
            "External aria2 RPC access requires a non-empty RPC secret"
        );
        let mut ok_secret = EngineSettings::default();
        ok_secret.rpc_secret = "s".into();
        let err = b
            .build_args(
                &ok_secret,
                true,
                Some(&Aria2ProxyOptions {
                    all_proxy: "socks5://host:0".into(),
                    no_proxy: String::new(),
                }),
                EffectiveSpeedLimit::default(),
                "/d",
                false,
            )
            .unwrap_err();
        assert_eq!(err, "Unsupported aria2 proxy credentials");
        ok_secret.user_agent = "bad\nvalue".into();
        let err = b
            .build_args(
                &ok_secret,
                true,
                None,
                EffectiveSpeedLimit::default(),
                "/d",
                false,
            )
            .unwrap_err();
        assert_eq!(err, "aria2 option values must not contain CR or LF");
    }

    #[test]
    fn sqlite_paths_and_quarantine() {
        let dir = temp_dir("sqlite");
        let b = builder(&dir, Aria2ConfigBuilderOptions::default());
        assert_eq!(
            b.resolve_sqlite_db_path(""),
            dir.join("cfg/aria2.db").to_string_lossy()
        );
        assert_eq!(
            b.resolve_sqlite_db_path("/custom/tasks.db"),
            "/custom/tasks.db"
        );
        let custom = dir.join("tasks.db");
        std::fs::write(&custom, b"db").unwrap();
        std::fs::write(dir.join("tasks.db-wal"), b"wal").unwrap();
        let result = tokio::runtime::Runtime::new()
            .unwrap()
            .block_on(b.quarantine_sqlite_database(&custom.to_string_lossy(), Some("incident-1")))
            .unwrap();
        assert_eq!(
            result.quarantine_base_path,
            format!("{}.corrupt-incident-1", custom.to_string_lossy())
        );
        assert_eq!(result.moved.len(), 2);
        assert!(!custom.exists());
        assert!(Path::new(&format!("{}.corrupt-incident-1", custom.to_string_lossy())).exists());
        assert!(Path::new(&format!(
            "{}.corrupt-incident-1-wal",
            custom.to_string_lossy()
        ))
        .exists());
    }

    #[tokio::test]
    async fn saved_session_detection() {
        let dir = temp_dir("session");
        let b = builder(&dir, Aria2ConfigBuilderOptions::default());
        assert!(!b.has_saved_session().await);
        std::fs::create_dir_all(dir.join("cfg")).unwrap();
        let session_path = dir.join("cfg/aria2.session");
        std::fs::write(session_path, b"").unwrap();
        assert!(b.has_saved_session().await);
    }
}
