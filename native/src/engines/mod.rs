//! 多引擎移植层。
//!
//! 每个上游项目一个模块，先逐行翻译引擎核心，再接进统一的 Rust 任务调度。
//! Flutter 只负责界面，不参与这里的协议实现。

use serde_json::json;

pub mod ghost;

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
    Translating,
    Queued,
    Compat,
}

impl EngineStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Ready => "ready",
            Self::Translating => "translating",
            Self::Queued => "queued",
            Self::Compat => "compat",
        }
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
        desc: "Rust 多线程 · 动态分段 · 默认",
        status: EngineStatus::Ready,
    },
    EngineDef {
        letter: 'B',
        kind: EngineKind::Mdm,
        name: "MDM",
        desc: "Rust 引擎 · Tauri 界面",
        status: EngineStatus::Queued,
    },
    EngineDef {
        letter: 'C',
        kind: EngineKind::Ghost,
        name: "Ghost Downloader 3",
        desc: "HTTP/BT/eD2k/FTP · 逐行移植中",
        status: EngineStatus::Translating,
    },
    EngineDef {
        letter: 'D',
        kind: EngineKind::Gopeed,
        name: "Gopeed",
        desc: "Go 引擎 · HTTP/BT/磁力",
        status: EngineStatus::Queued,
    },
    EngineDef {
        letter: 'E',
        kind: EngineKind::Ab,
        name: "AB Download Manager",
        desc: "Kotlin 引擎 · 队列/分段",
        status: EngineStatus::Queued,
    },
    EngineDef {
        letter: 'F',
        kind: EngineKind::FluxDown,
        name: "FluxDown",
        desc: "Rust 引擎 · 多协议/流媒体",
        status: EngineStatus::Queued,
    },
    EngineDef {
        letter: 'G',
        kind: EngineKind::Xdm,
        name: "XDM",
        desc: "Kotlin/Java · 浏览器接管",
        status: EngineStatus::Queued,
    },
    EngineDef {
        letter: 'H',
        kind: EngineKind::JDownloader,
        name: "JDownloader 2",
        desc: "Java · 网盘/插件体系",
        status: EngineStatus::Queued,
    },
    EngineDef {
        letter: 'I',
        kind: EngineKind::Motrix,
        name: "Motrix",
        desc: "Electron 外壳 · aria2 引擎",
        status: EngineStatus::Queued,
    },
    EngineDef {
        letter: 'J',
        kind: EngineKind::Persepolis,
        name: "Persepolis",
        desc: "Python 外壳 · aria2 引擎",
        status: EngineStatus::Queued,
    },
    EngineDef {
        letter: 'K',
        kind: EngineKind::Dlman,
        name: "DLMan",
        desc: "Rust 核心 · Tauri 界面",
        status: EngineStatus::Queued,
    },
    EngineDef {
        letter: 'L',
        kind: EngineKind::Risuko,
        name: "Risuko",
        desc: "Rust 引擎 · BT/eD2k/FTP",
        status: EngineStatus::Queued,
    },
    EngineDef {
        letter: 'M',
        kind: EngineKind::Idm,
        name: "IDM 兼容层",
        desc: "闭源 · .ef2/浏览器接管 · 仅兼容",
        status: EngineStatus::Compat,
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
                "available": item.status == EngineStatus::Ready,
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
}
