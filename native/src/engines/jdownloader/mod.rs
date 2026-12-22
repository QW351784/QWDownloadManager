//! JDownloader 2 引擎移植入口：先落 hoster 插件契约与 DirectHTTP 纯逻辑。
//! 上游：https://github.com/mirror/jdownloader （GPL-3.0，按 AGPL-3.0-or-later 兼容移植）。

pub mod contract;
pub mod direct_http;

pub use contract::{
    current_time_millis, link_status, AccountView, AvailableStatus, DownloadLink, Feature,
    HostPlugin, HostPluginDescriptor, HostPluginRegistry, LinkStatus, PluginException,
    PropertyValue, HOST_PLUGIN_INTERFACE_VERSION,
};
pub use direct_http::{
    DirectHttp, PreprocessResult, DIRECTHTTP_URL_PATTERN, ENDINGS, FORCE_NOCHUNKS, FORCE_NORESUME,
    FORCE_NOVERIFIEDFILESIZE, HTTP_LINKS_URL_PATTERN, IOEXCEPTIONS, NOCHUNKS, NORESUME,
    PROPERTY_AVOID_HEAD_REQUEST, PROPERTY_COOKIES, PROPERTY_CUSTOM_HOST, PROPERTY_DISABLE_PREFIX,
    PROPERTY_ENABLE_PREFIX, PROPERTY_HEADERS, PROPERTY_LAST_REFERER, PROPERTY_MAX_CONCURRENT,
    PROPERTY_OPTION_SET, PROPERTY_RATE_LIMIT, PROPERTY_RATE_LIMIT_TLD, PROPERTY_REQUEST_TYPE,
    PROPERTY_SERVER_COMPATIBLE_BYTE_RANGE, SSLTRUSTALL, SSLTRUSTALL_DEFAULT, TRY_ALL,
};
