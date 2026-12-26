//! 逐行移植自 JDownloader 2 `src/jd/plugins/PluginForHost.java`：
//! `FILENAME_SOURCE` 六来源文件名回退（CUSTOM→CONNECTION→FINAL→HEADER→URL→PLUGIN）、
//! `FILENAME_SOURCE.setFilename`、`basicLinkCheck` 的大小写入与文件名回退顺序、
//! `checkDownloadableRequest` 的 `completeContentLength > setSizeLargerThan` 规则，以及
//! `handleConnectionErrors`/`throwConnectionExceptions`/`throwFinalConnectionException`
//! 的 HTTP 403/404/429/503 与终态异常映射。
//! 上游 Copyright (C) 2009 JD-Team support@jdownloader.org（GPL-3.0，按 AGPL-3.0-or-later 兼容移植）。
//! 未移植：Browser 打开连接/重定向跟随/断开、HTML 内容判定与 HEAD followConnection 网络动作。

use super::contract::{link_status, DownloadLink, PluginException};
use super::plugin::{
    correct_or_apply_filename_extension, file_name_from_url, get_extension_from_connection,
    get_file_name_from_disposition_header,
};

/// 对应 `PluginForHost.FILENAME_SOURCE`（声明顺序即 `FILENAME_SOURCE.values()` 默认顺序）。
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum FilenameSource {
    Custom,
    Connection,
    Final,
    Header,
    Url,
    Plugin,
}

impl FilenameSource {
    pub const ALL: [Self; 6] = [
        Self::Custom,
        Self::Connection,
        Self::Final,
        Self::Header,
        Self::Url,
        Self::Plugin,
    ];
}

/// `URLConnectionAdapter` 参与文件名/扩展名判定的只读字段子集。
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ConnectionInfo<'a> {
    pub url: Option<&'a str>,
    pub disposition_header: Option<&'a str>,
    pub content_type: Option<&'a str>,
}

impl ConnectionInfo<'_> {
    /// 对应 `Plugin.getExtensionFromConnection(URLConnectionAdapter)`：
    /// disposition filename → MIME → URL 路径回退；返回带点或 MIME 原始值（上游语义）。
    pub fn connection_extension(&self) -> Option<String> {
        let disposition_filename = get_file_name_from_disposition_header(self.disposition_header);
        get_extension_from_connection(disposition_filename.as_deref(), self.content_type, self.url)
    }
}

/// `FILENAME_SOURCE.getFilename` 的入参上下文。
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct FilenameSourceContext<'a> {
    /// `basicLinkCheck(..., customFileName, defaultExtension, ...)` 的 customFileName。
    pub custom_name: Option<&'a str>,
    /// `defaultExtension`：传给 `correctOrApplyFileNameExtension` 的 newExtension。
    pub custom_extension: Option<&'a str>,
    pub connection: Option<ConnectionInfo<'a>>,
    /// 上游 `plugin` 参数是否非 null（`basicLinkCheck` 内为 `this`，恒 true）。
    pub plugin_present: bool,
}

impl FilenameSourceContext<'_> {
    fn connection_extension(&self) -> Option<String> {
        self.connection
            .as_ref()
            .and_then(ConnectionInfo::connection_extension)
    }

    fn correct_if_plugin(&self, filename: Option<String>) -> Option<String> {
        if self.plugin_present {
            correct_or_apply_filename_extension(
                filename.as_deref(),
                self.custom_extension,
                self.connection_extension().as_deref(),
            )
        } else {
            filename
        }
    }
}

