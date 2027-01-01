//! Motrix 2.7.3 核心引擎移植（`native/src/engines/motrix/`）。
//!
//! 上游：<https://github.com/agalwood/Motrix>，v2.7.3，MIT License，
//! Copyright (c) 2018-present Dr_rOot。保留上游版权与逐模块对应关系。

pub mod aria2_adapter;
pub mod aria2_pause_state;
pub mod aria2_proxy_routing;
pub mod aria2_session_identity_recovery;
pub mod completed_task_startup_guard;
pub mod config_builder;
pub mod dns_fallback;
pub mod error_utils;
pub mod feature_report;
pub mod host;
pub mod json_rpc_protocol;
pub mod legacy_checkpoint;
pub mod legacy_http;
pub mod legacy_path;
pub mod polling_scheduler;
pub mod process_inspector;
pub mod process_manager;
pub mod process_output;
pub mod rpc_client;
pub mod settings_store;
pub mod sqlite_recovery;
pub mod startup;
pub mod task_cookies;
pub mod task_file_metadata;
pub mod task_status_fields;
pub mod task_tracker;
pub mod task_tracker_service;
pub mod tracker_host;
pub mod tracker_manager;
pub mod tracker_prober;
pub mod tracker_selector;
pub mod tracker_store;
pub mod tracker_syncer;
pub mod translate;
pub mod trust_store;
pub mod tuning;
pub mod types;
pub mod web_socket_transport;
