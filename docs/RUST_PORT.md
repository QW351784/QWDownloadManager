# Rust 逐行移植进度

许可证：**AGPL-3.0-or-later**。上游 GPL/AGPL 源码移植后，本项目整体按 AGPL-3.0 发布；每个上游的版权与许可证见 `THIRD_PARTY_NOTICES.md`。

原则：不是“换个语言重写个大概”，而是保留原项目的状态机、边界条件、常量、断点格式和错误语义；每批必须能 `cargo test`，并用上游测试做 parity。Flutter 界面始终是本项目自己的，不从上游搬 UI。

## 阶段 0：近似接入（当前，仅作脚手架）

为了让 13 个入口先能跑起来，B–M 先接统一 HTTP/HTTPS 近似核心：任务记录带 `engine`、各引擎独立 UA 与连接上限、Ghost 额外同步 24 字节 `.ghd` 旁车。`approx` 只表示“能下 HTTP 直链”，**不是 1:1 完成**；最终每个入口都要用上游源码逐行替换，差分测试全绿后才改为 `ready`。

例外：C Ghost 与 D Gopeed 的 HTTP 执行层已切到各自 `engines/*` 移植代码，不再走统一近似核心；其余 B、E–M 仍是近似。

| 批次 | 引擎 | 原语言 | 当前状态 | 首个落地模块 |
|---|---|---|---|---|
| 1 | Ghost Downloader 3 | Python | HTTP 执行层 1:1（同步 4.6.6 / http_pack 1.2.6） | 任务模型、断点路径、`_runSubworker` 三分支、`_supervise`、`_autoSpeedUp`、Range 降级、单次读 30s 超时、1.2.6 的 `buildClient` 身份头过滤（显式 UA 优先、auto/raw 才透传来源 UA、具体指纹过滤 `sec-ch-ua`）、`features/http_pack/pack.py` 探测/文件名/任务构建/HttpParser 已完成，且 `lib.rs::run_ghost_task` 已改用 `ghost::pack::probe`（bytes=1-1/0-0 回退、文件名与 Last-Modified）；**features/http_pack 的 HttpTaskStep、matchRange、subworker、.ghd、Range/单流降级均已落地**；`features/arxiv_pack`（arXiv 编号/链接解析、标题抓取、PDF/TeX 源码/BibTeX 三步骤与 `ArxivTask` 勾选/快照/侧车清理）与 `features/github_pack`（GitHub 文件链接判定、代理站归一化/校验与延迟探测、`toProxyHeaders` 凭据剥离、`probeUrls` 并发候选回退、`GitHubParser`、`GitHubHttpTaskStep` 失败切换 URL 重试）与 `features/zip_pack`（尾部 Range + EOCD/ZIP64 中央目录解析、GBK 优先/UTF-8/CP437 回退、ZIP64 extra、0x7075 Unicode Path、安全路径/重复路径/加密/压缩算法校验、`SparseView`、`ZipTask` 全选原件/部分解压语义、`ZipExtractStep` span 并发 Range 下载 + 解压 + mtime + `.ghd` 清理、STORED/DEFLATED/BZIP2/LZMA）、`features/wrapped_link_pack`（thunder/flashget/qqdl Base64 解包、GBK 回退、嵌套/非法链接拒绝、WrappedLinkParser priority=10 与内层 HTTP 解析）及 `features/huggingface_pack`（镜像站/自定义站点归一化校验与延迟探测、模型/数据集/Space 链接与 revision/目录解析、Bearer 鉴权头、probeSite 重定向回官方站、gated 仓库 HEAD 预检与 401/403 错误映射、固定 commit 的多文件 `HuggingFaceTask`/`HuggingFaceStep` 运行前按当前 Token/站点刷新并逐文件输出）与 `features/ftp_pack`（FTP/FTPS plain/explicit/implicit 模式回退、UTF-8/GB18030 登录与编码回退、OPTS UTF8 ON、SIZE/CWD/MLST/LIST 探测、目录递归列表、REST 探测、24 字节 `.ghd` 记录、Range 已知/未知长度分片与不支持 REST 的单流降级、慢分片再拆分、自动加速；超时/530/550/50x 错误语义按上游；FTP 代理桥接待补）及 `features/ffmpeg_pack`（MP4/MOV/WebM 容器解析与 moov/cues/sidx 补探、裁剪区间 patchedHeader 拼接、FFmpegResourceStep/FFmpegStep/FFmpegTask、ffmpeg 子进程合并/裁剪与进度解析、VideoParser priority=97、MergeParser priority=60、relink、运行时路径/版本探测；配置页与二进制自动安装未接）已完成；BT/eD2k、yt-dlp、浏览器接管待移植 |
| 2 | Gopeed | Go | HTTP 执行层已接入 | 配置/选项/If-Range、Fetcher 状态机、慢启动、重试策略、Resolve、Range 分段与单流降级已落，`run_gopeed_task` 已接任务层与全局限速，完成校验和（md5/sha1/sha256）、`UseServerCtime` 文件时间回写、Resolve 响应体预取复用（`asyncPrefetch`/`stopPrefetchAndCopyData`/`resolveDataPos`）、连接 `Stats()`（`averageConnectionTotal`、终态完成标记、预取聚合连接）、`TimeoutReader` 单次读无进展超时（15s，接入 Range/顺序流/预取三条读取路径）已移植；有预取前缀时钉住 `If-Range` 已在进程内生效（资源变化退回整份 200），跨进程续传探测（`.gopeed` 记录）、暂停/恢复、BT/磁力待移植 |
| 3 | AB Download Manager | Kotlin | HTTP 执行层 1:1（v1.12.0） | 响应信息/Content-Range、`RangedPart`、`PartSplitSupport`、`HttpPartDownloader` 10 次重试、`HttpDownloadItem`、`splitToRange`、`HttpDownloadJob` 的分片创建/校验/重试计数已 1:1；新增 `beginDownloadParts` 调度（补足/动态切分/收缩）、`onPartStatusChanged`、`PartListFileStorage` 原子 JSON 持久化、`SimpleDownloadDestination` 随机写、`AbJobRunner` 多线程执行、`ReqwestAbClient` Range/HEAD 探测、启动前文件校验；`DownloadQueue` 并发上限、空队列停止、取消/裁剪集合、上下移动与交换顺序已落；`JobControl` 暂停/恢复、`AbSpeedLimiter`（OkioCustomizedThrottler 1:1）、作业级重试退避、`startTime`/`completeTime`、`ManualDownloadQueue` 全局并发/裁剪/恢复已落；统一任务入口 `run_ab_task` 已接（暂停/恢复/取消、进度回调、`.qwget-ab` 存档）；Flutter 入口、队列定时器待接 |
| 4 | XDM / JDownloader 2 | Kotlin/Java | XDM HTTP 模型/重试 1:1 起步 | XDM 已落 `Chunk`/`HttpTaskContext`/`PartAllocation`/`RetryPolicy`、`HttpChunkRetriever` 的 Range 连接/拷贝/重试、`ReqwestXdmClient`、`HttpDownloaderTask` 调度（分片拆分/重试/尾块抢占/暂停恢复/发布）、`ProgressTracker`+`ConnectionSlots`、`SpeedLimiter`、`.state` 二进制持久化；统一任务入口 `run_xdm_task` 与 JDownloader hoster 接口排队；Windows `fillsGaps` 已用 `GetVolumePathNameW`+`GetVolumeInformationW` 判定 FAT32/FAT/exFAT（Linux 读 `/proc/mounts`） |
| 5 | Motrix / Persepolis | JS/Python + aria2 | 近似可用，排队 1:1 | 外壳可翻；aria2 是 C++，用 Rust 引擎替代 |
| 6 | MDM / DLMan / Risuko / FLUXDOWN | Rust | Risuko 任务模型已 1:1，MDM/DLMan/FluxDown 排队 | Risuko 已落 `TaskStatus`/`TaskKind`/`RpcKeyMask`/`DownloadTask` 全字段与 `new_http`/`new_media`/`new_torrent`/`new_metalink`/`new_usenet`/`new_ftp`/`new_simple_protocol`、`to_rpc_status_masked` 全键输出、`TaskFileStamp`、`fs_component` 文件名清洗、`generate_gid`；调度/RPC 随后接；下载统计（分钟聚合、月/协议总量、速度分片、合并去重、`StatsStorage`）已落 `risuko/stats.rs`；错误码分类（`ErrorCode` 全套编号 + `classify_error`）已落 `risuko/error_code.rs`；代理层（`NoProxy` 解析/归一化/CIDR/端口匹配、`Proxy`、`ProxyConnector`）、代理配置归一化与 profile、限速（`RateLimiter` 突发窗口/epoch 重调、`Throttle` 两级、`parse_speed_limit`、`SpeedEma`）、`EngineOptions` 全字段与 `routing` 规则表、上传分类已落 `risuko/{proxy,config,limits,options,routing,upload}.rs`；HTTP 分片账本（`ChunkMeta`/强 ETag 校验/分片尺寸/`.part` 布局/跨盘搬迁/`.chunk-meta` 读写与磁盘长度裁剪）与 `.resume` 断点记录已落 `risuko/{http,resume_meta,filename}.rs`；`Piece`/`PieceQueue` 分片认领-完成-释放状态机、`StallWatchdog` 低速熔断、URI 选择器（`Inorder`/`Adaptive`/`Feedback`）、镜像池 `MirrorPool`（并发租约、按速率 rebalance、慢镜像摘除、endgame 回收）与 `MirrorTracker` 快照、`.chunk-meta` 进度快照、侧车反推探测、Cloudflare 拦截判定、重试预算/部分错误退避、凭据脱敏的头部日志、`.part` 路径与文件名推导、`Content-Range` 解析与单分片阻塞流式下载（Range/If-Match/身份编码/大小核对/定位写入）、`piece_worker` 多线程领片/租约/重试循环、`run_multi_chunk` 主循环（续传元数据/预分配/速度与停滞线程/定时快照/均衡线程/定稿改名）、`falloc` 模块与 `hasher` 校验和（整文件/分片/双重校验接入 `run_multi_chunk` 收尾）、远端时间戳回写与文件名采纳（`apply_remote_file_time`/`adopt_suggested_filename`/`adopt_content_type_extension`/`filename_from_content_disposition`/MIME 扩展名表）、请求头构建与 Basic 认证头、`cookies` 模块（Cookie `Jar`/RFC 6265 解析/PSL 公共后缀防护/Netscape cookies.txt 加载）、`build_client`/`load_cookie_jar`/`probe_range_support`（Range 探测+Cloudflare 诊断+跨源头）、单连接下载 `run_single_download`（断点续传/If-Range/416 定稿/Range 被忽略重下/滞留检测/校验）与 `verify_part`、`redact_url`、`part_claim` 模块（同名 `.part` 并发占用防护/等待/自动改名 `.1/.2…`）、按 URI 作用域生成请求头（`static_headers_for_uri`/`headers_for_uri`/`build_mirror_headers`、`cookie_store::host_of|host_matches`）、`run_single_uri_download` 完整单 URI 流程与 `run_http_download_multi`/`run_http_download_tracked` 对外入口（探测→命名采纳→`.part` 占用→多分片/单流回退→镜像轮换）、`netrc` 模块与 `apply_netrc_auth`（Basic 凭据注入/HTTPS default 限制/no-netrc 守卫）、`cookie_store` 完整持久化存储（`browser_cookies.json`、LRU 200、原子写盘、失败回滚、损坏备份）、`session` 会话持久化（`engine-session.json`、运行态归零、坏文件备份与挪开）、`events` 事件广播（`EngineEvent` + JSON-RPC 通知）、`boot_id` 开机标识判定、`archive_safety` 归档解压安全限额与成员路径校验、`metalink` 解析（v3/v4、优先级与哈希选择）、`util` 剩余工具函数、`archive_pipeline` 归档后清理策略、`rpc_paths` RPC 路径与文件选项守卫、`ws` 服务端 WebSocket 帧编解码（阻塞版）、`upload/rules` 上传规则匹配、`m3u8/parser` HLS 播放列表解析与凭据按源拉取（阻塞版）、`ftp/client` 阻塞版 FTP/FTPS 控制与数据连接（PASV/EPSV、TLS、STOR/RETR/RNFR）与 `upload/ftp` 上传 sink、`ftp/download` 阻塞版 FTP/FTPS 下载（断点续传/RESUME 降级 Restart from 0/校验/重试/自动改名/速度 EMA；代理桥接尚未搬，当前直连）、`ftp/sftp_download` 阻塞版 SFTP 下载（SSH 连接桥/TOFU/认证/64 路预读改顺序队列/短读补缺口/有序落盘/限速 EMA/`.resume` 续传/取消清理/重试；HTTP 代理桥待补）、`ssh_known_hosts` TOFU 固定与损坏存储拒连/原子落盘/legacy 迁移、`ssh_auth` 公钥优先+密码回退与 RSA SHA-2 协商超时、`upload/sftp` SFTP 上传 sink（russh 会话桥、write-ahead 参数、.part 写入/关闭/rename 重试/失败清理/stat 测试）并接入 `run_risuko_task`（ftp://、ftps://、sftp:// 自动走 FTP/SFTP 管线）、`ftp` URI 解析/协议判定/`run_ftp_download` 统一入口与 `initial_part_path`（`m3u8/download` 主下载管线（主/媒体播放列表、选变体、分片并发、合并/转封装）并接入 `run_risuko_task`（.m3u8/.m3u 自动走 HLS）、合并/转封装/输出预留/速度跟踪与临时目录命名/租约/迁移/清理与 `UploadFileSnapshot`、`m3u8/segment` 分片并发下载/密钥缓存/断点进度/解密写盘（std 线程阻塞版）、`m3u8/decrypt` AES-128-CBC 密钥拉取与解密、`media` yt-dlp 媒体探测/下载与 ffmpeg 查找（阻塞版，含进程树查杀与输出上限）、`upload/sink` 上传配置/错误/进度与路径校验、`sftp/wire` SFTP 二进制协议帧/状态码/Limits/文件属性编解码与阻塞请求会话（单 IO 线程串行处理，`set_timeout` 生效）、`usenet` NZB 解析/文件角色/延迟 par2 卷排序/Provider 配置校验、`usenet/pipeline` yEnc 解码/校验与装配侧车断点回执/4 并发抓取窗口/随机写落盘/原子发布（保留上游 async `ArticleSource`，tokio 运行时接入）、`usenet/par2` PAR2 校验/GF(2^16) 矩阵修复/分块多线程/暂存提升与回滚/取消预算（38 tests 通过，源码依赖 rust-par2 0.2.0）、`usenet/transport` NNTP 隐式 TLS/STARTTLS/AUTHINFO/CAPABILITIES/批量 ARTICLE/限速/已收计数/Provider 健康冷却与公平容量门/代理拨号（22 tests，tokio-rustls 0.26）、`usenet/worker` 失败切换/连接租约与复用/凭据缓存/3 层流水线/按需恢复卷/PAR2 修复/输出锁与大小写碰撞/清理与限额（49 tests，1 ignored 为上游原有）、`saved-login` 保存的登录凭据匹配/复用/下载时取用（阻塞 watch）、`upload/manager` 上传任务队列/信号量/重试与后处理（任务线程、sink 运行时缓存/配置合并/事件，WebDAV/S3/FTP/SFTP sink 均已接入）、`upload/s3` SigV4 单段/多段上传与进度（阻塞版）、`upload/webdav` WebDAV 上传（PUT/MKCOL/进度/取消，阻塞版）、`run_risuko_media_task` 接入引擎视频任务分发、`run_risuko_task` 接入统一任务分发（暂停/停止经取消令牌打断，进度镜像）已落 |

