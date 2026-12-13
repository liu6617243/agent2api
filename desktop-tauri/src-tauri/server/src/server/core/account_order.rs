use std::cmp::Ordering;
use std::collections::{BTreeMap, HashMap};
use std::sync::{Arc, Mutex, OnceLock};

use serde::Serialize;
use serde_json::{json, Value};

use crate::server::config::{self, AccountSortRule, AccountSortSettings, AddedSortDirection, BalanceSortDirection, CreditSortDirection};
use super::{account_order_balance::{self, AccountSortBalance, BalanceSortState}, routing, usage_records::UsageRecord};

struct UsageFacts {
    credit_expiries: Vec<i64>,
    credit_expiry_declared: bool,
    balance: AccountSortBalance,
    query_config: String,
}

type AccountFacts = HashMap<String, Arc<UsageFacts>>;

fn usage_slot() -> &'static Mutex<AccountFacts> {
    static FACTS: OnceLock<Mutex<AccountFacts>> = OnceLock::new();
    FACTS.get_or_init(|| Mutex::new(HashMap::new()))
}

fn number(value: &Value) -> Option<f64> {
    value.as_f64().or_else(|| value.as_str()?.trim().parse().ok())
        .filter(|value| value.is_finite())
}

/// `credits[]` 里一条**是不是积分包** —— 判据是有没有金额字段。
///
/// Trae 会把「周期规则」也塞进同一个数组，形如
/// `{"name":"免费","grantAt":1793462400000,"expireAt":1796054399000}`：它只说
/// 「这段时间免费」，`remain` / `total` / `used` 一项都没有。按名字判（含「免费」）
/// 会误伤正常的赠送包，按字段判才是事实。与前端
/// `ui-shared/usage-readings.ts` 的 `isAmountBearingCreditPack` 同一口径。
fn amount_bearing_credit_pack(pack: &Value) -> bool {
    ["remain", "total", "used", "remainingPercent", "amount", "balance"]
        .iter()
        .any(|key| pack.get(key).and_then(number).is_some())
}

/// 这条积分包**已经烧完了**吗 —— 三条判据任一命中即算用完。
///
/// 不能只认 `remain`：各家字段不全，实测有三种「没得烧」的写法：
///   · `remain <= 0`            —— 最直白
///   · `used >= total`          —— 只给已用与总量（`remain` 缺席）
///   · `remainingPercent <= 0`  —— 只给百分比
/// 只查 `remain` 会让后两种形态的已耗尽包继续占着「最先到期」的位置，
/// 选路时把请求导向一个烧不出东西的账号。
///
/// 与 `ui-shared/usage-readings.ts` 的 `isSpentCreditPack` 同一口径 ——
/// 两端口径一旦分叉，「桌面端显示已用完、手机端显示还有余额」这种矛盾
/// 就会在真机上出现，而且两边都各自「看着对」。
fn is_spent_credit_pack(pack: &Value) -> bool {
    // 上游兼容 `remaining` 别名（与 `expireAt`/`expiresAt` 同一套宽容口径）。
    if pack
        .get("remain")
        .or_else(|| pack.get("remaining"))
        .and_then(number)
        .is_some_and(|remain| remain <= 0.0)
    {
        return true;
    }
    if pack
        .get("remainingPercent")
        .and_then(number)
        .is_some_and(|percent| percent <= 0.0)
    {
        return true;
    }
    pack.get("used")
        .and_then(number)
        .zip(pack.get("total").and_then(number))
        .is_some_and(|(used, total)| total > 0.0 && used >= total)
}

