# 第三方说明

本项目包含对下列项目的**源码逐行移植**。移植部分按 AGPL-3.0-or-later 发布，并保留上游版权与许可证；未移植部分仍为独立实现。

- FluxDown（AGPL-3.0）— Rust 引擎全量 vendored（HTTP/FTP/HLS/DASH/队列/工作窃取分段）
- Ghost Downloader 3（GPL-3.0）— 抗劣化连接、免合并写盘思路
- Gopeed（GPL-3.0）— 跨平台任务抽象
- AB Download Manager（Apache-2.0）— 队列与卡片信息设计
- MDM（GPL-3.0）— 32 连接、IDM 列表兼容方向
- Xtreme Download Manager（GPL-2.0）— 浏览器接管
- JDownloader 2（GPL-2.0）— 网盘容器
- Motrix（MIT）、DLMan（MIT）、Risuko（MIT）

FluxDown 移植详情（AGPL-3.0，Copyright © FluxDown contributors，上游 <https://github.com/zerx-lab/FluxDown>，
commit `515dfeaa59dbc6be673dfd0c107f1f63dd585221`，2026-12-31 更新）：`native/vendor/fluxdown-engine/`、`native/vendor/fluxdown-logfile/`
（以及同目录 `file_name.rs`、`ios_documents.rs`）原样 vendored 上游 `native/engine`、`native/logfile`、`native/file_name.rs`、
`native/ios_documents.rs`，保留上游 LICENSE；`native/src/engines/fluxdown/runner.rs` 将 QW 任务接入上游 `Engine`
（独立 SQLite 任务库/写入者租约、事件循环、创建去重与 `resume_task` 续传、暂停/停止/进度镜像）。宿主编译适配仅两处：
`sqlx` 固定 `=0.9.1` 以与 QW 的 `libsqlite3-sys 0.30.1` 统一；去掉上游私有 reqwest fork 的 `fluxdown-legacy-tls` 特性
（QW 统一使用 crates.io reqwest 0.12 + rustls，不引入 OpenSSL 构建链）；上游新版对引擎/TLS/HLS 测试的 `rustls` 后端从 `aws-lc-rs` 统一改为 `ring`（QW 侧 `http_client.rs`/`tls.rs`/`session_cookies.rs` 同步该适配）。BT/eD2K 已按上游默认特性启用：`[patch.crates-io]` 将 `librqbit`/`librqbit-upnp` 固定到 zerx-lab/rqbit `d6ae77e…`、`librqbit-utp` 固定到 `f6d5098…`，`third_party/librqbit-dualstack-sockets` 原样 vendored 至 `native/vendor/librqbit-dualstack-sockets/`；HTTP/FTP/BT/eD2K/HLS/DASH/队列等核心引擎路径完整编入。

运行时依赖：

- Rust crates：reqwest、rusqlite、serde、serde_json、regex、once_cell、arboard、tiny_http、zip、bzip2（`libbz2-rs-sys` 纯 Rust 后端）、lzma-rs（各自 MIT/Apache-2.0）
- Flutter 及插件：flutter_acrylic、window_manager、shared_preferences、path_provider、ffi
- yt-dlp（Unlicense）— 安装包内置，用于视频站点解析
- Inno Setup（修改版自由许可）— 仅用于生成安装包
- Inno Setup 简体中文语言文件 ChineseSimplified.isl（维护者 Zhenghan Yang）

界面字体：Noto Sans SC（SIL Open Font License 1.1）。

## 源码移植

