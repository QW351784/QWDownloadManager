//! 宿主侧 Motrix 引擎启动：按上游 `Aria2ConfigBuilder` 生成 aria2 配置与参数，
//! 由 `Aria2ProcessManager` 监督本地 `aria2c` 进程，再交给 `Aria2Adapter`。

use crate::engines::motrix::config_builder::{
    Aria2ConfigBuilder, Aria2ConfigBuilderOptions, EffectiveSpeedLimit, EngineSettings,
};
use crate::engines::motrix::process_manager::Aria2ProcessManager;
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
    let binary = std::env::var("QW_ARIA2C").unwrap_or_else(|_| "aria2c".to_string());
    manager.spawn(&binary, &args, None)?;
    manager.drain_startup_output();
    Ok(())
}

/// 当前宿主托管的 aria2 进程 PID。
pub fn motrix_engine_pid() -> Option<u32> {
    PROCESS_MANAGER.get().and_then(|manager| manager.get_pid())
}
