//! 逐行移植自 JDownloader 2 `src/jd/controlling/{AccountController.java,AccountControllerEvent.java,AccountPropertyChangedEvent.java}`：
//! 账号注册表去重/合并、已启用/有效/临时禁用/多主机账号查询、账号检查前置判定、
//! 多主机支持映射维护与 premium 升降级/续期事件。
//! 上游 Copyright (C) 2009 JD-Team support@jdownloader.org（GPL-3.0，按 AGPL-3.0-or-later 兼容移植）。
//! 未移植（依赖具体 host 插件/Browser/GUI）：具体插件的 validateLogins/fetchAccountInfo
//! 实现、Browser/验证码生命周期、真实后台线程宿主与磁盘文件导入导出外壳、
//! Swing 事件分发；`load_accounts_with_plugin_finder` 已接入 `PluginFinder` 的插件归属与多主机白名单重写；`AccountSettings` 配置模型
//!（`account_settings.rs`）、延迟落盘/关机保存/5 分钟自动刷新调度
//!（`account_scheduler.rs`）与 `import_accounts_from_settings` 已移植；`updateAccountInfo`
//! 的账号状态机与 `AccountPlugin` 调用顺序（含 `AccountPluginFactory` 插件实例化失败分支
//! 及 ERROR 属性事件）已移植，`ControllerAccountCheckExecutor` 完成 `AccountChecker` 到
//! 共享控制器的线程安全接线。
//! 账号表持久化 DTO（`AccountData`）与 `AccountController.save/loadAccounts` 的 JSON 表
//! 已在 `account_data.rs` 与下方 `save_accounts/load_accounts/from_accounts_json` 移植。

use std::collections::HashMap;

use super::account::{
    Account, AccountError, AccountInfo, AccountProperty, AccountType, IS_MULTI_HOSTER_ACCOUNT,
};
use super::account_checker::{is_account_checker_thread, AccountCheckJob, AccountChecker};
use super::account_data::AccountData;
use super::account_settings::AccountSettings;
use super::contract::{AccountExceptionKind, HostPlugin, PropertyValue};
use super::plugin_finder::PluginFinder;

pub const LAST_KNOWN_ACCOUNT_TYPE_PROPERTY: &str = "lastKnownAccountType";
pub const LAST_KNOWN_VALID_UNTIL_TIMESTAMP_PROPERTY: &str = "lastKnownValidUntilTimeStamp";
/// `AccountController.minimumExtendTime`：续期时长必须超过 24 小时才算有限续期。
pub const MINIMUM_EXTEND_TIME_MS: i64 = 24 * 60 * 60 * 1000;

/// 对应 `AccountControllerEvent.Types`。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AccountControllerEventType {
    Added,
    Removed,
    AccountPropertyUpdate,
    AccountChecked,
    AccountUpOrDowngrade,
}

/// 对应 `AccountUpOrDowngradeEvent` 的纯数据快照。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AccountUpOrDowngrade {
    pub account_id: u64,
    pub is_premium_account: bool,
    pub is_premium_upgraded: bool,
    pub is_premium_downgraded: bool,
    pub is_premium_limited_renewal: bool,
    pub is_premium_unlimited_renewal: bool,
    pub premium_renewal_duration: i64,
    pub expire_time_stamp: i64,
}

/// 对应 `AccountControllerEvent` / `AccountPropertyChangedEvent`（`value` 对应 `AccountProperty.getValue()`）。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AccountControllerEvent {
    pub event_type: AccountControllerEventType,
    pub account_id: u64,
    pub property: Option<AccountProperty>,
    pub value: Option<String>,
    pub up_or_downgrade: Option<AccountUpOrDowngrade>,
}

/// 对应 `AccountController.updateAccountInfo` 中不依赖插件调用的前置判定。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AccountUpdatePrecheck {
    NoPlugin,
    SkipExpired,
    SkipInvalid,
    SkipFresh,
    NeedsCheck,
}

fn temp_disabled_now(account: &Account, now_ms: i64) -> bool {
    if account.get_error() != Some(AccountError::TempDisabled) {
        return false;
    }
    let timeout = account.get_tmp_disabled_timeout();
    timeout < 0 || now_ms < timeout
}

/// 对应 `AccountController.checkAccountUpOrDowngrade`：写入 lastKnown 属性并返回事件数据。
pub fn check_account_up_or_downgrade(
    account: &mut Account,
    now_ms: i64,
) -> Option<AccountUpOrDowngrade> {
    if account.get_account_info().is_none() {
        return None;
    }
    if account.get_error().is_some()
        || account.get_last_valid_timestamp() <= 0
        || !account.has_plugin()
    {
        return None;
    }
    let current_type = account.get_type();
    let last_known_account_type = account
        .get_string_property(
            LAST_KNOWN_ACCOUNT_TYPE_PROPERTY,
            Some(current_type.as_str()),
        )
        .unwrap_or_else(|| AccountType::Unknown.as_str().to_string());
    account.set_property(
        LAST_KNOWN_ACCOUNT_TYPE_PROPERTY.to_string(),
        Some(PropertyValue::Str(current_type.as_str().to_string())),
    );
    let current_valid_until = account.get_valid_premium_until();
    let has_last_known_valid_until = account
        .get_property(LAST_KNOWN_VALID_UNTIL_TIMESTAMP_PROPERTY)
        .is_some();
    let last_known_valid_until = account.get_long_property(
        LAST_KNOWN_VALID_UNTIL_TIMESTAMP_PROPERTY,
        current_valid_until,
    );
    let is_premium_account = matches!(current_type, AccountType::Premium | AccountType::Lifetime);
    let was_premium_account = last_known_account_type == AccountType::Premium.as_str()
        || last_known_account_type == AccountType::Lifetime.as_str();
    let is_premium_upgraded = is_premium_account && !was_premium_account;
    let is_premium_downgraded = !is_premium_account && was_premium_account;
    let is_limited_renewal = current_valid_until > last_known_valid_until
        && current_valid_until - last_known_valid_until > MINIMUM_EXTEND_TIME_MS;
    let is_premium_limited_renewal = is_premium_account && is_limited_renewal;
    let is_unlimited_renewal =
        current_valid_until != last_known_valid_until && current_valid_until == -1;
    let is_premium_unlimited_renewal = is_premium_account && is_unlimited_renewal;
    if is_premium_limited_renewal || is_premium_unlimited_renewal {
        account.set_property(
            LAST_KNOWN_VALID_UNTIL_TIMESTAMP_PROPERTY.to_string(),
            Some(PropertyValue::Int(current_valid_until)),
        );
    } else if is_premium_account && !has_last_known_valid_until {
        account.set_property(
            LAST_KNOWN_VALID_UNTIL_TIMESTAMP_PROPERTY.to_string(),
            Some(PropertyValue::Int(current_valid_until)),
        );
    }
    let renewal_duration = if current_valid_until > 0 {
        if last_known_valid_until > 0 && last_known_valid_until - now_ms > 0 {
            current_valid_until - last_known_valid_until
        } else {
            current_valid_until - now_ms
        }
    } else {
        0
    };
    if is_premium_downgraded
        || is_premium_upgraded
        || is_premium_limited_renewal
        || is_premium_unlimited_renewal
    {
        Some(AccountUpOrDowngrade {
            account_id: account.get_id(),
            is_premium_account,
            is_premium_upgraded,
            is_premium_downgraded,
            is_premium_limited_renewal,
            is_premium_unlimited_renewal,
            premium_renewal_duration: renewal_duration,
            expire_time_stamp: current_valid_until,
        })
    } else {
        None
    }
}

/// 对应 `PluginForHost` 在账号检查中使用的两个入口与异常处理钩子。
/// 插件查找器/Browser/验证码等由实现方负责，调用顺序与回写由 `update_account_info` 保持一致。
pub trait AccountPlugin {
    fn validate_logins(&mut self, account: &mut Account) -> Result<(), String>;

    /// 对应 `PluginForHost.fetchAccountInfo(Account)` 默认实现：空 AccountInfo 并把账号标为有效。
    fn fetch_account_info(&mut self, account: &mut Account) -> Result<Option<AccountInfo>, String> {
        let info = AccountInfo::new();
        account.set_valid(true, super::account::current_time_millis());
        Ok(Some(info))
    }

    /// 对应 `plugin.validateLastChallengeResponse()`：默认无操作。
    fn validate_last_challenge_response(&mut self, _account: &mut Account) {}

    /// 对应 `plugin.invalidateLastChallengeResponse()`：finally 中调用，默认无操作。
    fn invalidate_last_challenge_response(&mut self, _account: &mut Account) {}

    /// 对应 `plugin.handleAccountException(account, logger, e)`：默认把账号标为 PluginError。
    fn handle_account_exception(
        &mut self,
        account: &mut Account,
        message: &str,
        now_ms: i64,
    ) -> Option<AccountInfo> {
        account.set_error(
            Some(AccountError::PluginError),
            -1,
            Some(message),
            true,
            now_ms,
        );
        account.get_account_info().cloned()
    }

    /// 兼容 `PluginForHost.handleAccountException` 的类型化异常入口；默认把异常映射成
    /// 旧字符串入口，保留既有 `AccountPlugin` 实现行为，由 `HostPluginAccount` 覆盖。
    fn handle_account_exception_with_kind(
        &mut self,
        account: &mut Account,
        exception: &AccountExceptionKind,
        now_ms: i64,
    ) -> Option<AccountInfo> {
        let message = match exception {
            AccountExceptionKind::Plugin { message, .. }
            | AccountExceptionKind::Other { message } => message.clone().unwrap_or_default(),
            AccountExceptionKind::NoGateway => "No gateway available".to_string(),
            AccountExceptionKind::NullPointer => "Plugin defect".to_string(),
            AccountExceptionKind::Offline => "No Internet Connection".to_string(),
            AccountExceptionKind::DnsIssues => "DNS issues".to_string(),
        };
        self.handle_account_exception(account, &message, now_ms)
    }
}

/// 把 `PluginForHost` 风格的 `HostPlugin` 适配成 `AccountController::update_account_info`
/// 需要的 `AccountPlugin`：账号检查逻辑、挑战状态钩子与 `handleAccountException` 全部委托
/// 给宿主插件 trait，避免两套异常状态机分叉。
pub struct HostPluginAccount<'a> {
    plugin: &'a mut dyn HostPlugin,
}

impl<'a> HostPluginAccount<'a> {
    pub fn new(plugin: &'a mut dyn HostPlugin) -> Self {
        Self { plugin }
    }
}

impl AccountPlugin for HostPluginAccount<'_> {
    fn validate_logins(&mut self, account: &mut Account) -> Result<(), String> {
        self.plugin.validate_logins(account)
    }

    fn fetch_account_info(&mut self, account: &mut Account) -> Result<Option<AccountInfo>, String> {
        self.plugin.fetch_account_info(account)
    }

    fn validate_last_challenge_response(&mut self, _account: &mut Account) {
        self.plugin.validate_last_challenge_response();
    }

    fn invalidate_last_challenge_response(&mut self, _account: &mut Account) {
        self.plugin.invalidate_last_challenge_response();
    }

    fn handle_account_exception(
        &mut self,
        account: &mut Account,
        message: &str,
        now_ms: i64,
    ) -> Option<AccountInfo> {
        Some(self.plugin.handle_account_exception(
            account,
            &AccountExceptionKind::Other {
                message: Some(message.to_string()),
            },
            now_ms,
        ))
    }

    fn handle_account_exception_with_kind(
        &mut self,
        account: &mut Account,
        exception: &AccountExceptionKind,
        now_ms: i64,
    ) -> Option<AccountInfo> {
        Some(
            self.plugin
                .handle_account_exception(account, exception, now_ms),
        )
    }
}

/// 对应 `account.getPlugin().getLazyP().newInstance(cl)`：
/// 返回 `Ok(None)` 对应插件实例为 null，`Err(msg)` 对应实例化抛异常（写 PluginError 及异常文本）。
pub trait AccountPluginFactory: Send + Sync {
    fn create_plugin(&self, account: &Account) -> Result<Option<Box<dyn AccountPlugin>>, String>;
}

/// `begin_account_update` 的结果：区分无账号/无插件/前置跳过/进入插件检查。
enum AccountUpdateStart {
    NoAccount,
    NoPlugin,
    Skipped(Option<AccountError>),
    NeedsCheck(Option<AccountError>),
}

/// 对应 `jd.controlling.AccountController` 的无插件/无 Swing 同步状态机。
#[derive(Default)]
pub struct AccountController {
    accounts: Vec<Account>,
    events: Vec<AccountControllerEvent>,
    multihoster_accounts: HashMap<String, Vec<u64>>,
}

impl AccountController {
    pub fn new() -> Self {
        Self::default()
    }

    /// 对应 `AccountController.save()` 的账号表：`host -> AccountData[]`（跳过空数组）。
    pub fn save_accounts(&self) -> HashMap<String, Vec<AccountData>> {
        let mut result: HashMap<String, Vec<AccountData>> = HashMap::new();
        for account in &self.accounts {
            let Some(hoster) = account.get_hoster().filter(|host| !host.is_empty()) else {
                continue;
            };
            result
                .entry(hoster.to_string())
                .or_default()
                .push(AccountData::create(account));
        }
        result.retain(|_, accounts| !accounts.is_empty());
        result
    }

    /// 对应 `AccountSettings.accounts` 的 JSON 序列化（与上游 Storable 的
    /// `{ "hoster": [AccountData...] }` 顶层结构一致）。
    pub fn save_accounts_json(&self) -> Result<String, String> {
        serde_json::to_string_pretty(&self.save_accounts())
            .map_err(|error| format!("序列化账号表失败: {error}"))
    }

