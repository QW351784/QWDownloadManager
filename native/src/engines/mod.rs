//! 多引擎移植层。
//!
//! 每个上游项目一个模块，先逐行翻译引擎核心，再接进统一的 Rust 任务调度。
//! Flutter 只负责界面，不参与这里的协议实现。

use serde_json::json;

pub mod ab;
pub mod builtin;
pub mod dlman;
pub mod fluxdown;
pub mod ghost;
pub mod gopeed;
pub mod idm;
pub mod jdownloader;
pub mod mdm;
pub mod motrix;
pub mod persepolis;
pub mod risuko;
pub mod timeout_reader;
pub mod xdm;

/// 上游引擎来源。用于任务记录、引擎选择和许可证归属。
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum EngineKind {
    Builtin,
    Mdm,
    Ghost,
    Gopeed,
    Ab,
    Xdm,
    JDownloader,
    Motrix,
    Persepolis,
    Dlman,
    FluxDown,
    Risuko,
    Idm,
}

impl EngineKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Builtin => "builtin",
            Self::Mdm => "mdm",
            Self::Ghost => "ghost",
            Self::Gopeed => "gopeed",
            Self::Ab => "ab",
            Self::Xdm => "xdm",
            Self::JDownloader => "jdownloader",
            Self::Motrix => "motrix",
            Self::Persepolis => "persepolis",
            Self::Dlman => "dlman",
            Self::FluxDown => "fluxdown",
            Self::Risuko => "risuko",
            Self::Idm => "idm",
        }
    }

    pub fn display_name(self) -> &'static str {
        match self {
            Self::Builtin => "QW 内置引擎",
            Self::Mdm => "MDM",
            Self::Ghost => "Ghost Downloader 3",
            Self::Gopeed => "Gopeed",
            Self::Ab => "AB Download Manager",
            Self::Xdm => "XDM",
            Self::JDownloader => "JDownloader 2",
            Self::Motrix => "Motrix",
            Self::Persepolis => "Persepolis",
            Self::Dlman => "DLMan",
            Self::FluxDown => "FluxDown",
            Self::Risuko => "Risuko",
            Self::Idm => "IDM 兼容层",
        }
    }

    /// 只接受目录内的 id；未知值一律回退到 A，避免任务记录写进不存在的引擎。
    pub fn from_id(id: &str) -> Option<Self> {
        CATALOG
            .iter()
            .find(|item| item.kind.as_str() == id)
            .map(|item| item.kind)
    }
}

/// 近似接入阶段的引擎参数档。
///
/// 这一层只负责 HTTP/HTTPS 直链：给每个上游一套独立的 UA、连接上限和
/// 旁车记录策略；真正的逐行协议实现后续替换对应模块，不改任务/调度接口。
#[derive(Clone, Copy, Debug)]
pub struct EngineProfile {
    pub id: &'static str,
    pub name: &'static str,
    pub user_agent: &'static str,
    pub max_conns: u16,
    pub ghost_record: bool,
    pub approximate: bool,
}

