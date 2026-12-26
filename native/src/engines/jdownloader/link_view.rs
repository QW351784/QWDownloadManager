//! 逐行移植自 JDownloader 2 `src/org/jdownloader/controlling/DownloadLinkView.java`、
//! `DefaultDownloadLinkViewImpl.java`、`src/org/jdownloader/settings/UrlDisplayType.java` 与
//! `LinkTreeUtils.getUrlByType` 的显示视图纯逻辑。
//! 上游 Copyright (C) 2009 JD-Team support@jdownloader.org（GPL-3.0，按 AGPL-3.0-or-later 兼容移植）。
//! 未移植：`setLink`（Rust 以借用构造替代）、`getSpeedBps` 的 `SingleDownloadController` 速度源
//! （无控制器时上游同样返回 0）、`CFG_GENERAL.URL_ORDER` JsonConfig 持久化/事件监听与
//! `getDisplayUrl` 的配置初始顺序加载（默认顺序与 `UrlDisplayType` 声明顺序一致，可经
//! `with_display_order` 注入）。

use super::contract::DownloadLink;
use super::url_protection::UrlProtection;

/// 对应 `org.jdownloader.settings.UrlDisplayType`（声明顺序即上游默认显示顺序）。
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum UrlDisplayType {
    Custom,
    Referrer,
    Origin,
    Container,
    Content,
}

impl UrlDisplayType {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Custom => "CUSTOM",
            Self::Referrer => "REFERRER",
            Self::Origin => "ORIGIN",
            Self::Container => "CONTAINER",
            Self::Content => "CONTENT",
        }
    }

    /// 对应上游枚举声明顺序的默认显示顺序（`UrlDisplayType.values()`）。
    pub const fn default_order() -> [Self; 5] {
        [
            Self::Custom,
            Self::Referrer,
            Self::Origin,
            Self::Container,
            Self::Content,
        ]
    }
}

/// 对应 `LinkTreeUtils.getUrlByType(UrlDisplayType, AbstractNode)` 的 DownloadLink 分支。
pub fn get_url_by_type(link: &DownloadLink, display_type: UrlDisplayType) -> Option<String> {
    match display_type {
        UrlDisplayType::Custom => link.get_custom_url().map(str::to_string),
        UrlDisplayType::Referrer => link.get_referrer_url().map(str::to_string),
        UrlDisplayType::Container => link.get_container_url().map(str::to_string),
        UrlDisplayType::Origin => link.get_origin_url().map(str::to_string),
        UrlDisplayType::Content => match link.get_url_protection() {
            UrlProtection::Unset => link
                .get_content_url()
                .map(str::to_string)
                .or_else(|| Some(link.get_plugin_pattern_matcher().to_string())),
            _ => None,
        },
    }
}

/// 对应 `DefaultDownloadLinkViewImpl.getDisplayUrl()` 的顺序遍历：
/// 依次取 `get_url_by_type`，跳过 null/空串，返回第一个非空结果。
pub fn get_display_url_with_order(
    link: &DownloadLink,
    display_order: &[UrlDisplayType],
) -> Option<String> {
    for display_type in display_order {
        if let Some(url) = get_url_by_type(link, *display_type) {
            if !url.is_empty() {
                return Some(url);
            }
        }
    }
    None
}

/// 对应 `DownloadLinkView` 接口。
pub trait DownloadLinkView {
    fn get_bytes_loaded(&self) -> i64;
    fn get_speed_bps(&self) -> i64;
    fn get_chunks_progress(&self) -> Option<Vec<i64>>;
    fn get_bytes_total_estimated(&self) -> i64;
    fn get_bytes_total(&self) -> i64;
    fn get_bytes_total_verified(&self) -> i64;
    fn get_download_time(&self) -> i64;
    fn get_display_name(&self) -> String;
    fn get_display_url(&self) -> Option<String>;
}

/// 对应 `DefaultDownloadLinkViewImpl`：借用 `DownloadLink` 的只读视图。
#[derive(Clone, Debug)]
pub struct DefaultDownloadLinkView<'a> {
    link: &'a DownloadLink,
    display_order: Vec<UrlDisplayType>,
}

impl<'a> DefaultDownloadLinkView<'a> {
    pub fn new(link: &'a DownloadLink) -> Self {
        Self {
            link,
            display_order: UrlDisplayType::default_order().to_vec(),
        }
    }

    pub fn with_display_order(mut self, display_order: Vec<UrlDisplayType>) -> Self {
        self.display_order = display_order;
        self
    }

    /// 对应 `DefaultDownloadLinkViewImpl.link`（上游经 `setLink` 绑定）。
    pub fn get_link(&self) -> &'a DownloadLink {
        self.link
    }

    pub fn get_display_order(&self) -> &[UrlDisplayType] {
        &self.display_order
    }
}