- **Risuko** — https://github.com/YueMiyuki/Risuko
  - Copyright © YueMiyuki and Risuko contributors
  - 许可证：MIT
  - vendored 上游 crate（commit `eb2e9f4c20457a1847d25d0e04e1424cba1832c9` / v2.2.0，2026-12-31 更新，原样保留版权与 MIT 许可证）：`native/vendor/risuko-util`、`native/vendor/risuko-http`、`native/vendor/risuko-bt`、`native/vendor/risuko-ed2k`、`native/vendor/risuko-engine`、`native/vendor/risuko-slsk`（完整上游引擎，含 `manager.rs`/`rpc.rs`；`native/src/shared/configKeys.json` 来自上游 `src/shared/configKeys.json`）；阻塞包装层 `native/src/engines/risuko/p2p.rs` 调用其 `magnet::resolve_with_conn_budget`/`synth_torrent_bytes`、`Session::add_torrent` 与 `run_ed2k_download_with_proxy`，`native/src/engines/risuko/full_engine.rs` 重新导出 `StandaloneEngine`/`TaskManager`/`RpcServer` 并提供启动包装与集成测试
  - 移植文件：`native/src/engines/risuko/p2p.rs`、`native/src/engines/risuko/task.rs`、`native/src/engines/risuko/manager.rs`、`native/src/engines/risuko/rpc.rs`、`native/src/engines/risuko/stats.rs`、`native/src/engines/risuko/error_code.rs`、`native/src/engines/risuko/options.rs`、`native/src/engines/risuko/routing.rs`、`native/src/engines/risuko/config.rs`、`native/src/engines/risuko/limits.rs`、`native/src/engines/risuko/proxy.rs`、`native/src/engines/risuko/upload.rs`、`native/src/engines/risuko/http.rs`、`native/src/engines/risuko/resume_meta.rs`、`native/src/engines/risuko/filename.rs`、`native/src/engines/risuko/uri_selector.rs`、`native/src/engines/risuko/mirror.rs`、`native/src/engines/risuko/falloc.rs`、`native/src/engines/risuko/hasher.rs`、`native/src/engines/risuko/cookies.rs`、`native/src/engines/risuko/part_claim.rs`、`native/src/engines/risuko/cookie_store.rs`、`native/src/engines/risuko/netrc.rs`、`native/src/engines/risuko/session.rs`、`native/src/engines/risuko/events.rs`、`native/src/engines/risuko/boot_id.rs`、`native/src/engines/risuko/archive_safety.rs`、`native/src/engines/risuko/metalink.rs`、`native/src/engines/risuko/util.rs`、`native/src/engines/risuko/archive_pipeline.rs`、`native/src/engines/risuko/rpc_paths.rs`、`native/src/engines/risuko/ws.rs`、`native/src/engines/risuko/upload_rules.rs`、`native/src/engines/risuko/m3u8/parser.rs`、`native/src/engines/risuko/m3u8/download.rs`（部分：RequestHeaders/select_variant/NetrcStamp）、`native/src/engines/risuko/m3u8/decrypt.rs、m3u8/segment.rs、m3u8/download.rs（临时目录租约/迁移）`、`native/src/engines/risuko/media.rs`、`native/src/engines/risuko/upload_sink.rs`、`native/src/engines/risuko/upload_s3.rs、upload_webdav.rs`（及 `native/data/public_suffix_list.dat`）
  - 说明：任务状态/类型枚举、`RpcKeyMask` 位图、`DownloadTask` 全字段与序列化键名、各 `new_*` 构造、`to_rpc_status_masked` 输出、`TaskFileStamp`、`fs_component` 文件名清洗、`generate_gid` 均按上游 `crates/risuko-engine/src/engine/task.rs`（v2.2.0，commit eb2e9f4c）逐行搬运；`options.rs`/`routing.rs` 对应 `engine/options.rs`、`engine/routing.rs`；`config.rs` 对应 `config/mod.rs` 的代理段；`limits.rs` 对应 `crates/risuko-util/src/limiter.rs` 与 `engine/speed_limiter.rs`；`proxy.rs` 对应 `crates/risuko-http/src/proxy.rs`/`connector.rs`；`upload.rs` 对应 `engine/upload/mod.rs` 的分类函数；`http.rs` 对应 `engine/http.rs` 的分片账本段；`resume_meta.rs` 对应同名文件；`filename.rs` 对应 `crates/risuko-util/src/filename.rs`；`falloc.rs` 对应 `engine/falloc.rs`；`hasher.rs` 对应 `engine/hasher.rs`（`hex::encode` 换本地实现）；`part_claim.rs` 对应 `engine/part_claim.rs`；`cookie_store.rs` 对应 `engine/cookie_store.rs`（完整文件）；`netrc.rs` 对应 `engine/netrc.rs`；`session.rs` 对应 `engine/session.rs`；`events.rs` 对应 `engine/events.rs`；`boot_id.rs` 对应 `engine/boot_id.rs`；`archive_safety.rs` 对应 `engine/archive_safety.rs`；`metalink.rs` 对应 `engine/metalink.rs`；`util.rs` 对应 `engine/util.rs`；`archive_pipeline.rs` 对应 `engine/archive_pipeline.rs`；`rpc_paths.rs` 对应 `engine/rpc_paths.rs`；`ws.rs` 对应 `engine/ws.rs`；`upload_rules.rs` 对应 `engine/upload/rules.rs`；`m3u8/parser.rs` 对应 `engine/m3u8/parser.rs`；`m3u8/download.rs` 对应 `engine/m3u8/download.rs`（当前仅 RequestHeaders 段）；`m3u8/decrypt.rs` 对应 `engine/m3u8/decrypt.rs`；`media.rs` 对应 `engine/media.rs`；`upload_sink.rs` 对应 `engine/upload/sink.rs`；`upload_webdav.rs` 对应 `engine/upload/webdav.rs`；`upload_manager.rs` 对应 `engine/upload/manager.rs`（tokio 同步原语换本地 Condvar 信号量/mirror::Mutex/watch，SFTP sink 已接入；`upload_sftp.rs` 对应 `engine/upload/sftp.rs`（russh 异步连接置于独立线程运行时，经字节桥接入同步 RawSftpSession；块写改顺序发送）；`ssh_auth.rs` 对应 `engine/ssh_auth.rs`；`ssh_known_hosts.rs` 对应 `engine/ssh_known_hosts.rs`（tokio Mutex/spawn_blocking 改同步 Mutex；`dirs`/`base64`/`russh` 依赖与上游一致）；`sftp_download.rs` 对应 `engine/ftp/sftp_download.rs`（russh 会话桥接、FuturesUnordered 预读改顺序队列、std BufWriter 阻塞落盘；HTTP/SOCKS 代理经 `ProxyConnector::connect_tcp` 与 `russh::client::connect_stream` 接入）；`sftp_wire.rs` 对应 `engine/ftp/sftp_wire.rs`（tokio 读写任务换单 IO 线程 + std mpsc，超时用 recv_timeout，thiserror 手写 Display）；`usenet.rs` 对应 `engine/usenet.rs`（NZB XML 解析/Provider 校验，纯同步）；`usenet_pipeline.rs` 对应 `engine/usenet_pipeline.rs`（保留 async ArticleSource；本地原子写/清理/pwrite/磁盘空间辅助内联，rust-par2 依赖随上游）；`usenet_par2.rs` 对应 `engine/usenet_par2.rs`（CancellationToken 换本地 CancelToken，rust-par2 0.2.0 与上游同版本）；`usenet_transport.rs` 对应 `engine/usenet_transport.rs`（BoxedIo/ProxyConnector/拨号映射到本地 proxy 模块，tokio-rustls 0.26 与上游同版本，tls_roots 仅用 webpki-roots）；`usenet_worker.rs` 对应 `engine/usenet_worker.rs`（保留 async 结构，PAR2 阻塞取消经本地 CancelToken 桥接，tracing 换 eprintln，测试使用 tempfile 3 dev-dependency）；`saved_login.rs` 对应 `engine/saved_login.rs`（tokio watch 换本地阻塞 watch，密钥加载等待用 Condvar 超时）；`ftp.rs` 另含 `ftp/mod.rs` 的 `run_ftp_download` 与 `initial_part_path`（SFTP 分支走 `sftp_download`）；`ftp_download.rs` 对应 `engine/ftp/ftp_download.rs`（tokio 流/超时换成 std 阻塞；移植上游 `proxy_bridge` 本机回环一次性 token 桥接线程，FTP/FTPS explicit 控制连接与 `passive_proxy_builder` 被动数据连接均经 HTTP CONNECT/SOCKS5 代理，FTPS implicit 990 代理按上游拒绝）；`proxy.rs` 另含阻塞版 `BlockingTunnelStream`、HTTP CONNECT 与 SOCKS5 拨号；`manager.rs` 对应 `engine/manager.rs`（阻塞版任务管理器/调度/队列/会话/路由/更新/统计/清理，13 项单测）；`rpc.rs` 对应 `engine/rpc.rs`（阻塞版 HTTP/WebSocket JSON-RPC、认证/脱敏/PBH 兼容/安全策略，8 项单测）；任务线程用 std::thread）；`cookies.rs` 对应 `crates/risuko-http/src/cookies.rs`（PSL 数据直接内嵌 `native/data/public_suffix_list.dat`）；`http.rs` 另含 `run_multi_chunk`/`run_speed_tracker`/`finalize_download` 与 `engine/util.rs::dedup_path` 的阻塞移植。


