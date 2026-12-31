//! 逐行移植自 JDownloader 2 `src/jd/controlling/downloadcontroller/AccountCache.java`
//! 与 `org.jdownloader.controlling.hosterrule.CachedAccountGroup.java`：
//! 缓存账号条目（ORIGINAL/MULTI/NONE 类型判定、`hasCaptcha`、`canHandle`、账号/插件相等性）
//! 及账号组规则迭代（DISABLED/BALANCED/RANDOM/ORDER + 账号启用/有效过滤）。
//! 上游 Copyright (C) 2009 JD-Team support@jdownloader.org（GPL-3.0，按 AGPL-3.0-or-later 兼容移植）。
//! 说明：上游 `Account.getAccountController() == null` 的跳过条件在 Rust 侧无控制器引用，
//! 视为所有 Account 均已绑定控制器；`AccountCache` 以借用形式持有账号与插件引用。

use std::fmt;
use std::time::{SystemTime, UNIX_EPOCH};

use super::account::{Account, AccountType};
use super::contract::{AccountView, DownloadLink, HostPlugin};
use super::history_entry::HistoryAccountType;

/// 对应 `AccountCache.ACCOUNTTYPE`（与 `HistoryEntry` 共用同一枚举）。
pub type AccountCacheType = HistoryAccountType;

/// 对应 `AccountGroup.Rules`（声明顺序一致）。
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum AccountGroupRule {
    Random,
    Balanced,
    Order,
    Disabled,
}

impl AccountGroupRule {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Random => "RANDOM",
            Self::Balanced => "BALANCED",
            Self::Order => "ORDER",
            Self::Disabled => "DISABLED",
        }
    }
}

/// 对应 `AccountCache.CachedAccount`。
pub struct CachedAccount<'a> {
    host: String,
    account: Option<&'a Account>,
    account_type: AccountCacheType,
    plugin: Option<&'a dyn HostPlugin>,
}

impl<'a> CachedAccount<'a> {
    pub fn new(
        host: impl Into<String>,
        account: Option<&'a Account>,
        plugin: Option<&'a dyn HostPlugin>,
    ) -> Self {
        let host = host.into();
        let account_type = match account {
            None => AccountCacheType::None,
            Some(account) => {
                if account
                    .get_hoster()
                    .is_some_and(|hoster| host.eq_ignore_ascii_case(hoster))
                {
                    AccountCacheType::Original
                } else {
                    AccountCacheType::Multi
                }
            }
        };
        Self {
            host,
            account,
            account_type,
            plugin,
        }
    }

    pub fn get_host(&self) -> &str {
        &self.host
    }

