//! 逐行移植自 JDownloader 2 `src/jd/plugins/MultiHostHost.java`：
//! 多主机（multihoster）支持域名条目、状态、流量/次数/分块限制与不可用截止时间。
//! 上游 Copyright (C) 2009 JD-Team support@jdownloader.org（GPL-3.0，按 AGPL-3.0-or-later 兼容移植）。

use super::contract::current_time_millis;
use super::size_formatter::format_bytes;

pub const MAX_UNAVAILABLE_TIME_MS: i64 = 5 * 60 * 1000;

/// 对应 `MultiHostHost.MultihosterHostStatus`。
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum MultihosterHostStatus {
    Working,
    WorkingUnstable,
    DeactivatedJdownloader,
    DeactivatedJdownloaderUnsupported,
    DeactivatedMultihost,
    DeactivatedMultihostNotForThisAccountType,
    DeactivatedMultihostLimitReached,
}

impl MultihosterHostStatus {
    /// 对应 Java 枚举 `name()`（`toString()` 拼接用）。
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Working => "WORKING",
            Self::WorkingUnstable => "WORKING_UNSTABLE",
            Self::DeactivatedJdownloader => "DEACTIVATED_JDOWNLOADER",
            Self::DeactivatedJdownloaderUnsupported => "DEACTIVATED_JDOWNLOADER_UNSUPPORTED",
            Self::DeactivatedMultihost => "DEACTIVATED_MULTIHOST",
            Self::DeactivatedMultihostNotForThisAccountType => {
                "DEACTIVATED_MULTIHOST_NOT_FOR_THIS_ACCOUNT_TYPE"
            }
            Self::DeactivatedMultihostLimitReached => "DEACTIVATED_MULTIHOST_LIMIT_REACHED",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MultiHostHost {
    pub name: Option<String>,
    pub domains: Vec<String>,
    is_unlimited_traffic: Option<bool>,
    is_unlimited_links: Option<bool>,
    links_left: i64,
    links_max: i64,
    traffic_left: i64,
    traffic_max: i64,
    unavailable_message: Option<String>,
    unavailable_until_timestamp: i64,
    traffic_calculation_factor_percent: i16,
    max_chunks: i32,
    max_downloads: i32,
    resume: Option<bool>,
    status_text: Option<String>,
    status: Option<MultihosterHostStatus>,
}

impl Default for MultiHostHost {
    fn default() -> Self {
        Self {
            name: None,
            domains: Vec::new(),
            is_unlimited_traffic: Some(true),
            is_unlimited_links: Some(true),
            links_left: -1,
            links_max: -1,
            traffic_left: -1,
            traffic_max: -1,
            unavailable_message: None,
            unavailable_until_timestamp: -1,
            traffic_calculation_factor_percent: 100,
            max_chunks: 0,
            max_downloads: -1,
            resume: None,
            status_text: None,
            status: None,
        }
    }
}

impl MultiHostHost {
    pub fn new() -> Self {
        Self::default()
    }

    /// 对应 `MultiHostHost(String domain)`：同时设置 name 与 domains。
    pub fn with_domain(domain: &str) -> Self {
        let mut host = Self::new();
        host.name = Some(domain.to_string());
        host.add_domain(domain);
        host
    }

    pub fn get_name(&self) -> Option<&str> {
        self.name.as_deref()
    }

    pub fn set_name(&mut self, name: Option<String>) {
        self.name = name;
    }

    pub fn get_domains(&self) -> &[String] {
        &self.domains
    }

    pub fn get_domains_mut(&mut self) -> &mut Vec<String> {
        &mut self.domains
    }

    pub fn set_domain(&mut self, domain: &str) {
        self.domains.clear();
        self.domains.push(domain.to_string());
    }

    pub fn add_domain(&mut self, domain: &str) {
        if !self.domains.iter().any(|existing| existing == domain) {
            self.domains.push(domain.to_string());
        }
    }

    pub fn add_domains(&mut self, domains: &[String]) {
        for domain in domains {
            self.add_domain(domain);
        }
    }

    pub fn set_domains(&mut self, domains: Vec<String>) {
        self.domains = domains;
    }

    pub fn get_links_left(&self) -> i64 {
        self.links_left
    }

    pub fn set_links_left(&mut self, num: i64) {
        self.links_left = num;
        self.is_unlimited_links = Some(false);
    }

    pub fn get_links_max(&self) -> i64 {
        self.links_max
    }

    pub fn set_links_max(&mut self, num: i64) {
        self.links_max = num;
        self.is_unlimited_links = Some(false);
    }

    pub fn set_links_used(&mut self, num: i64) {
        self.links_left = self.links_max - num;
        self.is_unlimited_links = Some(false);
    }