fn credit_expiry_facts(usage: &Value) -> (Vec<i64>, bool) {
    let mut expiries = Vec::new();
    let mut declared = false;
    // 上游兼容：`credits` 为空时回退到 `packages` 数组。
    let packs = usage
        .get("credits")
        .and_then(Value::as_array)
        .filter(|rows| !rows.is_empty())
        .or_else(|| usage.get("packages").and_then(Value::as_array));
    for pack in packs.into_iter().flatten() {
        // 标记位：快照 / 流水 / 按日额度 / 滚动额度 / 无限量都不是「一包会过期
        // 的积分」，没有排队先烧的意义。
        if ["snapshot", "record", "daily", "rolling", "unlimited"]
            .iter()
            .any(|key| pack.get(key).and_then(Value::as_bool) == Some(true))
        {
            continue;
        }
        // `total == -1` 是「不计额度」的无限量包，不是「明天到期」。
        if pack.get("total").and_then(number).is_some_and(|total| total == -1.0) {
            continue;
        }
        // 周期规则不是积分包：Trae 把「这段时间免费」也塞进 credits[]，
        // 没有金额字段 → 它的 expireAt 只是规则到期，不是可烧余额。
        // 按名字判（含「免费」）会误伤正常赠送包，按字段判才是事实。
        if !amount_bearing_credit_pack(pack) { continue; }
        // 上游兼容：到期字段 accept `expireAt` / `expiresAt` 两种写法。
        let Some(expiry) = pack
            .get("expireAt")
            .or_else(|| pack.get("expiresAt"))
            .and_then(number)
            .filter(|value| *value > 0.0)
        else { continue; };
        declared = true;
        // 已用完的判定不能只认 `remain`：各家字段不全，`used >= total` 与
        // `remainingPercent <= 0` 同样是「没得烧」；上游还兼容 `remaining` 别名。
        // 这三条判据与下面 `quotaSources` / `windows` 两支完全同一口径 ——
        // 只改一支会让「同一条积分包换个来源字段就混进到期表」。
        if is_spent_credit_pack(pack) { continue; }
        expiries.push(expiry as i64);
    }
    for source in usage.get("quotaSources").and_then(Value::as_array).into_iter().flatten() {
        if source.get("unlimited").and_then(Value::as_bool) == Some(true)
            || source.get("localOnly").and_then(Value::as_bool) == Some(true)
        {
            continue;
        }
        let Some(expiry) = source.get("expiresAt").and_then(number).filter(|value| *value > 0.0) else { continue; };
        declared = true;
        if source.get("expiresAmount").and_then(number).is_some_and(|value| value <= 0.0) { continue; }
        let remaining = source.get("remaining").and_then(number);
        if remaining.is_some_and(|value| value <= 0.0) { continue; }
        if remaining.is_none() && (source.get("remainingPercent").and_then(number).is_some_and(|value| value <= 0.0)
            || source.get("used").and_then(number).zip(source.get("total").and_then(number))
                .is_some_and(|(used, total)| total > 0.0 && used >= total))
        {
            continue;
        }
        expiries.push(expiry as i64);
    }
    for row in usage.get("windows").and_then(Value::as_array).into_iter().flatten() {
        if row.get("unlimited").and_then(Value::as_bool) == Some(true) { continue; }
        let Some(expiry) = row.get("expiresAt").and_then(number).filter(|value| *value > 0.0) else { continue; };
        declared = true;
        if row.get("expiresAmount").and_then(number).is_some_and(|value| value <= 0.0) { continue; }
        let remaining = row.get("remaining").and_then(number);
        let balance = row.get("balance").and_then(number);
        if remaining.is_some_and(|value| value <= 0.0) || balance.is_some_and(|value| value <= 0.0) { continue; }
        if remaining.is_none() && balance.is_none()
            && row.get("remainingPercent").and_then(number).is_some_and(|value| value <= 0.0)
        {
            continue;
        }
        expiries.push(expiry as i64);
    }
    expiries.sort_unstable();
    expiries.dedup();
    (expiries, declared)
}

fn usage_facts(usage: &Value, query_config: &str) -> Arc<UsageFacts> {
    let (credit_expiries, credit_expiry_declared) = credit_expiry_facts(usage);
    Arc::new(UsageFacts {
        credit_expiries,
        credit_expiry_declared,
        balance: AccountSortBalance::from_usage(usage),
        query_config: query_config.to_string(),
    })
}

pub fn note_usage(id: &str, usage: &Value, query_config: &str) {
    if let Ok(mut facts) = usage_slot().lock() { facts.insert(id.to_string(), usage_facts(usage, query_config)); }
}

pub fn reload_usage(records: &HashMap<String, UsageRecord>) {
    let fresh = records.iter().filter_map(|(id, record)| {
        record.usage.as_ref().map(|usage| (id.clone(), usage_facts(usage, &record.query_config)))
    }).collect();
    if let Ok(mut facts) = usage_slot().lock() { *facts = fresh; }
}

