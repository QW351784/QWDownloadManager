//! 逐行移植自 JDownloader 2 `org.jdownloader.controlling.domainrules`：
//! `DomainRule.java`、`CompiledDomainRule.java`、`DomainRuleSet.java`、
//! `DomainRuleController.java` 的模型、正则匹配与规则集创建部分。
//! 上游 Copyright (C) JD-Team support@jdownloader.org（GPL-3.0，按 AGPL-3.0-or-later 兼容移植）。
//! 未移植：GUI 弹窗/事件监听（`DomainRuleControllerEventSender`）与全局 `CFG_GENERAL` 配置读写，
//! 规则列表由调用方传入并可通过 [`DomainRuleController::from_rules`] 重建。

use regex::Regex;
use serde::{Deserialize, Serialize};

/// 对应 `org.jdownloader.controlling.domainrules.DomainRule`（Storable 字段与默认值）。
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct DomainRule {
    filename_pattern: Option<String>,
    account_pattern: Option<String>,
    plugin_pattern: Option<String>,
    domain_pattern: Option<String>,
    enabled: bool,
    max_simultan_downloads: i32,
    max_chunks: Option<i32>,
    allow_to_exceed_the_global_limit: bool,
}

impl Default for DomainRule {
    fn default() -> Self {
        Self {
            filename_pattern: None,
            account_pattern: None,
            plugin_pattern: None,
            domain_pattern: None,
            enabled: false,
            max_simultan_downloads: 0,
            max_chunks: None,
            allow_to_exceed_the_global_limit: false,
        }
    }
}

impl DomainRule {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn is_enabled(&self) -> bool {
        self.enabled
    }

    pub fn set_enabled(&mut self, enabled: bool) {
        self.enabled = enabled;
    }

    pub fn get_domain_pattern(&self) -> Option<&str> {
        self.domain_pattern.as_deref()
    }

    pub fn set_domain_pattern(&mut self, pattern: Option<impl Into<String>>) {
        self.domain_pattern = pattern.map(Into::into);
    }

    pub fn get_filename_pattern(&self) -> Option<&str> {
        self.filename_pattern.as_deref()
    }

    pub fn set_filename_pattern(&mut self, pattern: Option<impl Into<String>>) {
        self.filename_pattern = pattern.map(Into::into);
    }

    pub fn get_plugin_pattern(&self) -> Option<&str> {
        self.plugin_pattern.as_deref()
    }

    pub fn set_plugin_pattern(&mut self, pattern: Option<impl Into<String>>) {
        self.plugin_pattern = pattern.map(Into::into);
    }

    pub fn get_account_pattern(&self) -> Option<&str> {
        self.account_pattern.as_deref()
    }

    pub fn set_account_pattern(&mut self, pattern: Option<impl Into<String>>) {
        self.account_pattern = pattern.map(Into::into);
    }

    pub fn is_allow_to_exceed_the_global_limit(&self) -> bool {
        self.allow_to_exceed_the_global_limit
    }

    pub fn set_allow_to_exceed_the_global_limit(&mut self, allow: bool) {
        self.allow_to_exceed_the_global_limit = allow;
    }

    pub fn get_max_simultan_downloads(&self) -> i32 {
        self.max_simultan_downloads
    }

    pub fn set_max_simultan_downloads(&mut self, max: i32) {
        self.max_simultan_downloads = max;
    }

    pub fn get_max_chunks(&self) -> Option<i32> {
        self.max_chunks
    }

    pub fn set_max_chunks(&mut self, max_chunks: Option<i32>) {
        self.max_chunks = max_chunks;
    }
}

fn compile_java_matches_pattern(pattern: Option<&str>) -> Result<Option<Regex>, regex::Error> {
    match pattern {
        None => Ok(None),
        // Java Pattern.compile(pattern, Pattern.DOTALL) + matcher.matches() 等价于
        // DOTALL 模式下整串锚定匹配（`\A`/`\z` 避免 `$` 允许尾随换行的差异）。
        Some(pattern) => Ok(Some(Regex::new(&format!(r"(?s)\A(?:{pattern})\z"))?)),
    }
}