    pub fn get_account(&self) -> Option<&'a Account> {
        self.account
    }

    pub fn get_type(&self) -> AccountCacheType {
        self.account_type
    }

    pub fn get_plugin(&self) -> Option<&'a dyn HostPlugin> {
        self.plugin
    }

    fn account_view(&self) -> Option<AccountView> {
        let account = self.account?;
        let account_type = account.get_type();
        Some(AccountView {
            hoster: account.get_hoster().unwrap_or("").to_string(),
            username: account.get_user().unwrap_or("").to_string(),
            premium: matches!(account_type, AccountType::Premium | AccountType::Lifetime),
            max_simultan_downloads: account.get_max_simultan_downloads(),
            account_type: account_type.as_str().to_string(),
            traffic_view: account
                .get_account_info()
                .map(super::contract::AccountTrafficView::from_account_info),
        })
    }

    /// 对应 `CachedAccount.hasCaptcha(DownloadLink)`：
    /// `plugin != null && Boolean.TRUE.equals(plugin.expectCaptcha(link, account))`。
    pub fn has_captcha(&self, link: &DownloadLink) -> bool {
        let Some(plugin) = self.plugin else {
            return false;
        };
        let account = self.account_view();
        plugin.expect_captcha(link, account.as_ref()) == Some(true)
    }

    /// 对应 `CachedAccount.canHandle(DownloadLink)`：上游 `link.getDefaultPlugin()`
    /// 在 Rust 侧通过 `default_plugin` 传入（None 等价上游 null）。
    pub fn can_handle(&self, link: &DownloadLink, default_plugin: Option<&dyn HostPlugin>) -> bool {
        let Some(plugin) = self.plugin else {
            return false;
        };
        let allow_handle = default_plugin
            .map(|link_plugin| link_plugin.allow_handle(link, plugin))
            .unwrap_or(true);
        if !allow_handle {
            return false;
        }
        let account = self.account_view();
        let mut can_handle = plugin.can_handle(link, account.as_ref())
            && plugin.enough_traffic_for(link, account.as_ref());
        if can_handle && self.account_type == AccountCacheType::Multi {
            let Some(account) = self.account else {
                return can_handle;
            };
            let Some(ai) = account.get_account_info() else {
                return false;
            };
            if let Some(supported) = ai.get_multi_host_support() {
                can_handle = supported.iter().any(|host| host == &link.get_host());
            }
        }
        can_handle
    }

    /// 对应 `CachedAccount.sameAccount(x, y)`：双方账号均非 null 且 `Account.equals`。
    pub fn same_account(x: Option<&Self>, y: Option<&Self>) -> bool {
        match (x.and_then(Self::get_account), y.and_then(Self::get_account)) {
            (Some(left), Some(right)) => account_equals(left, right),
            _ => false,
        }
    }

    /// 对应 `CachedAccount.samePlugin(x, y)`：双方插件均非 null 且对象身份相等。
    pub fn same_plugin(x: Option<&Self>, y: Option<&Self>) -> bool {
        match (x.and_then(Self::get_plugin), y.and_then(Self::get_plugin)) {
            (Some(left), Some(right)) => std::ptr::eq(left, right),
            _ => false,
        }
    }

    /// 对应 `CachedAccount.equals(CachedAccount)`。
    pub fn equals(&self, other: Option<&Self>) -> bool {
        let Some(other) = other else {
            return false;
        };
        if std::ptr::eq(self, other) {
            return true;
        }
        if self.account_type != other.account_type {
            return false;
        }
        Self::same_account(Some(self), Some(other)) && Self::same_plugin(Some(self), Some(other))
    }

    /// 对应 `CachedAccount.toString()`（上游 `plugin.getVersion()` 未建模，以 `?` 占位）。
    pub fn to_upstream_string(&self) -> String {
        match self.plugin {
            None => format!(
                "Plugin:none|Type:{}|Account:{}",
                self.account_type.as_str(),
                self.account_debug_string()
            ),
            Some(plugin) => format!(
                "Plugin:{}|Version:?|Type:{}|Account:{}",
                plugin.host(),
                self.account_type.as_str(),
                self.account_debug_string()
            ),
        }
    }

    fn account_debug_string(&self) -> String {
        match self.account {
            None => "null".to_string(),
            Some(account) => format!(
                "Account({}:{})",
                account.get_hoster().unwrap_or("null"),
                account.get_user().unwrap_or("null")
            ),
        }
    }
}

impl fmt::Debug for CachedAccount<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("CachedAccount")
            .field("host", &self.host)
            .field("type", &self.account_type)
            .field("plugin", &self.plugin.map(|plugin| plugin.host()))
            .finish()
    }
}

impl Clone for CachedAccount<'_> {
    fn clone(&self) -> Self {
        Self {
            host: self.host.clone(),
            account: self.account,
            account_type: self.account_type,
            plugin: self.plugin,
        }
    }
}

/// 对应 `Account.equals(Account)`（hoster → user → user 非空即相等 → pass）。
fn account_equals(left: &Account, right: &Account) -> bool {
    if std::ptr::eq(left, right) {
        return true;
    }
    if left.get_hoster() != right.get_hoster() {
        return false;
    }
    let left_user = left.get_user();
    let right_user = right.get_user();
    if left_user != right_user {
        return false;
    }
    if left_user.is_some_and(|user| !user.is_empty()) {
        return true;
    }
    left.get_pass() == right.get_pass()
}

/// 对应 `CachedAccountGroup`：带组规则的 `CachedAccount` 列表。
#[derive(Clone, Debug, Default)]
pub struct CachedAccountGroup<'a> {
    rule: Option<AccountGroupRule>,
    entries: Vec<CachedAccount<'a>>,
}

impl<'a> CachedAccountGroup<'a> {
    pub fn new(rule: AccountGroupRule) -> Self {
        Self {
            rule: Some(rule),
            entries: Vec::new(),
        }
    }

    pub fn get_rule(&self) -> AccountGroupRule {
        self.rule.unwrap_or(AccountGroupRule::Random)
    }

    pub fn push(&mut self, account: CachedAccount<'a>) {
        self.entries.push(account);
    }

    pub fn len(&self) -> usize {
        self.entries.len()
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    pub fn as_slice(&self) -> &[CachedAccount<'a>] {
        &self.entries
    }
}

/// 对应 `AccountCache`。
#[derive(Debug, Default)]
pub struct AccountCache<'a> {
    cache: Vec<CachedAccountGroup<'a>>,
}

