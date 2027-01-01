//! 宿主侧 Motrix 引擎启动：按上游 `Aria2ConfigBuilder` 生成 aria2 配置与参数，
//! 由 `Aria2ProcessManager` 监督本地 `aria2c` 进程，再交给 `Aria2Adapter`。

use crate::engines::motrix::config_builder::{
    Aria2ConfigBuilder, Aria2ConfigBuilderOptions, EffectiveSpeedLimit, EngineSettings,
};
use crate::engines::motrix::aria2_adapter::connect_motrix_adapter;
use crate::engines::motrix::process_manager::Aria2ProcessManager;
use crate::engines::motrix::settings_store::load_motrix_settings;
use std::sync::OnceLock;

static PROCESS_MANAGER: OnceLock<Aria2ProcessManager> = OnceLock::new();

const ARIA2_TEMPLATE: &str = include_str!("../../../assets/motrix-aria2.conf");

/// 确保本地 aria2 进程可用；已是运行状态则直接返回。
pub async fn ensure_motrix_engine(
    base_dir: &str,
    settings: &EngineSettings,
) -> Result<(), String> {
    let manager = PROCESS_MANAGER.get_or_init(Aria2ProcessManager::new);
    if manager.is_running() {
        return Ok(());
    }
    let config_dir = dirs::data_dir()
        .unwrap_or_else(std::env::temp_dir)
        .join("QWDownloadManager")
        .join("motrix");
    std::fs::create_dir_all(&config_dir)
        .map_err(|e| format!("Motrix config dir unavailable: {e}"))?;
    let template_path = config_dir.join("aria2.template.conf");
    if !template_path.exists() {
        std::fs::write(&template_path, ARIA2_TEMPLATE)
            .map_err(|e| format!("Motrix template write failed: {e}"))?;
    }
    let mut builder = Aria2ConfigBuilder::new(
        &template_path,
        &config_dir,
        Aria2ConfigBuilderOptions {
            persistence_directory: Some(config_dir.clone()),
            rpc_listen_all: Some(false),
            rpc_max_request_size_bytes: None,
            supervisor_pid: Some(std::process::id() as i64),
        },
    )?;
    builder.ensure_user_config().await?;
    let args = builder.build_args(
        settings,
        false,
        None,
        EffectiveSpeedLimit {
            download: 0,
            upload: 0,
        },
        base_dir,
        false,
    )?;
    let binary = resolve_aria2_binary();
    manager.spawn(&binary, &args, None)?;
    manager.drain_startup_output();
    Ok(())
}

/// 优先 QW_ARIA2C 环境变量，其次安装包同目录的 aria2c(.exe)，最后回退 PATH。
fn resolve_aria2_binary() -> String {
    if let Ok(explicit) = std::env::var("QW_ARIA2C") {
        if !explicit.trim().is_empty() {
            return explicit;
        }
    }
    let bundled_name = if cfg!(windows) { "aria2c.exe" } else { "aria2c" };
    if let Ok(exe) = std::env::current_exe() {
        if let Some(dir) = exe.parent() {
            let bundled = dir.join(bundled_name);
            if bundled.is_file() {
                return bundled.to_string_lossy().into_owned();
            }
        }
    }
    bundled_name.to_string()
}

/// 当前宿主托管的 aria2 进程 PID。
pub fn motrix_engine_pid() -> Option<u32> {
    PROCESS_MANAGER.get().and_then(|manager| manager.get_pid())
}

/// 停止由宿主托管的 aria2 进程（测试与退出清理使用）。
/// 先通过 `aria2.shutdown` RPC 请求引擎优雅退出，等待失败再走进程信号与强杀。
pub fn stop_motrix_engine() {
    crate::engines::motrix::tracker_host::notify_engine_disconnected();
    if let Some(manager) = PROCESS_MANAGER.get() {
        let settings = load_motrix_settings();
        let port = settings.rpc_port;
        let secret = settings.rpc_secret.clone();
        let request_shutdown = move || {
            let secret = secret.clone();
            std::thread::spawn(move || {
                let Ok(runtime) = tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                else {
                    return;
                };
                runtime.block_on(async move {
                    if let Ok(adapter) = connect_motrix_adapter(port, &secret).await {
                        let _ = adapter.shutdown().await;
                        let _ = adapter.dispose();
                    }
                });
            });
        };
        let _ = manager.graceful_stop(3_000, Some(&request_shutdown));
    }
}