> 关于“第 5 个”：如果指执行顺序第 5 批，就是 Motrix + Persepolis；如果指 7 个引擎清单里的第 5 个，就是 JDownloader 2，它在第 4 批，已包含，不会漏。

当前已完成文件：

- `native/src/engines/mod.rs` — 引擎枚举与统一 trait。
- `native/src/engines/ghost/filesystem.rs` — `toSafeFilename`、`splitStemExt`、`deletePath`、`deletePlaceholder`。
- `native/src/engines/ghost/task.rs` — `TaskStatus`、`TaskError`、`RemoteFile`、`TaskOptions`、`TaskFile`、`TaskStep`、`Task` 的状态优先级/选择/快照/占位路径/`.ghd` 规则。
- `native/src/engines/ghost/http.rs` — `matchRange`、`HttpSubworker`、`HttpTaskStep`、初始分片、慢分片再拆分、右侧空分片并入、24 字节 `.ghd` 读写、Range/单流布局。
- `native/src/engines/ghost/pack.rs` — 上游 `features/http_pack/pack.py`：`probe`（`bytes=1-1` 偏移 Range、200 且长度未知/1 时 `bytes=0-0` 回退、416 total、Content-Disposition `filename`/`filename*` RFC2231、Content-Location、`response-content-disposition` 查询参数、最终 URL 路径、Content-Type 扩展名补全、时间戳回退名）、`buildStep`/`buildTask`/`ResourceTaskOptions` 名称覆盖、`HttpParser` 的 HTTP 协议与可下载后缀被动匹配。
- `native/src/engines/ghost/arxiv.rs` — 上游 `features/arxiv_pack/pack.py` + `task.py`：`ArxivId` 解析（裸编号/`arxiv:` 前缀、arxiv.org/export.arxiv.org/alphaxiv.org/huggingface.co/papers 链接、math.GT 子类剥离）、`buildName`（冒号转 ` - `）、`fetchTitle`（citation_title + HTML 实体还原 + 空白折叠）、`ArxivParser`（PDF 探测、src 非 PDF 才加源码步骤、BibTeX 步骤、配置默认关闭源码/BibTeX）、`ArxivTask`（`isStepSelected`、`currentSnapshot` 平均进度、`setOptions` 关闭未下完侧车文件时重置并删除 `.ghd`）、`parse_with_origin` 测试差分入口。
- `native/src/engines/ghost/github.rs` — 上游 `features/github_pack/{pack.py,probe.py,config.py}`：`isGitHubFileUrl`、`GITHUB_PROXY_SITES` 21 站点与 `toProxySite`/校验/`selectedProxySite`、`toProxyHeaders`、`matchFile`（codeload/archive 非文本、其他 Range+已知大小）、`probeUrls`（并发探测、5 秒截止、首个成功、保留未失败候选）、`probeProxyLatencies`（-1/-2/毫秒）、`GitHubParser`（已选站点优先后自动回退、代理时不带 Authorization/Cookie、任务 packId=github、URL 还原为原始链接）、`GitHubHttpTaskStep`（普通错误切换下一个候选并清空分片/速度/加速状态；致命 IO 或非 Range 已有字节不切换；流式模式转 Range 时删除 `.ghd`）。
- `native/src/engines/ghost/zip.rs` — 上游 `features/zip_pack/{pack.py,task.py,sparse.py}`：`SparseView`（分段 Bytes/File 随机读视图、缺段报 `压缩包的这段数据还没有下载`）、`parse_central_layout`/`parse_central_offset`（标准 EOCD 与 ZIP64 EOCD locator/record）、`parse_infos_bytes`（UTF-8 flag 严格 UTF-8，否则先整体 GBK 严格解码失败再 CP437；ZIP64 0x0001 extra、0x7075 Unicode Path CRC 校验、NUL 截断）、`build_entries`/`to_spans`（0/8/12/14 压缩算法与加密校验、安全路径/大小写重复校验、窗口合并）、`fetch_range`（206 + Content-Range + 长度严格校验）、`ZipTask`（全选下载原包/部分选择解压到同名目录、`set_selection` 切换/重置提取步骤、`relink` 内容校验与状态迁移、`reset`、删除/占位路径、按选择走归档或解压步骤）、`ZipExtractStep`（尾部 Range → SparseView/ZipArchive 共享只读视图 → 按 span 并发 Range 下载与解压、`ZipArchive::by_index` 1MiB 拷贝、ZIP LZMA 属性重组走 `lzma-rs`、mtime 回写、每秒 supervise 进度/速度、取消/错误收敛、成功清理 `.ghd`）、`ZipParser`（priority=96、Range 已知大小 + `.zip` 后缀/Content-Type 匹配、4MiB 中央目录上限、tail 不足时二次补拉）。
- `native/src/engines/ghost/http.rs`（区间步骤）— 补齐上游 `rangeStep` 语义：`is_range_step` 区分顶层 `HttpTask` 与 `ZipTask` 子区间；写盘始终相对 0，Range 请求加 `http_byte_offset`；子区间不校验远端总长度。
- `native/src/engines/ghost/wrapped_link.rs` — 上游 `features/wrapped_link_pack/{pack.py,config.py}`：`to_inner_url`（截取 `&` 前内容、去尾 `/`、补 Base64 填充、UTF-8 失败回退 GBK、thunder `AA…ZZ`、flashget `[FLASHGET]…[/FLASHGET]`、拒绝多层包裹与无协议头）、`WrappedLinkParser`（priority=10、match、unwrap_options、parse_http 转内层 HTTP 解析）。
- `native/src/engines/ghost/ftp.rs` — 上游 `features/ftp_pack/{pack.py,task.py,config.py}`：`FtpConnectionInfo`（ftps 21 explicit/990 implicit 回退、按编码登录）、`FtpSession`（UTF-8/GB18030 编解码、OPTS UTF8 ON、MLST 失败回退父目录 LIST、MLSD 失败回退 LIST、SIZE/CWD 探测顺序、REST 探测）、`FtpParser`（priority=95、路径百分号解码 GB18030 回退、非 ASCII 路径 550 时切 GB18030 重试、单文件/递归目录任务构建）、`FtpStep`（`Subworker` 三分支、24 字节 `.ghd` 续传、单流中断保留已下字节、慢分片拆分、自动加速、每秒 supervise 落盘/进度/速度）、`FtpTask`（选择/状态同步/重置/暂停恢复/侧车清理）。
- `native/src/engines/ghost/ffmpeg_container.rs` — 上游 `features/ffmpeg_pack/container.py`：`buildTimeSuffix`；`parseBoxList`/`parseMp4Boxes`/`parseSidx`/`findMoovRange`（头/尾 moov、sidx 超 64K、moov mvex、WebM cues 超 64K 继续取）；`parseContainerIndex`（webm/fmp4/mp4）；`buildSegmentRange`/`buildMp4SegmentRange`（sidx 剔除、stco/co64 偏移与 mvhd/tkhd/mdhd 时长回写）/`buildWebmSegmentRange`（按 cues 切片）/`buildProgressiveSegmentRange`（同步帧切片并重建 moov）；EBML 变长整数/元素与 Cues 解析。全部为边界检查的纯字节解析。
- `native/src/engines/ghost/ffmpeg.rs` — 上游 `features/ffmpeg_pack/{task.py,pack.py,config.py}`：`fetchRange`（206/Content-Range/长度严格校验）与 `probeContainerIndex`（首探 64K、最多 3 轮补齐）；`FFmpegResourceStep`（role/extension/rawFileSize/segStartTime/probeEndByte/headerData/containerIndex/patchedHeader，`updateSegmentRange`，完成后前缀 patchedHeader 写临时文件替换）；`FFmpegStep`（canPause=false、shouldDeleteSource、源文件 `-ss`/全局 `-t`、`-c copy -strict unofficial`、stdout `out_time_us` 进度至 99.5/`progress=end` 置 100、ffprobe 时长、源文件 EBML/ISOBMFF 头校验、权限与通用失败文案、取消 kill 进程并置 Paused）；`FFmpegTask`（时长/裁剪/`baseName` 与时间后缀改名、`setTimeRange`/`setName`、`_syncSteps`/文件大小估算、裁剪后资源路径与未裁剪直写成品、选择/状态/快照/重置、`relink` 接受 ffmpeg/http/github 同尺寸单视频）；`VideoParser`（priority=97）与 `MergeParser`（priority=60）、`FFmpegPack`；`FFmpegRuntime`（应用数据目录 `FFmpeg` 子目录、PATH 回退、Android `libffmpeg.so`/`libffprobe.so`、VERSION/`-version` 探测、平台资产名）。未接：设置页与二进制自动下载安装；测试在 `ffmpeg_container_tests.rs`/`ffmpeg_tests.rs`（含 YouTube 样本 `native/tests/fixtures/youtube_video_header.bin`）。
- `native/src/engines/ghost/m3u8_manifest.rs` — 上游 `features/m3u8_pack/manifest.py`：`is_hls_text`/`parse_manifest`/`update_manifest`；HLS 主清单与媒体清单解析（ENDLIST/PLAYLIST-TYPE/Live 判定与时长、变体 URL 解析、分辨率/帧率/带宽/编码/VIDEO-RANGE 提取、音频组 DEFAULT/AUTOSELECT/CHANNELS 排序、字幕过滤、AES-128 排除与 SAMPLE-AES/FairPlay/Widevine 等 DRM 系统及 KEYID 归一化、update 合并 DRM/时长/live 归零）；DASH 解析（命名空间与大小写无关、Period 时长汇总与多 Period 选择器消歧、AdaptationSet/Representation 属性继承、contentType/mimeType/codec 过滤、SupplementalProperty 传输特性推断 HDR、ContentProtection/DRM、Label/Role/ChannelConfiguration）；SmoothStreaming 解析（VOD/Live、ProtectionHeader、视频分辨率/带宽/编码、音频语言/声道、文本字幕选择器）；`eq_selector`/`bw_selector`、候选排序与去重、视频/音频/字幕标签格式化；未引入 XML crate，使用内置轻量 DOM 解析器。测试在 `m3u8_manifest_tests.rs`（29 用例，样本 `native/tests/fixtures/x_master.m3u8`），其余 `m3u8_pack` 文件（pack/proxy/task/config/vimeo/cards）与 N_m3u8DL-RE 运行时未接。
- `native/src/engines/risuko/ftp_client.rs` — 本轮为 Ghost `ftp_pack` 扩展：可变连接/读超时构造、`login_bytes` 按连接编码发送凭据、`send_raw_line` 原始命令、`open_data_line` 数据命令并修复双 CRLF；原有 Risuko FTP 下载/上传接口不变。
- `native/src/engines/ghost/huggingface.rs` — 上游 `features/huggingface_pack/{config.py,pack.py,task.py}`：`HuggingFaceConfig`/`to_mirror_site`/`validate_mirror_site`/`correct_mirror_site`/`probe_mirror_latencies`；`parse_huggingface_url`（huggingface.co 与所选镜像 host、models/datasets/spaces、resolve/blob/tree、revision 与 path 百分号解码）；`HuggingFaceParser`（priority=85、revision API `?blobs=true`、`buildAuthHeaders`、`probeSite`、`toAuthError` 401/403 文案、gated LFS HEAD 预检、固定 sha 的 `/resolve/{commit}/{quote(path)}` 文件列表、单文件取 basename 否则 `org_repo`、空目录报错）；`HuggingFaceTask`/`HuggingFaceStep`（待执行步骤按当前 Token/镜像站重写 URL 与鉴权头、鉴权错误替换、逐文件建父目录运行、选择/重置/状态同步与 `.ghd` 清理）。
- `native/src/engines/ghost/runner.rs` — `HttpTaskStep::run`、`_runSubworker` 三分支、`_supervise` 每秒落盘/速度/进度、`_autoSpeedUp`、`_reassignSubworker`、Range 失败降级、暂停/收尾、`Finish` 共享标志。
- `native/src/engines/gopeed/http.rs` — `Config`、`ReqExtra`、`ChecksumOption`、`OptsExtra`、`Stats`、`RequestError`、`extractIfRangeValidator`、`isStrongETag`、`formatRangeHeader`；字节级 ETag 规则与 1 秒日期门槛按上游。
- `native/src/engines/gopeed/fetcher.rs` — 常量、Fetcher/Connection 状态枚举、`Chunk` 闭区间、`SlowStartController`（1→2→4 平方扩张、封顶恰好到上限）；连接循环与 Resolve 随后接上。
- `native/src/engines/gopeed/retry.rs` — 每连接配额/退避、对端成功免费重试与全量重置、无健康/在途请求时判定 exhausted；等待可被取消。
- `native/src/engines/gopeed/base.rs` — `Request`/`RequestProxy`/`Resource`/`FileInfo`，字段名与上游 JSON 一致，含 Validate、CalcSize、标签辅助函数。
- `native/src/engines/gopeed/http.rs` 增 `build_request_parts` — 重定向优先、`ReqExtra` 方法/头/体、缺省 UA 与独立 Host，对应上游 `buildRequestWithURL`。
- `native/src/engines/gopeed/helper.rs` — `parseRangeResponse`/`validateRangeResponse` 的完整校验与错误文案；`parseFilename`（`filename*` 优先且只接受 `charset'language'value` 三段式、ISO-8859-1 按字节解码、精确参数匹配、引号内分号、HTML 实体单次解码、Path 风格百分号解码、非 UTF-8 走 GBK）、`appendFilenameExtension`（Content-Type 补扩展）、`mayConfirmRange` 纯判定。
- `native/src/engines/ab/download_job.rs` — 上游 `HttpDownloadJob.kt` 编排：`setParts`、`getDownloadedSize`、`expectValid`、`createPartsIfNotCreated`、`fetchDownloadInfo`/`fetchDownloadInfoAndValidate`、`downloadFailedRetryOrPause` 计数、盲分片完成回写、`plan_download_parts`（补足活动下载器、动态对半切分、连接数收缩时停最右侧）、`on_part_status`、`save_parts_if_changed`/`restore_parts`。
- `native/src/engines/ab/part_store.rs` — 上游 `db/PartListFileStorage.kt`：`<id>.json`、kotlinx `Parts` 形态（`{"type":"ranges","list":[...]}`）、临时文件+原子替换、缺失/畸形 JSON 返回 None、`clear`。
- `native/src/engines/ab/destination.rs` — 上游 `destination/SimpleDownloadDestination.kt`：按分片偏移随机写同一文件、独立写入器、flush/set_len。
- `native/src/engines/ab/job_runner.rs` — 上游 `HttpDownloadJob.startDownload()`：`AbJobRunner` 按调度计划起线程、共享 `FileDestination`、合并分片进度、启动前 `isDownloadedPartsIsValid` 不合格则重置分片、完成后删除分片记录。
- `native/src/engines/ab/client.rs` — 上游 `HttpDownloaderClient`/OkHttp：`ReqwestAbClient` 的 Range 连接、headers/Referer/Basic/UA、`probe` 先 HEAD 0-255 再退全量 HEAD。
- `native/src/engines/ab/queue.rs` — 上游 `queue/DownloadQueue.kt`/`ManualDownloadQueue.kt`/`QueueModel`/`ScheduleTimes`：并发上限、`actualShake` 启动/裁剪、空队列自动停止、取消/裁剪集合、`move`/`swap`、`nearestDayOfWork`。
- `native/src/engines/ab/download_item.rs` — 上游 `HttpDownloadItem.kt`/`HttpDownloadCredentials.kt`/`DownloadStatus.kt`/`DownloadJobStatus.kt`：字段与默认值、`createWithCredentials`、`applyFrom`、`withHttpCredentials`、URL 校验、状态到下载状态的映射。
- `native/src/engines/ab/split.rs` — 上游 `utils/SplitToRange.kt`：最小分片数、最大连接数取小、余数从首片开始每片 +1，区间连续覆盖 `0..size-1`。
- `native/src/engines/ab/connection.rs` — 上游 `Connection.kt`/`HttpDownloaderClient.kt`：`Connection`、`HttpCredentials`、`DestWriter`、`SpeedLimiter`、`AbError`，`expectSuccess` 与限速器按 `fold` 顺序包装。
- `native/src/engines/ab/http_part_downloader.rs` — 上游 `HttpPartDownloader.kt`/`PartDownloader.kt`：`connectAndVerify`（2xx、Content-Length 与请求区间、严格模式允许 Content-Range 起点一致）、`copyDataSync`（8192 缓冲、`howMuchCanRead` 安全区、盲分片收尾）、`PART_MAX_TRIES=10`/`RetryDelay=1000ms` 重试状态机。
- `native/src/engines/ab/response.rs` — 上游 `HttpResponseInfo.kt` / `RangeHeaderExtractor.kt`：状态码、Content-Length、Content-Range（可省略 `bytes ` 前缀、`*` 处理、畸形返回 null）、总长、206 续传判定、401/Basic、HTML 判定、Last-Modified/ETag。
- `native/src/engines/ab/part.rs` — 上游 `RangedPart.kt` / `PartSplitSupport.kt`：闭区间分片、`current`/完成判定、盲分片收尾、安全区按 `128*8192` 推进、`howMuchCanRead` 的扩展条件、对半分裂与最小分片阈值。
- `native/src/engines/ghost/runner.rs`（读超时）— 上游 `STREAM_READ_TIMEOUT = 30`：Range 未知长度、单流、Range 已知长度三条读取循环都套 `TimeoutReader`，单次读 30 秒无进展即报错并按原有重试路径退避；reqwest 阻塞版同样只能事后上报，不能中途打断。
- `native/src/engines/ghost/http.rs`（身份头）— 上游 http_pack 1.2.6 `buildClient`：`client_identity()` 计算有效 UA 与过滤后的头。显式 `userAgent` 覆盖浏览器头并删除 UA/`sec-ch-ua`；`auto` 且未指定 UA 时沿用来源请求头 UA；`raw` 全量透传；指定具体指纹时不透传浏览器 UA。`request_headers()` 只再附加 `accept-encoding: identity` 与 Range，和 1.2.6 的 probe/Step 请求一致。
- `native/src/engines/gopeed/resolve.rs` — 上游 `Resolve`：无 Range 首请求、200/206 校验、Content-Length/Content-Range 取值、`sizeKnown`/`sequentialSizeUnknown`、If-Range、文件名、`reuseResolveBody`、`rangePending`；响应体保留给 Start；重试复用 `RetryPolicy`，响应头超时用独立线程 + 30 秒等待实现（body 不受总超时影响）。
- `native/src/engines/gopeed/start.rs` — 上游 `Start`：Range 可用时转 `range::start_ranges`，否则走整文件顺序流（优先消费 Resolve 保留的响应体、一次性 URL 路径；读失败按 `maxRetries` 从 0 重开并截断；64KiB 缓冲、原子进度、短响应判 `incomplete HTTP response`、未知长度按 EOF 收尾）。重试请求沿用 `meta.Req` 的方法/头/体。
- `native/src/engines/gopeed/range.rs` — 上游 `downloadLoop`/`startResolveDownload`/`expandConnections`/`startWorker`/`runConnection`/`downloadChunkOnce` 的 Range 主路径：开放式首请求 `bytes=start-` 从 Content-Range 探明总长、闭区间 206 逐片校验、慢启动 1→2→4 扩连（每批从剩余量最大的分片右半切出，切不动进稳态）、分片下完再按 3s/512KB 阈值窃取他人剩余工作的一半、分片被切走后按最新边界截断写入、`200 OK` 仅在「唯一主连接」时降级为整份顺序流并从 0 重写、线性退避可取消；Resolve 预取复用、连接 Stats、进程内 If-Range、单次读超时已接入。**尚未接：跨进程 `.gopeed` 续传探测、暂停/恢复、Resolve 与首个 Range 的重叠接管。**
- `native/src/engines/timeout_reader.rs` — 上游 `timeout_reader.go`（Gopeed 15s、Ghost 30s 共用）：一次 `Read` 超过阈值无进展即报 `read timeout`，计时只覆盖 `Read` 内部、调用方空闲不计；超时后后续读取保持失败，可选取消标志通知上层。reqwest 阻塞版无法外部打断已阻塞的读，等价上游 `cancel == nil` 降级。
- `native/src/engines/gopeed/range.rs`（If-Range）— 上游 `rangeValidatorPinned`/`resolveFallback` 分支：`start_offset > 0` 且 Resolve 拿到 ETag/Last-Modified 时，所有 Range 请求带 `If-Range`；服务器返回 200 即视为资源变化，走单流降级从 0 重写，避免把新旧版本字节拼在一起。跨进程续传仍需 `.gopeed` 元数据。
- `native/src/engines/gopeed/start.rs`（Stats）— 上游 `Stats()`/`averageConnectionTotal`：`Progress` 记录每连接已下载、重试次数、完成/失败，`stats()` 按当前连接数把总长上取整均分，终态未失败连接标完成；无正式连接但 Resolve 预取有字节时合成一条聚合连接，预取覆盖全文件时按总长显示。
- `native/src/engines/gopeed/prefetch.rs` — 上游 `asyncPrefetch`/`stopPrefetchAndCopyData`：Resolve 拿到响应头后由后台线程把响应体写临时文件；Start 时停止并拷到目标文件开头，返回 `resolveDataPos`，Range 连接从该偏移开始（`range::start_ranges_at`），跳过重复请求前缀。
- `native/src/engines/gopeed/start.rs`（时间回写）— 上游 `downloadLoop` 的 defer：`UseServerCtime` 且响应带 `Last-Modified` 时，用 `filetime` 把服务器时间写回目标文件的修改时间；顺序流与 Range 路径都在返回前执行，成功失败一致。
- `native/src/engines/gopeed/checksum.rs` — 上游 `verifyChecksum`：空配置放行、md5/sha1/sha256 白名单、64KiB 读缓冲、大小写折叠比较、`checksum mismatch: expected …, got …` 与不支持算法的文案逐字一致；`StartError::checksum` 标记校验失败且同轮不自动重试（对应上游 `checksumFailed` 下次全量重下）。
- `native/src/lib.rs` 的 `run_gopeed_task` — D 引擎执行层入口：Config 取引擎档案（UA、连接上限）、`Resolve` → `Start`（Range 自动分流）、stop/pause 映射成上游 context 取消、400ms 进度采样回写任务记录、`Progress::set_pacer` 接全局限速；任务名优先、解析文件名补位。