/// 对应 `org.jdownloader.controlling.domainrules.CompiledDomainRule`。
#[derive(Clone, Debug)]
pub struct CompiledDomainRule {
    rule: DomainRule,
    domain_pattern: Option<Regex>,
    account_pattern: Option<Regex>,
    filename_pattern: Option<Regex>,
    plugin_pattern: Option<Regex>,
}

impl CompiledDomainRule {
    pub fn new(rule: DomainRule) -> Result<Self, regex::Error> {
        let domain_pattern = compile_java_matches_pattern(rule.get_domain_pattern())?;
        let account_pattern = compile_java_matches_pattern(rule.get_account_pattern())?;
        let plugin_pattern = compile_java_matches_pattern(rule.get_plugin_pattern())?;
        let filename_pattern = compile_java_matches_pattern(rule.get_filename_pattern())?;
        Ok(Self {
            rule,
            domain_pattern,
            account_pattern,
            filename_pattern,
            plugin_pattern,
        })
    }

    /// 对应 `matches(Account account, String domain, String plugin, String filename)`：
    /// 判空转 `""`，按 account → filename → domain → plugin 顺序逐个检查 `matches()`。
    pub fn matches(
        &self,
        account_user: Option<&str>,
        domain: Option<&str>,
        plugin: Option<&str>,
        filename: Option<&str>,
    ) -> bool {
        if let Some(pattern) = &self.account_pattern {
            if !pattern.is_match(account_user.unwrap_or("")) {
                return false;
            }
        }
        if let Some(pattern) = &self.filename_pattern {
            if !pattern.is_match(filename.unwrap_or("")) {
                return false;
            }
        }
        if let Some(pattern) = &self.domain_pattern {
            if !pattern.is_match(domain.unwrap_or("")) {
                return false;
            }
        }
        if let Some(pattern) = &self.plugin_pattern {
            if !pattern.is_match(plugin.unwrap_or("")) {
                return false;
            }
        }
        true
    }

    pub fn get_max_simultan_downloads(&self) -> i32 {
        self.rule.get_max_simultan_downloads()
    }

    pub fn is_allow_to_exceed_the_global_limit(&self) -> bool {
        self.rule.is_allow_to_exceed_the_global_limit()
    }

    pub fn rule(&self) -> &DomainRule {
        &self.rule
    }
}

/// 对应 `org.jdownloader.controlling.domainrules.DomainRuleSet`：
/// 上游 `ArrayList<CompiledDomainRule>` + 按对象身份为键的 `HashMap<..., AtomicInteger>`。
/// 本模型保持规则插入顺序，并为每条规则保存一个独立计数器。
#[derive(Clone, Debug, Default)]
pub struct DomainRuleSet {
    rules: Vec<CompiledDomainRule>,
    counters: Vec<usize>,
}

impl DomainRuleSet {
    pub fn new() -> Self {
        Self::default()
    }

    /// 对应 `add(CompiledDomainRule e)`：计数表写入 0 并追加规则。
    pub fn add(&mut self, rule: CompiledDomainRule) {
        self.rules.push(rule);
        self.counters.push(0);
    }

    pub fn len(&self) -> usize {
        self.rules.len()
    }

    pub fn is_empty(&self) -> bool {
        self.rules.is_empty()
    }

    /// 对应 `getMap().entrySet()`：返回 `(rule, counter)` 当前快照。
    pub fn entries(&self) -> Vec<(&CompiledDomainRule, usize)> {
        self.rules
            .iter()
            .zip(self.counters.iter().copied())
            .collect()
    }

    pub fn counters(&self) -> &[usize] {
        &self.counters
    }

