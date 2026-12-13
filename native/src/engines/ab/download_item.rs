//! 上游 `downloaditem/http/HttpDownloadItem.kt` / `HttpDownloadCredentials.kt`
//! 与 `downloaditem/DownloadStatus.kt` / `DownloadJobStatus.kt` 的逐行移植。
//!
//! Kotlin 的 `copy(Option<T>)` 在这里用显式 `apply_from` 与 `with_*` 方法表达；
//! 字段名、默认值（`LENGTH_UNKNOWN = -1`、`speedLimit = 0`）保持上游一致。

use std::collections::HashMap;

use super::connection::HttpCredentials;

/// 上游 `IDownloadItem.LENGTH_UNKNOWN`。
pub const LENGTH_UNKNOWN: i64 = -1;

/// 上游 `DownloadStatus`。
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum DownloadStatus {
    Error,
    #[default]
    Added,
    Paused,
    Downloading,
    Completed,
}

/// 上游 `DownloadJobStatus`。
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum DownloadJobStatus {
    Downloading,
    Retrying { time_until_retry: i64 },
    Resuming,
    PreparingFile { percent: Option<i32> },
    Canceled { message: String, normal: bool },
    Idle,
    Finished,
}

impl DownloadJobStatus {
    pub fn order(&self) -> i32 {
        match self {
            Self::Downloading
            | Self::Retrying { .. }
            | Self::Resuming
            | Self::PreparingFile { .. } => 0,
            Self::Canceled { .. } | Self::Idle => 2,
            Self::Finished => 3,
        }
    }

    pub fn as_download_status(&self) -> DownloadStatus {
        match self {
            Self::Downloading
            | Self::Retrying { .. }
            | Self::Resuming
            | Self::PreparingFile { .. } => DownloadStatus::Downloading,
            Self::Canceled { normal: true, .. } => DownloadStatus::Paused,
            Self::Canceled { normal: false, .. } => DownloadStatus::Error,
            Self::Idle => DownloadStatus::Added,
            Self::Finished => DownloadStatus::Completed,
        }
    }

    pub fn is_active(&self) -> bool {
        matches!(
            self,
            Self::Downloading | Self::Retrying { .. } | Self::Resuming | Self::PreparingFile { .. }
        )
    }

    pub fn can_be_resumed(&self) -> bool {
        matches!(self, Self::Canceled { .. } | Self::Idle)
    }
}

/// 上游 `IHttpDownloadCredentials` 的数据部分，可直接作为凭据使用。
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct HttpCredentialsData {
    pub link: String,
    pub headers: Option<HashMap<String, String>>,
    pub username: Option<String>,
    pub password: Option<String>,
    pub download_page: Option<String>,
    pub user_agent: Option<String>,
}

impl HttpCredentials for HttpCredentialsData {
    fn link(&self) -> &str {
        &self.link
    }

    fn headers(&self) -> Option<&HashMap<String, String>> {
        self.headers.as_ref()
    }

    fn username(&self) -> Option<&str> {
        self.username.as_deref()
    }

    fn password(&self) -> Option<&str> {
        self.password.as_deref()
    }

    fn download_page(&self) -> Option<&str> {
        self.download_page.as_deref()
    }

    fn user_agent(&self) -> Option<&str> {
        self.user_agent.as_deref()
    }
}

impl HttpCredentialsData {
    pub fn validate(&self) -> Result<(), String> {
        if self.link.trim().is_empty() {
            return Err("url is not valid".to_string());
        }
        let url = reqwest::Url::parse(&self.link).map_err(|_| "url is not valid".to_string())?;
        if !matches!(url.scheme(), "http" | "https") || url.host_str().unwrap_or("").is_empty() {
            return Err("url is not valid".to_string());
        }
        Ok(())
    }
}

