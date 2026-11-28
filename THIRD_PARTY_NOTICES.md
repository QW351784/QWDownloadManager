# 第三方说明

本项目是独立实现，没有复制下列项目的源代码；仅在功能设计与交互上参考：

- FluxDown（AGPL-3.0）— Rust 引擎、工作窃取分段、MCP 思路
- Ghost Downloader 3（GPL-3.0）— 抗劣化连接、免合并写盘思路
- Gopeed（GPL-3.0）— 跨平台任务抽象
- AB Download Manager（Apache-2.0）— 队列与卡片信息设计
- MDM（GPL-3.0）— 32 连接、IDM 列表兼容方向
- Xtreme Download Manager（GPL-2.0）— 浏览器接管
- JDownloader 2（GPL-2.0）— 网盘容器
- Motrix（MIT）、Persepolis（GPL-3.0）、DLMan（MIT）、Risuko（MIT）

运行时依赖：

- Rust crates：reqwest、rusqlite、serde、serde_json、arboard、tiny_http（各自 MIT/Apache-2.0）
- Flutter 及插件：flutter_acrylic、window_manager、shared_preferences、path_provider、ffi
- yt-dlp（Unlicense）— 安装包内置，用于视频站点解析
- Inno Setup（修改版自由许可）— 仅用于生成安装包
- Inno Setup 简体中文语言文件 ChineseSimplified.isl（维护者 Zhenghan Yang）

界面字体：Noto Sans SC（SIL Open Font License 1.1）。
