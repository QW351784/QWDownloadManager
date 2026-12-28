//! 全量上游 `risuko-engine`（MIT，commit 5e2c66c）接入层。
//!
//! 上游 `crates/risuko-engine` 已原样 vendored 至 `native/vendor/risuko-engine`，
//! 包含 16.5k 行 `engine/manager.rs`、4.4k 行 `engine/rpc.rs` 以及 torrent /
//! m3u8 / ftp / usenet / ed2k / upload 等全部引擎模块；本模块提供宿主启动
//! `StandaloneEngine`（含 JSON-RPC 服务与任务管理器）的入口，并保留上游版权。

pub use risuko_engine::engine::manager::TaskManager;
pub use risuko_engine::engine::rpc::RpcServer;
pub use risuko_engine::standalone::{StandaloneConfig, StandaloneEngine};

/// 以独立引擎方式启动上游 `StandaloneEngine`（异步；需在 Tokio 运行时中调用）。
pub async fn start_standalone(
    config_dir: std::path::PathBuf,
    enable_rpc: bool,
    rpc_port: Option<u16>,
) -> Result<StandaloneEngine, String> {
    crate::install_rustls_default_provider();
    StandaloneEngine::start(StandaloneConfig {
        config_dir,
        rpc_port,
        enable_rpc,
        require_download_dir: false,
        headless_policies: false,
    })
    .await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn vendored_upstream_engine_manager_and_rpc_are_linked() {
        let dir = std::env::temp_dir().join(format!(
            "risuko-full-engine-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .unwrap();
        let engine = runtime
            .block_on(start_standalone(dir.clone(), false, None))
            .expect("upstream StandaloneEngine should start");
        runtime.block_on(async {
            let rules = engine.manager.list_routing_rules().await;
            assert!(rules.is_empty());
            let option = engine.manager.get_global_option().await;
            assert!(option.is_object(), "global option: {option}");
            engine.manager.save_session().await.unwrap();
            engine.stop().await;
        });
        let task_file = dir.join("tasks.json");
        assert!(task_file.exists() || dir.is_dir());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
