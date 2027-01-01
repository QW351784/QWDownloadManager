# 云析（YunX）合入说明

本轮把云析 **YunX-Unified**（Android / Windows Compose Desktop / GitHub 浏览器扩展三端融合工程，AGPL-3.0-or-later）的核心能力合入 QWDownloadManager（Rust `native/` 引擎 + Flutter `app/` 桌面端）。合入方式与既有引擎一致：**纯逻辑层逐行 1:1 移植到 Rust，命名/存储/字段/边界条件对齐上游 Kotlin 实现，上游版权保留，Flutter 界面由 QW 自带设计系统承载**。

- 上游工程：`YunX-Unified`（三端融合版 v6；远端 <https://github.com/QW351784/YunX-Unified>）
- 上游版权：Copyright (C) 2026 CYQawa, tidain, YunX contributors
- 许可证：AGPL-3.0-or-later（与 QW 兼容，QW 侧新增文件头注明了来源与版权）
- 许可证标识：AGPL-3.0-or-later
- 合入日期：2027-01-02

## 合入清单（已落地）

### Rust 层 `native/src/yunx/`

| 文件 | 对应上游 | 内容 |
| --- | --- | --- |
| `detect.rs` | `parse/InputDetection.kt`、`legacy/data/network/ShareLinkParser.kt`、`legacy/data/network/video/VideoLinkParser.kt`、`C139Kouling.kt`、`XunleiKouling.kt`、`StarSeaApi.looksLikeCommand`、`cloud/LinkTextParser.kt` | 10 个网盘（夸克 / UC / 迅雷 / 百度 / 139 / 123 / 115 / 光鸭 / 蓝奏云优享版 / 蓝奏云）分享链接正则与提取码回退、29 条视频站点规则（抖音 7、小红书 2、快手 4、微博 4、AcFun 1、B 站 3、Pixiv 2、微信公众号 6）、139 口令（全中文/混合）、迅雷口令归一化与判定、星海口令判定、直链文件名/MIME 猜测、`detect` 顺序与 `DetectedInput` JSON |
| `naming.rs` | `naming/FileNameService.kt`、`legacy/data/download/DownloadPathPolicy.kt`、`legacy/util/DownloadFileNames.kt`、`MediaTypeSniffer.kt`、`MediaNaming.kt` | 文件名净化（120 字符、Windows 非法字符/保留名/首尾空格点）、路径净化、重名后缀规范化（`x.apk (1)` → `x (1).apk`、`x.md.txt` → `x.md`）、图片扩展名嗅探、视频合集详细命名（标题 15 字、作者 20 字、`@authorId`、序号补零、本地时区 `%Y%m%d-%H%M`） |
| `download.rs` | `parse/ShareResolutionService.kt`、`download/HttpRangePolicy.kt`、`legacy/util/DigestUtil.kt` | 云析网盘默认目录 fid、按平台/凭证生成请求头（含百度 P2P 判定、Cookie 合并、Guest Cookie）、`Content-Range`/416 `bytes */total` 解析与校验、`Accept-Ranges`、`Content-Disposition` 文件名、重试退避、SHA-256 |
| `store.rs` | `account/AccountStore.kt`、`account/FileAccountStore.kt`、`account/JsonFileSupport.kt`、`history/HistoryRepository.kt`、`history/FileHistoryStore.kt` | 账号表（首个账号自动主账号、更新主账号保留标志、删主账号时由最近更新可用账号接任、`video:<SITE>` 平台键、凭证字段判定）、解析历史（稳定主键 `source|platform|link`、按最近成功时间倒序、200 条上限、搜索/删除/清空）、收藏（预设 8 分类、分类空回退「未分类」、首页置顶标签裁 2 字、`nextId` 递增）、JSON 文件落盘（`<name>.tmp` + 原子改名，损坏文件改名 `.corrupt` 后从空开始） |
| `mod.rs` | `parse/YunXCoreClient.kt`（纯逻辑部分）、`YunXAndroidRuntime.kt` 文件名约定 | 本机数据目录 `<数据库目录>/yunx/`、平台目录、识别/解析（解析时记录历史）、支持度判定、历史/收藏/账号 CRUD JSON 封装、详细命名预览 |

### FFI（`native/src/lib.rs` 末尾「云析（YunX）合入：FFI」段）

`qw_init` 初始化成功后设置 `<数据库目录>/yunx/` 存储目录。新增导出：

- 识别解析：`qw_yunx_catalog`、`qw_yunx_detect`、`qw_yunx_parse`、`qw_yunx_add_download`
- 历史：`qw_yunx_history_list`、`qw_yunx_history_delete`、`qw_yunx_history_clear`
- 收藏：`qw_yunx_bookmarks_list`、`qw_yunx_bookmark_save`、`qw_yunx_bookmark_toggle_pin`、`qw_yunx_bookmark_delete`
- 账号：`qw_yunx_accounts_list`、`qw_yunx_account_save`、`qw_yunx_account_remove`、`qw_yunx_account_set_primary`
- 命名与请求头：`qw_yunx_normalize_name`、`qw_yunx_sanitize_name`、`qw_yunx_download_headers`、`qw_yunx_naming_preview`