pub fn supports_credit_expiry(provider: &str) -> bool {
    super::plugin_host::account_features_of(provider).map(|features| features.credit_expiry)
        .unwrap_or_else(|| matches!(provider, "workbuddy" | "workbuddy-intl" | "trae" | "officeace"))
}

/// 一次性取「账号 id → 最早**未过期**积分到期时刻」（毫秒）的快照。
///
/// 返回表里 `None` 与「表里没有这个 id」是同一件事：**测不出有效期**。
/// 三种情况都归到 `None`，语义上也确实都测不出：
///   1. 该家不支持积分到期（`supports_credit_expiry` 为假，从未写过事实）；
///   2. 事实是空表（没有可用的积分包，或条目全是 unlimited / 快照 / 按日额度 /
///      无金额的周期规则 / 已用完的包，见 [`credit_expiries`] 过滤掉的那几类）；
///   3. 事实里的到期时刻全部已过（积分已作废，不再为它排队）。
///
/// ── 为什么选路也读这一份，而不是自己解析 `usage.credits` ─────────
/// 账号页「积分到期」列显示的到期时刻（`sorting` 里的 `creditExpiresAt`）与
/// 这里出自同一个函数、同一份内存事实。若选路另写一套解析，界面说「3 天后
/// 到期」而转发把该账号当「测不出」排在后面 —— 用户看到的就是自相矛盾。
///
/// 锁只在这一层持有：调用方拿到快照后随意遍历，不在持锁期间做排序。账号
/// 规模是几十量级，整表克隆（值都是 `Option<i64>`）比逐账号取锁更划算。
pub fn credit_expiries_at(now: i64) -> HashMap<String, Option<i64>> {
    let Ok(facts) = usage_slot().lock() else {
        return HashMap::new();
    };
    facts
        .iter()
        .map(|(id, facts)| {
            let soonest = facts.credit_expiries.iter().copied().find(|expiry| *expiry > now);
            (id.clone(), soonest)
        })
        .collect()
}

pub fn rule_enabled(provider: &str, rule: &AccountSortRule) -> bool {
    match rule {
        AccountSortRule::Credit { on, .. } => *on && supports_credit_expiry(provider),
        AccountSortRule::Balance { on, .. } => *on && super::usage_query::supports_usage_provider(provider),
        AccountSortRule::Added { on, .. } => *on,
    }
}

pub fn rules_for(provider: &str, settings: &AccountSortSettings) -> Vec<AccountSortRule> {
    let defaults = vec![
        AccountSortRule::Credit { on: supports_credit_expiry(provider), dir: CreditSortDirection::Soon },
        AccountSortRule::Balance { on: false, dir: BalanceSortDirection::High },
        AccountSortRule::Added { on: false, dir: AddedSortDirection::New },
    ];
    let Some(configured) = settings.get(provider) else { return defaults; };
    let mut rules = configured.clone();
    for mut rule in defaults {
        if rules.iter().any(|current| current.key() == rule.key()) { continue; }
        match &mut rule {
            AccountSortRule::Credit { on, .. } | AccountSortRule::Balance { on, .. } | AccountSortRule::Added { on, .. } => *on = false,
        }
        rules.push(rule);
    }
    rules
}

pub fn manual_groups(accounts: &[Value]) -> Vec<(String, Vec<Value>)> {
    let refs: Vec<&Value> = accounts.iter().collect();
    manual_group_refs(&refs)
        .into_iter()
        .map(|(provider, members)| (provider, members.into_iter().cloned().collect()))
        .collect()
}