    pub fn get_traffic_left(&self) -> i64 {
        self.traffic_left
    }

    pub fn set_traffic_left(&mut self, traffic_left: i64) {
        self.traffic_left = traffic_left;
        self.is_unlimited_traffic = Some(false);
    }

    pub fn get_traffic_max(&self) -> i64 {
        self.traffic_max
    }

    pub fn set_traffic_max(&mut self, bytes: i64) {
        self.traffic_max = bytes;
        self.is_unlimited_traffic = Some(false);
    }

    pub fn set_traffic_used(&mut self, bytes: i64) {
        self.traffic_left = self.traffic_max - bytes;
        self.is_unlimited_traffic = Some(false);
    }

    pub fn get_traffic_calculation_factor_percent(&self) -> i16 {
        self.traffic_calculation_factor_percent
    }

    pub fn set_traffic_calculation_factor_percent(&mut self, num: i16) {
        self.traffic_calculation_factor_percent = num;
    }

    pub fn is_unlimited_links(&self) -> bool {
        self.is_unlimited_links.unwrap_or(true)
    }

    pub fn is_unlimited_traffic(&self) -> bool {
        self.is_unlimited_traffic.unwrap_or(true)
    }

    /// 对应已弃用但仍保留语义的 `canDownload(DownloadLink)`；`bytes_total` 为链接总大小。
    pub fn can_download(&self, bytes_total: i64) -> bool {
        if self.is_unlimited_traffic() || self.is_unlimited_links() {
            true
        } else if self.links_left <= 0 {
            false
        } else if self.traffic_left <= 0 {
            false
        } else {
            !(bytes_total != -1 && self.traffic_left < bytes_total)
        }
    }

    pub fn get_status_text(&self) -> Option<&str> {
        self.status_text.as_deref()
    }

    pub fn set_status_text(&mut self, status_text: Option<String>) {
        self.status_text = status_text;
    }

    /// 对应 `getStatus()`：不可用时间戳未过期时覆盖为 `DEACTIVATED_JDOWNLOADER`，
    /// 否则未设置状态时默认 `WORKING`。
    pub fn get_status_at(&self, now_ms: i64) -> MultihosterHostStatus {
        if self.unavailable_until_timestamp > now_ms {
            MultihosterHostStatus::DeactivatedJdownloader
        } else {
            self.status.unwrap_or(MultihosterHostStatus::Working)
        }
    }

    pub fn get_status(&self) -> MultihosterHostStatus {
        self.get_status_at(current_time_millis())
    }

    pub fn set_status(&mut self, status: Option<MultihosterHostStatus>) {
        self.status = status;
    }

    pub fn get_max_chunks(&self) -> i32 {
        self.max_chunks
    }

    pub fn set_max_chunks(&mut self, max_chunks: i32) {
        self.max_chunks = max_chunks;
    }

    pub fn is_resume(&self) -> bool {
        self.resume.unwrap_or(true)
    }

    pub fn set_resume(&mut self, resume: bool) {
        self.resume = Some(resume);
    }

    /// 对应 `supportsDomain(String)`：域名英文小写后与 domains 做包含比较。
    pub fn supports_domain(&self, domain: Option<&str>) -> bool {
        let Some(domain) = domain else {
            return false;
        };
        let lower = domain.to_ascii_lowercase();
        self.domains.iter().any(|existing| *existing == lower)
    }

    pub fn get_unavailable_message(&self) -> Option<&str> {
        self.unavailable_message.as_deref()
    }

    pub fn set_unavailable_message(&mut self, unavailable_message: Option<String>) {
        self.unavailable_message = unavailable_message;
    }

    pub fn get_unavailable_until_timestamp(&self) -> i64 {
        self.unavailable_until_timestamp
    }

    /// 对应 `setUnavailableTime(long milliseconds)`：截断到最多 5 分钟并加到当前时间。
    pub fn set_unavailable_time(&mut self, milliseconds: i64) {
        let clamped = milliseconds.min(MAX_UNAVAILABLE_TIME_MS);
        self.unavailable_until_timestamp = current_time_millis() + clamped;
    }

    pub fn get_max_downloads(&self) -> i32 {
        self.max_downloads
    }

    pub fn set_max_downloads(&mut self, max_downloads: i32) {
        self.max_downloads = max_downloads;
    }

