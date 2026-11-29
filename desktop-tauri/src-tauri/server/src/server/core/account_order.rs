use std::cmp::Ordering;
use std::collections::{BTreeMap, HashMap};
use std::sync::{Arc, Mutex, OnceLock};

use serde::Serialize;
use serde_json::{json, Value};

use crate::server::config::{self, AccountSortRule, AccountSortSettings, AddedSortDirection, BalanceSortDirection, CreditSortDirection};
use super::{account_order_balance::{self, AccountSortBalance, BalanceSortState}, routing, usage_records::UsageRecord};

struct UsageFacts {
    credit_expiries: Vec<i64>,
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

/// 一份 usage 里「还能烧、且烧得完会作废」的积分到期时刻（升序、去重）。
///
/// 这里的判据同时决定三处结果，必须只写一份：
///   - 路由「积分到期优先」的档位（`credit_expiries_at`）；
///   - 账号页按到期排序（`sorting` 的 `credit_expires_at`）；
///   - 面板对同一份事实的预览（`routing_api` / `routing_groups`）。
/// 前端另有一套同名判据（TS），两边必须按同一语义过滤，否则会出现「界面说
/// 12/6 到期、转发却按 11/30 排」的自相矛盾。
fn credit_expiries(usage: &Value) -> Vec<i64> {
    let mut expiries: Vec<i64> = usage.get("credits").and_then(Value::as_array)
        .into_iter().flatten().filter_map(|pack| {
            // 标记位：快照 / 流水 / 按日额度 / 滚动额度 / 无限量都不是「一包会过期
            // 的积分」，没有排队先烧的意义。
            if ["snapshot", "record", "daily", "rolling", "unlimited"].iter()
                .any(|key| pack.get(key).and_then(Value::as_bool) == Some(true)) {
                return None;
            }
            // 周期规则不是积分包：没有金额就等于没有可烧的余额，它的 `expireAt`
            // 只是「这段规则到期」。把它当成最先到期的积分，会让整个账号被排进
            // 「7 天内到期」第一档 —— 明明没得烧，却抢在所有真积分包前面。
            if !amount_bearing_credit_pack(pack) { return None; }
            let remain = pack.get("remain").and_then(number);
            let total = pack.get("total").and_then(number);
            let used = pack.get("used").and_then(number);
            let percent = pack.get("remainingPercent").and_then(number);
            // `total == -1` 是「不计额度」的无限量包，不是「明天到期」。
            if total.is_some_and(|total| total == -1.0) { return None; }
            // 已用完 / 已作废的包不参与「临期先烧」——没得烧。remain 说得清就用
            // remain；说不清时按 used/total 或剩余百分比兜底（各家字段不全）。
            if remain.is_some_and(|remain| remain <= 0.0) { return None; }
            if remain.is_none()
                && (used.zip(total).is_some_and(|(used, total)| total > 0.0 && used >= total)
                    || percent.is_some_and(|percent| percent <= 0.0)) {
                return None;
            }
            let expiry = pack.get("expireAt").and_then(number)?;
            (expiry > 0.0).then_some(expiry as i64)
        }).collect();
    expiries.sort_unstable();
    expiries.dedup();
    expiries
}

fn usage_facts(usage: &Value, query_config: &str) -> Arc<UsageFacts> {
    Arc::new(UsageFacts { credit_expiries: credit_expiries(usage), balance: AccountSortBalance::from_usage(usage), query_config: query_config.to_string() })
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
    let mut accounts = accounts.to_vec();
    accounts.sort_by_key(|account| (
        account.get("priority").and_then(Value::as_i64).unwrap_or(i64::MAX),
        account.get("addedAt").and_then(Value::as_i64).unwrap_or(0),
    ));
    let mut groups: Vec<(String, Vec<Value>)> = Vec::new();
    for account in accounts {
        let provider = routing::provider_of(&account).to_string();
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

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AccountSorting {
    pub updated_at: i64,
    pub configured: AccountSortSettings,
    pub rules: AccountSortSettings,
    pub provider_order: Vec<String>,
    pub account_order: BTreeMap<String, Vec<String>>,
    pub credit_expires_at: BTreeMap<String, Option<i64>>,
    pub balances: BTreeMap<String, AccountSortBalance>,
    pub balance_sort_states: BTreeMap<String, BalanceSortState>,
}

pub fn sorting(accounts: &[Value], now: i64) -> AccountSorting {
    let configured = config::account_sort_settings();
    let mut result = AccountSorting {
        updated_at: now,
        configured: (*configured).clone(), rules: BTreeMap::new(), provider_order: Vec::new(),
        account_order: BTreeMap::new(), credit_expires_at: BTreeMap::new(),
        balances: BTreeMap::new(), balance_sort_states: BTreeMap::new(),
    };
    let facts = usage_slot().lock().map(|facts| facts.clone()).unwrap_or_default();
    for (provider, mut members) in manual_groups(accounts) {
        let credit_supported = supports_credit_expiry(&provider);
        let rules = rules_for(&provider, &configured);
        for account in &members {
            if let Some(id) = routing::account_id(account) {
                let fact = facts.get(id).filter(|fact| fact.query_config.is_empty()
                    || account.get("usageConfigKey").and_then(Value::as_str).is_none_or(|key| key == fact.query_config));
                let expiry = fact.and_then(|fact| fact.credit_expiries.iter().find(|expiry| **expiry > now)).copied();
                result.credit_expires_at.insert(id.to_string(), expiry);
                let balance = if account.get("isGuest") == Some(&Value::Bool(true)) { AccountSortBalance::default() }
                    else { fact.map(|fact| fact.balance.clone()).unwrap_or_default() };
                result.balances.insert(id.to_string(), balance);
            }
        }
        let balance_state = account_order_balance::state(super::usage_query::supports_usage_provider(&provider),
            members.iter().filter_map(|account| routing::account_id(account).and_then(|id| result.balances.get(id))));
        result.balance_sort_states.insert(provider.clone(), balance_state);
        members.sort_by(|left, right| {
            for rule in &rules {
                let order = match rule {
                    AccountSortRule::Credit { on: true, dir } if credit_supported => {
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

pub fn ordered_accounts(accounts: &[Value], sorting: &AccountSorting) -> Vec<Value> {
    let by_id: HashMap<&str, &Value> = accounts.iter().filter_map(|account| routing::account_id(account).map(|id| (id, account))).collect();
    sorting.provider_order.iter().flat_map(|provider| sorting.account_order.get(provider).into_iter().flatten())
        .filter_map(|id| by_id.get(id.as_str()).map(|account| (*account).clone())).collect()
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
        assert_eq!(credit_expiries(&usage), vec![1_796_520_968_000]);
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
        assert_eq!(credit_expiries(&usage), vec![1_796_520_968_000]);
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
        assert_eq!(credit_expiries(&usage), vec![1_796_520_968_000]);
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
            credit_expiries(&usage),
            vec![1_796_500_000_000, 1_796_600_000_000]
        );
    }
}
