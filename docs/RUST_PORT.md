# Rust 逐行移植进度

许可证：**AGPL-3.0-or-later**。上游 GPL/AGPL 源码移植后，本项目整体按 AGPL-3.0 发布；每个上游的版权与许可证见 `THIRD_PARTY_NOTICES.md`。

原则：不是“换个语言重写个大概”，而是保留原项目的状态机、边界条件、常量、断点格式和错误语义；每批必须能 `cargo test`，并用上游测试做 parity。Flutter 界面始终是本项目自己的，不从上游搬 UI。

| 批次 | 引擎 | 原语言 | 当前状态 | 首个落地模块 |
|---|---|---|---|---|
| 1 | Ghost Downloader 3 | Python | 进行中 | 任务模型、状态机、文件名/断点路径（已完成并通过测试）；HTTP 分段 pack 下一步 |
| 2 | Gopeed | Go | 排队 | HTTP/BT/磁力核心 |
| 3 | AB Download Manager | Kotlin | 排队 | 队列、分段、限速 |
| 4 | XDM / JDownloader 2 | Kotlin/Java | 排队 | 下载核心、协议层；JDownloader hoster 插件做兼容接口，不逐行翻 |
| 5 | Motrix / Persepolis | JS/Python + aria2 | 排队 | 外壳可翻；aria2 是 C++，用 Rust 引擎替代，不把 aria2 逐行翻 |

> 关于“第 5 个”：如果指执行顺序第 5 批，就是 Motrix + Persepolis；如果指 7 个引擎清单里的第 5 个，就是 JDownloader 2，它在第 4 批，已包含，不会漏。

当前已完成文件：

- `native/src/engines/mod.rs` — 引擎枚举与统一 trait。
- `native/src/engines/ghost/filesystem.rs` — `toSafeFilename`、`splitStemExt`、`deletePath`、`deletePlaceholder`。
- `native/src/engines/ghost/task.rs` — `TaskStatus`、`TaskError`、`RemoteFile`、`TaskOptions`、`TaskFile`、`TaskStep`、`Task` 的状态优先级/选择/快照/占位路径/`.ghd` 规则。

下一步：`features/http_pack/task.py` 的 `HttpTaskStep`、`matchRange`、subworker 拆分/窃取、`.ghd` 24 字节记录、Range 请求与降级单流。