    /// 对应 `MultiHostHost.toString()`：标题优先 name，否则 domains 首项，均为 null 时
    /// 输出 `null`；状态取 `getStatus()`（含不可用时间覆盖），流量大小走 `formatBytes`。
    pub fn to_upstream_string(&self) -> String {
        let title = self
            .name
            .as_deref()
            .or_else(|| self.domains.first().map(String::as_str))
            .unwrap_or("null");
        format!(
            "{title} | Status: {} | LinksAvailable: {}/{} | Traffic: {}/{} | Chunks: {} | Resume: {}",
            self.get_status().as_str(),
            self.get_links_left(),
            self.get_links_max(),
            format_bytes(self.get_traffic_left()),
            format_bytes(self.get_traffic_max()),
            self.get_max_chunks(),
            self.is_resume(),
        )
    }
}

impl std::fmt::Display for MultiHostHost {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.to_upstream_string())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn defaults_and_limits_match_upstream() {
        let mut host = MultiHostHost::with_domain("rapidgator.net");
        assert_eq!(host.get_name(), Some("rapidgator.net"));
        assert_eq!(host.get_domains(), &["rapidgator.net".to_string()]);
        assert!(host.is_unlimited_traffic());
        assert!(host.is_unlimited_links());
        assert!(host.is_resume());
        assert_eq!(host.get_links_left(), -1);
        assert_eq!(host.get_links_max(), -1);
        assert_eq!(host.get_traffic_left(), -1);
        assert_eq!(host.get_traffic_max(), -1);
        assert_eq!(host.get_traffic_calculation_factor_percent(), 100);
        assert_eq!(host.get_max_chunks(), 0);
        assert_eq!(host.get_max_downloads(), -1);
        assert_eq!(host.get_status_at(0), MultihosterHostStatus::Working);
        assert!(host.can_download(1_000_000));
        assert!(host.supports_domain(Some("RapidGator.NET")));
        assert!(!host.supports_domain(Some("other.net")));
        assert!(!host.supports_domain(None));

        host.add_domain("rg.to");
        host.add_domain("rg.to");
        assert_eq!(host.get_domains().len(), 2);
        host.set_domain("only.example");
        assert_eq!(host.get_domains(), &["only.example".to_string()]);

        host.set_traffic_max(1000);
        host.set_traffic_used(400);
        assert!(!host.is_unlimited_traffic());
        assert_eq!(host.get_traffic_left(), 600);
        host.set_links_max(5);
        host.set_links_used(2);
        assert_eq!(host.get_links_left(), 3);
        assert!(host.can_download(600));
        assert!(!host.can_download(601));
        host.set_links_left(0);
        assert!(!host.can_download(1));
    }

    #[test]
    fn status_override_and_unavailable_time_clamp() {
        let mut host = MultiHostHost::new();
        assert_eq!(host.get_status_at(100), MultihosterHostStatus::Working);
        host.set_status(Some(MultihosterHostStatus::WorkingUnstable));
        assert_eq!(
            host.get_status_at(100),
            MultihosterHostStatus::WorkingUnstable
        );
        let now = current_time_millis();
        host.set_unavailable_time(999_999_999);
        assert_eq!(
            host.get_status_at(now),
            MultihosterHostStatus::DeactivatedJdownloader
        );
        let until = host.get_unavailable_until_timestamp();
        assert!(until >= now && until <= current_time_millis() + MAX_UNAVAILABLE_TIME_MS);
        assert_eq!(
            host.get_status_at(host.get_unavailable_until_timestamp() + 1),
            MultihosterHostStatus::WorkingUnstable
        );
        host.set_resume(false);
        assert!(!host.is_resume());
    }

    #[test]
    fn to_string_matches_upstream_layout() {
        let mut host = MultiHostHost::new();
        host.set_status(Some(MultihosterHostStatus::Working));
        assert_eq!(
            host.to_upstream_string(),
            "null | Status: WORKING | LinksAvailable: -1/-1 | Traffic: -1 B/-1 B | Chunks: 0 | Resume: true"
        );
        host.add_domain("fixture.example");
        host.set_name(Some("FixtureHost".to_string()));
        host.set_links_left(2);
        host.set_links_max(5);
        host.set_traffic_left(1536);
        host.set_traffic_max(1_048_576);
        host.set_max_chunks(4);
        host.set_resume(false);
        host.set_status(Some(MultihosterHostStatus::WorkingUnstable));
        assert_eq!(
            host.to_upstream_string(),
            "FixtureHost | Status: WORKING_UNSTABLE | LinksAvailable: 2/5 | Traffic: 1.5 KB/1 MB | Chunks: 4 | Resume: false"
        );
        let mut domain_only = MultiHostHost::with_domain("only.example");
        domain_only.set_status(Some(
            MultihosterHostStatus::DeactivatedMultihostLimitReached,
        ));
        assert!(domain_only
            .to_upstream_string()
            .starts_with("only.example | Status: DEACTIVATED_MULTIHOST_LIMIT_REACHED |"));
    }
}