`qw_yunx_add_download` 路由规则：

- **直链** → 用当前下载目录/连接数/引擎（或默认 `builtin`）在 QW 任务库建任务并启动；文件名优先用云析探测到的 `fileName`，空则回退 `sanitize_name(url)`。
- **哔哩哔哩视频链接**（含 `b23.tv` / `bili2233.cn` 短链）→ 固定交给 QW `ghost` 引擎（Ghost 解析器链 `bili_pack`，已支持 DASH/高画质与 FFmpeg 合轨）。
- **网盘分享 / 口令 / 其余 7 个视频站点** → 返回 `ok:false` 与中文原因；识别结果、提取码、分享 ID 仍照常返回并写入解析历史（见下方「尚未合入」）。

### Flutter 层

- `app/lib/bridge.dart`：新增 `_YunxAddC/D`、`_Str4C/D` 与 19 个 `qw_yunx_*` 绑定及同名 Dart 方法（`yunxCatalog` / `yunxDetect` / `yunxParse` / `yunxAddDownload` / `yunxHistory*` / `yunxBookmarks*` / `yunxAccounts*` / `yunxNormalizeName` / `yunxSanitizeName` / `yunxDownloadHeaders` / `yunxNamingPreview`）。
- `app/lib/yunx.dart`：新增「云析」页，四个页签：
  - **识别**：粘贴分享文案/链接 → 实时识别（防抖于每次输入）→「识别并解析」展示类别、平台、分享 ID、提取码、链接、文件名、支持度提示；可「添加到下载」「收藏此分享」「复制链接」；页底「下载命名工具」调 Rust `normalize_download_name`/`sanitize_name`。
  - **历史**：关键词搜索（标题/作者/平台/链接）+ 来源筛选（网盘/视频/GitHub）+ 清空；每条可「填回识别框」或删除。
  - **收藏**：按分类筛选（预设 8 类 + 实际分类）；置顶到首页（可设 2 字标签）、复制链接、删除。
  - **账号**：按平台下拉切换；保存昵称 + 凭据（按平台自动写入 `cookie` / `accessToken` / `appToken` 字段）、备注；设为主账号、删除；凭据列表脱敏显示。
- `app/lib/pages.dart`：`MainShell` 的 `PageView` 与 `QwDock` 从 4 页扩为 5 页——「下载 / 云析 / 已完成 / 设置 / 关于」，`TickerMode` 索引同步。

## 尚未合入（如实说明，后续批次）

1. **8 个视频平台网络解析器**（抖音、小红书、快手、微博、AcFun、B 站、Pixiv、微信公众号，YunX 侧约 3.5k 行）：目前仅哔哩哔哩经 QW Ghost `bili_pack` 可下载；其他站点只做识别 + 历史记录。
2. **10 个网盘 Provider / API 实现**（约 9k 行）：YunX 原版 `CloudProviderRegistry` 本身为空注册表（Provider 未在 v6 交付），因此没有任何平台能解析出真实直链；`download.rs` 里的请求头/默认 fid 已就绪，后续接入 Provider 后即可建 QW 任务。
3. **口令联网换取**（139 口令、迅雷口令、星海口令）：只做本地判定，不发网络请求。
4. **云析其余模块**：上传、在线预览、设置/主题/多语言/诊断/公告、存储迁移、引导页、`AuthBackupPort`/`LegacyAccountSink`/`LegacyCrypto`、GitHub 扩展安装器、Android 工程壳。QW 自身已有设置/主题与扩展体系，不再重复搬运。

## 与 YunX 原版的已知差异

- 存储层：YunX 为 Kotlin 协程 + Android 文件存储；QW 用同步 `std::fs` + `serde_json`，字段名/文件名/排序/上限/损坏隔离语义保持一致。并发访问由 Flutter 端串行调用 FFI（UI isolate）保证。
- 历史去重：`HistoryEntry.stable_id` 以小写 `sourceType|platform|link.trim()` 计算，与上游一致。
- 命名：`normalize_download_name("x.md (1).txt")` 上游原样返回，本实现同样不改写。

## 验证

- 本地 `cargo check --manifest-path native/Cargo.toml --lib --tests --offline`：0 error（2027-01-02）。
- 本地 `cargo test --manifest-path native/Cargo.toml --lib yunx --offline`（共 27 项）：`detect` 7 项、`naming` 5 项、`download` 4 项、`store` 8 项、`mod` 3 项，**27 passed / 0 failed**（2318 filtered out，0.74s）。
- 本地 `dart analyze lib/bridge.dart lib/yunx.dart lib/pages.dart`：0 error（仅剩仓库原有的未使用 typedef 等 warning/info）。
- 全量测试与 Windows 构建由 GitHub Actions `main` 分支工作流执行（Windows 环境）。

## 参考

- 云析合入前基础版本：QWDownloadManager `4f79496`（`docs: correct Motrix magnet lifecycle test count and module list [skip ci]`）。
- 上游融合工程源码包：`YunX-Unified-五路全量合并源码包-v6.zip`（Kotlin 2.1.0 / Gradle 9.0.0 / JDK 17 / Compose）。
