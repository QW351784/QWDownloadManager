//! FluxDown 核心下载引擎（vendored 1:1 源码）。
//!
//! 上游：<https://github.com/zerx-lab/FluxDown>
//! commit `eea1c9d297872e27507ab0903f52d881025b6521`，AGPL-3.0。
//! `native/vendor/fluxdown-engine` 与 `native/vendor/fluxdown-logfile` 原样引入
//! 上游 `native/engine`、`native/logfile`（保留 LICENSE）；仅做两处宿主编译适配：
//! 1. `sqlx` 固定 `=0.9.1` 以与 QW 的 `libsqlite3-sys 0.30.1` 统一，避免双 SQLite；
//! 2. 去掉上游私有 reqwest fork 的 `fluxdown-legacy-tls` 特性（QW 统一使用
//!    crates.io reqwest 0.12 + rustls），Windows/Android 不引入 OpenSSL 构建链。
//! BT/eD2K 按上游默认特性启用（`[patch.crates-io]` 固定 zerx-lab/rqbit 与
//! librqbit-utp，`third_party/librqbit-dualstack-sockets` vendored）；
//! plugins/components 桌面插件市场子系统未编入。
//! 修改版本仍受 AGPL-3.0-or-later 约束并保留上游版权声明。

pub mod runner;