    /// 对应 `s.getValue().incrementAndGet()`。
    pub fn increment_counter(&mut self, index: usize) -> usize {
        self.counters[index] += 1;
        self.counters[index]
    }

    /// 对应 `s.getValue().get()`。
    pub fn counter(&self, index: usize) -> usize {
        self.counters[index]
    }

    pub fn rules(&self) -> &[CompiledDomainRule] {
        &self.rules
    }
}

/// 对应 `org.jdownloader.controlling.domainrules.DomainRuleController` 的规则编译缓存。
#[derive(Clone, Debug, Default)]
pub struct DomainRuleController {
    rules: Vec<CompiledDomainRule>,
    max_simultane_downloads: i32,
}

impl DomainRuleController {
    /// 对应 `update()`：过滤 `null`/disabled，逐个编译（非法正则在 Java 中捕获异常并跳过），
    /// 统计启用且允许突破全局上限规则的最大 `maxSimultanDownloads`。
    pub fn from_rules(rules: &[DomainRule]) -> Self {
        let mut compiled_rules = Vec::new();
        let mut max_downloads = 0;
        for rule in rules {
            if !rule.is_enabled() {
                continue;
            }
            let Ok(compiled) = CompiledDomainRule::new(rule.clone()) else {
                continue;
            };
            if compiled.is_allow_to_exceed_the_global_limit() {
                max_downloads = max_downloads.max(compiled.get_max_simultan_downloads());
            }
            compiled_rules.push(compiled);
        }
        Self {
            rules: compiled_rules,
            max_simultane_downloads: max_downloads,
        }
    }

    pub fn update(&mut self, rules: &[DomainRule]) {
        *self = Self::from_rules(rules);
    }

    pub fn get_max_simultan_downloads(&self) -> i32 {
        self.max_simultane_downloads
    }

    pub fn rules(&self) -> &[CompiledDomainRule] {
        &self.rules
    }