/// 上游 `HttpDownloadItem`。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HttpDownloadItem {
    pub link: String,
    pub headers: Option<HashMap<String, String>>,
    pub username: Option<String>,
    pub password: Option<String>,
    pub download_page: Option<String>,
    pub user_agent: Option<String>,
    pub server_etag: Option<String>,
    pub id: i64,
    pub folder: String,
    pub name: String,
    pub content_length: i64,
    pub date_added: i64,
    pub start_time: Option<i64>,
    pub complete_time: Option<i64>,
    pub status: DownloadStatus,
    pub preferred_connection_count: Option<i32>,
    pub speed_limit: i64,
    pub file_checksum: Option<String>,
}

impl HttpCredentials for HttpDownloadItem {
    fn link(&self) -> &str {
        &self.link
    }

    fn headers(&self) -> Option<&HashMap<String, String>> {
        self.headers.as_ref()
    }

    fn username(&self) -> Option<&str> {
        self.username.as_deref()
    }

    fn password(&self) -> Option<&str> {
        self.password.as_deref()
    }

    fn download_page(&self) -> Option<&str> {
        self.download_page.as_deref()
    }

    fn user_agent(&self) -> Option<&str> {
        self.user_agent.as_deref()
    }
}

impl HttpDownloadItem {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        link: impl Into<String>,
        id: i64,
        folder: impl Into<String>,
        name: impl Into<String>,
    ) -> Self {
        Self {
            link: link.into(),
            headers: None,
            username: None,
            password: None,
            download_page: None,
            user_agent: None,
            server_etag: None,
            id,
            folder: folder.into(),
            name: name.into(),
            content_length: LENGTH_UNKNOWN,
            date_added: 0,
            start_time: None,
            complete_time: None,
            status: DownloadStatus::Added,
            preferred_connection_count: None,
            speed_limit: 0,
            file_checksum: None,
        }
    }

    /// 上游 `HttpDownloadItem.createWithCredentials`。
    pub fn create_with_credentials(
        credentials: &dyn HttpCredentials,
        id: i64,
        folder: impl Into<String>,
        name: impl Into<String>,
    ) -> Self {
        Self {
            link: credentials.link().to_string(),
            headers: credentials.headers().cloned(),
            username: credentials.username().map(str::to_string),
            password: credentials.password().map(str::to_string),
            download_page: credentials.download_page().map(str::to_string),
            user_agent: credentials.user_agent().map(str::to_string),
            server_etag: None,
            id,
            folder: folder.into(),
            name: name.into(),
            content_length: LENGTH_UNKNOWN,
            date_added: 0,
            start_time: None,
            complete_time: None,
            status: DownloadStatus::Added,
            preferred_connection_count: None,
            speed_limit: 0,
            file_checksum: None,
        }
    }

    /// 上游 `applyFrom(other)`：整体覆盖除凭据外的所有字段。
    pub fn apply_from(&mut self, other: &Self) {
        self.link = other.link.clone();
        self.headers = other.headers.clone();
        self.username = other.username.clone();
        self.password = other.password.clone();
        self.download_page = other.download_page.clone();
        self.user_agent = other.user_agent.clone();

        self.id = other.id;
        self.folder = other.folder.clone();
        self.name = other.name.clone();

        self.content_length = other.content_length;
        self.server_etag = other.server_etag.clone();

        self.date_added = other.date_added;
        self.start_time = other.start_time;
        self.complete_time = other.complete_time;
        self.status = other.status;
        self.preferred_connection_count = other.preferred_connection_count;
        self.speed_limit = other.speed_limit;

        self.file_checksum = other.file_checksum.clone();
    }

    /// 上游 `withHttpCredentials`：只覆盖凭据相关字段。
    pub fn with_http_credentials(&mut self, credentials: &dyn HttpCredentials) {
        self.link = credentials.link().to_string();
        self.headers = credentials.headers().cloned();
        self.username = credentials.username().map(str::to_string);
        self.password = credentials.password().map(str::to_string);
        self.download_page = credentials.download_page().map(str::to_string);
        self.user_agent = credentials.user_agent().map(str::to_string);
    }

    pub fn validate_credentials(&self) -> Result<(), String> {
        let credentials = HttpCredentialsData {
            link: self.link.clone(),
            ..HttpCredentialsData::default()
        };
        credentials.validate()
    }

    pub fn validate_item(&self) -> Result<(), String> {
        self.validate_credentials()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn download_job_status_maps_to_download_status() {
        assert_eq!(
            DownloadJobStatus::Downloading.as_download_status(),
            DownloadStatus::Downloading
        );
        assert_eq!(
            DownloadJobStatus::Retrying {
                time_until_retry: 3000
            }
            .as_download_status(),
            DownloadStatus::Downloading
        );
        assert_eq!(
            DownloadJobStatus::Canceled {
                message: "cancelled".into(),
                normal: true
            }
            .as_download_status(),
            DownloadStatus::Paused
        );
        assert_eq!(
            DownloadJobStatus::Canceled {
                message: "boom".into(),
                normal: false
            }
            .as_download_status(),
            DownloadStatus::Error
        );
        assert_eq!(
            DownloadJobStatus::Finished.as_download_status(),
            DownloadStatus::Completed
        );
        assert_eq!(DownloadJobStatus::Idle.order(), 2);
        assert!(DownloadJobStatus::PreparingFile { percent: Some(10) }.is_active());
        assert!(DownloadJobStatus::Idle.can_be_resumed());
    }

    #[test]
    fn create_with_credentials_copies_http_fields() {
        let credentials = HttpCredentialsData {
            link: "https://example.com/file".into(),
            headers: Some(HashMap::from([("x-test".into(), "1".into())])),
            username: Some("user".into()),
            password: Some("pass".into()),
            download_page: Some("https://example.com".into()),
            user_agent: Some("UA/1.0".into()),
        };
        let item = HttpDownloadItem::create_with_credentials(&credentials, 7, "/tmp", "file");
        assert_eq!(item.link, "https://example.com/file");
        assert_eq!(item.username.as_deref(), Some("user"));
        assert_eq!(item.content_length, LENGTH_UNKNOWN);
        assert_eq!(item.speed_limit, 0);
        assert_eq!(item.status, DownloadStatus::Added);
        assert!(item.validate_item().is_ok());
    }

    #[test]
    fn apply_from_overwrites_all_mutable_fields() {
        let mut item = HttpDownloadItem::new("https://a.example/1", 1, "/a", "one");
        let mut other = HttpDownloadItem::new("https://b.example/2", 2, "/b", "two");
        other.content_length = 100;
        other.server_etag = Some("\"v2\"".into());
        other.status = DownloadStatus::Completed;
        other.preferred_connection_count = Some(8);
        other.speed_limit = 1024;
        item.apply_from(&other);
        assert_eq!(item.link, "https://b.example/2");
        assert_eq!(item.id, 2);
        assert_eq!(item.content_length, 100);
        assert_eq!(item.server_etag.as_deref(), Some("\"v2\""));
        assert_eq!(item.status, DownloadStatus::Completed);
        assert_eq!(item.preferred_connection_count, Some(8));
        assert_eq!(item.speed_limit, 1024);
    }

    #[test]
    fn with_http_credentials_keeps_item_fields() {
        let mut item = HttpDownloadItem::new("https://a.example/1", 9, "/a", "one");
        item.content_length = 50;
        let credentials = HttpCredentialsData {
            link: "https://b.example/2".into(),
            user_agent: Some("UA/2".into()),
            ..HttpCredentialsData::default()
        };
        item.with_http_credentials(&credentials);
        assert_eq!(item.link, "https://b.example/2");
        assert_eq!(item.user_agent.as_deref(), Some("UA/2"));
        assert_eq!(item.id, 9);
        assert_eq!(item.content_length, 50);
    }

    #[test]
    fn validates_http_and_https_only() {
        assert!(HttpCredentialsData {
            link: "https://example.com/x".into(),
            ..Default::default()
        }
        .validate()
        .is_ok());
        for link in ["", "ftp://example.com/x", "example.com/x"] {
            assert!(
                HttpCredentialsData {
                    link: link.into(),
                    ..Default::default()
                }
                .validate()
                .is_err(),
                "link={link}"
            );
        }
    }
}
