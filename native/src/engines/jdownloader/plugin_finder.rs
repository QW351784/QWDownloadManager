//! 逐行移植自 JDownloader 2 `src/org/jdownloader/plugins/controller/host/PluginFinder.java`：
//! host 重写链分派、结果缓存、坏插件黑名单、ASSIGN_PLUGIN 列表。
//! 上游 Copyright (C) 2009 JD-Team support@jdownloader.org（GPL-3.0，按 AGPL-3.0-or-later 兼容移植）。
//! 说明：本层以 `HostPluginRegistry` 扁平插件目录承载上游 `HostPluginController` 的静态列表，
//! 插件实例即原型（`rewrite_host`/`allow_handle` 均为只读）；`assignPlugin(DownloadLink/Account, boolean)`
//! 已按上游顺序实现（懒解析→插件绑定→onPluginAssigned→fallback 插件）；递归重写增加了循环保护，
//! 避免上游无环假设下出现无限递归。

use std::collections::{HashMap, HashSet};

use super::account::Account;
use super::contract::{DownloadLink, Feature, HostPlugin, HostPluginRegistry};

const BROKEN_PLUGIN_PROBE_HOST: &str = "__plugin_finder_probe__.invalid";

pub struct PluginFinder<'a> {
    registry: &'a HostPluginRegistry,
    host_mappings: HashMap<String, Option<String>>,
    broken_plugins: HashSet<String>,
    assign_plugins: Vec<String>,
}

impl<'a> PluginFinder<'a> {
    pub fn new(registry: &'a HostPluginRegistry) -> Self {
        let mut finder = Self {
            registry,
            host_mappings: HashMap::new(),
            broken_plugins: HashSet::new(),
            assign_plugins: Vec::new(),
        };
        finder.update_cache();
        finder
    }