    /// 对应构造器 `loadAccounts(config)`（无 PluginFinder 版本）：按小写 host 归组，
    /// 恢复账号并重建多主机映射；不触发 Added 事件（与上游直接填 ACCOUNTS 一致）。
    pub fn load_accounts(&mut self, data: HashMap<String, Vec<AccountData>>) {
        for (saved_host, list) in data {
            if list.is_empty() {
                continue;
            }
            let host = saved_host.to_lowercase();
            for account_data in list {
                let mut account = account_data.to_account();
                // loadAccounts 先 setHoster(nextHost)，再由 PluginFinder 决定最终 host；
                // 移植层无插件查找器，以保存键作为 host 并保持账号可用（hoster 即插件绑定标记）。
                account.set_hoster(Some(&host));
                if let Some(info) = account.account_info_mut() {
                    if info.get_multi_host_support().unwrap_or(&[]).is_empty() {
                        // 与上游无插件分支 ai.setMultiHostSupport(null, null, null) 对齐：清空空列表。
                        info.set_multi_host_support(None);
                    }
                }
                self.accounts.push(account);
            }
        }
        self.accounts.sort_by_key(|account| account.get_id());
        let ids: Vec<u64> = self.accounts.iter().map(Account::get_id).collect();
        for id in ids {
            self.update_internal_multi_hoster_map(id);
        }
    }

    /// 从 `save_accounts_json` / 上游 AccountSettings JSON 载入账号控制器。
    pub fn from_accounts_json(json: &str) -> Result<Self, String> {
        let data: HashMap<String, Vec<AccountData>> =
            serde_json::from_str(json).map_err(|error| format!("解析账号表失败: {error}"))?;
        let mut controller = Self::new();
        controller.load_accounts(data);
        Ok(controller)
    }

    /// 对应构造器 `loadAccounts(config)`（带 `PluginFinder` 版本）：
    /// 每个保存账号先按小写保存键 `setHoster`，再由 `assignPlugin(acc, true)` 解析插件：
    /// 命中 premium/offline 插件时绑定规范插件 host 并把旧 host 追加进 hosterHistory；
    /// 有插件时用 `AccountInfo.setMultiHostSupport(plugin, 原列表, pluginFinder)` 清洗白名单，
    /// 无插件时清空 `multiHostSupport`；最后重建账号表与多主机映射。
    pub fn load_accounts_with_plugin_finder(
        &mut self,
        data: HashMap<String, Vec<AccountData>>,
        plugin_finder: &mut PluginFinder<'_>,
    ) {
        for (saved_host, list) in data {
            if list.is_empty() {
                continue;
            }
            let host = saved_host.to_lowercase();
            for account_data in list {
                let mut account = account_data.to_account();
                account.set_hoster(Some(&host));
                let assigned_plugin_host = plugin_finder.assign_plugin_account(&mut account, true);
                if let Some(info) = account.account_info_mut() {
                    if let Some(plugin_host) = assigned_plugin_host.as_deref() {
                        let support = info.get_multi_host_support().map(|items| items.to_vec());
                        match plugin_finder.get_plugin(plugin_host) {
                            Some(plugin) => {
                                info.set_multi_host_support_from_strings(
                                    Some(plugin),
                                    support.as_deref(),
                                    plugin_finder,
                                );
                            }
                            None => info.set_multi_host_support(None),
                        }
                    } else {
                        // 上游 `ai.setMultiHostSupport(null, null, null)` 删除属性。
                        info.set_multi_host_support(None);
                    }
                }
                self.accounts.push(account);
            }
        }
        self.accounts.sort_by_key(|account| account.get_id());
        let ids: Vec<u64> = self.accounts.iter().map(Account::get_id).collect();
        for id in ids {
            self.update_internal_multi_hoster_map(id);
        }
    }

    /// 对应 `AccountController.checkPluginUpdates()`：插件更新后重新清洗所有已绑定插件且
    /// 有多主机信息的账号白名单，每个处理成功的账号广播 ACCOUNT_CHECKED 事件。
    /// 说明：上游逐个 `account.getPlugin()` 获取实例并捕获 Throwable 记日志；
    /// 本层插件来自 `plugin_finder.registry()`，找不到插件时跳过（等同于 plugin == null）。
    pub fn check_plugin_updates(&mut self, plugin_finder: &PluginFinder<'_>) {
        let ids: Vec<u64> = self
            .accounts
            .iter()
            .filter(|account| {
                account.has_plugin()
                    && account.is_multi_host()
                    && account.get_account_info().is_some()
            })
            .map(Account::get_id)
            .collect();
        for account_id in ids {
            let Some(account) = self.get_account_mut(account_id) else {
                continue;
            };
            let Some(hoster) = account.get_hoster().map(str::to_string) else {
                continue;
            };
            let Some(plugin) = plugin_finder.get_plugin(&hoster) else {
                continue;
            };
            let Some(info) = account.account_info_mut() else {
                continue;
            };
            let support = info.get_multi_host_support().map(|items| items.to_vec());
            info.set_multi_host_support_from_strings(
                Some(plugin),
                support.as_deref(),
                plugin_finder,
            );
            self.push_event(AccountControllerEvent {
                event_type: AccountControllerEventType::AccountChecked,
                account_id,
                property: None,
                value: None,
                up_or_downgrade: None,
            });
        }
    }

    /// 对应 `AccountController.importAccounts(File)` 的账号导入部分：从 `AccountSettings`
    /// 读出账号表，为每个账号新建 `Account(user, pass)`、按保存 host 设置 hoster，并写入
    /// `im`（导入时间戳）、`slid`（listID）、`slv`（listVersion）三个属性，再调用
    /// `add_account(acc, true)`；返回加入/合并后的账号 id 列表（与上游返回列表顺序对应）。
    pub fn import_accounts_from_settings(
        &mut self,
        settings: &AccountSettings,
        now_ms: i64,
    ) -> Vec<u64> {
        let mut added = Vec::new();
        for (saved_host, list) in &settings.accounts {
            if list.is_empty() {
                continue;
            }
            let host = saved_host.to_lowercase();
            for account_data in list {
                // 上游 importAccounts 只取 user/pass 新建 Account，不复制 AccountInfo 等运行态。
                let mut account = Account::new(
                    account_data.get_user().unwrap_or(""),
                    account_data.get_password().unwrap_or(""),
                );
                account.set_hoster(Some(&host));
                account.set_property("im".to_string(), Some(PropertyValue::Int(now_ms)));
                account.set_property(
                    "slid".to_string(),
                    Some(PropertyValue::Int(settings.list_id)),
                );
                account.set_property(
                    "slv".to_string(),
                    Some(PropertyValue::Int(settings.list_version)),
                );
                added.push(self.add_account(account, true));
            }
        }
        added
    }