- **Gopeed** — https://github.com/GopeedLab/gopeed
  - Copyright © GopeedLab and Gopeed contributors
  - 许可证：GPL-3.0
  - 上游同步：`b1c5681cdb283c638fa9a5bc71b55effd093d714`（2026-12-30）；HTTP 请求身份编码、206 顺序重试校验、预取精确复制、Content-Encoding 逆序解码（gzip/deflate/br/zstd；206 带编码拒绝）、`filename*`/RFC2047 文件名解析已同步。
  - 移植文件：`native/src/engines/gopeed/bt.rs`、`native/src/engines/gopeed/bt_trackers.rs` 等（HTTP 执行层各文件）
  - 说明：`bt.rs` 对应上游 `internal/protocol/bt/config.go`、`trackers.go`、`fetcher.go` 的 `torrentFileLayout`/`SelectFiles` 过滤与 `pkg/base/piece_map.go`，并实现 `.torrent`/magnet 解析所需的 bencode 解码与 info hash；`bt_trackers.rs` 对应 `internal/protocol/bt/trackers.go` 的订阅抓取（4 并发、2 MiB 上限、状态字段与 `last_tracker_update_time`、配置原子读写）；BT/磁力网络执行层通过共享 vendored MIT `risuko-bt` 会话（`native/vendor/risuko-bt`）执行，`run_gopeed_task` 已接 magnet/.torrent 分派并分派 eD2k/FTP/SFTP/HLS 到共享协议栈，保留上游版权与许可证声明。