impl<'a> AccountCache<'a> {
    /// 对应 `AccountCache NA`：空缓存。
    pub fn none() -> Self {
        Self { cache: Vec::new() }
    }

    pub fn new(cache: Vec<CachedAccountGroup<'a>>) -> Self {
        Self { cache }
    }

    pub fn is_customized_cache(&self) -> bool {
        false
    }

    /// 对应 `getRuleAwareIterator()`：DISABLED 跳过；BALANCED/ORDER 原序展开；
    /// RANDOM 在组内多于 1 项时先打乱；仅单组且规则 ORDER 时直接原序。
    fn rule_aware_entries(&self) -> Vec<CachedAccount<'a>> {
        if self.cache.is_empty() {
            return Vec::new();
        }
        if self.cache.len() == 1 && self.cache[0].get_rule() == AccountGroupRule::Order {
            return self.cache[0].entries.clone();
        }
        let mut ret = Vec::new();
        for group in &self.cache {
            match group.get_rule() {
                AccountGroupRule::Disabled => continue,
                AccountGroupRule::Balanced => ret.extend(group.entries.iter().cloned()),
                AccountGroupRule::Random => {
                    let mut entries = group.entries.clone();
                    if entries.len() > 1 {
                        shuffle(&mut entries);
                    }
                    ret.extend(entries);
                }
                AccountGroupRule::Order => ret.extend(group.entries.iter().cloned()),
            }
        }
        ret
    }

    /// 对应 `AccountCache.iterator()`：在规则迭代基础上过滤已禁用/无效账号
    /// （上游同时跳过 `getAccountController()==null` 的账号；Rust 侧视为已绑定控制器）。
    pub fn iter(&self) -> std::vec::IntoIter<CachedAccount<'a>> {
        let entries = self
            .rule_aware_entries()
            .into_iter()
            .filter(|cached| match cached.get_account() {
                None => true,
                Some(account) => account.is_enabled() && account.is_valid(),
            })
            .collect::<Vec<_>>();
        entries.into_iter()
    }
}

impl<'a> IntoIterator for &'a AccountCache<'a> {
    type Item = CachedAccount<'a>;
    type IntoIter = std::vec::IntoIter<CachedAccount<'a>>;

    fn into_iter(self) -> Self::IntoIter {
        self.iter()
    }
}