    /// 对应 `createRuleSet(Account account, String downloadDomain, String pluginDomain, String name)`。
    pub fn create_rule_set(
        &self,
        account_user: Option<&str>,
        download_domain: Option<&str>,
        plugin_domain: Option<&str>,
        name: Option<&str>,
    ) -> DomainRuleSet {
        let mut set = DomainRuleSet::new();
        for rule in &self.rules {
            if rule.matches(account_user, download_domain, plugin_domain, name) {
                set.add(rule.clone());
            }
        }
        set
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rule(
        enabled: bool,
        max: i32,
        allow_exceed: bool,
        domain: Option<&str>,
        filename: Option<&str>,
        account: Option<&str>,
        plugin: Option<&str>,
    ) -> DomainRule {
        let mut rule = DomainRule::new();
        rule.set_enabled(enabled);
        rule.set_max_simultan_downloads(max);
        rule.set_allow_to_exceed_the_global_limit(allow_exceed);
        rule.set_domain_pattern(domain);
        rule.set_filename_pattern(filename);
        rule.set_account_pattern(account);
        rule.set_plugin_pattern(plugin);
        rule
    }

    #[test]
    fn compiled_rule_matches_full_string_dotall_and_handles_nulls() {
        let full = rule(
            true,
            3,
            true,
            Some("example\\.com"),
            Some("clip.*\\d+\\.mp4"),
            Some("user\\d+"),
            Some("Direct.*"),
        );
        let compiled = CompiledDomainRule::new(full).unwrap();
        assert!(compiled.matches(
            Some("user42"),
            Some("example.com"),
            Some("DirectHTTP"),
            Some("clip\n1.mp4")
        ));
        assert!(!compiled.matches(
            Some("user42"),
            Some("example.com"),
            Some("DirectHTTP"),
            Some("prefix clip 1.mp4")
        ));
        assert!(!compiled.matches(
            None,
            Some("example.com"),
            Some("DirectHTTP"),
            Some("clip1.mp4")
        ));
        assert!(!compiled.matches(Some("user42"), None, Some("DirectHTTP"), Some("clip1.mp4")));
        assert_eq!(compiled.get_max_simultan_downloads(), 3);
        assert!(compiled.is_allow_to_exceed_the_global_limit());

        // 无论 Null 参数还是模式本身为 None：空串与未设置模式匹配语义。
        let only_domain =
            CompiledDomainRule::new(rule(true, 1, false, Some(".*"), None, Some(""), None))
                .unwrap();
        assert!(only_domain.matches(None, None, Some("anything"), None));
        assert!(!only_domain.matches(Some("u"), None, Some("anything"), None));

        // `$` 默认允许结尾换行的差异：Java matches 必须整串，空模式不匹配非空/空均按原样。
        let exact =
            CompiledDomainRule::new(rule(true, 1, false, Some("abc"), None, None, None)).unwrap();
        assert!(exact.matches(None, Some("abc"), None, None));
        assert!(!exact.matches(None, Some("abc\n"), None, None));
        assert!(!exact.matches(None, Some(" abc"), None, None));
    }

    #[test]
    fn controller_filters_disabled_invalid_rules_and_creates_rule_set_counts() {
        let rules = vec![
            rule(true, 2, true, Some("example\\.com"), None, None, None),
            rule(false, 100, true, Some("example\\.com"), None, None, None),
            rule(true, 9, true, Some("["), None, None, None), // 非法正则跳过
            rule(true, 5, true, Some("other\\.com"), None, None, None),
            rule(true, 1, false, Some("example\\.com"), None, None, None),
        ];
        let controller = DomainRuleController::from_rules(&rules);
        assert_eq!(controller.rules().len(), 3);
        assert_eq!(controller.get_max_simultan_downloads(), 5);
        let mut set = controller.create_rule_set(None, Some("example.com"), None, Some("clip.mp4"));
        assert_eq!(set.len(), 2);
        assert!(set.entries().iter().all(|(_, count)| *count == 0));
        assert_eq!(set.increment_counter(0), 1);
        assert_eq!(set.increment_counter(1), 1);
        assert_eq!(set.increment_counter(0), 2);
        assert_eq!(set.counters(), &[2, 1]);
        assert_eq!(set.entries()[0].1, 2);
        let empty = controller.create_rule_set(None, Some("nope.example"), None, None);
        assert!(empty.is_empty());
        let _ = set.rules();
    }

    #[test]
    fn domain_rule_storable_json_camel_case_round_trips_with_defaults() {
        let json = r#"{"enabled":true,"maxSimultanDownloads":4,"allowToExceedTheGlobalLimit":true,"maxChunks":2,"filenamePattern":"a.*","accountPattern":"b.*","pluginPattern":"c.*","domainPattern":"d.*"}"#;
        let rule: DomainRule = serde_json::from_str(json).unwrap();
        assert!(rule.is_enabled());
        assert_eq!(rule.get_max_simultan_downloads(), 4);
        assert!(rule.is_allow_to_exceed_the_global_limit());
        assert_eq!(rule.get_max_chunks(), Some(2));
        assert_eq!(rule.get_filename_pattern(), Some("a.*"));
        assert_eq!(rule.get_account_pattern(), Some("b.*"));
        assert_eq!(rule.get_plugin_pattern(), Some("c.*"));
        assert_eq!(rule.get_domain_pattern(), Some("d.*"));
        let empty: DomainRule = serde_json::from_str("{}").unwrap();
        assert_eq!(empty, DomainRule::default());
        assert!(!empty.is_enabled());
        assert_eq!(empty.get_max_simultan_downloads(), 0);
        assert_eq!(empty.get_max_chunks(), None);
        let text = serde_json::to_string(&rule).unwrap();
        assert!(text.contains("\"maxSimultanDownloads\":4"));
        assert!(text.contains("\"allowToExceedTheGlobalLimit\":true"));
    }
}