    /// `importAccounts(File)` 的磁盘入口：读取 `AccountSettings` JSON 文件（上游读取
    /// `f.getParent()/org.jdownloader.settings.AccountSettings`，本函数直接接收该文件路径）
    /// 并以当前时间为导入时间戳调用 `import_accounts_from_settings`。
    pub fn import_accounts_from_file(
        &mut self,
        settings_file: &std::path::Path,
    ) -> Result<Vec<u64>, String> {
        let text = std::fs::read_to_string(settings_file)
            .map_err(|error| format!("读取账号设置失败 {}: {error}", settings_file.display()))?;
        let settings = AccountSettings::from_json(&text)?;
        let now_ms = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|duration| duration.as_millis() as i64)
            .unwrap_or(0);
        Ok(self.import_accounts_from_settings(&settings, now_ms))
    }

    pub fn get_events(&self) -> &[AccountControllerEvent] {
        &self.events
    }

    fn push_event(&mut self, event: AccountControllerEvent) {
        self.events.push(event);
    }

    fn index_of_id(&self, account_id: u64) -> Option<usize> {
        self.accounts
            .iter()
            .position(|account| account.get_id() == account_id)
    }

    pub fn get_account(&self, account_id: u64) -> Option<&Account> {
        self.accounts
            .iter()
            .find(|account| account.get_id() == account_id)
    }

    pub fn get_account_mut(&mut self, account_id: u64) -> Option<&mut Account> {
        self.accounts
            .iter_mut()
            .find(|account| account.get_id() == account_id)
    }

    pub fn accounts(&self) -> &[Account] {
        &self.accounts
    }

    /// 对应 `updateInternalMultiHosterMap(Account, AccountInfo)`。
    pub fn update_internal_multi_hoster_map(&mut self, account_id: u64) {
        self.multihoster_accounts.retain(|_, ids| {
            ids.retain(|id| *id != account_id);
            !ids.is_empty()
        });
        let support = self
            .get_account(account_id)
            .and_then(|account| account.get_account_info())
            .and_then(|info| info.get_multi_host_support().map(|items| items.to_vec()));
        let mut is_multi = false;
        if let Some(support) = support {
            is_multi = true;
            for domain in support {
                self.multihoster_accounts
                    .entry(domain.to_ascii_lowercase())
                    .or_default()
                    .push(account_id);
            }
        }
        if let Some(account) = self.get_account_mut(account_id) {
            account.set_property(
                IS_MULTI_HOSTER_ACCOUNT.to_string(),
                Some(PropertyValue::Bool(is_multi)),
            );
        }
    }

    /// 对应 `AccountController.addAccount(Account, boolean)`：同 host 下按对象/同用户名同密码/
    /// 同用户名查找已有账号；存在则合并密码、错误、账号信息与属性并重新启用，不存在则新增。
    pub fn add_account(
        &mut self,
        account: Account,
        force_account_check_on_property_change: bool,
    ) -> u64 {
        let Some(raw_host) = account.get_hoster().map(str::to_string) else {
            return account.get_id();
        };
        if raw_host.is_empty() {
            return account.get_id();
        }
        let host = raw_host.to_ascii_lowercase();
        let username = account.get_user().filter(|user| !user.is_empty());
        // 上游按两轮扫描：先找同 user+pass（或同一对象），再退回仅同用户名。
        let host_matches = |candidate: &Account| {
            candidate
                .get_hoster()
                .is_some_and(|candidate_host| candidate_host.to_ascii_lowercase() == host)
        };
        let existing_index = self
            .accounts
            .iter()
            .position(|candidate| {
                host_matches(candidate)
                    && (candidate.get_id() == account.get_id()
                        || (username.is_some()
                            && candidate.get_user() == username
                            && candidate.get_pass() == account.get_pass()))
            })
            .or_else(|| {
                self.accounts.iter().position(|candidate| {
                    host_matches(candidate)
                        && username.is_some()
                        && candidate.get_user() == username
                })
            });
        if let Some(index) = existing_index {
            let existing = &mut self.accounts[index];
            if existing.get_pass() != account.get_pass() {
                let new_pass = account.get_pass();
                existing.set_pass(new_pass.as_deref(), false);
            }
            let new_error = account.get_error();
            let new_account_info = account.get_account_info().cloned();
            if new_error.is_none() {
                existing.set_error(None, -1, None, false, 0);
                existing.set_account_info(new_account_info);
                existing.set_properties(account.clone_properties());
            } else {
                existing.set_error(new_error, -1, account.get_error_string(), false, 0);
                existing.set_tmp_disabled_timeout(account.get_tmp_disabled_timeout());
                if let Some(mut new_info) = new_account_info {
                    if let Some(old_info) = existing.get_account_info() {
                        for (key, value) in old_info.get_properties() {
                            // 上游用旧 AccountInfo 的属性覆盖新对象中的同名项。
                            new_info.set_property(key, Some(value.clone()));
                        }
                    }
                    existing.set_account_info(Some(new_info));
                }
                for (key, value) in account.clone_properties() {
                    existing.set_property(key, Some(value));
                }
            }
            existing.set_enabled(true, force_account_check_on_property_change);
            let existing_id = existing.get_id();
            self.update_internal_multi_hoster_map(existing_id);
            self.push_event(AccountControllerEvent {
                event_type: AccountControllerEventType::AccountChecked,
                account_id: existing_id,
                property: None,
                value: None,
                up_or_downgrade: None,
            });
            existing_id
        } else {
            let account_id = account.get_id();
            self.accounts.push(account);
            self.update_internal_multi_hoster_map(account_id);
            self.push_event(AccountControllerEvent {
                event_type: AccountControllerEventType::Added,
                account_id,
                property: None,
                value: None,
                up_or_downgrade: None,
            });
            account_id
        }
    }

    /// 对应已弃用的 `AccountController.addAccount(PluginForHost, Account)`：
    /// 先按插件规范 host 设置账号 hoster，再走 `addAccount(account)`（强制检查模式）。
    pub fn add_account_with_plugin(
        &mut self,
        plugin: &dyn HostPlugin,
        mut account: Account,
        force_account_check_on_property_change: bool,
    ) -> u64 {
        account.set_hoster(Some(&plugin.host()));
        self.add_account(account, force_account_check_on_property_change)
    }

    /// 对应 `AccountController.removeAccount(Account)`。
    pub fn remove_account(&mut self, account_id: u64) -> bool {
        let Some(index) = self.index_of_id(account_id) else {
            return false;
        };
        self.accounts.remove(index);
        self.update_internal_multi_hoster_map(account_id);
        self.push_event(AccountControllerEvent {
            event_type: AccountControllerEventType::Removed,
            account_id,
            property: None,
            value: None,
            up_or_downgrade: None,
        });
        true
    }

    /// 对应 `AccountController.list(String host)`：只返回已绑定插件的账号。
    pub fn list(&self, host: Option<&str>) -> Vec<&Account> {
        self.accounts
            .iter()
            .filter(|account| account.has_plugin())
            .filter(|account| match host {
                None => true,
                Some(host) => account
                    .get_hoster()
                    .is_some_and(|candidate| candidate.eq_ignore_ascii_case(host)),
            })
            .collect()
    }

    pub fn list_all(&self) -> Vec<&Account> {
        self.list(None)
    }

    /// 对应 `AccountController.getAllAccounts(String host)`：直接委托 `list(host)`。
    pub fn get_all_accounts(&self, host: &str) -> Vec<&Account> {
        self.list(Some(host))
    }

    pub fn get_accounts_size(&self, host: &str) -> usize {
        self.accounts
            .iter()
            .filter(|account| {
                account
                    .get_hoster()
                    .is_some_and(|candidate| candidate.eq_ignore_ascii_case(host))
            })
            .count()
    }

    /// 对应 `AccountController.getValidAccounts(host)`：已启用、有效、未临时禁用且已绑定插件，
    /// 保持注册表原顺序（上游逆序移除等价于保序过滤）。
    pub fn get_valid_accounts(&self, host: &str, now_ms: i64) -> Vec<&Account> {
        if host.is_empty() {
            return Vec::new();
        }
        self.accounts
            .iter()
            .filter(|account| {
                account
                    .get_hoster()
                    .is_some_and(|candidate| candidate.eq_ignore_ascii_case(host))
            })
            .filter(|account| {
                account.has_plugin()
                    && account.is_enabled()
                    && account.is_valid()
                    && !temp_disabled_now(account, now_ms)
            })
            .collect()
    }

    pub fn get_valid_account(&self, host: &str, now_ms: i64) -> Option<&Account> {
        self.get_valid_accounts(host, now_ms).into_iter().next()
    }

    /// 对应 `getValidAccounts(PluginForHost)` / `getValidAccount(PluginForHost)`：
    /// 以插件规范 host 查询有效账号。
    pub fn get_valid_accounts_for_plugin(
        &self,
        plugin: &dyn HostPlugin,
        now_ms: i64,
    ) -> Vec<&Account> {
        self.get_valid_accounts(&plugin.host(), now_ms)
    }

    pub fn get_valid_account_for_plugin(
        &self,
        plugin: &dyn HostPlugin,
        now_ms: i64,
    ) -> Option<&Account> {
        self.get_valid_accounts_for_plugin(plugin, now_ms)
            .into_iter()
            .next()
    }

    /// 对应 `AccountController.hasAccount(host, isEnabled, isValid, isPremium, isExpired)`。
    /// 注：上游此处 `isValid` 以 `getError()==null` 判定，`isPremium` 只认 PREMIUM（不含 LIFETIME）。
    pub fn has_account(
        &self,
        host: &str,
        is_enabled: Option<bool>,
        is_valid: Option<bool>,
        is_premium: Option<bool>,
        is_expired: Option<bool>,
        now_ms: i64,
    ) -> bool {
        if host.is_empty() {
            return false;
        }
        let accounts = self.accounts.iter().filter(|account| account.has_plugin());
        for account in accounts {
            if !account
                .get_hoster()
                .is_some_and(|candidate| candidate.eq_ignore_ascii_case(host))
            {
                continue;
            }
            if is_enabled.is_some_and(|expected| expected != account.is_enabled()) {
                continue;
            }
            if is_valid.is_some_and(|expected| expected != (account.get_error().is_none())) {
                continue;
            }
            if is_premium
                .is_some_and(|expected| expected != (account.get_type() == AccountType::Premium))
            {
                continue;
            }
            if let Some(expected) = is_expired {
                if let Some(info) = account.get_account_info() {
                    let valid_until = info.get_valid_until();
                    let expired = valid_until > 0 && valid_until - now_ms < 0;
                    if expected != expired {
                        continue;
                    }
                }
            }
            return true;
        }
        false
    }

    pub fn get_multi_host_accounts(&self, host: &str) -> Vec<&Account> {
        let Some(ids) = self.multihoster_accounts.get(&host.to_ascii_lowercase()) else {
            return Vec::new();
        };
        ids.iter().filter_map(|id| self.get_account(*id)).collect()
    }

    pub fn has_multi_host_accounts(&self, host: &str) -> bool {
        self.multihoster_accounts
            .contains_key(&host.to_ascii_lowercase())
    }

    /// 对应 `refreshAccountStats` 的待检查账号列表。
    pub fn refresh_account_stats(&self, now_ms: i64) -> Vec<u64> {
        self.accounts
            .iter()
            .filter(|account| {
                account.has_plugin()
                    && account.is_enabled()
                    && account.is_valid()
                    && account.refresh_timeout_reached_at(now_ms)
            })
            .map(Account::get_id)
            .collect()
    }

    /// 对应 `refreshAccountStats()` 中对每个待刷新账号调用
    /// `AccountChecker.getInstance().check(acc, false)` 的接线部分。
    pub fn refresh_account_stats_and_schedule(
        &self,
        now_ms: i64,
        checker: &AccountChecker,
    ) -> Vec<AccountCheckJob> {
        let candidates: Vec<(u64, String)> = self
            .refresh_account_stats(now_ms)
            .into_iter()
            .filter_map(|account_id| {
                self.get_account(account_id)
                    .and_then(|account| account.get_hoster())
                    .filter(|host| !host.is_empty())
                    .map(|host| (account_id, host.to_string()))
            })
            .collect();
        candidates
            .into_iter()
            .filter_map(|(account_id, hoster)| checker.check(account_id, Some(&hoster), false).ok())
            .collect()
    }

    /// 对应 `AccountController.onAccountControllerEvent` 的事件监听/自动重检调度：
    /// - ADDED/ACCOUNT_CHECKED 只更新多主机映射后返回；REMOVED 清理映射后返回；
    /// - ACCOUNT_PROPERTY_UPDATE 中 Enabled=false 或 Error 非空直接返回，否则按
    ///   Enabled=true/Error=null/Username/Password 强制重检（其余属性不强制）；
    /// - ACCOUNT_UP_OR_DOWNGRADE 落入默认分支，不强制重检；
    /// - 账号不存在/未启用或在 `AccountCheckerThread` 中时不再入队。
    pub fn on_account_controller_event(
        &mut self,
        event: &AccountControllerEvent,
        checker: &AccountChecker,
    ) -> Option<AccountCheckJob> {
        self.on_account_controller_event_on_thread(event, checker, is_account_checker_thread())
    }

    /// 与 `on_account_controller_event` 相同，可显式指定当前线程是否 `AccountCheckerThread`。
    pub fn on_account_controller_event_on_thread(
        &mut self,
        event: &AccountControllerEvent,
        checker: &AccountChecker,
        on_checker_thread: bool,
    ) -> Option<AccountCheckJob> {
        let mut force_recheck = false;
        match event.event_type {
            AccountControllerEventType::Added | AccountControllerEventType::AccountChecked => {
                self.update_internal_multi_hoster_map(event.account_id);
                return None;
            }
            AccountControllerEventType::Removed => {
                // 账号已从注册表移除；update_internal_multi_hoster_map 会清理残留映射。
                self.update_internal_multi_hoster_map(event.account_id);
                return None;
            }
            AccountControllerEventType::AccountPropertyUpdate => {
                let property = event.property?;
                match property {
                    AccountProperty::Enabled => {
                        if event.value.as_deref() == Some("false") {
                            return None;
                        }
                        force_recheck = true;
                    }
                    AccountProperty::Error => {
                        if event.value.is_some() {
                            return None;
                        }
                        force_recheck = true;
                    }
                    AccountProperty::Password | AccountProperty::Username => {
                        force_recheck = true;
                    }
                }
            }
            AccountControllerEventType::AccountUpOrDowngrade => {}
        }
        let account = self.get_account(event.account_id)?;
        if !account.is_enabled() {
            return None;
        }
        if on_checker_thread {
            return None;
        }
        let hoster = account.get_hoster()?;
        checker
            .check(account.get_id(), Some(hoster), force_recheck)
            .ok()
    }

    /// 对应 `AccountController.fireAccountPropertyChange`：检查中的属性变化不向外广播。
    pub fn fire_account_property_change(
        &mut self,
        account_id: u64,
        property: AccountProperty,
        value: Option<String>,
    ) -> bool {
        let Some(account) = self.get_account(account_id) else {
            return false;
        };
        if account.is_checking() {
            return false;
        }
        self.push_event(AccountControllerEvent {
            event_type: AccountControllerEventType::AccountPropertyUpdate,
            account_id,
            property: Some(property),
            value,
            up_or_downgrade: None,
        });
        true
    }

    /// 对应账号检查收尾的 `ACCOUNT_CHECKED` + `checkAccountUpOrDowngrade` 事件。
    /// 对应 `AccountController.updateAccountInfo(Account, forceupdate)` 的插件调用主体：
    /// 前置判定复刻（无插件直接返回、未强制时按过期/无效/刷新超时跳过）；通过后清空错误、
    /// 先重置 AccountInfo（lastValidUntil=validUntil、expired=false、validUntil=-1）再调用
    /// 插件 `validateLogins`/`fetchAccountInfo`/`validateLastChallengeResponse`，回写
    /// info/updateTime、校验 invalid/expired/临时禁用解除，finally 调
    /// `invalidateLastChallengeResponse` 后清 checking，触发 ACCOUNT_CHECKED、升降级检查，
    /// 若错误变化再广播 ERROR 属性事件。
    pub fn update_account_info(
        &mut self,
        account_id: u64,
        force_update: bool,
        now_ms: i64,
        plugin: &mut dyn AccountPlugin,
    ) -> Option<AccountInfo> {
        let error_before = match self.begin_account_update(account_id, force_update, now_ms) {
            AccountUpdateStart::NoAccount => return None,
            AccountUpdateStart::NoPlugin => {
                return self
                    .get_account(account_id)
                    .and_then(|account| account.get_account_info().cloned());
            }
            AccountUpdateStart::Skipped(error_before) => {
                self.finalize_account_update(account_id, error_before, now_ms);
                return self
                    .get_account(account_id)
                    .and_then(|account| account.get_account_info().cloned());
            }
            AccountUpdateStart::NeedsCheck(error_before) => error_before,
        };
        self.run_account_plugin_update(account_id, now_ms, plugin, error_before)
    }

    /// 对应 `PluginForHost`/`HostPlugin` 直接作为账号检查插件调用：内部经
    /// `HostPluginAccount` 适配到 `update_account_info` 状态机，异常处理走宿主插件实现。
    pub fn update_account_info_with_host_plugin(
        &mut self,
        account_id: u64,
        force_update: bool,
        now_ms: i64,
        plugin: &mut dyn HostPlugin,
    ) -> Option<AccountInfo> {
        let mut account_plugin = HostPluginAccount::new(plugin);
        self.update_account_info(account_id, force_update, now_ms, &mut account_plugin)
    }

    /// 对应完整上游 `updateAccountInfo` 中 `getLazyP().newInstance(cl)` 的插件实例化分支：
    /// 实例为 null 或实例化抛异常时写 `PLUGIN_ERROR`（异常分支写异常文本）、走 finally 收尾并返回 None。
    pub fn update_account_info_with_factory(
        &mut self,
        account_id: u64,
        force_update: bool,
        now_ms: i64,
        factory: &dyn AccountPluginFactory,
    ) -> Option<AccountInfo> {
        let error_before = match self.begin_account_update(account_id, force_update, now_ms) {
            AccountUpdateStart::NoAccount => return None,
            AccountUpdateStart::NoPlugin => {
                return self
                    .get_account(account_id)
                    .and_then(|account| account.get_account_info().cloned());
            }
            AccountUpdateStart::Skipped(error_before) => {
                self.finalize_account_update(account_id, error_before, now_ms);
                return self
                    .get_account(account_id)
                    .and_then(|account| account.get_account_info().cloned());
            }
            AccountUpdateStart::NeedsCheck(error_before) => error_before,
        };
        let created = self
            .get_account(account_id)
            .map(|account| factory.create_plugin(account))
            .unwrap_or(Ok(None));
        match created {
            Ok(Some(mut plugin)) => {
                self.run_account_plugin_update(account_id, now_ms, plugin.as_mut(), error_before)
            }
            Ok(None) => {
                if let Some(account) = self.get_account_mut(account_id) {
                    account.set_error(Some(AccountError::PluginError), -1, None, true, now_ms);
                    account.set_checking(false);
                }
                self.finalize_account_update(account_id, error_before, now_ms);
                None
            }
            Err(message) => {
                if let Some(account) = self.get_account_mut(account_id) {
                    account.set_error(
                        Some(AccountError::PluginError),
                        -1,
                        Some(&message),
                        true,
                        now_ms,
                    );
                    account.set_checking(false);
                }
                self.finalize_account_update(account_id, error_before, now_ms);
                None
            }
        }
    }

    /// 对应 `setChecking(true)` + 非强制刷新前置判定；`Skipped` 时已清 checking，
    /// 由调用方走统一的 finally 收尾。
    fn begin_account_update(
        &mut self,
        account_id: u64,
        force_update: bool,
        now_ms: i64,
    ) -> AccountUpdateStart {
        let Some(account) = self.get_account_mut(account_id) else {
            return AccountUpdateStart::NoAccount;
        };
        if !account.has_plugin() {
            return AccountUpdateStart::NoPlugin;
        }
        let error_before = account.get_error();
        // 上游 setChecking(true) 在预检查之前；预检查提前 return 也会走 finally 广播
        // ACCOUNT_CHECKED 并执行升降级检查。
        account.set_checking(true);
        let precheck = update_account_info_precheck(account, force_update, now_ms);
        if precheck != AccountUpdatePrecheck::NeedsCheck {
            account.set_checking(false);
            return AccountUpdateStart::Skipped(error_before);
        }
        AccountUpdateStart::NeedsCheck(error_before)
    }

    fn run_account_plugin_update(
        &mut self,
        account_id: u64,
        now_ms: i64,
        plugin: &mut dyn AccountPlugin,
        error_before: Option<AccountError>,
    ) -> Option<AccountInfo> {
        let Some(account) = self.get_account_mut(account_id) else {
            return None;
        };
        let mut returned: Option<Option<AccountInfo>> = None;
        // 对应 plugin.init() 后的 account.setError(null, -1, null)。
        account.set_error(None, -1, None, true, now_ms);
        // 上游在清空错误后才记录临时禁用超时。
        let temp_disabled_before = account.get_tmp_disabled_timeout();
        // 对应 try 内：账号信息先原地重置（保留旧 validUntil 到 lastValidUntil）。
        if let Some(info) = account.account_info_mut() {
            reset_account_info_for_update(info);
        }
        let validated = plugin.validate_logins(account);
        let fetched = validated.and_then(|_| plugin.fetch_account_info(account));
        match fetched {
            Ok(info) => {
                plugin.validate_last_challenge_response(account);
                account.set_account_info(info.clone());
                account.set_update_time(now_ms);
                if !account.is_valid() {
                    account.set_error(Some(AccountError::Invalid), -1, None, true, now_ms);
                } else {
                    account.set_last_valid_timestamp(now_ms);
                    if account
                        .get_account_info()
                        .is_some_and(|info| info.is_expired_at(now_ms))
                    {
                        account.set_error(Some(AccountError::Expired), -1, None, true, now_ms);
                    } else if temp_disabled_before > 0
                        && account.get_tmp_disabled_timeout() == temp_disabled_before
                    {
                        account.set_temp_disabled(false, now_ms);
                    }
                }
                returned = Some(info);
            }
            Err(message) => {
                // 上游 validateLogins/fetchAccountInfo 的 finally 仍写入 updateTime。
                account.set_update_time(now_ms);
                returned = Some(plugin.handle_account_exception_with_kind(
                    account,
                    &AccountExceptionKind::Other {
                        message: Some(message),
                    },
                    now_ms,
                ));
            }
        }
        // 对应插件最内层 finally 的 invalidateLastChallengeResponse（clean/logger close 无状态）。
        plugin.invalidate_last_challenge_response(account);
        account.set_checking(false);
        self.finalize_account_update(account_id, error_before, now_ms);
        returned.unwrap_or_else(|| {
            self.get_account(account_id)
                .and_then(|account| account.get_account_info().cloned())
        })
    }

    /// 对应 `updateAccountInfo` 外层 finally：清 checking 后的 ACCOUNT_CHECKED、
    /// checkAccountUpOrDowngrade，以及错误状态变化时的 ERROR 属性事件。
    fn finalize_account_update(
        &mut self,
        account_id: u64,
        error_before: Option<AccountError>,
        now_ms: i64,
    ) {
        let error_now = self
            .get_account(account_id)
            .and_then(|account| account.get_error());
        self.on_account_checked(account_id, now_ms);
        if error_before != error_now {
            self.push_event(AccountControllerEvent {
                event_type: AccountControllerEventType::AccountPropertyUpdate,
                account_id,
                property: Some(AccountProperty::Error),
                value: error_now.map(|error| format!("{error:?}")),
                up_or_downgrade: None,
            });
        }
    }

    pub fn on_account_checked(
        &mut self,
        account_id: u64,
        now_ms: i64,
    ) -> Option<AccountUpOrDowngrade> {
        let Some(account) = self.get_account_mut(account_id) else {
            return None;
        };
        let upgrade = check_account_up_or_downgrade(account, now_ms);
        self.update_internal_multi_hoster_map(account_id);
        self.push_event(AccountControllerEvent {
            event_type: AccountControllerEventType::AccountChecked,
            account_id,
            property: None,
            value: None,
            up_or_downgrade: None,
        });
        if let Some(upgrade) = &upgrade {
            self.push_event(AccountControllerEvent {
                event_type: AccountControllerEventType::AccountUpOrDowngrade,
                account_id,
                property: None,
                value: None,
                up_or_downgrade: Some(upgrade.clone()),
            });
        }
        upgrade
    }

    /// 对应 `AccountController.createFullBuyPremiumUrl(String buyPremiumUrl, String id)`：
    /// id 追加 `""/ddMMyyyy_HHmm"` 本地时间戳，经 Java `URLEncoder` 语义编码后拼到
    /// `http://update3.jdownloader.org/jdserv/BuyPremiumInterface/redirect?`。
    pub fn create_full_buy_premium_url(buy_premium_url: &str, id: &str) -> String {
        Self::create_full_buy_premium_url_at(
            buy_premium_url,
            id,
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_secs() as i64)
                .unwrap_or(0),
        )
    }

    /// 同 `createFullBuyPremiumUrl`，时间戳由参数指定（内部/测试可复现用）。
    pub fn create_full_buy_premium_url_at(
        buy_premium_url: &str,
        id: &str,
        epoch_seconds: i64,
    ) -> String {
        let timestamp = format_afflink_timestamp_local(epoch_seconds);
        let id = format!("{id}/{timestamp}");
        format!(
            "http://update3.jdownloader.org/jdserv/BuyPremiumInterface/redirect?{}&{}",
            java_url_encode(buy_premium_url),
            java_url_encode(&id)
        )
    }

    /// 对应 `AccountController.buildAfflink(LazyHostPlugin, PluginForHost, String source)`：
    /// 优先使用插件 `getBuyPremiumUrl()`，URL 不合法时回退到 `https://<lazy host>`；
    /// 仍为空返回 `None`，否则经 `createFullBuyPremiumUrl` 包装。
    /// 本项目插件目录为扁平 `HostPluginRegistry`，`plugin` 对应已解析的原型插件，
    /// `lazy_host` 对应未解析时的 `LazyHostPlugin.getHost()`（无懒加载原型时传 `None`）。
    pub fn build_afflink(
        plugin: Option<&dyn HostPlugin>,
        lazy_host: Option<&str>,
        source: &str,
    ) -> Option<String> {
        let mut ret = plugin
            .map(|plugin| plugin.get_buy_premium_url())
            .unwrap_or_default();
        if !is_valid_http_url(&ret) {
            ret.clear();
        }
        if ret.is_empty() {
            if let Some(host) = lazy_host.filter(|host| !host.is_empty()) {
                ret = format!("https://{host}");
            }
        }
        if ret.is_empty() {
            return None;
        }
        Some(Self::create_full_buy_premium_url(&ret, source))
    }

    /// 对应 `AccountController.openAfflink(...)`：构造 afflink 后经系统默认浏览器打开
    ///（上游 `CrossSystem.openURL`）。返回实际打开的 URL，构造失败或启动失败返回 `None`。
    pub fn open_afflink(
        plugin: Option<&dyn HostPlugin>,
        lazy_host: Option<&str>,
        source: &str,
    ) -> Option<String> {
        let url = Self::build_afflink(plugin, lazy_host, source)?;
        let mut command = if cfg!(target_os = "windows") {
            let mut command = std::process::Command::new("cmd");
            command.args(["/C", "start", "", &url]);
            command
        } else if cfg!(target_os = "macos") {
            let mut command = std::process::Command::new("open");
            command.arg(&url);
            command
        } else {
            let mut command = std::process::Command::new("xdg-open");
            command.arg(&url);
            command
        };
        match command.spawn() {
            Ok(_) => Some(url),
            Err(_) => None,
        }
    }
}