    pub fn registry(&self) -> &'a HostPluginRegistry {
        self.registry
    }

    fn update_cache(&mut self) {
        self.host_mappings.clear();
        self.assign_plugins = self
            .registry
            .plugins()
            .iter()
            .filter(|plugin| plugin.has_feature(Feature::AssignPlugin))
            .map(|plugin| plugin.host())
            .collect();
        self.broken_plugins.clear();
        self.blacklist_broken_plugins();
        self.host_mappings.clear();
    }

    /// 对应 `blacklistBrokenPlugins()`：用一个不可解析的探针 host 反复 `assignHost`，
    /// 若仍被分派到某个插件，则说明该插件的 `rewriteHost` 会把任意 host 重写回自身，记入黑名单。
    fn blacklist_broken_plugins(&mut self) {
        loop {
            self.host_mappings.remove(BROKEN_PLUGIN_PROBE_HOST);
            let mut visiting = HashSet::new();
            let Some(assigned) = self.assign_host_inner(BROKEN_PLUGIN_PROBE_HOST, &mut visiting)
            else {
                break;
            };
            let Some(plugin) = self.registry.find_exact_host(&assigned) else {
                break;
            };
            let id = plugin.host().to_ascii_lowercase();
            if !self.broken_plugins.insert(id) {
                break;
            }
        }
    }

    pub fn list_assign_plugins(&self) -> &[String] {
        &self.assign_plugins
    }

    /// 对应 `getPlugin(LazyHostPlugin)`：本项目插件注册表直接持有原型实例，返回该插件。
    pub fn get_plugin(&self, host: &str) -> Option<&'a dyn HostPlugin> {
        self.registry.find_exact_host(host)
    }

    /// 对应 `assignHost(String)`：返回重写链最终落到的规范插件 host。
    pub fn assign_host(&mut self, host: &str) -> Option<String> {
        let mut visiting = HashSet::new();
        self.assign_host_inner(host, &mut visiting)
    }

    /// 对应 `_assignHost(String host)`：
    /// 1. 命中注册表插件时：无 rewrite 直接返回；有 rewrite 且结果忽略大小写等于自身返回，
    ///    非空且不同则沿结果继续递归；
    /// 2. 否则遍历全部带 rewrite 的未拉黑插件，命中自身直接返回，命中其他非空 host 递归；
    /// 3. 均未命中缓存 `None` 并返回 `null`。
    fn assign_host_inner(&mut self, host: &str, visiting: &mut HashSet<String>) -> Option<String> {
        if let Some(cached) = self.host_mappings.get(host) {
            return cached.clone();
        }
        let visit_key = host.to_ascii_lowercase();
        if !visiting.insert(visit_key.clone()) {
            // 上游未显式处理 rewriteHost 循环；这里直接落空，避免递归爆栈。
            return None;
        }
        let registry = self.registry;
        if let Some(plugin) = registry.find_exact_host(host) {
            if !plugin.has_rewrite() {
                let canonical = plugin.host();
                self.host_mappings
                    .insert(host.to_string(), Some(canonical.clone()));
                visiting.remove(&visit_key);
                return Some(canonical);
            }
            if let Some(rewritten) = plugin.rewrite_host(Some(host)) {
                if rewritten.eq_ignore_ascii_case(host) {
                    let canonical = plugin.host();
                    self.host_mappings
                        .insert(host.to_string(), Some(canonical.clone()));
                    visiting.remove(&visit_key);
                    return Some(canonical);
                } else if !rewritten.is_empty() {
                    let resolved = self.assign_host_inner(&rewritten, visiting);
                    self.host_mappings
                        .insert(host.to_string(), resolved.clone());
                    visiting.remove(&visit_key);
                    return resolved;
                }
            }
        }
        let candidates: Vec<&dyn HostPlugin> = registry
            .plugins()
            .iter()
            .filter(|plugin| {
                plugin.has_rewrite()
                    && !self
                        .broken_plugins
                        .contains(&plugin.host().to_ascii_lowercase())
            })
            .map(|plugin| plugin.as_ref())
            .collect();
        for candidate in candidates {
            let Some(rewritten) = candidate.rewrite_host(Some(host)) else {
                continue;
            };
            if rewritten.eq_ignore_ascii_case(host) {
                let canonical = candidate.host();
                self.host_mappings
                    .insert(host.to_string(), Some(canonical.clone()));
                visiting.remove(&visit_key);
                return Some(canonical);
            } else if !rewritten.is_empty() {
                let resolved = self.assign_host_inner(&rewritten, visiting);
                self.host_mappings
                    .insert(host.to_string(), resolved.clone());
                visiting.remove(&visit_key);
                return resolved;
            }
        }
        self.host_mappings.insert(host.to_string(), None);
        visiting.remove(&visit_key);
        None
    }

    /// 对应 `PluginFinder.assignPlugin(Account acc, boolean assignPlugin)`（账号分支）：
    /// 先按 `acc.getHoster()` 解析插件；命中且插件为 premium/offline 时执行
    /// `PluginForHost.assignPlugin(Account)`（旧 host 追加进 hosterHistory、hoster 设为插件规范 host），
    /// 返回最终插件 host；未命中或非 premium/offline 插件返回 `None`（调用方保留原 hoster）。
    /// 说明：`assignPlugin=false` 时只做插件归属判定，不改写账号 hoster/history。
    pub fn assign_plugin_account(
        &mut self,
        account: &mut Account,
        assign_plugin: bool,
    ) -> Option<String> {
        let old_host = account.get_hoster().map(str::to_string)?;
        let resolved_host = self.assign_host(&old_host)?;
        let plugin = self.registry.find_exact_host(&resolved_host)?;
        if !(plugin.is_premium_plugin() || plugin.is_offline_plugin()) {
            return None;
        }
        let canonical_host = plugin.host();
        if assign_plugin {
            let mut history = account
                .get_hoster_history()
                .map(|items| items.to_vec())
                .unwrap_or_default();
            if !history.iter().any(|item| item == &old_host) {
                history.push(old_host);
            }
            account.set_hoster_history(Some(&history));
            account.set_hoster(Some(&canonical_host));
        }
        Some(canonical_host)
    }

    /// 对应 `PluginFinder.assignPlugin(DownloadLink link, boolean assignPlugin)`：
    /// 1. `_assignHost(link.getHost())` 命中插件后，若 `assign_plugin=false` 直接返回插件 host；
    ///    否则调用 `plugin.assignPlugin(link)`，成功后再调 `onPluginAssigned(link)` 返回插件 host；
    ///    返回 `false`/未命中则继续回退；
    /// 2. 回退到注册表中第一个 `isFallbackPlugin()` 插件，同样按 `assign_plugin` 决定是否绑定；
    /// 3. 均失败返回 `None`（对应上游 `Could not assign any plugin for link`）。
    pub fn assign_plugin_to_link(
        &mut self,
        link: &mut DownloadLink,
        assign_plugin: bool,
    ) -> Option<String> {
        let current_host = link.get_host().to_string();
        if let Some(resolved_host) = self.assign_host(&current_host) {
            if let Some(plugin) = self.registry.find_exact_host(&resolved_host) {
                if !assign_plugin {
                    return Some(plugin.host());
                }
                // DirectHTTP.assignPlugin 覆盖：当链接 host 仍是 DirectHTTP 时，先把链接交给
                // ASSIGN_PLUGIN 列表中的专用插件，全部失败后再执行 DirectHTTP 默认绑定。
                if plugin.is_direct_http_plugin()
                    && plugin.host().eq_ignore_ascii_case(link.get_host())
                {
                    let assign_hosts = self.assign_plugins.clone();
                    for candidate_host in assign_hosts {
                        if candidate_host.eq_ignore_ascii_case(&plugin.host()) {
                            continue;
                        }
                        let Some(candidate) = self.registry.find_exact_host(&candidate_host) else {
                            continue;
                        };
                        if candidate.assign_plugin(link) {
                            candidate.on_plugin_assigned(link);
                            return Some(candidate.host());
                        }
                    }
                }
                if plugin.assign_plugin(link) {
                    plugin.on_plugin_assigned(link);
                    return Some(plugin.host());
                }
            }
        }
        let fallback_host = self
            .registry
            .plugins()
            .iter()
            .find(|plugin| plugin.is_fallback_plugin())
            .map(|plugin| plugin.host());
        if let Some(fallback_host) = fallback_host {
            if let Some(plugin) = self.registry.find_exact_host(&fallback_host) {
                if !assign_plugin || plugin.assign_plugin(link) {
                    if assign_plugin {
                        plugin.on_plugin_assigned(link);
                    }
                    return Some(plugin.host());
                }
            }
        }
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engines::jdownloader::contract::{
        AvailableStatus, DownloadLink, HostPluginDescriptor, PluginException,
    };

    struct TestPlugin {
        descriptor: HostPluginDescriptor,
        features: Vec<Feature>,
        sites: Vec<String>,
        offline: bool,
        fallback: bool,
        has_rewrite: bool,
        has_allow_handle: bool,
        premium: bool,
        reject_assign: bool,
        assigned_hook: bool,
        direct_http: bool,
        rewrite: Option<fn(&str) -> Option<String>>,
    }

    impl TestPlugin {
        fn new(host: &str) -> Self {
            Self {
                descriptor: HostPluginDescriptor {
                    names: vec![host.to_string()],
                    urls: vec![format!("https://{host}/.*")],
                    interface_version: 2,
                    revision: "1".to_string(),
                },
                features: Vec::new(),
                sites: Vec::new(),
                offline: false,
                fallback: false,
                has_rewrite: false,
                has_allow_handle: false,
                premium: false,
                reject_assign: false,
                assigned_hook: false,
                direct_http: false,
                rewrite: None,
            }
        }

        fn premium(mut self) -> Self {
            self.premium = true;
            self
        }

        fn reject_assign(mut self) -> Self {
            self.reject_assign = true;
            self
        }

        fn assigned_hook(mut self) -> Self {
            self.assigned_hook = true;
            self
        }

        fn direct_http(mut self) -> Self {
            self.direct_http = true;
            self
        }

        fn with_feature(mut self, feature: Feature) -> Self {
            self.features.push(feature);
            self
        }

        fn with_rewrite(mut self, rewrite: fn(&str) -> Option<String>) -> Self {
            self.has_rewrite = true;
            self.rewrite = Some(rewrite);
            self
        }

        fn boxed(self) -> Box<dyn HostPlugin> {
            Box::new(self)
        }
    }

    impl HostPlugin for TestPlugin {
        fn descriptor(&self) -> &HostPluginDescriptor {
            &self.descriptor
        }

        fn features(&self) -> Vec<Feature> {
            self.features.clone()
        }

        fn sites_supported(&self) -> Vec<String> {
            if self.sites.is_empty() {
                HostPlugin::sites_supported(self)
            } else {
                self.sites.clone()
            }
        }

        fn is_offline_plugin(&self) -> bool {
            self.offline
        }

        fn is_fallback_plugin(&self) -> bool {
            self.fallback
        }

        fn has_rewrite(&self) -> bool {
            self.has_rewrite
        }

        fn has_allow_handle(&self) -> bool {
            self.has_allow_handle
        }

        fn is_premium_enabled(&self) -> bool {
            self.premium
        }

        fn is_direct_http_plugin(&self) -> bool {
            self.direct_http
        }

        fn assign_plugin(&self, link: &mut DownloadLink) -> bool {
            if self.reject_assign {
                return false;
            }
            link.set_host(self.host());
            link.set_default_plugin_host(Some(self.host()));
            true
        }

        fn on_plugin_assigned(&self, link: &mut DownloadLink) {
            if self.assigned_hook {
                link.set_final_file_name(format!("assigned:{}", self.host()));
            }
        }

        fn allow_handle(&self, _link: &DownloadLink, other: &dyn HostPlugin) -> bool {
            self.has_allow_handle && other.host() != "blocked-by"
        }

        fn rewrite_host(&self, host: Option<&str>) -> Option<String> {
            if let Some(rewrite) = self.rewrite {
                return rewrite(host.unwrap_or(""));
            }
            HostPlugin::rewrite_host(self, host)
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
    }

    #[test]
    fn exact_and_rewrite_chain_resolution() {
        fn rewrite_alias(host: &str) -> Option<String> {
            match host {
                "alias" => Some("target".to_string()),
                "target" => Some("target".to_string()),
                "mirror" => Some("alias".to_string()),
                _ => None,
            }
        }
        fn rewrite_self(host: &str) -> Option<String> {
            (host == "self").then(|| "self".to_string())
        }
        let mut registry = HostPluginRegistry::new();
        registry.register(TestPlugin::new("target").boxed());
        registry.register(TestPlugin::new("untouched").boxed());
        registry.register(
            TestPlugin::new("rewriter")
                .with_rewrite(rewrite_alias)
                .boxed(),
        );
        registry.register(TestPlugin::new("self").with_rewrite(rewrite_self).boxed());
        let mut finder = PluginFinder::new(&registry);

        assert_eq!(finder.assign_host("target"), Some("target".to_string()));
        assert_eq!(
            finder.assign_host("untouched"),
            Some("untouched".to_string())
        );
        assert_eq!(finder.assign_host("alias"), Some("target".to_string()));
        assert_eq!(finder.assign_host("mirror"), Some("target".to_string()));
        assert_eq!(finder.assign_host("self"), Some("self".to_string()));
        assert_eq!(finder.assign_host("missing"), None);
        // 缓存命中（再次查询仍返回相同结果）
        assert_eq!(finder.assign_host("alias"), Some("target".to_string()));
        assert_eq!(finder.get_plugin("untouched").unwrap().host(), "untouched");
    }

    #[test]
    fn rewrite_cycles_do_not_recurse_forever() {
        fn rewrite_a(host: &str) -> Option<String> {
            (host == "a" || host == "b").then(|| "b".to_string())
        }
        fn rewrite_b(host: &str) -> Option<String> {
            (host == "a" || host == "b").then(|| "a".to_string())
        }
        let mut registry = HostPluginRegistry::new();
        registry.register(TestPlugin::new("a").with_rewrite(rewrite_a).boxed());
        registry.register(TestPlugin::new("b").with_rewrite(rewrite_b).boxed());
        let mut finder = PluginFinder::new(&registry);
        assert_eq!(finder.assign_host("a"), None);
        assert_eq!(finder.assign_host("b"), None);
    }

    #[test]
    fn broken_plugins_are_blacklisted_and_assign_plugins_listed() {
        fn always_broken(_host: &str) -> Option<String> {
            Some("broken".to_string())
        }
        let mut registry = HostPluginRegistry::new();
        registry.register(
            TestPlugin::new("broken")
                .with_rewrite(always_broken)
                .boxed(),
        );
        let mut assigner = TestPlugin::new("assigner");
        assigner.features.push(Feature::AssignPlugin);
        registry.register(assigner.boxed());
        let mut finder = PluginFinder::new(&registry);
        assert_eq!(finder.list_assign_plugins(), &["assigner".to_string()]);
        // 探针被 "broken" 插件重写为自身后，该插件进入黑名单，不再参与候选扫描。
        assert_eq!(finder.assign_host("unknown"), None);
        // 直接精确命中的 host 仍按自身 rewrite 语义返回。
        assert_eq!(finder.assign_host("broken"), Some("broken".to_string()));
    }

    #[test]
    fn account_assignment_rewrites_hoster_history_for_premium_only() {
        fn rewrite_to_premium(host: &str) -> Option<String> {
            match host {
                "oldhost" | "premium" => Some("premium".to_string()),
                _ => None,
            }
        }
        let mut registry = HostPluginRegistry::new();
        registry.register(
            TestPlugin::new("premium")
                .premium()
                .with_rewrite(rewrite_to_premium)
                .boxed(),
        );
        registry.register(TestPlugin::new("freehost").boxed());
        let mut finder = PluginFinder::new(&registry);

        let mut account = Account::new("alice", "pw");
        account.set_hoster(Some("oldhost"));
        assert_eq!(
            finder.assign_plugin_account(&mut account, true),
            Some("premium".to_string())
        );
        assert_eq!(account.get_hoster(), Some("premium"));
        assert_eq!(
            account.get_hoster_history(),
            Some(&["oldhost".to_string()][..])
        );
        // 再次绑定会把当前 host 也追加进历史（与上游 assignPlugin(Account) 一致）。
        assert_eq!(
            finder.assign_plugin_account(&mut account, true),
            Some("premium".to_string())
        );
        assert_eq!(
            account.get_hoster_history(),
            Some(&["oldhost".to_string(), "premium".to_string()][..])
        );

        // assignPlugin=false 只判定归属，不改写账号。
        let mut dry_run = Account::new("bob", "pw");
        dry_run.set_hoster(Some("oldhost"));
        assert_eq!(
            finder.assign_plugin_account(&mut dry_run, false),
            Some("premium".to_string())
        );
        assert_eq!(dry_run.get_hoster(), Some("oldhost"));
        assert_eq!(dry_run.get_hoster_history(), None);

        // 非 premium 且非 offline 插件不会被绑定，账号保持原 host。
        let mut free = Account::new("carol", "pw");
        free.set_hoster(Some("freehost"));
        assert_eq!(finder.assign_plugin_account(&mut free, true), None);
        assert_eq!(free.get_hoster(), Some("freehost"));
        assert_eq!(free.get_hoster_history(), None);
    }

    #[test]
    fn link_assignment_handles_rewrite_dry_run_reject_and_fallback() {
        fn rewrite_old(host: &str) -> Option<String> {
            (host == "oldhost").then(|| "normal".to_string())
        }
        let mut registry = HostPluginRegistry::new();
        registry.register(
            TestPlugin::new("rewriter")
                .with_rewrite(rewrite_old)
                .boxed(),
        );
        registry.register(TestPlugin::new("normal").assigned_hook().boxed());
        registry.register(TestPlugin::new("reject").reject_assign().boxed());
        let mut finder = PluginFinder::new(&registry);

        let mut link = DownloadLink::new("a.bin", "https://example/a.bin", "oldhost");
        assert_eq!(
            finder.assign_plugin_to_link(&mut link, false),
            Some("normal".to_string())
        );
        assert_eq!(link.get_host(), "oldhost");
        assert_eq!(link.get_default_plugin_host(), None);
        assert_eq!(link.get_final_file_name(), None);
        assert_eq!(link.get_live_plugin_host(), None);

        assert_eq!(
            finder.assign_plugin_to_link(&mut link, true),
            Some("normal".to_string())
        );
        assert_eq!(link.get_host(), "normal");
        assert_eq!(link.get_default_plugin_host(), Some("normal"));
        assert_eq!(link.get_final_file_name(), Some("assigned:normal"));

        // 拒绝绑定 -> 无 fallback -> None，链接保持原样。
        let mut rejected = DownloadLink::new("r.bin", "https://example/r.bin", "reject");
        assert_eq!(finder.assign_plugin_to_link(&mut rejected, true), None);
        assert_eq!(rejected.get_host(), "reject");
        assert_eq!(rejected.get_default_plugin_host(), None);

        // 加入 fallback 插件后，拒绝绑定会自动落到 fallback。
        let mut fallback = TestPlugin::new("fallback");
        fallback.fallback = true;
        fallback = fallback.assigned_hook();
        registry.register(fallback.boxed());
        let mut finder_with_fallback = PluginFinder::new(&registry);
        let mut rejected = DownloadLink::new("r.bin", "https://example/r.bin", "reject");
        assert_eq!(
            finder_with_fallback.assign_plugin_to_link(&mut rejected, true),
            Some("fallback".to_string())
        );
        assert_eq!(rejected.get_host(), "fallback");
        assert_eq!(rejected.get_default_plugin_host(), Some("fallback"));
        assert_eq!(rejected.get_final_file_name(), Some("assigned:fallback"));

        // 完全未命中且存在 fallback 时同样走 fallback。
        let mut unknown = DownloadLink::new("u.bin", "https://example/u.bin", "unknown");
        assert_eq!(
            finder_with_fallback.assign_plugin_to_link(&mut unknown, true),
            Some("fallback".to_string())
        );
        assert_eq!(unknown.get_host(), "fallback");
    }

    #[test]
    fn direct_http_link_delegates_to_assign_plugins_before_self() {
        let mut registry = HostPluginRegistry::new();
        registry.register(TestPlugin::new("directhttp").direct_http().boxed());
        registry.register(
            TestPlugin::new("special")
                .assigned_hook()
                .with_feature(Feature::AssignPlugin)
                .boxed(),
        );
        let mut finder = PluginFinder::new(&registry);
        let mut link = DownloadLink::new("v.bin", "https://x/v.bin", "directhttp");
        assert_eq!(
            finder.assign_plugin_to_link(&mut link, true),
            Some("special".to_string())
        );
        assert_eq!(link.get_host(), "special");
        assert_eq!(link.get_default_plugin_host(), Some("special"));
        assert_eq!(link.get_final_file_name(), Some("assigned:special"));

        // AssignPlugin 插件拒绝时回到 DirectHTTP 自身默认绑定。
        let mut registry = HostPluginRegistry::new();
        registry.register(TestPlugin::new("directhttp").direct_http().boxed());
        registry.register(
            TestPlugin::new("special")
                .reject_assign()
                .with_feature(Feature::AssignPlugin)
                .boxed(),
        );
        let mut finder = PluginFinder::new(&registry);
        let mut link = DownloadLink::new("v.bin", "https://x/v.bin", "directhttp");
        assert_eq!(
            finder.assign_plugin_to_link(&mut link, true),
            Some("directhttp".to_string())
        );
        assert_eq!(link.get_host(), "directhttp");
        assert_eq!(link.get_default_plugin_host(), Some("directhttp"));
    }
}