Ghost HTTP 执行层要点：

- 未知长度走 `bytes=pos-` 探测；已知长度首连接用 200 全量响应确认 `Content-Length` 后按 `subworkerCount` 拆分。
- 每块写入前先并入右侧空分片，超过末尾的块只写到当前边界，避免空洞与重复计数。
- `supervise` 每秒把每个分片的 `start/position/end` 按 24 字节小端写回 `.ghd`，同时算瞬时速度与进度。
- 自动加速：5 个速度样本波动 <15% 时先拆 4 次，5 秒后比较 worker/速度增幅决定继续或停用。
- Range 不成立时降级单流；续传范围对不上则清空重下，错误语义与上游一致。
- 尚未覆盖：上游 `tests/http_pack` 差分、BT/eD2k、yt-dlp、浏览器接管。`STREAM_READ_TIMEOUT` 已按 `TimeoutReader` 接入三条读取路径，但 reqwest 阻塞版只能事后上报、不能中途打断。`ftp_pack` 已逐行移植（阻塞线程替代 aioftp/asyncio；FTP 代理桥与阻塞读中途打断仍待补）。`ffmpeg_pack` 已逐行移植（阻塞子进程 + 线程并发读 stdout/stderr 替代 asyncio；配置页与 FFmpeg 二进制自动安装/更新未接）。`m3u8_pack` 的纯清单解析 `manifest.py` 已逐行移植（HLS/DASH/SmoothStreaming/DRM/选择器，29 用例），pack/proxy/task 与 N_m3u8DL-RE 运行时待搬。