/// Java `URLEncoder.encode(value, "UTF-8")` 语义：字母数字与 `. - * _` 保留，
/// 空格转 `+`，其余按 UTF-8 字节输出大写 `%XX`。
pub fn java_url_encode(value: &str) -> String {
    const HEX: &[u8; 16] = b"0123456789ABCDEF";
    let mut out = String::with_capacity(value.len());
    for byte in value.as_bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'.' | b'-' | b'*' | b'_' => {
                out.push(*byte as char)
            }
            b' ' => out.push('+'),
            other => {
                out.push('%');
                out.push(HEX[(other >> 4) as usize] as char);
                out.push(HEX[(other & 0x0F) as usize] as char);
            }
        }
    }
    out
}

/// 近似 `URLHelper.verifyURL(new URL(ret))`：要求 http/https 且 host 非空、不含空白。
fn is_valid_http_url(value: &str) -> bool {
    let trimmed = value.trim();
    if trimmed != value || value.is_empty() || value.chars().any(char::is_whitespace) {
        return false;
    }
    let lower = value.to_ascii_lowercase();
    let rest = if let Some(rest) = lower.strip_prefix("https://") {
        rest
    } else if let Some(rest) = lower.strip_prefix("http://") {
        rest
    } else {
        return false;
    };
    let authority = rest.split(['/', '?', '#']).next().unwrap_or("");
    let host = authority.rsplit('@').next().unwrap_or("");
    let host = if let Some(stripped) = host.strip_prefix('[') {
        stripped.split(']').next().unwrap_or("")
    } else {
        host.split(':').next().unwrap_or("")
    };
    !host.is_empty()
}

/// 本地时区 `ddMMyyyy_HHmm`（对应上游 `SimpleDateFormat("ddMMyyyy'_'HHmm")`）。
fn format_afflink_timestamp_local(epoch_seconds: i64) -> String {
    let (year, month, day, hour, minute) = local_time_components(epoch_seconds);
    format!("{day:02}{month:02}{year:04}_{hour:02}{minute:02}")
}

#[cfg(unix)]
fn local_time_components(epoch_seconds: i64) -> (i32, i32, i32, i32, i32) {
    let time = epoch_seconds as libc::time_t;
    let mut tm: libc::tm = unsafe { std::mem::zeroed() };
    let converted = unsafe { libc::localtime_r(&time, &mut tm) };
    if converted.is_null() {
        return utc_time_components(epoch_seconds);
    }
    (
        tm.tm_year + 1900,
        tm.tm_mon + 1,
        tm.tm_mday,
        tm.tm_hour,
        tm.tm_min,
    )
}

#[cfg(windows)]
fn local_time_components(epoch_seconds: i64) -> (i32, i32, i32, i32, i32) {
    use windows::Win32::Foundation::{FILETIME, SYSTEMTIME};
    use windows::Win32::System::Time::{FileTimeToSystemTime, SystemTimeToTzSpecificLocalTime};
    let ticks = (epoch_seconds + 11_644_473_600).max(0) as u64 * 10_000_000;
    let file_time = FILETIME {
        dwLowDateTime: (ticks & 0xFFFF_FFFF) as u32,
        dwHighDateTime: (ticks >> 32) as u32,
    };
    let mut utc = SYSTEMTIME::default();
    let mut local = SYSTEMTIME::default();
    unsafe {
        if FileTimeToSystemTime(&file_time, &mut utc).is_ok() {
            let target = if SystemTimeToTzSpecificLocalTime(None, &utc, &mut local).is_ok() {
                &local
            } else {
                &utc
            };
            return (
                target.wYear as i32,
                target.wMonth as i32,
                target.wDay as i32,
                target.wHour as i32,
                target.wMinute as i32,
            );
        }
    }
    utc_time_components(epoch_seconds)
}

#[cfg(not(any(unix, windows)))]
fn local_time_components(epoch_seconds: i64) -> (i32, i32, i32, i32, i32) {
    utc_time_components(epoch_seconds)
}

/// 公历 UTC 分解（Howard Hinnant civil_from_days 算法）。
fn utc_time_components(epoch_seconds: i64) -> (i32, i32, i32, i32, i32) {
    let days = epoch_seconds.div_euclid(86_400);
    let seconds = epoch_seconds.rem_euclid(86_400);
    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = (if m <= 2 { y + 1 } else { y }) as i32;
    let hour = (seconds / 3_600) as i32;
    let minute = ((seconds % 3_600) / 60) as i32;
    (year, m as i32, d as i32, hour, minute)
}

/// 对应 `updateAccountInfo` 中插件调用前的纯判定：无插件直接返回；非强制刷新时按
/// 已过期/无效/刷新超时跳过，其余进入插件登录与配额抓取。
pub fn update_account_info_precheck(
    account: &mut Account,
    force_update: bool,
    now_ms: i64,
) -> AccountUpdatePrecheck {
    if !account.has_plugin() {
        return AccountUpdatePrecheck::NoPlugin;
    }
    if !force_update {
        if account.last_update_time() != 0 {
            if account
                .get_account_info()
                .is_some_and(|info| info.is_expired_at(now_ms))
            {
                account.set_error(Some(AccountError::Expired), -1, None, true, now_ms);
                return AccountUpdatePrecheck::SkipExpired;
            }
            if !account.is_valid() {
                account.set_error(Some(AccountError::Invalid), -1, None, true, now_ms);
                return AccountUpdatePrecheck::SkipInvalid;
            }
        }
        if now_ms - account.last_update_time() < account.get_refresh_timeout() {
            return AccountUpdatePrecheck::SkipFresh;
        }
    }
    AccountUpdatePrecheck::NeedsCheck
}