- **AB Download Manager** — https://github.com/amir1376/ab-download-manager
  - Copyright © Amir Hossein Abdolmotallebi
  - 许可证：Apache-2.0
  - 上游同步：`7d7c936248930637f304193ccf2af14e39d4ee31`（2026-12-14，v1.12.0 后）；`DefaultCategories` 新增 `msix`/`appimage`/`dmg`/`pkg` 扩展名已移植到 `default_categories.rs`；checksum UI 动画/解析兜底属 Compose 界面，由 Flutter 界面承载。
  - 移植文件：`native/src/engines/ab/response.rs`、`native/src/engines/ab/part.rs`、`native/src/engines/ab/connection.rs`、`native/src/engines/ab/http_part_downloader.rs`、`native/src/engines/ab/download_item.rs`、`native/src/engines/ab/download_job.rs`、`native/src/engines/ab/split.rs`
  - 说明：按 Apache-2.0 与 AGPL-3.0 兼容方式并入本项目，保留上游版权与许可证声明。

- **Xtreme Download Manager（XDM）** — https://github.com/subhra74/xdm
  - Copyright © Subhra Das Gupta
  - 许可证：GPL-3.0-or-later，附 XDM 官方商店构建附加条款（`xdm-android/NOTICE`）；本项目仅移植桌面下载核心，不包含该附加条款相关代码。
  - 上游同步：v9.0.13（`38600fc30b34e05235edaecd102950ef9aec814d`，2026-12-16）；QW 覆盖的 xdm-core 媒体/muxer 无接口差异，HTTP 客户端 UA 升至 `XDM/9.0.13`；xdm-manager 队列排期/UI 属桌面管理端，暂不在 Rust 核心范围。
  - 移植文件：`native/src/engines/xdm/models.rs`、`native/src/engines/xdm/allocation.rs`、`native/src/engines/xdm/retry.rs`、`native/src/engines/xdm/response.rs`、`native/src/engines/xdm/retriever.rs`、`native/src/engines/xdm/client.rs`、`native/src/engines/xdm/downloader.rs`、`native/src/engines/xdm/progress.rs`、`native/src/engines/xdm/speed.rs`、`native/src/engines/xdm/tail_racer.rs`、`native/src/engines/xdm/state.rs`、`native/src/engines/xdm/host.rs`
  - 说明：按 GPL-3.0-or-later 与 AGPL-3.0 兼容方式并入本项目，保留上游版权与许可证声明。