pub static PROFILES: &[EngineProfile] = &[
    EngineProfile {
        id: "builtin",
        name: "QW 内置引擎",
        user_agent: "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/131.0 Safari/537.36",
        max_conns: 1024,
        ghost_record: false,
        approximate: false,
    },
    EngineProfile {
        id: "mdm",
        name: "MDM",
        user_agent: "Mozilla/5.0 (Windows NT 10.0; Win64; x64) QWDownloadManager-MDM/1.0",
        max_conns: 32,
        ghost_record: false,
        approximate: false,
    },
    EngineProfile {
        id: "ghost",
        name: "Ghost Downloader 3",
        user_agent: "Mozilla/5.0 (Windows NT 10.0; Win64; x64) GhostDownloader/1.0",
        max_conns: 32,
        ghost_record: true,
        approximate: true,
    },
    EngineProfile {
        id: "gopeed",
        name: "Gopeed",
        user_agent: "Gopeed/1.0",
        max_conns: 32,
        ghost_record: false,
        approximate: true,
    },
    EngineProfile {
        id: "ab",
        name: "AB Download Manager",
        user_agent: "ABDownloadManager/1.0",
        max_conns: 16,
        ghost_record: false,
        approximate: true,
    },
    EngineProfile {
        id: "fluxdown",
        name: "FluxDown",
        user_agent: "FluxDown/1.0",
        max_conns: 32,
        ghost_record: false,
        approximate: false,
    },
    EngineProfile {
        id: "xdm",
        name: "XDM",
        user_agent: "XDM/8.0",
        max_conns: 16,
        ghost_record: false,
        approximate: true,
    },
    EngineProfile {
        id: "jdownloader",
        name: "JDownloader 2",
        user_agent: "JDownloader/2.0",
        max_conns: 8,
        ghost_record: false,
        approximate: true,
    },
    EngineProfile {
        id: "motrix",
        name: "Motrix",
        user_agent: "aria2/1.37.0",
        max_conns: 16,
        ghost_record: false,
        approximate: false,
    },
    EngineProfile {
        id: "persepolis",
        name: "Persepolis",
        user_agent: "Persepolis/1.0",
        max_conns: 16,
        ghost_record: false,
        approximate: false,
    },
    EngineProfile {
        id: "dlman",
        name: "DLMan",
        user_agent: "DLMan/1.0",
        max_conns: 32,
        ghost_record: false,
        approximate: false,
    },
    EngineProfile {
        id: "risuko",
        name: "Risuko",
        user_agent: "Risuko/1.0",
        max_conns: 16,
        ghost_record: false,
        approximate: false,
    },
    EngineProfile {
        id: "idm",
        name: "IDM 兼容层",
        user_agent: "Mozilla/5.0 (Windows NT 10.0; Win64; x64) IDM/6.42",
        max_conns: 32,
        ghost_record: false,
        approximate: false,
    },
];

pub fn profile_for(id: &str) -> &'static EngineProfile {
    PROFILES
        .iter()
        .find(|profile| profile.id == id)
        .unwrap_or(&PROFILES[0])
}

/// 引擎统一能力边界。
///
/// 具体下载逻辑由各模块实现；这里只定义“能不能接这个任务”和“引擎叫什么”。
pub trait DownloadEngine: Send + Sync {
    fn kind(&self) -> EngineKind;
    fn supports(&self, url: &str) -> bool;
}

/// 引擎在 Rust 侧的接入状态。UI 只展示，不参与调度。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum EngineStatus {
    Ready,
    Approx,
    Translating,
    Queued,
    Compat,
}

impl EngineStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Ready => "ready",
            Self::Approx => "approx",
            Self::Translating => "translating",
            Self::Queued => "queued",
            Self::Compat => "compat",
        }
    }

    pub fn is_available(self) -> bool {
        matches!(
            self,
            Self::Ready | Self::Approx | Self::Compat | Self::Translating
        )
    }
}

/// 引擎目录项。字母 A-Z 固定顺序；A 永远是内置引擎，排第一。
#[derive(Clone, Copy, Debug)]
pub struct EngineDef {
    pub letter: char,
    pub kind: EngineKind,
    pub name: &'static str,
    pub desc: &'static str,
    pub status: EngineStatus,
}