/// 对应 `FILENAME_SOURCE.getFilename(Plugin, DownloadLink, String, String, URLConnectionAdapter)`。
pub fn filename_from_source(
    source: FilenameSource,
    link: &DownloadLink,
    context: &FilenameSourceContext<'_>,
) -> Option<String> {
    match source {
        FilenameSource::Custom => {
            context.correct_if_plugin(context.custom_name.map(str::to_string))
        }
        FilenameSource::Connection => {
            let header = filename_from_source(FilenameSource::Header, link, context);
            if header.is_some() {
                return header;
            }
            filename_from_source(FilenameSource::Url, link, context)
        }
        FilenameSource::Final => {
            context.correct_if_plugin(link.get_final_file_name().map(str::to_string))
        }
        FilenameSource::Header => context.connection.and_then(|connection| {
            get_file_name_from_disposition_header(connection.disposition_header)
        }),
        FilenameSource::Url => {
            let url_filename = context
                .connection
                .and_then(|connection| connection.url)
                .and_then(|url| file_name_from_url(url));
            context.correct_if_plugin(url_filename)
        }
        FilenameSource::Plugin => {
            let plugin_name = link.get_name_set_by_plugin();
            let plugin_name = (!plugin_name.is_empty()).then(|| plugin_name.to_string());
            context.correct_if_plugin(plugin_name)
        }
    }
}

/// 对应 `FILENAME_SOURCE.setFilename(Plugin, DownloadLink, String)`：
/// 非 null 时调用 `link.setFinalFileName(filename)` 并返回 true；null 返回 false。
pub fn set_filename_from_source(link: &mut DownloadLink, filename: Option<&str>) -> bool {
    if let Some(filename) = filename {
        link.set_final_file_name(filename);
        true
    } else {
        false
    }
}

/// 对应 `basicLinkCheck` 中按 `fileNameSource` 顺序尝试并写入首个非 null 文件名。
/// 返回是否写入了最终文件名；`sources` 为空时不尝试。
pub fn apply_filename_sources(
    link: &mut DownloadLink,
    context: &FilenameSourceContext<'_>,
    sources: &[FilenameSource],
) -> bool {
    for source in sources {
        let filename = filename_from_source(*source, link, context);
        if set_filename_from_source(link, filename.as_deref()) {
            return true;
        }
    }
    false
}

/// 对应 `basicLinkCheck` 的响应长度写入：`completeContentLength > 0` 时，解码内容清
/// verifiedFileSize(-1) 并写 downloadSize，未解码内容写 verifiedFileSize。
pub fn apply_basic_link_check_size(
    link: &mut DownloadLink,
    complete_content_length: i64,
    is_content_decoded: bool,
) {
    if complete_content_length > 0 {
        if is_content_decoded {
            link.set_verified_file_size(-1);
            link.set_download_size(complete_content_length);
        } else {
            link.set_verified_file_size(complete_content_length);
        }
    }
}

/// 对应 `basicLinkCheck` 的大小+文件名处理顺序（网络连接/followConnection 由调用方完成）。
pub fn apply_basic_link_check(
    link: &mut DownloadLink,
    complete_content_length: i64,
    is_content_decoded: bool,
    context: &FilenameSourceContext<'_>,
    sources: &[FilenameSource],
) -> bool {
    apply_basic_link_check_size(link, complete_content_length, is_content_decoded);
    !sources.is_empty() && apply_filename_sources(link, context, sources)
}

/// 对应 `checkDownloadableRequest`：仅当 `completeContentLength > setSizeLargerThan` 时写大小；
/// 解码内容写 downloadSize，否则写 verifiedFileSize。
pub fn apply_check_downloadable_request_size(
    link: &mut DownloadLink,
    complete_content_length: i64,
    is_content_decoded: bool,
    set_size_larger_than: i64,
) {
    if complete_content_length > set_size_larger_than {
        if is_content_decoded {
            link.set_download_size(complete_content_length);
        } else {
            link.set_verified_file_size(complete_content_length);
        }
    }
}

/// 对应 `throwConnectionExceptions`：403/404 → `ERROR_TEMPORARILY_UNAVAILABLE` 1 小时；
/// 429 → `ERROR_IP_BLOCKED` 1 分钟；503 → `ERROR_HOSTER_TEMPORARILY_UNAVAILABLE` 5 分钟；
/// 其他状态码不抛异常。
pub fn throw_connection_exceptions(response_code: u16) -> Result<(), PluginException> {
    match response_code {
        403 => Err(PluginException::with_value(
            link_status::ERROR_TEMPORARILY_UNAVAILABLE,
            Some("Server error 403"),
            60 * 60 * 1000,
        )),
        404 => Err(PluginException::with_value(
            link_status::ERROR_TEMPORARILY_UNAVAILABLE,
            Some("Server error 404"),
            60 * 60 * 1000,
        )),
        429 => Err(PluginException::with_value(
            link_status::ERROR_IP_BLOCKED,
            Some("429 Too Many Requests"),
            60 * 1000,
        )),
        503 => Err(PluginException::with_value(
            link_status::ERROR_HOSTER_TEMPORARILY_UNAVAILABLE,
            Some("Server error 503 connection limit reached"),
            5 * 60 * 1000,
        )),
        _ => Ok(()),
    }
}

