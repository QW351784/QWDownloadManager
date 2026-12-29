//! DLMan 核心下载引擎。
//!
//! 上游：<https://github.com/novincode/dlman>（v1.11.1，commit
//! `8300e1f91490cc02b689208475f00faf936d247d`），MIT License，
//! Copyright (c) 2025-present Novin Code。
//! 上游 `dlman-core` 与 `dlman-types` 原样 vendored 至
//! `native/vendor/dlman-core/`、`native/vendor/dlman-types/`，保留全部版权与许可证。
//! Tauri 桌面壳由 QWDownloadManager 的 Flutter 界面替代，本模块提供宿主桥接。

pub use dlman_core::*;
pub use dlman_types::*;

pub mod runner;