- **Ghost Downloader 3** — https://github.com/XiaoYouChR/Ghost-Downloader-3
  - Copyright © 2023-2026 XiaoYouChR
  - 许可证：GPL-3.0
  - 上游同步：v4.7.3（`ac5047e553b9839f15816072f0ba463286b96642`，2026-12-30）；已同步 `filesystem.rs`（UTF-8 字节长度截断/复合扩展名）、`runner.rs`（子 worker 认领/接管/合并/慢分片再拆/采样加速）、`m3u8_manifest.rs`/`m3u8_pack.rs`/`m3u8_task.rs`、`yt_dlp_pack.rs`/`yt_dlp.rs`（YouTube Cookie 过滤与错误提示）、`browser_service.rs`（协议版本 4.7.3/扩展 3.0.3）、`headers.rs`（curl/请求头解析）。上游新增的 `market_service`/`markdown`/`pack_page`/动态插件 loader 与 Android UI 属应用壳/商店页面，QW 为编译期静态 pack 模块 + Flutter 界面，不在 Rust 引擎移植范围。
  - 移植文件：`native/src/engines/ghost/filesystem.rs`、`native/src/engines/ghost/task.rs`、`native/src/engines/ghost/http.rs`、`native/src/engines/ghost/runner.rs`、`native/src/engines/ghost/pack.rs`、`native/src/engines/ghost/arxiv.rs`、`native/src/engines/ghost/github.rs`、`native/src/engines/ghost/zip.rs`、`native/src/engines/ghost/wrapped_link.rs`、`native/src/engines/ghost/huggingface.rs`、`native/src/engines/ghost/ftp.rs`、`native/src/engines/ghost/ffmpeg_container.rs`、`native/src/engines/ghost/ffmpeg.rs`、`native/src/engines/ghost/m3u8_manifest.rs`、`native/src/engines/ghost/m3u8_config.rs`、`native/src/engines/ghost/m3u8_vimeo.rs`、`native/src/engines/ghost/m3u8_task.rs`、`native/src/engines/ghost/m3u8_pack.rs`、`native/src/engines/ghost/m3u8_proxy.rs`、`native/src/engines/ghost/m3u8_android.rs`、`native/src/engines/ghost/m3u8_cards.rs`、`native/src/engines/ghost/parser_chain.rs`
  - 说明：按 GPL-3.0 与 AGPL-3.0 兼容方式并入本项目；`zip_pack` 的 `pack.py`/`task.py`/`sparse.py` 逐行移植，LZMA 解压在 zip 2.x 不兼容 ZIP 头时改由纯 Rust `lzma-rs` 按 APPNOTE 重组 `.lzma` 头解码；`ftp_pack` 的 `pack.py`/`task.py`/`config.py` 逐行移植，aioftp/asyncio 换成本地阻塞 `FtpClient`/线程（并扩展 `risuko/ftp_client.rs` 的编码登录、原始命令与可变超时），FTP 代理转发暂未接入；`ffmpeg_pack` 的 `container.py`/`task.py`/`pack.py`/`config.py` 逐行移植，asyncio 子进程换成本地阻塞线程并发读写管道，FFmpeg 二进制下载安装与设置页未接入；`m3u8_pack` 的 `manifest.py`/`config.py`/`vimeo.py`/`pack.py`/`task.py`/`proxy.py` 逐行移植，ElementTree 换成本地轻量 XML DOM 解析器，asyncio 子进程与网络请求换成本地阻塞线程/reqwest，wreq 换 reqwest（按请求选择自动解压/身份客户端，支持 gzip/deflate/brotli/zstd）且客户端身份伪装简化，`config.py` 的 release 查询/资产下载/zip 与 tar.gz 解压自动安装已搬（`tar`/`flate2` 依赖），`android.py` 字段适配与 `cards.py` 展示纯函数已搬，配置 JSON 持久化、FFI 与 Flutter 设置页/运行时一键安装已接入，新增任务级 `options` 列与跨重启持久化、`qw_ghost_m3u8_inspect_start`/`qw_ghost_m3u8_inspect_poll`/`qw_add_ghost_m3u8_task`/`qw_ghost_m3u8_task_inspect_start`/`qw_ghost_m3u8_task_options_get`/`qw_ghost_m3u8_task_options_set` FFI、Flutter 新建任务草稿选项弹窗与已暂停任务选项编辑入口（轨道/字幕/裁剪/DRM 密钥/录制限制/混流导入/请求头），并按上游 `app/services/feature_service.py::FeatureService._parse` 逐行移植统一解析器链 `parser_chain.rs`（已移植的 10 个解析器按上游 priority 10–100 稳定排序：wrapped_link 10、Merge 60、github 75、arxiv 80、m3u8 80、huggingface 85、ftp 95、zip 96、video 97、http 100；未 probe 只跑 matched[0]，已 probe 依次尝试、失败记警告并回落最后一个；wrapped_link 解包后回到链上、http 未 probe 由 HttpParser.probe 后重新分派；wrapped_link/m3u8/http/ftp/github/zip/arxiv/huggingface/video 均已接执行层（Merge 仅匹配 MergeTaskOptions）；解析器链配置 JSON 持久化、`qw_ghost_parser_chain_config_get/set` FFI 与 Flutter 设置页「解析器链」卡片已接）；Qt 控件层未接入；修改后的版本仍受 AGPL-3.0 约束。