下一步：补上游 `tests/http_pack` 差分用例，然后按批次推进 D–M。

## 引擎字母目录

A 永远是内置引擎，排第一；B–L 是 11 个开源上游引擎，M 是 IDM 闭源兼容层。顺序固定，不会因为状态变化重排。

| 字母 | id | 引擎 | 当前 |
|---|---|---|---|
| A | builtin | QW 内置引擎 | 可用，默认 |
| B | mdm | MDM | 近似 HTTP；1:1 排队 |
| C | ghost | Ghost Downloader 3 | HTTP/ZIP/HuggingFace/WrappedLink/FTP/FFmpeg 逐行 1:1；m3u8 清单解析已搬；BT/eD2k 待移植 |
| D | gopeed | Gopeed | HTTP 执行层已接入（Range 分段/单流降级/限速） |
| E | ab | AB Download Manager | HTTP 执行层 1:1；已接统一任务入口，Flutter/定时器待接 |
| F | fluxdown | FluxDown | 近似 HTTP；1:1 排队 |
| G | xdm | XDM | HTTP 模型/预分配/重试/Range 分片读取/任务调度/进度/限速/`.state` 持久化/统一入口 1:1；Flutter 入口与 JDownloader 契约待接 |
| H | jdownloader | JDownloader 2 | 近似 HTTP；1:1 排队 |
| I | motrix | Motrix | 近似 HTTP；1:1 排队 |
| J | persepolis | Persepolis | 近似 HTTP；1:1 排队 |
| K | dlman | DLMan | 近似 HTTP；1:1 排队 |
| L | risuko | Risuko | 任务模型/状态位图/统计/错误码/代理/限速/EngineOptions/RPC路由 1:1；HTTP 执行层（客户端、Range 探测、多分片/单分片/重试/校验、对外 multi/tracked 入口）、URL 运行时入口 `run_risuko_task` 已落；调度器排队与 manager/RPC 未搬 |
| M | idm | IDM 兼容层 | 兼容近似；1:1 只做 `.ef2`/浏览器/队列 |

