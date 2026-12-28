//! MDM（Mister Download Manager）核心下载引擎。
//!
//! 上游：<https://github.com/anefzaoui/misterdownloadmanager>
//! commit `d891c222688a5488372048307d20342723438534`（2026-12-26），
//! GPL-3.0-or-later，Author: Ahmed Nefzaoui。核心 crate `mdm-engine`
//! 原样 vendored 至 `native/vendor/mdm-engine/`，保留全部上游版权与许可证。

pub use mdm_engine::*;

/// MDM 任务选项与上游 `mdm_engine::Options` 的衔接辅助。
pub mod runner;