impl DownloadLinkView for DefaultDownloadLinkView<'_> {
    fn get_bytes_loaded(&self) -> i64 {
        self.link.get_download_current()
    }

    /// 上游读取 `SingleDownloadController` 的实时速度；Rust 侧控制器未建模，
    /// 与上游无控制器分支一致返回 0。
    fn get_speed_bps(&self) -> i64 {
        0
    }

    fn get_chunks_progress(&self) -> Option<Vec<i64>> {
        self.link.get_chunks_progress().map(<[i64]>::to_vec)
    }

    fn get_bytes_total_estimated(&self) -> i64 {
        self.link.get_download_size()
    }

    fn get_bytes_total(&self) -> i64 {
        self.link.get_known_download_size()
    }

    fn get_bytes_total_verified(&self) -> i64 {
        self.link.get_verified_file_size()
    }

    fn get_download_time(&self) -> i64 {
        self.link.get_download_time()
    }

    fn get_display_name(&self) -> String {
        self.link.get_name()
    }

    fn get_display_url(&self) -> Option<String> {
        get_display_url_with_order(self.link, &self.display_order)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engines::jdownloader::contract::URL_CUSTOM;

    fn link() -> DownloadLink {
        DownloadLink::new(
            "movie.mp4",
            "https://example.test/files/movie.mp4",
            "example.test",
        )
    }

    #[test]
    fn default_view_mirrors_download_link_fields() {
        let mut link = link();
        link.set_download_size(1_000);
        link.set_download_current(250);
        assert_eq!(link.get_view().get_bytes_loaded(), 250);
        assert_eq!(link.get_view().get_bytes_total_estimated(), 1_000);
        assert_eq!(link.get_view().get_bytes_total(), 1_000);
        assert_eq!(link.get_view().get_bytes_total_verified(), -1);
        assert_eq!(link.get_view().get_speed_bps(), 0);
        assert_eq!(link.get_view().get_download_time(), 0);
        assert_eq!(link.get_view().get_display_name(), "movie.mp4");
        assert_eq!(link.get_view().get_chunks_progress(), None);
        assert_eq!(link.get_view().get_link().get_host(), "example.test");

        link.set_verified_file_size(1_200);
        assert_eq!(link.get_view().get_bytes_total_estimated(), 1_200);
        assert_eq!(link.get_view().get_bytes_total(), 1_200);
        assert_eq!(link.get_view().get_bytes_total_verified(), 1_200);

        link.set_chunks_progress(Some(vec![10, 20]));
        link.add_download_time(150);
        let view = link.get_view();
        assert_eq!(view.get_chunks_progress(), Some(vec![10, 20]));
        assert_eq!(view.get_download_time(), 150);
        assert_eq!(
            view.get_display_url().as_deref(),
            Some(link.get_plugin_pattern_matcher())
        );
    }

    #[test]
    fn display_url_honors_order_empty_values_and_url_protection() {
        let mut link = link();
        link.set_origin_url(Some("https://origin.test/item"));
        link.set_referrer_url("https://referrer.test/page");
        assert_eq!(
            link.get_view().get_display_url().as_deref(),
            Some("https://referrer.test/page")
        );

        link.set_custom_url_with(None, Some(""));
        assert_eq!(
            link.get_view().get_display_url().as_deref(),
            Some("https://referrer.test/page")
        );
        link.set_custom_url_with(None, Some("https://custom.test/item"));
        assert_eq!(
            link.get_view().get_display_url().as_deref(),
            Some("https://custom.test/item")
        );

        let ordered = link
            .get_view()
            .with_display_order(vec![UrlDisplayType::Origin, UrlDisplayType::Referrer]);
        assert_eq!(
            ordered.get_display_url().as_deref(),
            Some("https://origin.test/item")
        );
        assert_eq!(ordered.get_display_order()[0], UrlDisplayType::Origin);

        // CONTENT：UNSET 时 content 优先，否则回退 pluginPatternMatcher。
        link.set_content_url(Some("https://content.test/item"));
        assert_eq!(
            get_url_by_type(&link, UrlDisplayType::Content).as_deref(),
            Some("https://content.test/item")
        );
        link.set_content_url(None);
        assert_eq!(
            get_url_by_type(&link, UrlDisplayType::Content).as_deref(),
            Some("https://example.test/files/movie.mp4")
        );
        link.set_url_protection(Some(UrlProtection::ProtectedContainer));
        assert_eq!(get_url_by_type(&link, UrlDisplayType::Content), None);
        assert_eq!(
            get_url_by_type(&link, UrlDisplayType::Custom).as_deref(),
            Some("https://custom.test/item")
        );
        assert_eq!(get_url_by_type(&link, UrlDisplayType::Container), None);
        assert_eq!(UrlDisplayType::default_order()[4], UrlDisplayType::Content);
        assert_eq!(UrlDisplayType::Custom.as_str(), "CUSTOM");
        assert_eq!(
            link.get_string_property(URL_CUSTOM, None).as_deref(),
            Some("https://custom.test/item")
        );
    }
}