/// 对应 `AccountInfo` 新检查前的重置：lastValidUntil=validUntil，清过期，validUntil=-1。
pub fn reset_account_info_for_update(info: &mut AccountInfo) {
    let previous = info.get_valid_until();
    info.set_last_valid_until(previous);
    info.set_expired(false);
    info.set_valid_until(-1);
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engines::jdownloader::account::current_time_millis;

    fn account_with_host(user: &str, pass: &str, host: &str) -> Account {
        let mut account = Account::new(user, pass);
        account.set_hoster(Some(host));
        account
    }

    #[test]
    fn add_account_dedupes_by_username_and_merges_state() {
        let mut controller = AccountController::new();
        let mut first = account_with_host("alice", "old", "Example.COM");
        first.set_enabled(true, false);
        let first_id = controller.add_account(first, true);
        assert_eq!(controller.get_events().len(), 1);
        assert_eq!(controller.list(Some("example.com")).len(), 1);
        assert_eq!(controller.get_accounts_size("EXAMPLE.com"), 1);

        // 同用户名（密码不同）命中已有账号：更新密码并重新启用。
        let mut second = account_with_host("alice", "new", "example.com");
        second.set_error(Some(AccountError::Invalid), -1, Some("bad"), false, 0);
        let mut info = AccountInfo::new();
        info.set_traffic_left(777);
        second.set_account_info(Some(info));
        second.set_error(None, -1, None, false, 0);
        controller
            .get_account_mut(first_id)
            .unwrap()
            .set_enabled(false, false);
        let got_id = controller.add_account(second, true);
        assert_eq!(got_id, first_id);
        let existing = controller.get_account(first_id).unwrap();
        assert_eq!(existing.get_pass().as_deref(), Some("new"));
        assert!(existing.is_enabled());
        assert_eq!(existing.get_account_info().unwrap().get_traffic_left(), 777);
        assert!(matches!(
            controller.get_events().last().unwrap().event_type,
            AccountControllerEventType::AccountChecked
        ));

        // 同用户名同密码也去重，不会增加注册表大小。
        let duplicate = account_with_host("alice", "new", "example.com");
        controller.add_account(duplicate, true);
        assert_eq!(controller.accounts().len(), 1);

        // 无 hoster（无插件）的账号直接原样返回，不进入注册表。
        let orphan = Account::new("bob", "pw");
        let orphan_id = orphan.get_id();
        assert_eq!(controller.add_account(orphan, true), orphan_id);
        assert_eq!(controller.accounts().len(), 1);
    }

    #[test]
    fn add_account_error_merge_keeps_old_info_properties() {
        let mut controller = AccountController::new();
        let mut first = account_with_host("alice", "pw", "host");
        let mut old_info = AccountInfo::new();
        old_info.set_property("cookie", Some(PropertyValue::Str("keep".to_string())));
        old_info.set_traffic_left(100);
        first.set_account_info(Some(old_info));
        let id = controller.add_account(first, true);

        let mut second = account_with_host("alice", "pw", "host");
        let mut new_info = AccountInfo::new();
        new_info.set_property("cookie", Some(PropertyValue::Str("new".to_string())));
        new_info.set_traffic_left(200);
        second.set_account_info(Some(new_info));
        second.set_error(
            Some(AccountError::TempDisabled),
            999,
            Some("wait"),
            false,
            0,
        );
        second.set_tmp_disabled_timeout(12345);
        second.set_property("custom".to_string(), Some(PropertyValue::Int(5)));
        controller.add_account(second, true);

        let existing = controller.get_account(id).unwrap();
        assert_eq!(existing.get_error(), Some(AccountError::TempDisabled));
        assert_eq!(existing.get_error_string(), Some("wait"));
        assert_eq!(existing.get_tmp_disabled_timeout(), 12345);
        let merged = existing.get_account_info().unwrap();
        assert_eq!(merged.get_traffic_left(), 200);
        // 旧 AccountInfo 属性覆盖新对象同键。
        assert_eq!(
            merged.get_property("cookie"),
            Some(&PropertyValue::Str("keep".to_string()))
        );
        assert_eq!(
            existing.get_property("custom"),
            Some(&PropertyValue::Int(5))
        );
    }

    #[test]
    fn remove_account_updates_registry_events_and_multihoster_map() {
        let mut controller = AccountController::new();
        let mut account = account_with_host("u", "p", "host");
        account.set_id(99);
        let mut info = AccountInfo::new();
        info.set_multi_host_support(Some(vec!["a.example".into(), "B.example".into()]));
        account.set_account_info(Some(info));
        controller.add_account(account, true);
        assert!(controller.has_multi_host_accounts("a.example"));
        assert!(controller.has_multi_host_accounts("b.example"));
        assert_eq!(controller.get_multi_host_accounts("A.example").len(), 1);
        let stored = controller.get_account(99).unwrap();
        assert!(stored.is_multi_host());

        // 更新支持列表后旧 host 映射清理。
        controller
            .get_account_mut(99)
            .unwrap()
            .get_account_info()
            .unwrap();
        let mut info = AccountInfo::new();
        info.set_multi_host_support(Some(vec!["c.example".into()]));
        controller
            .get_account_mut(99)
            .unwrap()
            .set_account_info(Some(info));
        controller.update_internal_multi_hoster_map(99);
        assert!(!controller.has_multi_host_accounts("a.example"));
        assert!(controller.has_multi_host_accounts("c.example"));
        assert!(controller.get_account(99).unwrap().is_multi_host());

        assert!(controller.remove_account(99));
        assert!(!controller.remove_account(99));
        assert!(controller.get_account(99).is_none());
        assert!(!controller.has_multi_host_accounts("c.example"));
        assert!(matches!(
            controller.get_events().last().unwrap().event_type,
            AccountControllerEventType::Removed
        ));
    }

    #[test]
    fn valid_and_has_account_queries_match_upstream_filters() {
        let now = current_time_millis();
        let mut controller = AccountController::new();
        let mut valid = account_with_host("u1", "p", "host");
        valid.set_id(1);
        valid.set_valid(true, now);
        let mut info = AccountInfo::new();
        info.set_valid_until(now + 60_000);
        valid.set_account_info(Some(info));
        controller.add_account(valid, true);

        let mut expired = account_with_host("u2", "p", "host");
        expired.set_id(2);
        expired.set_valid(true, now);
        let mut info = AccountInfo::new();
        info.set_valid_until(now - 60_000);
        expired.set_account_info(Some(info));
        controller.add_account(expired, true);

        let mut temp = account_with_host("u3", "p", "host");
        temp.set_id(3);
        temp.set_valid(true, now);
        temp.set_error(Some(AccountError::TempDisabled), 60_000, None, false, now);
        controller.add_account(temp, true);

        // getValidAccounts 只过滤 disabled/invalid/tempDisabled/无插件，过期账号仍在列表内。
        let valid_accounts = controller.get_valid_accounts("HOST", now);
        assert_eq!(valid_accounts.len(), 2);
        assert_eq!(valid_accounts[0].get_id(), 1);
        assert_eq!(valid_accounts[1].get_id(), 2);
        assert_eq!(
            controller.get_valid_account("host", now).unwrap().get_id(),
            1
        );
        assert!(controller.get_valid_accounts("", now).is_empty());

        assert!(controller.has_account("host", Some(true), Some(true), None, None, now));
        assert!(controller.has_account("host", Some(true), Some(true), None, Some(false), now));
        assert!(controller.has_account("host", Some(true), Some(true), None, Some(true), now));
        // isValid 上游以 error==null 判定：临时禁用账号不算 valid。
        assert!(controller.has_account("host", None, Some(false), None, None, now));
        assert!(!controller.has_account("host", Some(false), Some(false), None, None, now));
        assert!(!controller.has_account("", None, None, None, None, now));
    }

    #[test]
    fn update_precheck_skips_expired_invalid_fresh_and_checks_stale() {
        let now = 1_000_000_000i64;
        let mut orphan = Account::new("u", "p");
        assert_eq!(
            update_account_info_precheck(&mut orphan, false, now),
            AccountUpdatePrecheck::NoPlugin
        );

        let mut account = account_with_host("u", "p", "host");
        assert_eq!(
            update_account_info_precheck(&mut account, false, now),
            AccountUpdatePrecheck::NeedsCheck
        );
        account.set_update_time(now - 10_000);
        assert_eq!(
            update_account_info_precheck(&mut account, false, now - 9_000),
            AccountUpdatePrecheck::SkipFresh
        );
        // 超过默认 30 分钟刷新间隔进入检查。
        assert_eq!(
            update_account_info_precheck(&mut account, false, now + 31 * 60 * 1000),
            AccountUpdatePrecheck::NeedsCheck
        );
        // forceUpdate 忽略过期/无效/超时限制。
        account.set_error(Some(AccountError::Invalid), -1, None, false, now);
        assert_eq!(
            update_account_info_precheck(&mut account, true, now),
            AccountUpdatePrecheck::NeedsCheck
        );

        let mut expired = account_with_host("u", "p", "host");
        expired.set_update_time(now - 10_000);
        let mut info = AccountInfo::new();
        info.set_valid_until(now - 1);
        expired.set_account_info(Some(info));
        assert_eq!(
            update_account_info_precheck(&mut expired, false, now),
            AccountUpdatePrecheck::SkipExpired
        );
        assert_eq!(expired.get_error(), Some(AccountError::Expired));

        let mut invalid = account_with_host("u", "p", "host");
        invalid.set_update_time(now - 10_000);
        invalid.set_error(Some(AccountError::Invalid), -1, None, false, now);
        assert_eq!(
            update_account_info_precheck(&mut invalid, false, now),
            AccountUpdatePrecheck::SkipInvalid
        );
    }

    #[test]
    fn upgrade_downgrade_limited_and_unlimited_renewal_events() {
        let now = 2_000_000_000_000i64;
        let mut account = account_with_host("u", "p", "host");
        account.set_id(7);
        account.set_last_valid_timestamp(now);
        let mut info = AccountInfo::new();
        info.set_valid_until(now + 60 * 60 * 1000);
        account.set_account_info(Some(info.clone()));
        account.set_type(Some(AccountType::Free));
        // 首次检查记录 lastKnownAccountType=FREE（上游只有检查完成后才持久化该属性）。
        assert!(check_account_up_or_downgrade(&mut account, now).is_none());
        assert_eq!(
            account.get_property(LAST_KNOWN_ACCOUNT_TYPE_PROPERTY),
            Some(&PropertyValue::Str("FREE".to_string()))
        );

        // FREE → PREMIUM 升级并首次记录 lastKnownValidUntil。
        account.set_type(Some(AccountType::Premium));
        let up = check_account_up_or_downgrade(&mut account, now).unwrap();
        assert!(up.is_premium_account && up.is_premium_upgraded);
        assert!(!up.is_premium_downgraded);
        assert_eq!(up.expire_time_stamp, now + 60 * 60 * 1000);
        // 首次升级前没有 lastKnownValidUntil，按默认=当前到期时间计算续期时长为 0。
        assert_eq!(up.premium_renewal_duration, 0);
        assert_eq!(
            account.get_property(LAST_KNOWN_ACCOUNT_TYPE_PROPERTY),
            Some(&PropertyValue::Str("PREMIUM".to_string()))
        );
        assert_eq!(
            account.get_long_property(LAST_KNOWN_VALID_UNTIL_TIMESTAMP_PROPERTY, 0),
            now + 60 * 60 * 1000
        );

        // 再次检查无变化不发事件。
        assert!(check_account_up_or_downgrade(&mut account, now).is_none());

        // 到期时间延长超过 24 小时 → 有限续期。
        account.get_account_info().unwrap();
        let mut renewed = AccountInfo::new();
        renewed.set_valid_until(now + 48 * 60 * 60 * 1000);
        account.set_account_info(Some(renewed));
        let up = check_account_up_or_downgrade(&mut account, now).unwrap();
        assert!(up.is_premium_limited_renewal);
        assert_eq!(up.premium_renewal_duration, 47 * 60 * 60 * 1000);
        assert_eq!(
            account.get_long_property(LAST_KNOWN_VALID_UNTIL_TIMESTAMP_PROPERTY, 0),
            now + 48 * 60 * 60 * 1000
        );

        // 延长不足 24 小时不算续期事件。
        let mut small = AccountInfo::new();
        small.set_valid_until(now + 48 * 60 * 60 * 1000 + 60_000);
        account.set_account_info(Some(small));
        assert!(check_account_up_or_downgrade(&mut account, now).is_none());

        // 无限续期：有效期为 -1（持久化 VALID_UNTIL 属性为 -1，区别于 0 默认值）。
        account.set_property("VALID_UNTIL".to_string(), Some(PropertyValue::Int(-1)));
        let mut unlimited_info = AccountInfo::new();
        unlimited_info.set_valid_until(-1);
        account.set_account_info(Some(unlimited_info));
        let up = check_account_up_or_downgrade(&mut account, now).unwrap();
        assert!(up.is_premium_unlimited_renewal);
        assert_eq!(up.expire_time_stamp, -1);
        assert_eq!(
            account.get_long_property(LAST_KNOWN_VALID_UNTIL_TIMESTAMP_PROPERTY, 0),
            -1
        );

        // PREMIUM → FREE 降级。
        account.set_type(Some(AccountType::Free));
        let up = check_account_up_or_downgrade(&mut account, now).unwrap();
        assert!(up.is_premium_downgraded);
        assert!(!up.is_premium_account);

        // 控制器事件流：先 ACCOUNT_CHECKED 再 ACCOUNT_UP_OR_DOWNGRADE。
        let mut controller = AccountController::new();
        account.set_id(8);
        account.set_type(Some(AccountType::Free));
        account.set_property(
            LAST_KNOWN_ACCOUNT_TYPE_PROPERTY.to_string(),
            Some(PropertyValue::Str("FREE".to_string())),
        );
        let id = controller.add_account(account, true);
        let events_before = controller.get_events().len();
        controller
            .get_account_mut(id)
            .unwrap()
            .set_type(Some(AccountType::Premium));
        let upgrade = controller.on_account_checked(id, now).unwrap();
        assert!(upgrade.is_premium_upgraded);
        let tail = &controller.get_events()[events_before..];
        assert_eq!(
            tail[0].event_type,
            AccountControllerEventType::AccountChecked
        );
        assert_eq!(
            tail[1].event_type,
            AccountControllerEventType::AccountUpOrDowngrade
        );
        assert_eq!(tail[1].up_or_downgrade.as_ref().unwrap().account_id, id);
    }

    #[test]
    fn save_and_load_accounts_json_preserves_controller_state() {
        let mut controller = AccountController::new();
        let mut alice = account_with_host("alice", "secret", "Example.COM");
        alice.set_id(900_000);
        alice.set_max_simultan_downloads(4);
        alice.set_property("customFlag".to_string(), Some(PropertyValue::Bool(true)));
        let mut info = AccountInfo::new();
        info.set_traffic_left(123);
        info.set_valid_until(5_000);
        info.set_status(Some("Premium Account"));
        info.set_traffic_refill(false);
        info.set_multi_host_support(Some(vec!["HostA".to_string(), "hostB".to_string()]));
        alice.set_type(Some(AccountType::Premium));
        alice.set_account_info(Some(info));
        let alice_id = controller.add_account(alice, true);

        let mut bob = account_with_host("bob", "pw2", "other.example");
        bob.set_id(900_001);
        bob.set_account_info(Some(AccountInfo::new()));
        let bob_id = controller.add_account(bob, true);
        assert_eq!(alice_id, 900_000);
        assert_eq!(bob_id, 900_001);

        let json = controller.save_accounts_json().unwrap();
        let raw: serde_json::Value = serde_json::from_str(&json).unwrap();
        assert!(raw.get("Example.COM").is_some());
        assert_eq!(
            raw["Example.COM"][0]["properties"]["ACCOUNT_TYPE"],
            "PREMIUM"
        );
        assert_eq!(raw["Example.COM"][0]["maxSimultanDownloads"], 4);
        assert_eq!(
            raw["Example.COM"][0]["infoProperties"]["multiHostSupport"],
            serde_json::json!(["HostA", "hostB"])
        );

        let mut restored = AccountController::from_accounts_json(&json).unwrap();
        assert_eq!(restored.accounts().len(), 2);
        // Added 事件不随持久化重放。
        assert!(restored.get_events().is_empty());
        let alice = restored.get_account(900_000).unwrap();
        assert_eq!(alice.get_hoster(), Some("example.com"));
        assert_eq!(alice.get_user(), Some("alice"));
        assert_eq!(alice.get_pass().as_deref(), Some("secret"));
        assert_eq!(alice.get_max_simultan_downloads(), 4);
        assert_eq!(
            alice.get_property("customFlag"),
            Some(&PropertyValue::Bool(true))
        );
        assert_eq!(alice.get_type(), AccountType::Premium);
        let restored_info = alice.get_account_info().unwrap();
        assert_eq!(restored_info.get_traffic_left(), 123);
        assert_eq!(restored_info.get_valid_until(), 5_000);
        assert_eq!(restored_info.get_status(), Some("Premium Account"));
        assert!(!restored_info.is_traffic_refill());
        assert_eq!(
            restored_info.get_multi_host_support(),
            Some(["HostA".to_string(), "hostB".to_string()].as_slice())
        );
        assert!(alice.is_multi_host());
        assert_eq!(restored.get_multi_host_accounts("hosta").len(), 1);
        assert_eq!(restored.get_multi_host_accounts("HOSTB").len(), 1);
        assert_eq!(restored.get_accounts_size("example.com"), 1);
        assert_eq!(restored.get_accounts_size("other.example"), 1);
        assert!(restored.get_valid_account("example.com", 1_000).is_some());
        assert!(restored
            .get_account(900_001)
            .unwrap()
            .get_account_info()
            .is_some());

        // 载入高 ID 后新建账号不再复用已占用的 ID。
        let fresh = Account::new("new", "pw");
        assert!(fresh.get_id() > 900_001);

        // 再保存一次，结构与首次保存等价。
        let again: serde_json::Value =
            serde_json::from_str(&restored.save_accounts_json().unwrap()).unwrap();
        assert_eq!(again["example.com"][0]["id"], 900_000);
        assert!(AccountController::from_accounts_json("{bad json").is_err());
    }

    #[derive(Default)]
    struct PluginHookCounters {
        validate: std::sync::atomic::AtomicUsize,
        fetch: std::sync::atomic::AtomicUsize,
        challenge_validated: std::sync::atomic::AtomicUsize,
        challenge_invalidated: std::sync::atomic::AtomicUsize,
    }

    struct HookRecordingPlugin {
        counters: std::sync::Arc<PluginHookCounters>,
        info: AccountInfo,
        fail_message: Option<String>,
    }

    impl AccountPlugin for HookRecordingPlugin {
        fn validate_logins(&mut self, account: &mut Account) -> Result<(), String> {
            self.counters
                .validate
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            assert!(account.is_checking());
            match &self.fail_message {
                Some(message) => Err(message.clone()),
                None => Ok(()),
            }
        }

        fn fetch_account_info(
            &mut self,
            _account: &mut Account,
        ) -> Result<Option<AccountInfo>, String> {
            self.counters
                .fetch
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            Ok(Some(self.info.clone()))
        }

        fn validate_last_challenge_response(&mut self, _account: &mut Account) {
            self.counters
                .challenge_validated
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        }

        fn invalidate_last_challenge_response(&mut self, _account: &mut Account) {
            self.counters
                .challenge_invalidated
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        }
    }

    enum TestFactoryOutcome {
        Missing,
        Fail(String),
        Plugin {
            info: AccountInfo,
            fail_message: Option<String>,
        },
    }

    struct TestAccountPluginFactory {
        outcome: TestFactoryOutcome,
        calls: std::sync::atomic::AtomicUsize,
        counters: std::sync::Arc<PluginHookCounters>,
    }

    impl TestAccountPluginFactory {
        fn new(outcome: TestFactoryOutcome) -> Self {
            Self {
                outcome,
                calls: std::sync::atomic::AtomicUsize::new(0),
                counters: std::sync::Arc::new(PluginHookCounters::default()),
            }
        }

        fn calls(&self) -> usize {
            self.calls.load(std::sync::atomic::Ordering::SeqCst)
        }
    }

    impl AccountPluginFactory for TestAccountPluginFactory {
        fn create_plugin(
            &self,
            _account: &Account,
        ) -> Result<Option<Box<dyn AccountPlugin>>, String> {
            self.calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            match &self.outcome {
                TestFactoryOutcome::Missing => Ok(None),
                TestFactoryOutcome::Fail(message) => Err(message.clone()),
                TestFactoryOutcome::Plugin { info, fail_message } => {
                    Ok(Some(Box::new(HookRecordingPlugin {
                        counters: self.counters.clone(),
                        info: info.clone(),
                        fail_message: fail_message.clone(),
                    })))
                }
            }
        }
    }

    #[test]
    fn update_account_info_factory_instantiates_plugins_and_handles_missing_or_error() {
        let now = 2_000_000_000_000i64;
        let mut controller = AccountController::new();
        let account = account_with_host("factory", "pw", "example.com");
        let id = controller.add_account(account, true);

        // 成功实例化：走完整状态机与 challenge 校验/失效钩子，返回账号检查结果。
        let mut info = AccountInfo::new();
        info.set_traffic_left(321);
        let factory = TestAccountPluginFactory::new(TestFactoryOutcome::Plugin {
            info: info.clone(),
            fail_message: None,
        });
        let returned = controller
            .update_account_info_with_factory(id, true, now, &factory)
            .unwrap();
        assert_eq!(returned.get_traffic_left(), 321);
        assert_eq!(factory.calls(), 1);
        assert_eq!(
            factory
                .counters
                .validate
                .load(std::sync::atomic::Ordering::SeqCst),
            1
        );
        assert_eq!(
            factory
                .counters
                .fetch
                .load(std::sync::atomic::Ordering::SeqCst),
            1
        );
        assert_eq!(
            factory
                .counters
                .challenge_validated
                .load(std::sync::atomic::Ordering::SeqCst),
            1
        );
        assert_eq!(
            factory
                .counters
                .challenge_invalidated
                .load(std::sync::atomic::Ordering::SeqCst),
            1
        );
        assert!(!controller.get_account(id).unwrap().is_checking());

        // 未强制且刷新超时未到：不实例化插件，预检查提前收尾但仍发 ACCOUNT_CHECKED。
        let skipped = controller
            .update_account_info_with_factory(id, false, now + 1_000, &factory)
            .unwrap();
        assert_eq!(skipped.get_traffic_left(), 321);
        assert_eq!(factory.calls(), 1);
        assert_eq!(
            controller.get_events().last().unwrap().event_type,
            AccountControllerEventType::AccountChecked
        );

        // 插件实例为 null：PLUGIN_ERROR、无异常文本，返回 None，finally 广播检查与 ERROR 事件。
        let missing_account = account_with_host("missing", "pw", "example.com");
        let missing_id = controller.add_account(missing_account, true);
        let missing_factory = TestAccountPluginFactory::new(TestFactoryOutcome::Missing);
        assert!(controller
            .update_account_info_with_factory(missing_id, true, now, &missing_factory)
            .is_none());
        let missing = controller.get_account(missing_id).unwrap();
        assert_eq!(missing.get_error(), Some(AccountError::PluginError));
        assert_eq!(missing.get_error_string(), None);
        assert!(!missing.is_checking());
        let events = controller.get_events();
        assert_eq!(
            events[events.len() - 2].event_type,
            AccountControllerEventType::AccountChecked
        );
        assert_eq!(
            events.last().unwrap().event_type,
            AccountControllerEventType::AccountPropertyUpdate
        );

        // 实例化抛异常：写 PLUGIN_ERROR 与异常文本，返回 None。
        let error_account = account_with_host("error", "pw", "example.com");
        let error_id = controller.add_account(error_account, true);
        let fail_factory = TestAccountPluginFactory::new(TestFactoryOutcome::Fail(
            "class init failed".to_string(),
        ));
        assert!(controller
            .update_account_info_with_factory(error_id, true, now, &fail_factory)
            .is_none());
        let failed = controller.get_account(error_id).unwrap();
        assert_eq!(failed.get_error(), Some(AccountError::PluginError));
        assert_eq!(failed.get_error_string(), Some("class init failed"));
        assert!(!failed.is_checking());

        // 插件执行抛异常：finally 仍调用 invalidateLastChallengeResponse 并转 PluginError。
        let failing_account = account_with_host("failing", "pw", "example.com");
        let failing_id = controller.add_account(failing_account, true);
        let failing_factory = TestAccountPluginFactory::new(TestFactoryOutcome::Plugin {
            info: AccountInfo::new(),
            fail_message: Some("login failed".to_string()),
        });
        assert!(controller
            .update_account_info_with_factory(failing_id, true, now, &failing_factory)
            .is_none());
        assert_eq!(
            failing_factory
                .counters
                .challenge_validated
                .load(std::sync::atomic::Ordering::SeqCst),
            0
        );
        assert_eq!(
            failing_factory
                .counters
                .challenge_invalidated
                .load(std::sync::atomic::Ordering::SeqCst),
            1
        );
        assert_eq!(
            controller.get_account(failing_id).unwrap().get_error(),
            Some(AccountError::PluginError)
        );
    }

    struct ScriptedAccountPlugin {
        validate_calls: u32,
        fetch_calls: u32,
        info: Option<AccountInfo>,
        fail_message: Option<String>,
        mark_invalid: bool,
        upgrade_to_premium: bool,
        saw_checking: bool,
    }

    impl ScriptedAccountPlugin {
        fn returning(info: AccountInfo) -> Self {
            Self {
                validate_calls: 0,
                fetch_calls: 0,
                info: Some(info),
                fail_message: None,
                mark_invalid: false,
                upgrade_to_premium: false,
                saw_checking: false,
            }
        }
    }

    impl AccountPlugin for ScriptedAccountPlugin {
        fn validate_logins(&mut self, account: &mut Account) -> Result<(), String> {
            self.validate_calls += 1;
            self.saw_checking |= account.is_checking();
            match &self.fail_message {
                Some(message) => Err(message.clone()),
                None => Ok(()),
            }
        }

        fn fetch_account_info(
            &mut self,
            account: &mut Account,
        ) -> Result<Option<AccountInfo>, String> {
            self.fetch_calls += 1;
            self.saw_checking |= account.is_checking();
            if self.upgrade_to_premium {
                account.set_type(Some(AccountType::Premium));
            }
            if self.mark_invalid {
                account.set_valid(false, 0);
            }
            Ok(self.info.clone())
        }
    }

    #[test]
    fn update_account_info_runs_plugin_respects_refresh_and_emits_upgrade() {
        let now = 2_000_000_000_000i64;
        let mut controller = AccountController::new();
        let mut account = account_with_host("alice", "pw", "example.com");
        account.set_type(Some(AccountType::Free));
        account.set_property(
            LAST_KNOWN_ACCOUNT_TYPE_PROPERTY.to_string(),
            Some(PropertyValue::Str("FREE".to_string())),
        );
        let id = controller.add_account(account, true);

        let mut info = AccountInfo::new();
        info.set_traffic_left(500);
        info.set_valid_until(now + 100_000);
        info.set_status(Some("Premium Account"));
        info.set_multi_host_support(Some(vec!["HostA".to_string()]));
        let mut plugin = ScriptedAccountPlugin::returning(info);
        plugin.upgrade_to_premium = true;
        let returned = controller
            .update_account_info(id, false, now, &mut plugin)
            .unwrap();
        assert_eq!(plugin.validate_calls, 1);
        assert_eq!(plugin.fetch_calls, 1);
        assert!(plugin.saw_checking);
        assert_eq!(returned.get_traffic_left(), 500);
        let account = controller.get_account(id).unwrap();
        assert!(!account.is_checking());
        assert_eq!(account.get_error(), None);
        assert_eq!(account.last_update_time(), now);
        assert_eq!(account.get_last_valid_timestamp(), now);
        assert_eq!(account.get_type(), AccountType::Premium);
        assert_eq!(
            account.get_account_info().unwrap().get_status(),
            Some("Premium Account")
        );
        let tail = &controller.get_events()[controller.get_events().len() - 2..];
        assert_eq!(
            tail[0].event_type,
            AccountControllerEventType::AccountChecked
        );
        assert_eq!(
            tail[1].event_type,
            AccountControllerEventType::AccountUpOrDowngrade
        );
        let upgrade = tail[1].up_or_downgrade.as_ref().unwrap();
        assert!(upgrade.is_premium_upgraded);
        assert_eq!(upgrade.account_id, id);
        assert_eq!(controller.get_multi_host_accounts("hosta").len(), 1);

        // 刷新超时未到：跳过插件调用，直接返回当前 AccountInfo；上游 finally 仍广播 ACCOUNT_CHECKED。
        let events_before = controller.get_events().len();
        let returned = controller
            .update_account_info(id, false, now + 1_000, &mut plugin)
            .unwrap();
        assert_eq!(plugin.validate_calls, 1);
        assert_eq!(plugin.fetch_calls, 1);
        assert_eq!(returned.get_traffic_left(), 500);
        let events = controller.get_events();
        assert_eq!(events.len(), events_before + 1);
        assert_eq!(
            events.last().unwrap().event_type,
            AccountControllerEventType::AccountChecked
        );

        // forceUpdate=true 绕过刷新超时检查。
        let returned = controller
            .update_account_info(id, true, now + 1_000, &mut plugin)
            .unwrap();
        assert_eq!(plugin.validate_calls, 2);
        assert_eq!(plugin.fetch_calls, 2);
        assert_eq!(returned.get_traffic_left(), 500);
        assert!(controller.get_events().len() > events_before + 1);
    }

    #[test]
    fn update_account_info_handles_plugin_error_expired_and_invalid() {
        let now = 2_000_000_000_000i64;
        let mut controller = AccountController::new();
        let mut account = account_with_host("bob", "pw", "example.com");
        let mut old_info = AccountInfo::new();
        old_info.set_traffic_left(9);
        account.set_account_info(Some(old_info));
        let id = controller.add_account(account, true);

        let mut failing = ScriptedAccountPlugin::returning(AccountInfo::new());
        failing.fail_message = Some("login failed".to_string());
        let returned = controller.update_account_info(id, true, now, &mut failing);
        assert!(failing.saw_checking);
        // 默认异常处理返回重置后仍保留的旧 AccountInfo（trafficLeft 未丢）。
        assert_eq!(returned.unwrap().get_traffic_left(), 9);
        let account = controller.get_account(id).unwrap();
        assert!(!account.is_checking());
        assert_eq!(account.get_error(), Some(AccountError::PluginError));
        assert_eq!(account.get_error_string(), Some("login failed"));
        assert_eq!(account.last_update_time(), now);
        assert_eq!(account.get_last_valid_timestamp(), -1);
        let events = controller.get_events();
        assert_eq!(
            events[events.len() - 2].event_type,
            AccountControllerEventType::AccountChecked
        );
        // 上游 finally 在 ACCOUNT_CHECKED 后因 errorBefore != errorNow 广播 ERROR 属性变化。
        let error_event = events.last().unwrap();
        assert_eq!(
            error_event.event_type,
            AccountControllerEventType::AccountPropertyUpdate
        );
        assert_eq!(error_event.property, Some(AccountProperty::Error));

        // 过期账号：先记录 lastValidTimestamp，再标 Expired。
        let expired_account = account_with_host("carol", "pw", "example.com");
        let expired_id = controller.add_account(expired_account, true);
        let mut expired_info = AccountInfo::new();
        expired_info.set_valid_until(now - 1);
        let mut expired_plugin = ScriptedAccountPlugin::returning(expired_info);
        let returned = controller
            .update_account_info(expired_id, true, now, &mut expired_plugin)
            .unwrap();
        assert_eq!(returned.get_valid_until(), now - 1);
        let account = controller.get_account(expired_id).unwrap();
        assert_eq!(account.get_error(), Some(AccountError::Expired));
        assert_eq!(account.get_last_valid_timestamp(), now);
        assert_eq!(account.last_update_time(), now);
        assert!(!account.is_checking());

        // 插件判定无效（setValid(false)）：保持 Invalid 且不写 lastValidTimestamp。
        let invalid_account = account_with_host("dave", "pw", "example.com");
        let invalid_id = controller.add_account(invalid_account, true);
        let mut invalid_info = AccountInfo::new();
        invalid_info.set_traffic_left(5);
        let mut invalid_plugin = ScriptedAccountPlugin::returning(invalid_info);
        invalid_plugin.mark_invalid = true;
        let returned = controller
            .update_account_info(invalid_id, true, now, &mut invalid_plugin)
            .unwrap();
        assert_eq!(returned.get_traffic_left(), 5);
        let account = controller.get_account(invalid_id).unwrap();
        assert_eq!(account.get_error(), Some(AccountError::Invalid));
        assert_eq!(account.get_last_valid_timestamp(), -1);
        assert_eq!(account.last_update_time(), now);
        assert!(!account.is_checking());
    }

    struct RecordingCheckExecutor {
        log: std::sync::Mutex<Vec<(u64, bool)>>,
    }

    impl RecordingCheckExecutor {
        fn new() -> std::sync::Arc<Self> {
            std::sync::Arc::new(Self {
                log: std::sync::Mutex::new(Vec::new()),
            })
        }

        fn log(&self) -> Vec<(u64, bool)> {
            self.log.lock().unwrap().clone()
        }
    }

    impl super::super::account_checker::AccountCheckExecutor for RecordingCheckExecutor {
        fn update_account_info(&self, account_id: u64, force: bool) -> Option<AccountInfo> {
            self.log.lock().unwrap().push((account_id, force));
            Some(AccountInfo::new())
        }
    }

    fn wait_until(mut predicate: impl FnMut() -> bool) {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(3);
        while std::time::Instant::now() < deadline {
            if predicate() {
                return;
            }
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        panic!("condition not reached before timeout");
    }

    fn property_event(
        account_id: u64,
        property: AccountProperty,
        value: Option<&str>,
    ) -> AccountControllerEvent {
        AccountControllerEvent {
            event_type: AccountControllerEventType::AccountPropertyUpdate,
            account_id,
            property: Some(property),
            value: value.map(str::to_string),
            up_or_downgrade: None,
        }
    }

    #[test]
    fn controller_event_listener_schedules_rechecks_like_upstream() {
        let mut controller = AccountController::new();
        let account = account_with_host("sched", "pw", "example.com");
        let id = controller.add_account(account, true);
        let executor = RecordingCheckExecutor::new();
        let checker = AccountChecker::new(executor.clone());

        // Enabled=false 不重检；Error 非空不重检。
        assert!(controller
            .on_account_controller_event(
                &property_event(id, AccountProperty::Enabled, Some("false")),
                &checker
            )
            .is_none());
        assert!(controller
            .on_account_controller_event(
                &property_event(id, AccountProperty::Error, Some("PluginError")),
                &checker
            )
            .is_none());
        assert!(executor.log().is_empty());

        // Enabled=true、Error=null、Password、Username 均强制重检。
        for (index, (property, value)) in [
            (AccountProperty::Enabled, Some("true")),
            (AccountProperty::Error, None),
            (AccountProperty::Password, Some("pw2")),
            (AccountProperty::Username, Some("sched2")),
        ]
        .into_iter()
        .enumerate()
        {
            controller
                .on_account_controller_event(&property_event(id, property, value), &checker)
                .unwrap();
            wait_until(|| executor.log().len() == index + 1);
            assert_eq!(executor.log()[index], (id, true));
        }

        // 检查线程内不再二次入队；普通线程遇到 UP_OR_DOWNGRADE 落默认分支非强制重检。
        let upgrade = AccountControllerEvent {
            event_type: AccountControllerEventType::AccountUpOrDowngrade,
            account_id: id,
            property: None,
            value: None,
            up_or_downgrade: None,
        };
        assert!(controller
            .on_account_controller_event_on_thread(&upgrade, &checker, true)
            .is_none());
        assert!(controller
            .on_account_controller_event_on_thread(&upgrade, &checker, false)
            .is_some());
        wait_until(|| executor.log().len() == 5);
        assert_eq!(executor.log()[4], (id, false));

        // ACCOUNT_CHECKED/ADDED 只维护映射不调度。
        let checked = AccountControllerEvent {
            event_type: AccountControllerEventType::AccountChecked,
            account_id: id,
            property: None,
            value: None,
            up_or_downgrade: None,
        };
        assert!(controller
            .on_account_controller_event(&checked, &checker)
            .is_none());
        assert_eq!(executor.log().len(), 5);

        // fireAccountPropertyChange 在检查中返回 false，平时携带 value 记录事件。
        assert!(controller.fire_account_property_change(
            id,
            AccountProperty::Password,
            Some("newpass".to_string())
        ));
        let last = controller.get_events().last().unwrap();
        assert_eq!(last.value.as_deref(), Some("newpass"));
        controller.get_account_mut(id).unwrap().set_checking(true);
        assert!(!controller.fire_account_property_change(id, AccountProperty::Error, None));
        controller.get_account_mut(id).unwrap().set_checking(false);

        // 禁用账号不调度。
        controller
            .get_account_mut(id)
            .unwrap()
            .set_enabled(false, false);
        assert!(controller
            .on_account_controller_event(
                &property_event(id, AccountProperty::Error, None),
                &checker
            )
            .is_none());
        assert_eq!(executor.log().len(), 5);
    }

    #[test]
    fn refresh_account_stats_and_schedule_enqueues_due_accounts() {
        let now = 2_000_000_000_000i64;
        let mut controller = AccountController::new();
        let due = account_with_host("due", "pw", "example.com");
        let due_id = controller.add_account(due, true);
        let fresh = account_with_host("fresh", "pw", "example.com");
        let fresh_id = controller.add_account(fresh, true);
        controller
            .get_account_mut(fresh_id)
            .unwrap()
            .set_update_time(now);
        let mut disabled = account_with_host("disabled", "pw", "example.com");
        disabled.set_enabled(false, false);
        let _disabled_id = controller.add_account(disabled, true);
        assert_eq!(controller.refresh_account_stats(now), vec![due_id]);
        let executor = RecordingCheckExecutor::new();
        let checker = AccountChecker::new(executor.clone());
        let jobs = controller.refresh_account_stats_and_schedule(now, &checker);
        assert_eq!(jobs.len(), 1);
        wait_until(|| executor.log().len() == 1);
        assert_eq!(executor.log()[0], (due_id, false));
        assert!(jobs[0].is_checked());
    }

    #[test]
    fn import_accounts_from_settings_sets_import_markers_and_merges_duplicates() {
        let mut seed = AccountController::new();
        seed.add_account(account_with_host("u1", "p1", "Example.com"), true);
        seed.add_account(account_with_host("u2", "p2", "Example.com"), true);
        let mut settings = AccountSettings::with_initialized_list_id(111);
        settings.set_list_version(222);
        settings.set_accounts(seed.save_accounts());

        let mut target = AccountController::new();
        let imported = target.import_accounts_from_settings(&settings, 999);
        assert_eq!(imported.len(), 2);
        assert_eq!(target.accounts().len(), 2);
        for id in &imported {
            let account = target.get_account(*id).unwrap();
            assert_eq!(account.get_hoster(), Some("example.com"));
            assert_eq!(account.get_long_property("im", 0), 999);
            assert_eq!(account.get_long_property("slid", 0), 111);
            assert_eq!(account.get_long_property("slv", 0), 222);
        }
        assert_eq!(
            target
                .get_events()
                .iter()
                .filter(|event| event.event_type == AccountControllerEventType::Added)
                .count(),
            2
        );

        // 再次导入同用户名：命中已有账号合并，属性更新为新的 listID/version，不新增账号。
        settings.set_list_id(333);
        settings.set_list_version(444);
        let again = target.import_accounts_from_settings(&settings, 1000);
        assert_eq!(again.len(), 2);
        assert_eq!(target.accounts().len(), 2);
        for id in &again {
            let account = target.get_account(*id).unwrap();
            assert_eq!(account.get_long_property("im", 0), 1000);
            assert_eq!(account.get_long_property("slid", 0), 333);
            assert_eq!(account.get_long_property("slv", 0), 444);
        }
    }

    struct ControllerTestHostPlugin {
        descriptor: crate::engines::jdownloader::contract::HostPluginDescriptor,
        sites: Vec<String>,
        premium: bool,
        buy_premium_url: String,
    }

    impl ControllerTestHostPlugin {
        fn new(host: &str, sites: &[&str]) -> Self {
            Self {
                descriptor: crate::engines::jdownloader::contract::HostPluginDescriptor {
                    names: vec![host.to_string()],
                    urls: vec![format!("https://{host}/.*")],
                    interface_version: 2,
                    revision: "1".to_string(),
                },
                sites: sites.iter().map(|site| site.to_string()).collect(),
                premium: false,
                buy_premium_url: String::new(),
            }
        }

        fn premium(mut self) -> Self {
            self.premium = true;
            self
        }

        fn buy_premium_url(mut self, url: &str) -> Self {
            self.buy_premium_url = url.to_string();
            self
        }
    }

    impl crate::engines::jdownloader::contract::HostPlugin for ControllerTestHostPlugin {
        fn descriptor(&self) -> &crate::engines::jdownloader::contract::HostPluginDescriptor {
            &self.descriptor
        }

        fn sites_supported(&self) -> Vec<String> {
            self.sites.clone()
        }

        fn is_premium_enabled(&self) -> bool {
            self.premium
        }

        fn get_buy_premium_url(&self) -> String {
            self.buy_premium_url.clone()
        }

        fn request_file_information(
            &self,
            _link: &mut crate::engines::jdownloader::contract::DownloadLink,
        ) -> Result<
            crate::engines::jdownloader::contract::AvailableStatus,
            crate::engines::jdownloader::contract::PluginException,
        > {
            Ok(crate::engines::jdownloader::contract::AvailableStatus::True)
        }

        fn handle_free(
            &self,
            _link: &mut crate::engines::jdownloader::contract::DownloadLink,
        ) -> Result<(), crate::engines::jdownloader::contract::PluginException> {
            Ok(())
        }

        fn reset_download_link(
            &mut self,
            _link: &mut crate::engines::jdownloader::contract::DownloadLink,
        ) {
        }
    }

    #[test]
    fn load_accounts_with_plugin_finder_assigns_plugins_and_rewrites_multi_host_support() {
        use crate::engines::jdownloader::contract::HostPluginRegistry;
        use crate::engines::jdownloader::plugin_finder::PluginFinder;
        let mut registry = HostPluginRegistry::new();
        registry.register(Box::new(
            ControllerTestHostPlugin::new("rapidgator", &["rapidgator.net"]).premium(),
        ));
        let mut finder = PluginFinder::new(&registry);

        let mut source = AccountController::new();
        let mut alice = account_with_host("alice", "pw", "rapidgator");
        let mut info = AccountInfo::new();
        info.set_multi_host_support(Some(vec![
            "rapidgator.net".to_string(),
            "bad.example".to_string(),
            "https://ignored.example".to_string(),
        ]));
        alice.set_account_info(Some(info));
        source.add_account(alice, true);
        let mut orphan = account_with_host("orphan", "pw2", "unknown.example");
        let mut orphan_info = AccountInfo::new();
        orphan_info.set_multi_host_support(Some(vec!["rapidgator.net".to_string()]));
        orphan.set_account_info(Some(orphan_info));
        source.add_account(orphan, true);

        let data = source.save_accounts();
        assert!(data.contains_key("rapidgator"));
        assert!(data.contains_key("unknown.example"));
        let mut restored = AccountController::new();
        restored.load_accounts_with_plugin_finder(data, &mut finder);
        assert_eq!(restored.accounts().len(), 2);
        assert!(restored.get_events().is_empty());

        let alice = restored
            .accounts()
            .iter()
            .find(|account| account.get_user() == Some("alice"))
            .unwrap();
        assert_eq!(alice.get_hoster(), Some("rapidgator"));
        assert_eq!(
            alice.get_account_info().unwrap().get_multi_host_support(),
            Some(&["rapidgator".to_string()][..])
        );
        assert!(restored.has_multi_host_accounts("rapidgator"));

        let orphan = restored
            .accounts()
            .iter()
            .find(|account| account.get_user() == Some("orphan"))
            .unwrap();
        assert_eq!(orphan.get_hoster(), Some("unknown.example"));
        assert_eq!(
            orphan.get_account_info().unwrap().get_multi_host_support(),
            None,
            "无插件账号按 setMultiHostSupport(null,null,null) 清空 multiHostSupport"
        );
    }

    #[test]
    fn check_plugin_updates_rechecks_only_multi_host_accounts_with_plugins() {
        use crate::engines::jdownloader::contract::HostPluginRegistry;
        use crate::engines::jdownloader::plugin_finder::PluginFinder;
        let mut registry = HostPluginRegistry::new();
        registry.register(Box::new(
            ControllerTestHostPlugin::new("rapidgator", &["rapidgator.net"]).premium(),
        ));
        let finder = PluginFinder::new(&registry);

        let mut controller = AccountController::new();
        let mut bob = account_with_host("bob", "pw", "rapidgator");
        bob.set_property(
            IS_MULTI_HOSTER_ACCOUNT.to_string(),
            Some(PropertyValue::Bool(true)),
        );
        let mut bob_info = AccountInfo::new();
        bob_info.set_multi_host_support(Some(vec![
            "rapidgator.net".to_string(),
            "http://ignored.example".to_string(),
        ]));
        bob.set_account_info(Some(bob_info));
        let bob_id = controller.add_account(bob, true);

        // 未标记为多主机的账号不在 checkPluginUpdates 处理范围内。
        let mut carol = account_with_host("carol", "pw2", "rapidgator");
        let mut carol_info = AccountInfo::new();
        carol_info.set_multi_host_support(Some(vec!["rapidgator.net".to_string()]));
        carol.set_account_info(Some(carol_info));
        let carol_id = controller.add_account(carol, true);
        controller.get_account_mut(carol_id).unwrap().set_property(
            IS_MULTI_HOSTER_ACCOUNT.to_string(),
            Some(PropertyValue::Bool(false)),
        );

        controller.check_plugin_updates(&finder);
        let bob = controller.get_account(bob_id).unwrap();
        assert_eq!(
            bob.get_account_info().unwrap().get_multi_host_support(),
            Some(&["rapidgator".to_string()][..])
        );
        let carol = controller.get_account(carol_id).unwrap();
        assert_eq!(
            carol.get_account_info().unwrap().get_multi_host_support(),
            Some(&["rapidgator.net".to_string()][..]),
            "非多主机账号保持原始列表"
        );
        let checked: Vec<u64> = controller
            .get_events()
            .iter()
            .filter(|event| event.event_type == AccountControllerEventType::AccountChecked)
            .map(|event| event.account_id)
            .collect();
        assert_eq!(checked, vec![bob_id]);
    }

    #[test]
    fn buy_premium_url_and_afflink_follow_upstream_encoding_and_fallback() {
        assert_eq!(
            java_url_encode("http://example.com/a b?x=1&y=~*"),
            "http%3A%2F%2Fexample.com%2Fa+b%3Fx%3D1%26y%3D%7E*"
        );
        let wrapped = AccountController::create_full_buy_premium_url_at(
            "https://example.com/buy?plan=premium",
            "source/1",
            0,
        );
        let prefix =
            "http://update3.jdownloader.org/jdserv/BuyPremiumInterface/redirect?https%3A%2F%2Fexample.com%2Fbuy%3Fplan%3Dpremium&source%2F1%2F";
        assert!(wrapped.starts_with(prefix), "{wrapped}");
        let timestamp = &wrapped[prefix.len()..];
        assert_eq!(timestamp.len(), 13, "{timestamp}");
        assert_eq!(timestamp.as_bytes()[8], b'_');
        assert!(timestamp[..8].bytes().all(|b| b.is_ascii_digit()));
        assert!(timestamp[9..].bytes().all(|b| b.is_ascii_digit()));

        let valid = ControllerTestHostPlugin::new("example", &["example.com"])
            .buy_premium_url("https://example.com/buy?plan=premium");
        let aff = AccountController::build_afflink(Some(&valid), Some("fallback.example"), "src/1")
            .expect("afflink");
        assert!(aff.contains("https%3A%2F%2Fexample.com%2Fbuy%3Fplan%3Dpremium"));
        assert!(aff.contains("src%2F1%2F"));

        // 非法 buyPremiumUrl 丢弃后回退 https://<lazy host>。
        let invalid =
            ControllerTestHostPlugin::new("example", &["example.com"]).buy_premium_url("not a url");
        let aff = AccountController::build_afflink(Some(&invalid), Some("fallback.example"), "s")
            .expect("fallback afflink");
        assert!(aff.contains("https%3A%2F%2Ffallback.example&s%2F"));
        assert!(AccountController::build_afflink(Some(&invalid), None, "s").is_none());
        assert!(AccountController::build_afflink(None, None, "s").is_none());
        assert!(
            AccountController::build_afflink(None, Some("hoster.example"), "s")
                .unwrap()
                .contains("https%3A%2F%2Fhoster.example&s%2F")
        );
    }

    #[test]
    fn import_accounts_from_file_loads_account_settings_json() {
        let mut seed = AccountController::new();
        seed.add_account(
            account_with_host("disk-user", "disk-pass", "hoster.example"),
            true,
        );
        let mut settings = AccountSettings::with_initialized_list_id(77);
        settings.set_list_version(88);
        settings.set_accounts(seed.save_accounts());
        let path = std::env::temp_dir().join(format!(
            "qw-jd-account-settings-{}-{}.json",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        ));
        std::fs::write(&path, settings.to_json().unwrap()).unwrap();
        let mut controller = AccountController::new();
        let ids = controller.import_accounts_from_file(&path).unwrap();
        let _ = std::fs::remove_file(&path);
        assert_eq!(ids.len(), 1);
        let account = controller.get_account(ids[0]).unwrap();
        assert_eq!(account.get_user(), Some("disk-user"));
        assert_eq!(account.get_pass().as_deref(), Some("disk-pass"));
        assert_eq!(account.get_hoster(), Some("hoster.example"));
        assert_eq!(account.get_long_property("slid", 0), 77);
        assert_eq!(account.get_long_property("slv", 0), 88);
        assert!(account.get_long_property("im", 0) > 0);
    }

    #[test]
    fn plugin_account_overloads_set_canonical_host_and_query_valid_accounts() {
        let plugin = ControllerTestHostPlugin::new("canonical", &["canonical.example"]);
        let mut controller = AccountController::new();
        let id = controller.add_account_with_plugin(&plugin, Account::new("u", "p"), true);
        let account = controller.get_account(id).unwrap();
        assert_eq!(account.get_hoster(), Some("canonical"));
        assert!(account.has_plugin());
        assert_eq!(controller.get_accounts_size("CANONICAL"), 1);
        let now = crate::engines::jdownloader::account::current_time_millis();
        assert_eq!(
            controller
                .get_valid_account_for_plugin(&plugin, now)
                .map(|account| account.get_user()),
            Some(Some("u"))
        );
        assert_eq!(
            controller.get_valid_accounts_for_plugin(&plugin, now).len(),
            1
        );
    }

    struct AdapterHostPlugin {
        base: ControllerTestHostPlugin,
        fail_message: Option<String>,
        validated: usize,
        invalidated: usize,
    }

    impl crate::engines::jdownloader::contract::HostPlugin for AdapterHostPlugin {
        fn descriptor(&self) -> &crate::engines::jdownloader::contract::HostPluginDescriptor {
            self.base.descriptor()
        }

        fn validate_logins(&self, _account: &Account) -> Result<(), String> {
            match &self.fail_message {
                Some(message) => Err(message.clone()),
                None => Ok(()),
            }
        }

        fn validate_last_challenge_response(&mut self) {
            self.validated += 1;
        }

        fn invalidate_last_challenge_response(&mut self) {
            self.invalidated += 1;
        }

        fn request_file_information(
            &self,
            _link: &mut crate::engines::jdownloader::contract::DownloadLink,
        ) -> Result<
            crate::engines::jdownloader::contract::AvailableStatus,
            crate::engines::jdownloader::contract::PluginException,
        > {
            Ok(crate::engines::jdownloader::contract::AvailableStatus::True)
        }

        fn handle_free(
            &self,
            _link: &mut crate::engines::jdownloader::contract::DownloadLink,
        ) -> Result<(), crate::engines::jdownloader::contract::PluginException> {
            Ok(())
        }

        fn reset_download_link(
            &mut self,
            _link: &mut crate::engines::jdownloader::contract::DownloadLink,
        ) {
        }
    }

    #[test]
    fn host_plugin_adapter_runs_account_check_hooks_and_exception_mapping() {
        let now = 3_000_000_000_000i64;
        let mut controller = AccountController::new();
        let id = controller.add_account(account_with_host("u", "p", "example.com"), true);

        // 成功路径：默认 fetch_account_info 生成空 AccountInfo、标有效并调用挑战钩子。
        let mut plugin = AdapterHostPlugin {
            base: ControllerTestHostPlugin::new("example.com", &["example.com"]),
            fail_message: None,
            validated: 0,
            invalidated: 0,
        };
        let info = controller
            .update_account_info_with_host_plugin(id, true, now, &mut plugin)
            .expect("account info");
        assert_eq!(info.get_traffic_left(), 0);
        assert_eq!(plugin.validated, 1);
        assert_eq!(plugin.invalidated, 1);
        {
            let account = controller.get_account(id).unwrap();
            assert!(account.is_valid());
            assert_eq!(account.get_error(), None);
            assert_eq!(account.last_update_time(), now);
            assert!(!account.is_checking());
        }

        // 失败路径：走 HostPlugin.handle_account_exception(Other) → TempDisabled 1 小时。
        let mut plugin = AdapterHostPlugin {
            base: ControllerTestHostPlugin::new("example.com", &["example.com"]),
            fail_message: Some("login failed".to_string()),
            validated: 0,
            invalidated: 0,
        };
        controller.update_account_info_with_host_plugin(id, true, now, &mut plugin);
        let account = controller.get_account(id).unwrap();
        assert_eq!(account.get_error(), Some(AccountError::TempDisabled));
        assert_eq!(account.get_error_string(), Some("login failed"));
        assert_eq!(account.get_tmp_disabled_timeout(), now + 60 * 60 * 1000);
        assert_eq!(account.last_update_time(), now);
        assert_eq!(plugin.invalidated, 1);
        assert!(!account.is_checking());
    }
}