- **Mister Download Manager（MDM）** — https://github.com/anefzaoui/misterdownloadmanager
  - Copyright © Ahmed Nefzaoui 与 MDM 贡献者
  - 许可证：GPL-3.0-or-later
  - vendored 上游 `crates/engine/src` 至 `native/vendor/mdm-engine/src`（commit `d891c222688a5488372048307d20342723438534`，46 个 `.rs` 文件原样保留），`craft-atomic` 至 `native/vendor/craft-atomic`（MIT/Apache-2.0，Copyright © 2026 ArtCraft Team and the craft-libs contributors）；两份上游许可证文件随目录保留；`native/src/engines/mdm/runner.rs` 提供 QW `Task` 到 MDM `Download::start`/`snapshot`/`cancel` 的宿主桥接，已接入 `run_task` 分派与目录状态 `Ready`。
  - 说明：按 GPL-3.0 与 AGPL-3.0 兼容方式并入本项目并根据 AGPL-3.0 发布。

- **Motrix** — https://github.com/agalwood/Motrix
  - Copyright © 2018-present Dr_rOot
  - 许可证：MIT
  - 移植与引用文件：`native/src/engines/motrix/*.rs`（含 `aria2_adapter.rs`、`aria2_session_identity_recovery.rs`、`host.rs`、`tracker_selector.rs` 等 32 个模块，v2.7.3）、`native/assets/motrix-aria2.conf`（上游 `extra/aria2.conf` 模板）；宿主启动链 `host::ensure_motrix_engine` + `run_motrix_task` 已接入统一任务分派，FFI 设置读取与 Flutter 入口保留上游版权声明。