fn manual_group_refs<'a>(accounts: &[&'a Value]) -> Vec<(String, Vec<&'a Value>)> {
    let mut accounts: Vec<&'a Value> = accounts.to_vec();
    accounts.sort_by_key(|account| (
        account.get("priority").and_then(Value::as_i64).unwrap_or(i64::MAX),
        account.get("addedAt").and_then(Value::as_i64).unwrap_or(0),
    ));
    let mut groups: Vec<(String, Vec<&'a Value>)> = Vec::new();
    for account in accounts {
        let provider = routing::provider_of(account).to_string();
        match groups.iter_mut().find(|(id, _)| *id == provider) {
            Some((_, members)) => members.push(account),
            None => groups.push((provider, vec![account])),
        }
    }
    groups
}

fn compare_expiry(left: Option<i64>, right: Option<i64>, direction: CreditSortDirection) -> Ordering {
    match (left, right) {
        (Some(left), Some(right)) => match direction {
            CreditSortDirection::Soon => left.cmp(&right),
            CreditSortDirection::Late => right.cmp(&left),
        },
        (Some(_), None) => Ordering::Less,
        (None, Some(_)) => Ordering::Greater,
        (None, None) => Ordering::Equal,
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum CreditSortState { Ready, NoData, Unsupported }

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AccountSorting {
    pub updated_at: i64,
    pub configured: AccountSortSettings,
    pub rules: AccountSortSettings,
    pub provider_order: Vec<String>,
    pub account_order: BTreeMap<String, Vec<String>>,
    pub credit_expires_at: BTreeMap<String, Option<i64>>,
    pub credit_sort_states: BTreeMap<String, CreditSortState>,
    pub balances: BTreeMap<String, AccountSortBalance>,
    pub balance_sort_states: BTreeMap<String, BalanceSortState>,
}

impl AccountSorting {
    pub fn rule_enabled(&self, provider: &str, rule: &AccountSortRule) -> bool {
        match rule {
            AccountSortRule::Credit { on, .. } => *on && self.credit_sort_states.get(provider)
                .map_or_else(|| supports_credit_expiry(provider), |state| *state != CreditSortState::Unsupported),
            AccountSortRule::Balance { on, .. } => *on && self.balance_sort_states.get(provider)
                .map_or_else(|| super::usage_query::supports_usage_provider(provider), |state| *state != BalanceSortState::Unsupported),
            AccountSortRule::Added { on, .. } => *on,
        }
    }
}

pub fn sorting(accounts: &[Value], now: i64) -> AccountSorting {
    let refs: Vec<&Value> = accounts.iter().collect();
    let configured = config::account_sort_settings();
    let facts = usage_slot().lock().map(|facts| facts.clone()).unwrap_or_default();
    sorting_refs_with(&refs, now, &configured, &facts, true)
}

/// 选路热路径专用轻量排序：直接消费只读引用，且仅对实际开启的排序规则计算积分过期/余额状态。
pub fn sorting_for_routing(accounts: &[&Value], now: i64) -> AccountSorting {
    let configured = config::account_sort_settings();
    let facts = usage_slot().lock().map(|facts| facts.clone()).unwrap_or_default();
    sorting_refs_with(accounts, now, &configured, &facts, false)
}

#[cfg(test)]
fn sorting_with(accounts: &[Value], now: i64, configured: &AccountSortSettings, facts: &AccountFacts) -> AccountSorting {
    let refs: Vec<&Value> = accounts.iter().collect();
    sorting_refs_with(&refs, now, configured, facts, true)
}

fn sorting_refs_with(
    accounts: &[&Value],
    now: i64,
    configured: &AccountSortSettings,
    facts: &AccountFacts,
    compute_display_states: bool,
) -> AccountSorting {
    let mut result = AccountSorting {
        updated_at: now,
        configured: configured.clone(), rules: BTreeMap::new(), provider_order: Vec::new(),
        account_order: BTreeMap::new(), credit_expires_at: BTreeMap::new(),
        credit_sort_states: BTreeMap::new(),
        balances: BTreeMap::new(), balance_sort_states: BTreeMap::new(),
    };
    for (provider, mut members) in manual_group_refs(accounts) {
        let rules = rules_for(&provider, configured);
        let need_credit = compute_display_states
            || rules.iter().any(|rule| matches!(rule, AccountSortRule::Credit { on: true, .. }));
        let need_balance = compute_display_states
            || rules.iter().any(|rule| matches!(rule, AccountSortRule::Balance { on: true, .. }));
        let mut any_credit_ready = false;
        let mut any_credit_declared = false;
        if need_credit || need_balance {
            for account in &members {
                if let Some(id) = routing::account_id(account) {
                    let guest = account.get("isGuest") == Some(&Value::Bool(true));
                    let fact = if guest { None } else {
                        facts.get(id).filter(|fact| fact.query_config.is_empty()
                            || account.get("usageConfigKey").and_then(Value::as_str).is_none_or(|key| key == fact.query_config))
                    };
                    if need_credit {
                        let expiry = fact.and_then(|fact| fact.credit_expiries.iter().find(|expiry| **expiry > now)).copied();
                        if expiry.is_some() { any_credit_ready = true; }
                        if fact.is_some_and(|fact| fact.credit_expiry_declared) { any_credit_declared = true; }
                        result.credit_expires_at.insert(id.to_string(), expiry);
                    }
                    if need_balance {
                        let balance = fact.map(|fact| fact.balance.clone()).unwrap_or_default();
                        result.balances.insert(id.to_string(), balance);
                    }
                }
            }
        }
        let credit_state = if need_credit {
            let credit_supported = supports_credit_expiry(&provider);
            let credit_configured_on = configured.get(&provider)
                .is_some_and(|rules| rules.iter().any(|rule| matches!(rule, AccountSortRule::Credit { on: true, .. })));
            let state = if any_credit_ready {
                CreditSortState::Ready
            } else if credit_supported || any_credit_declared
                || (credit_configured_on && super::usage_query::supports_usage_provider(&provider))
            {
                CreditSortState::NoData
            } else {
                CreditSortState::Unsupported
            };
            result.credit_sort_states.insert(provider.clone(), state);
            state
        } else {
            CreditSortState::Unsupported
        };
        let balance_state = if need_balance {
            let state = account_order_balance::state(
                super::usage_query::supports_usage_provider(&provider),
                members.iter().filter_map(|account| routing::account_id(account).and_then(|id| result.balances.get(id))),
            );
            result.balance_sort_states.insert(provider.clone(), state);
            state
        } else {
            BalanceSortState::Unsupported
        };
        members.sort_by(|left, right| {
            for rule in &rules {
                let order = match rule {
                    AccountSortRule::Credit { on: true, dir } if credit_state == CreditSortState::Ready => {
                        let expiry = |account: &Value| routing::account_id(account)
                            .and_then(|id| result.credit_expires_at.get(id)).copied().flatten();
                        compare_expiry(expiry(left), expiry(right), *dir)
                    }
                    AccountSortRule::Balance { on: true, dir } if balance_state == BalanceSortState::Ready => {
                        let balance = |account: &Value| routing::account_id(account)
                            .and_then(|id| result.balances.get(id)).and_then(AccountSortBalance::comparable);
                        account_order_balance::compare(balance(left), balance(right), *dir)
                    }
                    AccountSortRule::Added { on: true, dir } => {
                        let added = |account: &Value| account.get("addedAt").and_then(number).unwrap_or(0.0);
                        let order = added(left).total_cmp(&added(right));
                        match dir { AddedSortDirection::Old => order, AddedSortDirection::New => order.reverse() }
                    }
                    _ => Ordering::Equal,
                };
                if order != Ordering::Equal { return order; }
            }
            Ordering::Equal
        });
        result.provider_order.push(provider.clone());
        result.account_order.insert(provider.clone(), members.iter().filter_map(|account| routing::account_id(account).map(str::to_string)).collect());
        result.rules.insert(provider, rules);
    }
    result
}

pub fn ordered_account_refs<'a>(accounts: &[&'a Value], sorting: &AccountSorting) -> Vec<&'a Value> {
    let by_id: HashMap<&str, &'a Value> = accounts.iter().filter_map(|account| routing::account_id(account).map(|id| (id, *account))).collect();
    sorting.provider_order.iter().flat_map(|provider| sorting.account_order.get(provider).into_iter().flatten())
        .filter_map(|id| by_id.get(id.as_str()).copied()).collect()
}