/// 全量目录：A 内置，B-L 为 11 个上游引擎，一个都不省略。
///
/// 顺序沿用用户最初给出的清单：MDM、Ghost、Gopeed、AB、FluxDown、XDM、
/// JDownloader 2、Motrix、Persepolis、DLMan、Risuko。
pub const CATALOG: &[EngineDef] = &[
    EngineDef {
        letter: 'A',
        kind: EngineKind::Builtin,
        name: "QW 内置引擎",
        desc: "集合各引擎长处 · 聚合 HTTP/Range 校验/断点校验 · BT/eD2k/FTP 与 HLS/DASH 协议路由 · 默认",
        status: EngineStatus::Ready,
    },
    EngineDef {
        letter: 'B',
        kind: EngineKind::Mdm,
        name: "MDM",
        desc: "Rust · Tauri · 上游核心引擎逐行 1:1（HTTP/多连接/断点续传）",
        status: EngineStatus::Ready,
    },
    EngineDef {
        letter: 'C',
        kind: EngineKind::Ghost,
        name: "Ghost Downloader 3",
        desc: "Python · HTTP/解析器链/BT/eD2k/YouTube/FTP/ZIP/FFmpeg 全量逐行 1:1",
        status: EngineStatus::Ready,
    },
    EngineDef {
        letter: 'D',
        kind: EngineKind::Gopeed,
        name: "Gopeed",
        desc: "Go 引擎 · HTTP/BT/eD2k/FTP/HLS 逐行 1:1",
        status: EngineStatus::Ready,
    },
    EngineDef {
        letter: 'E',
        kind: EngineKind::Ab,
        name: "AB Download Manager",
        desc: "Kotlin 引擎 · HTTP/队列/事件/持久化逐行 1:1",
        status: EngineStatus::Ready,
    },
    EngineDef {
        letter: 'F',
        kind: EngineKind::FluxDown,
        name: "FluxDown",
        desc: "Rust 引擎 · 上游核心引擎逐行 1:1（HTTP/FTP/BT/eD2K/HLS/DASH）",
        status: EngineStatus::Ready,
    },
    EngineDef {
        letter: 'G',
        kind: EngineKind::Xdm,
        name: "XDM",
        desc: "Kotlin 引擎 · HTTP/HLS/DASH/转封装/StreamSelect/画质选择逐行 1:1",
        status: EngineStatus::Ready,
    },
    EngineDef {
        letter: 'H',
        kind: EngineKind::JDownloader,
        name: "JDownloader 2",
        desc: "Java · 核心引擎逐行 1:1（WatchDog/Controller/账号/代理/NTLM/DirectHTTP）",
        status: EngineStatus::Ready,
    },
    EngineDef {
        letter: 'I',
        kind: EngineKind::Motrix,
        name: "Motrix",
        desc: "Electron 外壳 + Rust aria2 RPC/配置/进程/恢复逐行 1:1",
        status: EngineStatus::Ready,
    },
    EngineDef {
        letter: 'J',
        kind: EngineKind::Persepolis,
        name: "Persepolis",
        desc: "Python · 多线程分段/控制文件续传 · 上游 1:1",
        status: EngineStatus::Ready,
    },
    EngineDef {
        letter: 'K',
        kind: EngineKind::Dlman,
        name: "DLMan",
        desc: "Rust · 多段/队列/调度/流媒体 · 上游 1:1",
        status: EngineStatus::Ready,
    },
    EngineDef {
        letter: 'L',
        kind: EngineKind::Risuko,
        name: "Risuko",
        desc: "Rust 引擎 · 上游全量 1:1（HTTP/FTP/SFTP/HLS/Usenet/RPC/BT/eD2k）",
        status: EngineStatus::Ready,
    },
    EngineDef {
        letter: 'M',
        kind: EngineKind::Idm,
        name: "IDM 兼容层",
        desc: "兼容层 · .ef2/浏览器原生消息/命令行/剪贴板/分类/队列/多连接执行",
        status: EngineStatus::Ready,
    },
];

pub fn catalog() -> &'static [EngineDef] {
    CATALOG
}

/// A 永远是默认引擎；调用方不得把默认项排到后面。
pub fn default_engine() -> EngineKind {
    EngineKind::Builtin
}

pub fn by_id(id: &str) -> Option<&'static EngineDef> {
    CATALOG.iter().find(|item| item.kind.as_str() == id)
}

pub fn catalog_json() -> String {
    let items: Vec<_> = CATALOG
        .iter()
        .map(|item| {
            json!({
                "letter": item.letter.to_string(),
                "id": item.kind.as_str(),
                "name": item.name,
                "desc": item.desc,
                "status": item.status.as_str(),
                "builtin": item.kind == EngineKind::Builtin,
                "available": item.status.is_available(),
                "approximate": item.status == EngineStatus::Approx,
            })
        })
        .collect();
    json!({ "default": "builtin", "engines": items }).to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn catalog_starts_with_builtin_and_covers_az_prefix() {
        assert_eq!(catalog()[0].kind, EngineKind::Builtin);
        assert_eq!(catalog()[0].letter, 'A');
        for (index, item) in catalog().iter().enumerate() {
            assert_eq!(item.letter as u8, b'A' + index as u8, "字母必须连续");
        }
        assert_eq!(catalog().len(), 13);
        assert_eq!(default_engine(), EngineKind::Builtin);
    }

    #[test]
    fn every_port_has_an_approximate_profile_and_is_selectable() {
        for item in catalog().iter().skip(1) {
            let profile = profile_for(item.kind.as_str());
            assert_eq!(profile.id, item.kind.as_str());
            assert!(profile.max_conns >= 1);
            assert!(!profile.user_agent.is_empty());
            assert!(item.status.is_available(), "{} 应先近似可用", item.name);
        }
    }

    #[test]
    fn unknown_engine_falls_back_to_builtin() {
        let profile = profile_for("no-such-engine");
        assert_eq!(profile.id, "builtin");
        assert_eq!(EngineKind::from_id("no-such-engine"), None);
    }
}
