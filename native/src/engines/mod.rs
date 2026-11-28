//! 多引擎移植层。
//!
//! 每个上游项目一个模块，先逐行翻译引擎核心，再接进统一的 Rust 任务调度。
//! Flutter 只负责界面，不参与这里的协议实现。

pub mod ghost;

/// 上游引擎来源。用于任务记录、引擎选择和许可证归属。
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum EngineKind {
    Builtin,
    Ghost,
    Gopeed,
    Ab,
    Xdm,
    JDownloader,
    Motrix,
    Persepolis,
}

impl EngineKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Builtin => "builtin",
            Self::Ghost => "ghost",
            Self::Gopeed => "gopeed",
            Self::Ab => "ab",
            Self::Xdm => "xdm",
            Self::JDownloader => "jdownloader",
            Self::Motrix => "motrix",
            Self::Persepolis => "persepolis",
        }
    }

    pub fn display_name(self) -> &'static str {
        match self {
            Self::Builtin => "QW 内置引擎",
            Self::Ghost => "Ghost Downloader 3",
            Self::Gopeed => "Gopeed",
            Self::Ab => "AB Download Manager",
            Self::Xdm => "XDM",
            Self::JDownloader => "JDownloader 2",
            Self::Motrix => "Motrix",
            Self::Persepolis => "Persepolis",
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
