//! Persepolis Download Manager 5.2.0 核心下载引擎。
//!
//! 上游：<https://github.com/persepolisdm/persepolis>
//! commit `109e95261fa2827bf7bf1b24173328d90235a53e`（VERSION 5.2.0），
//! GPL-3.0（Copyright © 2017-2025 Persepolis contributors / AliReza AmirSamimi）。
//! 本模块逐行移植 `persepolis/scripts/persepolis_lib_prime.py`、
//! `useful_tools.py` 下载相关工具函数以及 `queue.py` 的下载队列调度语义；
//! PySide/Qt 界面由 QWDownloadManager 的 Flutter 界面承载。
//! 修改后的版本仍受 AGPL-3.0-or-later 约束并保留上游 GPL-3.0 声明。

pub mod download;
pub mod queue;
pub mod runner;
pub mod utils;

pub use download::{
    AddLinkOptions, Download, DownloadConfig, DownloadStatus, PartInfo, PartStatus, TellStatus,
};