- **aria2（Motrix fork，随 Windows 安装包分发的 aria2c.exe）** — https://github.com/motrixapp/aria2
  - Copyright © Tatsuhiro Tsujikawa、Dr_rOot 与 aria2/Motrix 贡献者
  - 许可证：GPL-2.0-or-later
  - 构建脚本 `scripts/build_windows.ps1` 从 `motrixapp/aria2` release `v1.37.0-motrix.30` 下载 `aria2c-1.37.0-motrix.30-win32-x64.zip`，按上游 `scripts/engine.lock.json` 的 `archiveSha256`（`50c075d2...0f5ab`）校验后仅提取 `aria2c.exe` 放入安装包目录，供 Motrix 2.7.3 引擎的 `host::ensure_motrix_engine` 启动；对应源码见上述仓库 `v1.37.0-motrix.30` 标签。

- **DLMan** — https://github.com/novincode/dlman
  - Copyright (c) 2025-present Novin Code
  - 许可证：MIT
  - vendored 上游 `crates/dlman-core` 与 `crates/dlman-types` 至 `native/vendor/dlman-core/`、`native/vendor/dlman-types/`（v1.12.0，commit `8300e1f91490cc02b689208475f00faf936d247d`，全部 `.rs` 源文件与 LICENSE 原样保留；仅将 Cargo.toml 从 workspace 继承改为独立路径依赖，并将 sqlx 升级为 0.8 以与 QW 的 bundled SQLite 链接版本统一、quick-xml 固定为上游 0.36.2）；`native/src/engines/dlman/{mod.rs,runner.rs}` 提供 QW `Task` 到 `DlmanCore::add_download`/`resume_download`/`pause_download`/`cancel_download` 与 `CoreEvent::DownloadProgress` 的宿主桥接，接入 `run_task` 分派、目录状态 `Ready` 与 Flutter 引擎卡；Tauri 桌面壳由 Flutter 界面替代。
  - 说明：按 MIT 与 AGPL-3.0 兼容方式并入本项目，保留上游版权与许可证声明。

- **云析（YunX / YunX-Unified）** — https://github.com/QW351784/YunX-Unified
  - Copyright (C) 2026 CYQawa, tidain, YunX contributors
  - 许可证：AGPL-3.0-or-later
  - 来源：YunX-Unified 三端融合工程（Android Compose + Windows Compose Desktop + GitHub 浏览器扩展，五路合并 v6）；合入基线 `main` `41cba52`（2027-01-02 核对）。
  - 已移植到 Rust（逐行对齐上游 Kotlin，保留上游版权头）：`native/src/yunx/detect.rs`（`parse/InputDetection.kt`、`legacy/data/network/ShareLinkParser.kt`、`legacy/data/network/video/VideoLinkParser.kt`、`C139Kouling.kt`、`XunleiKouling.kt`、`StarSeaApi.looksLikeCommand`、`cloud/LinkTextParser.kt`）、`naming.rs`（`naming/FileNameService.kt`、`legacy/data/download/DownloadPathPolicy.kt`、`legacy/util/DownloadFileNames.kt`、`MediaTypeSniffer.kt`、`MediaNaming.kt`）、`download.rs`（`parse/ShareResolutionService.kt`、`download/HttpRangePolicy.kt`、`legacy/util/DigestUtil.kt`）、`store.rs`（`account/AccountStore.kt`、`account/FileAccountStore.kt`、`account/JsonFileSupport.kt`、`history/HistoryRepository.kt`、`history/FileHistoryStore.kt`）、`mod.rs`（`parse/YunXCoreClient.kt` 纯逻辑部分与 `YunXAndroidRuntime.kt` 文件名约定）；FFI 见 `native/src/lib.rs` 的 `qw_yunx_*`；Flutter 界面 `app/lib/yunx.dart` 由本项目自有设计系统实现。
  - 说明：按 AGPL-3.0-or-later 并入本项目并保留上游版权；未移植部分（8 视频平台网络解析器、10 网盘 Provider/API、口令联网换取、上传/预览/设置等应用壳模块）见 `docs/YUNX_MERGE.md`。