pub fn ordered_accounts(accounts: &[Value], sorting: &AccountSorting) -> Vec<Value> {
    let refs: Vec<&Value> = accounts.iter().collect();
    ordered_account_refs(&refs, sorting).into_iter().cloned().collect()
}

pub fn enrich_snapshot(snapshot: &mut Value) {
    let accounts = routing::accounts_of(snapshot);
    let sorting = sorting(&accounts, crate::server::logging::now_ms());
    snapshot["sorting"] = json!(sorting);
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Trae 真实形态：周期规则（无金额）与真积分包混在同一个 `credits[]` 里，
    /// 而且两者 `expireAt` 相同。周期规则不能冒充「最先到期的积分」。
    #[test]
    fn a_period_rule_without_amounts_is_not_a_credit_pack() {
        let usage = json!({
            "credits": [
                {"name": "免费", "grantAt": 1_793_462_400_000i64, "expireAt": 1_796_054_399_000i64},
                {"name": "每月登录赠送", "remain": 0, "total": 500, "used": 500,
                 "expireAt": 1_796_054_399_000i64},
                {"name": "签到奖励", "remain": 30.83, "total": 100, "used": 69.17,
                 "expireAt": 1_796_520_968_000i64}
            ]
        });
        // 只剩真积分包那一条；11/30 的周期规则与已用完的赠送包都不该出现。
        assert_eq!(credit_expiry_facts(&usage).0, vec![1_796_520_968_000]);
    }

    /// 已用完的判定不能只认 `remain`：各家字段不全，`used >= total` 与
    /// `remainingPercent <= 0` 同样是「没得烧」。
    #[test]
    fn spent_packs_are_skipped_even_without_a_remain_field() {
        let usage = json!({
            "credits": [
                {"name": "按次", "used": 500, "total": 500, "expireAt": 1_796_054_399_000i64},
                {"name": "按百分比", "remainingPercent": 0, "expireAt": 1_796_054_399_001i64},
                {"name": "还剩", "remainingPercent": 12.5, "expireAt": 1_796_520_968_000i64}
            ]
        });
        assert_eq!(credit_expiry_facts(&usage).0, vec![1_796_520_968_000]);
    }

    /// 无限量与标记位条目继续按原口径排除，别因为加了「有金额」判据而把它们放进来。
    #[test]
    fn unlimited_and_flag_only_entries_stay_out() {
        let usage = json!({
            "credits": [
                {"name": "无限", "total": -1, "remain": -1, "expireAt": 1_796_054_399_000i64},
                {"name": "快照", "snapshot": true, "remain": 10, "expireAt": 1_796_054_399_000i64},
                {"name": "滚动", "rolling": true, "remain": 10, "expireAt": 1_796_054_399_000i64},
                {"name": "真包", "remain": 1, "expireAt": 1_796_520_968_000i64}
            ]
        });
        assert_eq!(credit_expiry_facts(&usage).0, vec![1_796_520_968_000]);
    }

    /// 多条真实包取升序去重，档内「剩余时间最短的先烧」依赖这个顺序。
    #[test]
    fn expiries_are_sorted_and_deduped() {
        let usage = json!({
            "credits": [
                {"remain": 5, "expireAt": 1_796_600_000_000i64},
                {"remain": 5, "expireAt": 1_796_500_000_000i64},
                {"remain": 5, "expireAt": 1_796_600_000_000i64}
            ]
        });
        assert_eq!(
            credit_expiry_facts(&usage).0,
            vec![1_796_500_000_000, 1_796_600_000_000]
        );
    }

    fn account(id: &str, provider: &str, priority: i64) -> Value {
        json!({ "id": id, "provider": provider, "priority": priority, "addedAt": priority * 1000 })
    }

    #[test]
    fn window_and_quota_source_expiries_unlock_credit_sort_for_script_plugins() {
        let now = 1_700_000_000_000i64;
        let provider = "magpie-workbuddy";
        let accounts = vec![
            account("a1", provider, 1),
            account("a2", provider, 2),
            account("a3", provider, 3),
        ];
        let mut facts = AccountFacts::new();
        // a1: only cyclic resetsAt, no credit expiry
        facts.insert("a1".into(), usage_facts(&json!({
            "windows": [{ "key": "plan", "remaining": 200, "resetsAt": now + 10_000 }],
            "quotaSources": [{ "id": "window:plan", "remaining": 200, "resetsAt": now + 10_000 }],
        }), ""));
        // a2: later expiry in quotaSources + exhausted earlier window ignored
        facts.insert("a2".into(), usage_facts(&json!({
            "windows": [
                { "key": "spent", "remaining": 0, "expiresAt": now + 5_000, "expiresAmount": 50 },
                { "key": "zero-exp", "remaining": 100, "expiresAt": now + 6_000, "expiresAmount": 0 },
                { "key": "total", "remaining": 300, "expiresAt": now + 30_000, "expiresAmount": 100 },
            ],
            "quotaSources": [
                { "id": "window:total", "remaining": 300, "expiresAt": now + 30_000, "expiresAmount": 100 },
            ],
        }), ""));
        // a3: earliest expiry on an aside bonus window (not in quotaSources)
        facts.insert("a3".into(), usage_facts(&json!({
            "windows": [
                { "key": "plan", "remaining": 200, "resetsAt": now + 50_000 },
                { "key": "extra", "aside": true, "remaining": 80, "expiresAt": now + 15_000, "expiresAmount": 80 },
            ],
            "quotaSources": [
                { "id": "window:plan", "remaining": 200, "resetsAt": now + 50_000 },
            ],
        }), ""));

        // Default remains OFF so existing order is untouched until user opts in.
        let default_sort = sorting_with(&accounts, now, &AccountSortSettings::new(), &facts);
        assert_eq!(default_sort.credit_sort_states.get(provider), Some(&CreditSortState::Ready));
        assert_eq!(default_sort.account_order.get(provider).unwrap(), &vec!["a1", "a2", "a3"]);
        assert_eq!(default_sort.credit_expires_at.get("a1"), Some(&None));
        assert_eq!(default_sort.credit_expires_at.get("a2"), Some(&Some(now + 30_000)));
        assert_eq!(default_sort.credit_expires_at.get("a3"), Some(&Some(now + 15_000)));

        // Enabling credit/soon sorts earliest expiry first and places no-expiry accounts last.
        let mut configured = AccountSortSettings::new();
        configured.insert(provider.into(), vec![AccountSortRule::Credit { on: true, dir: CreditSortDirection::Soon }]);
        let enabled_sort = sorting_with(&accounts, now, &configured, &facts);
        assert_eq!(enabled_sort.account_order.get(provider).unwrap(), &vec!["a3", "a2", "a1"]);

        // Routing-only lightweight sorting matches full sorting order while skipping disabled balance/credit precomputation.
        let refs: Vec<&Value> = accounts.iter().collect();
        let routing_default = sorting_refs_with(&refs, now, &AccountSortSettings::new(), &facts, false);
        assert_eq!(routing_default.provider_order, default_sort.provider_order);
        assert_eq!(routing_default.account_order, default_sort.account_order);
        assert!(routing_default.balances.is_empty());
        assert!(routing_default.credit_expires_at.is_empty());

        let routing_enabled = sorting_refs_with(&refs, now, &configured, &facts, false);
        assert_eq!(routing_enabled.provider_order, enabled_sort.provider_order);
        assert_eq!(routing_enabled.account_order, enabled_sort.account_order);
        assert!(routing_enabled.balances.is_empty());
        assert!(!routing_enabled.credit_expires_at.is_empty());
        assert!(enabled_sort.rule_enabled(provider, &AccountSortRule::Credit { on: true, dir: CreditSortDirection::Soon }));

        // Once all expiring credits pass, provider degrades to NoData instead of Unsupported.
        let expired_sort = sorting_with(&accounts, now + 40_000, &configured, &facts);
        assert_eq!(expired_sort.credit_sort_states.get(provider), Some(&CreditSortState::NoData));
        assert!(expired_sort.rule_enabled(provider, &AccountSortRule::Credit { on: true, dir: CreditSortDirection::Soon }));
    }

    #[test]
    fn resets_only_script_plugin_stays_unsupported_for_credit_expiry() {
        let now = 1_700_000_000_000i64;
        let provider = "magpie-copilot";
        let accounts = vec![account("c1", provider, 1)];
        let mut facts = AccountFacts::new();
        facts.insert("c1".into(), usage_facts(&json!({
            "windows": [{ "key": "5h", "remainingPercent": 80, "resetsAt": now + 10_000 }],
            "quotaSources": [{ "id": "window:5h", "remainingPercent": 80, "resetsAt": now + 10_000 }],
        }), ""));

        let sort = sorting_with(&accounts, now, &AccountSortSettings::new(), &facts);
        assert_eq!(sort.credit_sort_states.get(provider), Some(&CreditSortState::Unsupported));
        assert_eq!(sort.credit_expires_at.get("c1"), Some(&None));
    }
}