UI 中黄色“近似”表示可下载 HTTP 直链但还没完成 1:1；绿色“可用”只给逐行移植验收通过的引擎。字母位置永远不变。

## 界面主体与安装器

- 界面主体沿用 QW 安全电脑管家 1.1 的液态玻璃设计系统：`theme.dart`、`glass_shader.dart`、悬浮 Dock、连续曲率圆角、呼吸光、极光背景、按需 16ms 动画时钟。
- 借鉴 12/13 款的功能布局：IDM 的分类/队列/浏览器接管，Gopeed/Motrix 的简洁任务卡，AB 的信息密度，JDownloader 的插件能力标签，Ghost 的分段进度带，MDM 的线程数展示；不另起一套视觉。
- 设置页新增：动画效果逐项开关（不做“预设”）、开机自启动（HKCU Run，Rust 写入）、引擎能力标签、自动更新开关、密码保护。
- 安装/卸载改为管家同款链路：Rust SFX `qw_setup.exe` 在末尾追加 payload.zip + trailer，解压到临时目录后拉起 Flutter 安装向导；不再套 Inno。`QWDownloadManager-Setup.exe` / `QWDownloadManager-Uninstall.exe` 是同一份 Flutter 二进制按文件名分流；复制、推荐目录、快捷方式、注册表、卸载清理由 `native/src/installer.rs` 执行。

安装器 Rust 入口：

- `qw_recommend_install_dir` — NVMe > SSD > HDD，同档非系统盘、剩余空间大的优先。
- `qw_install_precheck` — 检查主程序、Flutter 运行库、核心 DLL、data 目录。
- `qw_install_run` — 复制、快捷方式、自启动、卸载登记、覆盖升级。
- `qw_uninstall_run` — 结束占用进程、删目录/配置/快捷方式/注册表，必要时登记下次登录清理。
- `qw_ensure_elevated` — 安装、卸载都按需 UAC 提权，默认管理员权限。
- `qw_install_progress` — Flutter 每 120ms 轮询复制进度。
