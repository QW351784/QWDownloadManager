//! 逐行移植自 JDownloader 2 `src/org/jdownloader/DomainInfo.java`：
//! 域名缓存键归一化、弱引用实例缓存、`tld`/`domain` 字段与 `Comparable` 语义。
//! 上游 Copyright (C) 2009 JD-Team support@jdownloader.org（GPL-3.0，按 AGPL-3.0-or-later 兼容移植）。
//! 未移植：Swing/FavIcon/IconIdentifier 图标系统（保留域名对应的硬编码图标键查询）。

use std::cmp::Ordering;
use std::collections::HashMap;
use std::fmt;
use std::sync::{Arc, Mutex, OnceLock, Weak};

use super::clean_url::browser_get_host;

/// 对应 `DomainInfo.getCacheID(String)`：小写化后截断首个空格或斜杠（仅当 index > 0）。
pub fn domain_info_cache_id(domain: &str) -> String {
    let mut result = domain.to_ascii_lowercase();
    if let Some(index) = result.find(' ') {
        if index > 0 {
            result.truncate(index);
        }
    }
    if let Some(index) = result.find('/') {
        if index > 0 {
            result.truncate(index);
        }
    }
    result
}

/// 对应 `DomainInfo.HARDCODEDFAVICONS`：域名到图标键的静态映射。
pub fn hardcoded_domain_icon_key(domain: &str) -> Option<&'static str> {
    match domain {
        "http" | "ftp" | "directhttp" | "f4m" | "m3u8" | "updaterequired" | "jdlog"
        | "cloudcache" => Some("url"),
        "filesystem" => Some("harddisk"),
        "usenet" | "genericusenet" => Some("logo_nzb"),
        _ => None,
    }
}

/// 对应 `org.jdownloader.DomainInfo`：身份为实例身份（缓存复用同一 `Arc`），
/// `compareTo` 按 `tld` 字符串排序，`toString()` 返回 `tld`。
pub struct DomainInfo {
    tld: String,
    domain: String,
}

impl DomainInfo {
    fn new(tld: &str, domain: Option<&str>) -> Self {
        let tld = tld.to_string();
        let domain = match domain {
            None => tld.clone(),
            Some(domain) if domain == tld => tld.clone(),
            Some(domain) => domain.to_string(),
        };
        Self { tld, domain }
    }

    fn cache() -> &'static Mutex<HashMap<String, Weak<DomainInfo>>> {
        static CACHE: OnceLock<Mutex<HashMap<String, Weak<DomainInfo>>>> = OnceLock::new();
        CACHE.get_or_init(|| Mutex::new(HashMap::new()))
    }

    /// 对应 `DomainInfo.getInstance(String domain)`：null 返回 None；大小写/空格/斜杠归一化后查弱缓存，
    /// 未命中则 `new DomainInfo(Browser.getHost(lcaseTld, true), lcaseTld)` 并写入缓存。
    pub fn get_instance(domain: Option<&str>) -> Option<Arc<DomainInfo>> {
        let domain = domain?;
        let lcase_tld = domain_info_cache_id(domain);
        let mut cache = Self::cache().lock().expect("domain info cache poisoned");
        if let Some(existing) = cache.get(&lcase_tld).and_then(Weak::upgrade) {
            return Some(existing);
        }
        let tld = browser_get_host(&lcase_tld, true);
        let info = Arc::new(Self::new(&tld, Some(&lcase_tld)));
        cache.insert(lcase_tld, Arc::downgrade(&info));
        Some(info)
    }

    /// 对应 `getTld()`。
    pub fn get_tld(&self) -> &str {
        &self.tld
    }

    /// 对应 `getDomain()`。
    pub fn get_domain(&self) -> &str {
        &self.domain
    }

    /// 对应 `compareTo(DomainInfo)`：`getTld().compareTo(o.getTld())`。
    pub fn compare_to(&self, other: &DomainInfo) -> Ordering {
        self.tld.cmp(&other.tld)
    }
}

impl PartialEq for DomainInfo {
    fn eq(&self, other: &Self) -> bool {
        std::ptr::eq(self, other)
    }
}

impl fmt::Display for DomainInfo {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.tld)
    }
}

impl fmt::Debug for DomainInfo {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("DomainInfo")
            .field("tld", &self.tld)
            .field("domain", &self.domain)
            .finish()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cache_id_domain_fields_and_compare_match_upstream() {
        assert_eq!(domain_info_cache_id("Example.COM/path"), "example.com");
        assert_eq!(
            domain_info_cache_id("EXAMPLE.com extra/path"),
            "example.com"
        );
        assert_eq!(domain_info_cache_id(" example.com"), " example.com");
        assert_eq!(domain_info_cache_id("/leading/path"), "/leading/path");
        assert_eq!(domain_info_cache_id("sub.example.com"), "sub.example.com");

        assert!(DomainInfo::get_instance(None).is_none());
        let a = DomainInfo::get_instance(Some("Example.COM/path")).unwrap();
        let b = DomainInfo::get_instance(Some("example.com/other")).unwrap();
        assert!(Arc::ptr_eq(&a, &b));
        assert_eq!(a.get_tld(), "example.com");
        assert_eq!(a.get_domain(), "example.com");
        assert_eq!(a.to_string(), "example.com");

        let ip = DomainInfo::get_instance(Some("127.0.0.1/file")).unwrap();
        assert_eq!(ip.get_tld(), "127.0.0.1");
        assert_eq!(ip.get_domain(), "127.0.0.1");

        let z = DomainInfo::get_instance(Some("z.example")).unwrap();
        assert_eq!(a.compare_to(&z), Ordering::Less);
        assert_eq!(z.compare_to(&a), Ordering::Greater);
        assert_eq!(a.compare_to(&a), Ordering::Equal);

        assert_eq!(hardcoded_domain_icon_key("m3u8"), Some("url"));
        assert_eq!(hardcoded_domain_icon_key("usenet"), Some("logo_nzb"));
        assert_eq!(hardcoded_domain_icon_key("filesystem"), Some("harddisk"));
        assert_eq!(hardcoded_domain_icon_key("other"), None);
    }
}
