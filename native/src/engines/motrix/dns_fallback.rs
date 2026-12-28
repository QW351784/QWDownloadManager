//! 逐行移植自 Motrix `src/core/engine/aria2/dns-fallback.ts`（MIT License，
//! Copyright (c) 2018-present Dr_rOot）的纯判定部分。

use serde::{Deserialize, Serialize};

/// c-ares 无法联系任何 DNS 服务器时的精确错误文本（只有这些结果允许回退系统解析器）。
const DNS_TRANSPORT_FAILURE_TEXTS: &[&str] = &[
    "Could not contact DNS servers",
    "Timeout while contacting DNS servers",
    "No DNS servers were configured",
];

/// 无公网 IPv6 路由但本机存在虚拟/ULA IPv6 地址时，aria2 内置 c-ares
/// 会优先返回 AAAA 记录并立即报路由不可达；系统 getaddrinfo 会按路由策略过滤。
const UNREACHABLE_ROUTE_FAILURE_TEXTS: &[&str] = &[
    "A socket operation was attempted to an unreachable network",
    "A socket operation was attempted to an unreachable host",
    "Unknown socket error 10051",
    "Unknown socket error 10065",
    "Network is unreachable",
    "No route to host",
];

/// 上游 `DnsResolutionMode`：`auto` / `system` / `engine`。
#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum DnsResolutionMode {
    Auto,
    System,
    Engine,
}

impl DnsResolutionMode {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Auto => "auto",
            Self::System => "system",
            Self::Engine => "engine",
        }
    }
}

pub fn is_dns_contact_failure(error_message: Option<&str>) -> bool {
    error_message
        .map(|text| {
            DNS_TRANSPORT_FAILURE_TEXTS
                .iter()
                .any(|needle| text.contains(needle))
        })
        .unwrap_or(false)
}

pub fn is_unreachable_route_failure(error_message: Option<&str>) -> bool {
    error_message
        .map(|text| {
            UNREACHABLE_ROUTE_FAILURE_TEXTS
                .iter()
                .any(|needle| text.contains(needle))
        })
        .unwrap_or(false)
}

pub fn should_trigger_dns_fallback(error_message: Option<&str>) -> bool {
    is_dns_contact_failure(error_message) || is_unreachable_route_failure(error_message)
}

/// `mode != 'system'` 时启用 aria2 的 async-dns（auto 先乐观启用，运行时再回退）。
pub fn dns_mode_to_async_dns(mode: DnsResolutionMode) -> bool {
    !matches!(mode, DnsResolutionMode::System)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn detects_c_ares_transport_failures_only() {
        assert!(is_dns_contact_failure(Some(
            "Could not contact DNS servers"
        )));
        assert!(is_dns_contact_failure(Some(
            "Timeout while contacting DNS servers"
        )));
        assert!(is_dns_contact_failure(Some(
            "No DNS servers were configured"
        )));
        assert!(!is_dns_contact_failure(Some("NXDOMAIN")));
        assert!(!is_dns_contact_failure(None));
    }

    #[test]
    fn detects_unreachable_route_failures() {
        assert!(is_unreachable_route_failure(Some("Network is unreachable")));
        assert!(is_unreachable_route_failure(Some(
            "Unknown socket error 10051"
        )));
        assert!(!is_unreachable_route_failure(Some("Connection refused")));
        assert!(should_trigger_dns_fallback(Some("No route to host")));
    }

    #[test]
    fn async_dns_maps_modes() {
        assert!(dns_mode_to_async_dns(DnsResolutionMode::Auto));
        assert!(dns_mode_to_async_dns(DnsResolutionMode::Engine));
        assert!(!dns_mode_to_async_dns(DnsResolutionMode::System));
    }
}