fn shuffle<T>(items: &mut [T]) {
    use std::sync::atomic::{AtomicU64, Ordering};
    static SEED_COUNTER: AtomicU64 = AtomicU64::new(0x9E37_79B9_7F4A_7C15);
    let mut state = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_nanos() as u64)
        .unwrap_or(0)
        ^ SEED_COUNTER.fetch_add(0x9E37_79B9_7F4A_7C15, Ordering::Relaxed);
    for index in (1..items.len()).rev() {
        state ^= state << 13;
        state ^= state >> 7;
        state ^= state << 17;
        let swap = (state % (index as u64 + 1)) as usize;
        items.swap(index, swap);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engines::jdownloader::account::AccountInfo;
    use crate::engines::jdownloader::contract::{
        clear_captcha_cache_for_tests, captcha_cache_test_lock, AvailableStatus, HostPluginDescriptor, PluginException,
    };

    struct CachePlugin {
        descriptor: HostPluginDescriptor,
        can_handle: bool,
        allow_handle: bool,
        has_captcha: bool,
    }

    impl CachePlugin {
        fn new(host: &str) -> Self {
            Self {
                descriptor: HostPluginDescriptor {
                    names: vec![host.to_string()],
                    urls: vec![format!(r"https://{}\.*", host.replace('.', r"\."))],
                    interface_version: 2,
                    revision: "$Revision$".to_string(),
                },
                can_handle: true,
                allow_handle: true,
                has_captcha: false,
            }
        }
    }

    impl HostPlugin for CachePlugin {
        fn descriptor(&self) -> &HostPluginDescriptor {
            &self.descriptor
        }

        fn request_file_information(
            &self,
            _link: &mut DownloadLink,
        ) -> Result<AvailableStatus, PluginException> {
            Ok(AvailableStatus::True)
        }

        fn handle_free(&self, _link: &mut DownloadLink) -> Result<(), PluginException> {
            Ok(())
        }

        fn reset_download_link(&mut self, _link: &mut DownloadLink) {}

        fn can_handle(&self, _link: &DownloadLink, _account: Option<&AccountView>) -> bool {
            self.can_handle
        }

        fn allow_handle(&self, _link: &DownloadLink, _other: &dyn HostPlugin) -> bool {
            self.allow_handle
        }

        fn has_captcha(&self, _link: &DownloadLink, _account: Option<&AccountView>) -> bool {
            self.has_captcha
        }
    }

    #[test]
    fn cached_account_type_and_multi_can_handle() {
        let _guard = captcha_cache_test_lock();
        clear_captcha_cache_for_tests();
        let plugin = CachePlugin::new("multihost.test");
        let mut original = Account::new("alice", "pw");
        original.set_hoster(Some("example.test"));
        let mut multi_no_info = Account::new("bob", "pw");
        multi_no_info.set_hoster(Some("multihost.test"));
        let mut unsupported = Account::new("carol", "pw");
        unsupported.set_hoster(Some("multihost.test"));
        unsupported.set_account_info(Some(AccountInfo::default()));

        let cached_original = CachedAccount::new("EXAMPLE.test", Some(&original), Some(&plugin));
        assert_eq!(cached_original.get_type(), AccountCacheType::Original);
        assert_eq!(cached_original.get_host(), "EXAMPLE.test");
        let cached_multi = CachedAccount::new("example.test", Some(&multi_no_info), Some(&plugin));
        assert_eq!(cached_multi.get_type(), AccountCacheType::Multi);
        let cached_none = CachedAccount::new("example.test", None::<&Account>, None);
        assert_eq!(cached_none.get_type(), AccountCacheType::None);

        let link = DownloadLink::new("f.bin", "https://example.test/f.bin", "example.test");
        // 多账号没有 AccountInfo 直接 false（上游“不应发生”分支）。
        assert!(!cached_multi.can_handle(&link, None));
        let mut info = AccountInfo::default();
        info.set_multi_host_support(Some(vec!["example.test".to_string()]));
        let mut multi = Account::new("bob", "pw");
        multi.set_hoster(Some("multihost.test"));
        multi.set_account_info(Some(info));
        let cached_multi = CachedAccount::new("example.test", Some(&multi), Some(&plugin));
        assert!(cached_multi.can_handle(&link, None));
        let other_link = DownloadLink::new("f.bin", "https://other.test/f.bin", "other.test");
        assert!(!cached_multi.can_handle(&other_link, None));
        assert!(cached_original.can_handle(&link, None));

        let mut deny = CachePlugin::new("example.test");
        deny.allow_handle = false;
        assert!(!cached_original.can_handle(&link, Some(&deny)));

        assert_eq!(
            cached_none.to_upstream_string(),
            "Plugin:none|Type:NONE|Account:null"
        );
        assert!(cached_original
            .to_upstream_string()
            .starts_with("Plugin:multihost.test|"));
    }

    #[test]
    fn cached_account_captcha_uses_plugin_expect_captcha() {
        let _guard = captcha_cache_test_lock();
        clear_captcha_cache_for_tests();
        let mut plugin = CachePlugin::new("captcha.test");
        plugin.has_captcha = true;
        let mut account = Account::new("alice", "pw");
        account.set_hoster(Some("captcha.test"));
        account.set_type(Some(AccountType::Premium));
        let link = DownloadLink::new("f.bin", "https://captcha.test/f.bin", "captcha.test");
        let free_link = DownloadLink::new(
            "f.bin",
            "https://free.captcha.test/f.bin",
            "free.captcha.test",
        );
        let cached = CachedAccount::new("captcha.test", Some(&account), Some(&plugin));
        assert!(cached.has_captcha(&link));
        let view = AccountView {
            hoster: "captcha.test".to_string(),
            username: "alice".to_string(),
            premium: true,
            max_simultan_downloads: 0,
            account_type: "PREMIUM".to_string(),
            traffic_view: None,
        };
        plugin.set_has_captcha(&link, Some(&view), Some(true));
        plugin.set_has_captcha(&free_link, Some(&view), Some(false));
        assert!(
            !CachedAccount::new("captcha.test", Some(&account), Some(&plugin))
                .has_captcha(&free_link)
        );
        assert!(!CachedAccount::new("captcha.test", None::<&Account>, None).has_captcha(&link));
        clear_captcha_cache_for_tests();
    }

    #[test]
    fn account_equality_and_cache_iterator_filter() {
        let mut a = Account::new("alice", "pw1");
        a.set_hoster(Some("example.test"));
        let mut same = Account::new("alice", "pw2");
        same.set_hoster(Some("example.test"));
        let mut different = Account::new("bob", "pw1");
        different.set_hoster(Some("example.test"));
        assert!(account_equals(&a, &same));
        assert!(!account_equals(&a, &different));
        let mut anonymous1 = Account::with_optional(None, Some("pw"));
        anonymous1.set_hoster(Some("example.test"));
        let mut anonymous2 = Account::with_optional(None, Some("pw"));
        anonymous2.set_hoster(Some("example.test"));
        let mut anonymous3 = Account::with_optional(None, Some("other"));
        anonymous3.set_hoster(Some("example.test"));
        assert!(account_equals(&anonymous1, &anonymous2));
        assert!(!account_equals(&anonymous1, &anonymous3));

        let plugin = CachePlugin::new("example.test");
        let mut disabled = Account::new("disabled", "pw");
        disabled.set_hoster(Some("example.test"));
        disabled.set_enabled(false, false);
        let mut invalid = Account::new("invalid", "pw");
        invalid.set_hoster(Some("example.test"));
        invalid.set_valid(false, 1_000);
        let valid = Account::new("valid", "pw");
        let mut valid_mut = valid;
        valid_mut.set_hoster(Some("example.test"));

        let mut disabled_group = CachedAccountGroup::new(AccountGroupRule::Disabled);
        disabled_group.push(CachedAccount::new(
            "example.test",
            Some(&valid_mut),
            Some(&plugin),
        ));
        let mut order_group = CachedAccountGroup::new(AccountGroupRule::Order);
        order_group.push(CachedAccount::new(
            "example.test",
            Some(&disabled),
            Some(&plugin),
        ));
        order_group.push(CachedAccount::new(
            "example.test",
            Some(&invalid),
            Some(&plugin),
        ));
        let order_valid = CachedAccount::new("example.test", Some(&valid_mut), Some(&plugin));
        order_group.push(order_valid.clone());
        let cache = AccountCache::new(vec![disabled_group, order_group]);
        let entries: Vec<_> = cache.iter().collect();
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].get_account().unwrap().get_user(), Some("valid"));
        assert!(!cache.is_customized_cache());
        assert_eq!(AccountCache::none().iter().count(), 0);
        assert!(order_valid.equals(Some(&order_valid.clone())));
        assert!(
            order_valid.equals(Some(&entries[0])),
            "Account.equals 按 hoster/user 值比较"
        );
    }
    #[test]
    fn cached_account_can_handle_applies_account_info_traffic_rules() {
        let plugin = CachePlugin::new("traffic.test");
        let mut account = Account::new("alice", "pw");
        account.set_hoster(Some("traffic.test"));
        let mut info = AccountInfo::default();
        account.set_account_info(Some(info.clone()));
        let mut link = DownloadLink::new("f.bin", "https://traffic.test/f.bin", "traffic.test");
        link.set_download_size(1_000);

        // trafficLeft=0 且不可补满 -> 流量不足，canHandle=false。
        info.set_traffic_refill(false);
        info.set_traffic_left(0);
        account.set_account_info(Some(info.clone()));
        let cached = CachedAccount::new("traffic.test", Some(&account), Some(&plugin));
        assert!(!cached.can_handle(&link, None));

        info.set_traffic_left(2_000);
        account.set_account_info(Some(info.clone()));
        let cached = CachedAccount::new("traffic.test", Some(&account), Some(&plugin));
        assert!(cached.can_handle(&link, None));

        // 剩余 500 < 需下载 1000：不可补满 false；可补满对应 WaitForTraffic，bool 同样 false。
        info.set_traffic_left(500);
        account.set_account_info(Some(info.clone()));
        assert!(
            !CachedAccount::new("traffic.test", Some(&account), Some(&plugin))
                .can_handle(&link, None)
        );
        info.set_traffic_refill(true);
        account.set_account_info(Some(info.clone()));
        assert!(
            !CachedAccount::new("traffic.test", Some(&account), Some(&plugin))
                .can_handle(&link, None)
        );

        // 特殊流量 / 不限流量直接放行。
        info.set_special_traffic(true);
        account.set_account_info(Some(info.clone()));
        assert!(
            CachedAccount::new("traffic.test", Some(&account), Some(&plugin))
                .can_handle(&link, None)
        );
        info.set_special_traffic(false);
        info.set_unlimited_traffic();
        account.set_account_info(Some(info));
        assert!(
            CachedAccount::new("traffic.test", Some(&account), Some(&plugin))
                .can_handle(&link, None)
        );
    }
}
