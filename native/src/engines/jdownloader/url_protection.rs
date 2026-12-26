//! 逐行移植自 JDownloader 2 `src/org/jdownloader/controlling/UrlProtection.java`。
//! 上游 Copyright (C) 2009 JD-Team support@jdownloader.org（GPL-3.0，按 AGPL-3.0-or-later 兼容移植）。

use super::contract::DownloadLink;

/// 对应 `org.jdownloader.controlling.UrlProtection`。
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum UrlProtection {
    ProtectedContainer,
    ProtectedDecrypter,
    Unset,
}

impl Default for UrlProtection {
    fn default() -> Self {
        Self::Unset
    }
}

impl UrlProtection {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::ProtectedContainer => "PROTECTED_CONTAINER",
            Self::ProtectedDecrypter => "PROTECTED_DECRYPTER",
            Self::Unset => "UNSET",
        }
    }

    /// 对应 `setTo(ArrayList<DownloadLink>)`：逐个写入链接保护状态。
    pub fn set_to(self, links: &mut [DownloadLink]) {
        for link in links {
            link.set_url_protection(Some(self));
        }
    }

    /// 对应 `setTo(DownloadLink)`。
    pub fn set_to_one(self, link: &mut DownloadLink) {
        link.set_url_protection(Some(self));
    }
}