/// 对应 `throwFinalConnectionException`：`ERROR_TEMPORARILY_UNAVAILABLE` + `Content broken?`。
pub fn throw_final_connection_exception() -> Result<(), PluginException> {
    Err(PluginException::with_message(
        link_status::ERROR_TEMPORARILY_UNAVAILABLE,
        "Content broken?",
    ))
}

/// 对应 `handleConnectionErrors`：内容看起来可下载时通过；否则先按 403/404/429/503 抛异常，
/// 未命中时抛终态 `Content broken?`。
pub fn handle_connection_errors(
    looks_like_downloadable: bool,
    response_code: u16,
) -> Result<(), PluginException> {
    if looks_like_downloadable {
        return Ok(());
    }
    throw_connection_exceptions(response_code)?;
    throw_final_connection_exception()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn link() -> DownloadLink {
        DownloadLink::new(
            "clip.bin",
            "https://example.test/path/clip.bin",
            "example.test",
        )
    }

    #[test]
    fn filename_sources_follow_upstream_priority_and_extension_rules() {
        let connection = ConnectionInfo {
            url: Some("https://example.test/download/file.unknown"),
            disposition_header: Some("attachment; filename=\"disp.mp4\""),
            content_type: Some("video/mp4"),
        };
        let mut link = link();
        link.set_final_file_name("final.avi");
        link.set_name_unsafe(Some("plugin.mkv"));
        let mut context = FilenameSourceContext {
            custom_name: Some("custom.mkv"),
            custom_extension: Some("mp4"),
            connection: Some(connection),
            plugin_present: true,
        };
        // CUSTOM 走 correctOrApplyFileNameExtension：connection extension 优先（.mp4 来自 disposition）。
        assert_eq!(
            filename_from_source(FilenameSource::Custom, &link, &context).as_deref(),
            Some("custom.mp4")
        );
        // CONNECTION = HEADER（不纠扩展名）优先，其次 URL（纠扩展名）。
        assert_eq!(
            filename_from_source(FilenameSource::Connection, &link, &context).as_deref(),
            Some("disp.mp4")
        );
        let no_header = ConnectionInfo {
            disposition_header: None,
            ..connection
        };
        context.connection = Some(no_header);
        assert_eq!(
            filename_from_source(FilenameSource::Connection, &link, &context).as_deref(),
            Some("file.unknown.mp4")
        );
        assert_eq!(
            filename_from_source(FilenameSource::Final, &link, &context).as_deref(),
            Some("final.mp4")
        );
        // getNameSetbyPlugin 优先 finalFileName，故与 FINAL 来源一致。
        assert_eq!(
            filename_from_source(FilenameSource::Plugin, &link, &context).as_deref(),
            Some("final.mp4")
        );
        link.clear_final_file_name();
        assert_eq!(
            filename_from_source(FilenameSource::Plugin, &link, &context).as_deref(),
            Some("plugin.mp4")
        );
        assert_eq!(
            filename_from_source(FilenameSource::Header, &link, &context),
            None
        );
        assert_eq!(
            filename_from_source(FilenameSource::Url, &link, &context).as_deref(),
            Some("file.unknown.mp4")
        );

        // plugin_present=false：不纠扩展名，按原样返回。
        link.set_final_file_name("final.avi");
        context.plugin_present = false;
        assert_eq!(
            filename_from_source(FilenameSource::Custom, &link, &context).as_deref(),
            Some("custom.mkv")
        );
        assert_eq!(
            filename_from_source(FilenameSource::Final, &link, &context).as_deref(),
            Some("final.avi")
        );
        assert_eq!(
            filename_from_source(FilenameSource::Url, &link, &context).as_deref(),
            Some("file.unknown")
        );

        // 按来源顺序写最终文件名：首个非 null 生效。
        context.plugin_present = true;
        assert!(apply_filename_sources(
            &mut link,
            &context,
            &FilenameSource::ALL
        ));
        assert_eq!(link.get_final_file_name(), Some("custom.mp4"));
        assert!(!apply_filename_sources(&mut link, &context, &[]));
        // 空来源/全 null 不写。
        let mut empty = DownloadLink::new("", "", "example.test");
        let context = FilenameSourceContext::default();
        assert!(!apply_filename_sources(
            &mut empty,
            &context,
            &FilenameSource::ALL
        ));
        assert_eq!(empty.get_final_file_name(), None);
    }

    #[test]
    fn basic_link_check_size_and_connection_error_mapping_match_upstream() {
        let mut link = link();
        apply_basic_link_check_size(&mut link, 500, false);
        assert_eq!(link.get_verified_file_size(), 500);
        assert_eq!(link.get_download_size(), 500);
        apply_basic_link_check_size(&mut link, 800, true);
        assert_eq!(link.get_verified_file_size(), -1);
        assert_eq!(link.get_download_size(), 800);
        // <=0 不写。
        let mut untouched = self::link();
        apply_basic_link_check_size(&mut untouched, 0, false);
        assert_eq!(untouched.get_verified_file_size(), -1);
        assert_eq!(untouched.get_download_size(), 0);

        // checkDownloadableRequest：仅当 completeContentLength > setSizeLargerThan。
        let mut req = self::link();
        apply_check_downloadable_request_size(&mut req, 500, false, 500);
        assert_eq!(req.get_verified_file_size(), -1);
        apply_check_downloadable_request_size(&mut req, 501, true, 500);
        assert_eq!(req.get_download_size(), 501);

        for (code, status, message, value) in [
            (
                403u16,
                link_status::ERROR_TEMPORARILY_UNAVAILABLE,
                "Server error 403",
                3_600_000i64,
            ),
            (
                404,
                link_status::ERROR_TEMPORARILY_UNAVAILABLE,
                "Server error 404",
                3_600_000,
            ),
            (
                429,
                link_status::ERROR_IP_BLOCKED,
                "429 Too Many Requests",
                60_000,
            ),
            (
                503,
                link_status::ERROR_HOSTER_TEMPORARILY_UNAVAILABLE,
                "Server error 503 connection limit reached",
                300_000,
            ),
        ] {
            let exception = throw_connection_exceptions(code).unwrap_err();
            assert_eq!(exception.link_status.status, status);
            assert_eq!(
                exception.link_status.error_message.as_deref(),
                Some(message)
            );
            assert_eq!(exception.value, value);
        }
        assert!(throw_connection_exceptions(200).is_ok());
        assert!(throw_connection_exceptions(500).is_ok());

        let final_exception = throw_final_connection_exception().unwrap_err();
        assert_eq!(
            final_exception.link_status.status,
            link_status::ERROR_TEMPORARILY_UNAVAILABLE
        );
        assert_eq!(
            final_exception.link_status.error_message.as_deref(),
            Some("Content broken?")
        );
        assert_eq!(final_exception.value, -1);

        assert!(handle_connection_errors(true, 403).is_ok());
        let exception = handle_connection_errors(false, 429).unwrap_err();
        assert_eq!(exception.link_status.status, link_status::ERROR_IP_BLOCKED);
        let exception = handle_connection_errors(false, 500).unwrap_err();
        assert_eq!(
            exception.link_status.error_message.as_deref(),
            Some("Content broken?")
        );

        // basicLinkCheck 顺序：先写大小，再按来源写文件名。
        let mut combined = self::link();
        let context = FilenameSourceContext {
            custom_name: Some("custom.mkv"),
            custom_extension: Some("mp4"),
            connection: None,
            plugin_present: true,
        };
        assert!(apply_basic_link_check(
            &mut combined,
            1000,
            false,
            &context,
            &FilenameSource::ALL
        ));
        assert_eq!(combined.get_verified_file_size(), 1000);
        assert_eq!(combined.get_final_file_name(), Some("custom.mp4"));
    }
}
