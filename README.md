# QW 多线程下载管理器

> QW Download Manager 1.0 — Rust 引擎 + Flutter 桌面。
> 把开源下载器真正好用的部分合成一个，界面沿用 QW 安全电脑管家那套云母 / 液态玻璃设计。

![status](https://img.shields.io/badge/build-GitHub%20Actions-2F7BFF)
![engine](https://img.shields.io/badge/engine-Rust%201.0-000000)
![ui](https://img.shields.io/badge/UI-Flutter-46B5F5)
![license](https://img.shields.io/badge/license-AGPL--3.0-1FAF62)

## 它解决什么问题

IDM 的更新几乎全在视频嗅探、TS 拼接、MKV 复用、403 修复上，核心分段引擎多年没动；而速度与协议能力的第一梯队其实在开源侧：

| 来源 | 拿过来的能力 |
|---|---|
| FluxDown | Rust 引擎、工作窃取式动态分段、MCP 工具面 |
| Ghost Downloader 3 | 抗劣化连接、免合并写盘、TLS 指纹思路 |
| Gopeed | 全平台抽象、REST/扩展生态 |
| AB Download Manager | 现代队列与任务卡片信息密度 |
| MDM | 多连接上限、IDM `.ef2` 列表兼容方向 |
| XDM | 浏览器接管与右键菜单 |
| JDownloader 2 | 网盘容器（1.1 规划） |
| Motrix | 简洁桌面体验 |
| DLMan / Risuko | 队列与轻量交互参考 |

## 1.0 已实现

- **Rust 核心**：HTTP/HTTPS 直链、1–1024 线程（默认 8）、动态分段、断点续传、全局限速、SQLite 任务库、本地 REST API（`127.0.0.1:18765`）、MCP 服务（`qwget_mcp.exe`）。
- **Flutter 桌面**：真 Mica / Acrylic、液态玻璃、连续曲率柔边、边缘折射、光追高光、水纹、呼吸光、极光背景、悬浮 Dock、分段进度带。
- **视频任务**：调用 yt-dlp，安装包内置最新 `yt-dlp.exe`。
- **浏览器扩展**：右键“使用 QW 下载”、弹窗接管当前页、可选自动接管浏览器原生下载。
- **云析（YunX 合入）**：第 5 个页签「云析」——粘贴分享文案/链接识别 10 网盘与 8 视频站点，管理解析历史、收藏与平台账号；直链与哔哩哔哩链接可直接进 QW 下载队列（其余站点/网盘 Provider 待后续批次，见 `docs/YUNX_MERGE.md`）。
- **安装卸载**：Rust SFX 单文件（不套 Inno）；解压后由 Rust + Flutter 安装向导执行，自动推荐 NVMe/SSD/非系统盘位置，写入开始菜单、桌面快捷方式、开机自启动和卸载登记；安装、卸载默认管理员权限。
- **云端构建**：GitHub Actions `windows-latest` 直接产出 EXE、安装包、扩展包。

## 引擎接入状态

A 是默认 QW 内置引擎；C Ghost 的 HTTP 执行层已按上游逐行接入，其余 B、D–M 仍接统一 HTTP/HTTPS 近似核心，可在设置页切换。近似层只保证直链下载、断点、限速和分段，**不等于 1:1 移植完成**；逐行替换和差分测试进度见 `docs/RUST_PORT.md`。每个入口的字母位置固定，不会因为状态变化重排。

## 安装

下载 [Releases](../../releases) 里的：

1. `QWDownloadManager-Setup-1.1.0.exe` — 安装版，带开始菜单 / 桌面快捷方式；
2. `QWDownloadManager-1.1.0-extension.zip` — 浏览器扩展（Chrome / Edge 开发者模式加载）。

> 需要 Windows 10/11 x64。安装包已带 VC++ 运行库与 yt-dlp，无需另装环境。

## 浏览器扩展

1. 打开 `chrome://extensions`（Edge 是 `edge://extensions`）；
2. 打开“开发者模式”，点“加载已解压的扩展程序”，选择解压后的 `extension` 目录；
3. 保持 QW 下载器运行，右键链接即可“使用 QW 多线程下载”；
4. 弹窗里可打开“自动接管浏览器下载”，之后浏览器下载会自动转给 QW。

## MCP

`qwget_mcp.exe` 是一个 stdio MCP 服务，暴露 `qw_list` / `qw_add` / `qw_pause` / `qw_resume`。`qw_add` 支持 `engine` 参数（`builtin`、`ghost`、`gopeed`、`ab`、`idm` 等），用于指定由哪个入口接任务。任何 MCP 客户端都可接入，让 AI 直接安排下载任务。需要 QW 主程序处于运行状态（REST 服务在 18765）。

## 从源码构建

```powershell
# 需要 Rust stable、Flutter stable
git clone https://github.com/QW351784/QWDownloadManager.git
cd QWDownloadManager
pwsh -File scripts/build_windows.ps1
```

产物在 `dist/`。正常提交只需 push，Actions 会自动构建。

## 目录

```
app/                 Flutter 桌面端（lib/theme.dart 为管家设计系统移植）
native/              Rust 引擎（lib.rs 核心，bin/qwget_mcp.rs MCP 服务）
extension/           MV3 浏览器扩展
installer/           旧 Inno 脚本（已不再参与构建）
scripts/             Windows 构建脚本
.github/workflows/   云端构建
```

## 路线

- **1.0**：HTTP 多线程、视频、浏览器接管、MCP、Rust SFX 安装包；B–M 近似 HTTP 核心可切换。
- **1.1**（当前）：Ghost HTTP 执行层已 1:1 接入（`engines/ghost/runner.rs`）；本版先发这个能力。1.2 起按批次替换 Gopeed / AB / XDM / FluxDown / MDM 等 HTTP 核心；FTP / BT / eD2k、网盘容器、IDM `.ef2` 导入、计划任务与关机下载。
- **1.2**：整站抓取、镜像加速、局域网 NAS 推送。
- **云析合入**：输入识别、命名、请求头策略、历史/收藏/账号存储已从 YunX-Unified 逐行移植到 Rust 并接入 Flutter「云析」页；网盘 Provider 与其余视频站点解析器按批次补齐（`docs/YUNX_MERGE.md`）。

## License

AGPL-3.0。逐行移植的第三方源码与许可证见 `THIRD_PARTY_NOTICES.md`。
