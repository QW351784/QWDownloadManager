# 移植批次计划与版本节奏

许可证：**AGPL-3.0-or-later**。所有上游移植保留原作者版权与许可证声明，整体项目按 AGPL-3.0 发布，清单见 `THIRD_PARTY_NOTICES.md`。

## 验收口径

- 唯一完成标准是**源码级 1:1**：保留上游状态机、边界条件、常量、断点格式、错误语义；用上游测试做差分。
- 统一近似核心只是脚手架，标 `Approx`，不算完成。
- IDM 闭源，只做 `.ef2` 导入、浏览器接管、剪贴板、队列/分类兼容层，不宣称内核级 1:1。

## 交付方式

不做“全部做完再发版”。每个引擎的 HTTP 执行层完成一轮，就发一个可用版本；后续版本继续加协议与长尾能力。

| 版本 | 内容 | 状态 |
|---|---|---|
| v1.1.0 | C Ghost HTTP 执行层 1:1（三分支、`.ghd`、自动加速、Range 降级） | 已发 |
| v1.1.x | Ghost 逐次读超时、上游 `tests/http_pack` 差分 | 进行中 |
| v1.2 | D Gopeed HTTP 核心（`internal/protocol/http` + `internal/httpclient`） | 下一批 |
| v1.3 | E AB Download Manager 队列/分段/限速 | 排队 |
| v1.4 | G XDM + H JDownloader 2 下载核心与 hoster 兼容接口 | 排队 |
| v1.5 | I Motrix（外壳与 aria2 语义，用 Rust 引擎承接）；Persepolis 因 2025-08 起停更已移除 | 已移除 Persepolis |
| v1.6 | B MDM、J DLMan、K Risuko、F FluxDown（Rust 上游，移植最快） | 排队 |
| v1.7 | BT / eD2k / FTP / 网盘容器 / yt-dlp 扩展 | 排队 |
| v2.0 | L IDM 兼容层收口 + 全引擎协议补齐 | 排队 |

## 时间口径

- 单引擎 HTTP 核心 1:1：Go 的 Gopeed 约 4–6 周（`internal/protocol/http` 2,812 行 + helper 577 + retry 281 + client 346）；Kotlin/Java 的 AB、XDM、JDownloader 各约 3–5 周；Rust 上游的 MDM、DLMan、Risuko、FluxDown 各约 1–2 周。
- 10 个开源上游引擎 HTTP 核心全部 1:1（已移除停更的 Persepolis）：约 6–8 个月。
- 加上 BT/eD2k/FTP、网盘容器、浏览器接管、IDM 兼容与实机验收：约 12–18 个月。
- 这些是按“逐行对照 + 上游测试差分”估的，不接受用近似实现换时间；能压缩的只有批次顺序，不能压缩验收。

## 无人回应时的默认动作

1. 按上表顺序推进当前批次，不等待确认，不空转。
2. 每完成一个可编译、测试全绿的小步就提交；推送前先跑 `cargo test`、`cargo check`。
3. 构建失败先读日志修；简单问题直接修并推送，复杂问题在回复里说明。
4. 不重复触发无意义构建，不改已发布的 Release 附件；发新版必须走新 tag。
5. 每次盯梢只报“变化 + 当前批次 + 下一步”，无变化保持一行。

## 当前工作树约定

- 本地工程 `qwget`，分支 `master` 跟踪 `origin/main`，推送 `git push origin master:main`。
- 上游参考源码放 agent scratch，不进仓库；仓库只放移植后的 Rust 代码与许可证清单。
- 版本号位置：`native/Cargo.toml`、`native/src/lib.rs`、`native/src/installer.rs`、`native/src/bin/qwget_mcp.rs`、`app/pubspec.yaml`、`extension/manifest.json`、`.github/workflows/build.yml`、`scripts/build_windows.ps1`。
