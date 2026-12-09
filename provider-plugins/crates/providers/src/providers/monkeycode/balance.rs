//! MonkeyCode 余额 / 流水 / 订阅查询（三个只读 GET）。
//!
//! ── 上游是什么（wasm 版 `wallet.rs` / `transactions.rs` / `subscription.rs`）──
//! ```text
//! GET /api/v1/users/wallet               → {balance, daily_token_balance, daily_token_limit, id}
//! GET /api/v1/users/wallet/transaction   → {transactions:[…], page:{next_token,has_next_page,total_count}}
//! GET /api/v1/users/subscription         → {plan, expires_at, current_period_end, auto_renew, …}
//! ```
//! 统一信封 `{code, msg, data}`，`code == 0` 才算业务成功（`client::request` 已判）。
//!
//! ── 刻度：`balance` 是**毫积分** ────────────────────────────
//! 官方前端 `balance / 1000` 才是积分（与 cline 的微 credit 同一类问题）。
//! 换算只写一处（`MILLI_PER_POINT`），原始值留在 `raw` 里备查 —— 将来上游改
//! 刻度只改这个常数。`daily_token_*` 是**独立计数**，不是积分，`daily` 标记
//! 让界面画成「每日重置」那一类，不做相加。
//!
//! ── 局部失败不拖垮整体 ──────────────────────────────────────
//! 钱包是主读数，流水与订阅是附加信息：后两者失败只记 `warnings` / `errors`，
//! 不把整次查询变成红色失败（与 raccoon `balance.rs` 的取向一致）。
//! **绝不捏造空账单**：读失败就是 `null`，不是 `[]`。
//!
//! ── 硬约束 ──────────────────────────────────────────────────
//! release 是 `panic=abort`：本文件零 unwrap/expect/panic。

use serde_json::{json, Map, Value};

use agent2api_provider_sdk::PluginCtx;

use crate::errors::GatewayError;

use super::client;
use super::credentials;
use super::endpoints;
use super::region::Region;

/// 毫积分 → 积分的换算基数（官方前端固定 `/1000`）。
const MILLI_PER_POINT: f64 = 1000.0;

/// 流水单页上限（上游 `size` 允许 1..=100）
const LEDGER_PAGE_SIZE: u64 = 20;

/// 数字取值（容忍字符串形态；非有限值一律丢）
fn number(value: &Value, key: &str) -> Option<f64> {
    let raw = value.get(key)?;
    raw.as_f64()
        .or_else(|| raw.as_str()?.trim().parse::<f64>().ok())
        .filter(|value| value.is_finite())
}

fn integer(value: &Value, key: &str) -> Option<i64> {
    let raw = value.get(key)?;
    raw.as_i64()
        .or_else(|| raw.as_str()?.trim().parse::<i64>().ok())
}

/// 文本取值（`s` 为空串时返回 `""`，调用方自己判空）
///
/// 带上 `session` 做脱敏：上游 `remark` 里曾出现过带登录态的串，透出去等于泄露。
fn public_text(value: &Value, key: &str, session: &str, limit: usize) -> String {
    let raw = value
        .get(key)
        .and_then(Value::as_str)
        .map(str::trim)
        .unwrap_or("");
    if raw.is_empty() {
        return String::new();
    }
    let redacted = if session.is_empty() {
        raw.to_string()
    } else {
        raw.replace(session, "[已隐藏]")
    };
    redacted
        .chars()
        .filter(|ch| !ch.is_control())
        .take(limit)
        .collect()
}

/// 一条流水。
///
/// ── 方向怎么判 ──────────────────────────────────────────────
/// 优先读 `inout_type`（`in` / `out`）；缺失时按 `kind` 归类（上游的枚举里
/// 发放类与消费类是固定的两批）。**判不出来就不猜**：`amount` 给 `null`，
/// 绝不用 `0` 冒充 —— 界面上「0」和「没读到」是两件事。
fn project_transaction(row: &Value, session: &str, page: u64, index: usize) -> Value {
    let direction = match public_text(row, "inout_type", session, 16).as_str() {
        "in" => Some(1_i8),
        "out" => Some(-1_i8),
        _ => match public_text(row, "kind", session, 64).as_str() {
            "signup_bonus" | "voucher_exchange" | "invitation_reward" | "pro_upgrade_refund"
            | "daily_grant" | "top_up" | "checkin" => Some(1),
            "vm_consumption" | "model_consumption" | "mcp_tool_consumption"
            | "pro_subscription" | "pro_auto_renew" | "ultra_subscription"
            | "ultra_auto_renew" | "violation_fine" => Some(-1),
            _ => None,
        },
    };
    let raw_amount = number(row, "amount");
    let balance_amount = number(row, "amount_balance");
    let daily_amount = number(row, "amount_daily");
    // 只有两部分都在才允许合计；真实的 0 不能被 fallback 覆盖
    let total = raw_amount.or_else(|| {
        balance_amount
            .zip(daily_amount)
            .map(|(balance, daily)| balance + daily)
    });
    let signed = total
        .zip(direction)
        .map(|(amount, sign)| amount.abs() * f64::from(sign) / MILLI_PER_POINT);
    let kind = public_text(row, "kind", session, 128);
    let remark = public_text(row, "remark", session, 512);
    let created = integer(row, "created_at").filter(|at| *at >= 0);
    json!({
        "key": format!("transaction:{page}:{index}"),
        "name": if remark.is_empty() {
            if kind.is_empty() { "积分流水".to_string() } else { kind.clone() }
        } else { remark.clone() },
        "record": true,
        "unit": "积分",
        "amount": signed,
        "direction": direction.map(|sign| if sign > 0 { "in" } else { "out" }),
        "kind": kind,
        "remark": remark,
        "createdAt": created,
    })
}

/// 读钱包（主读数）。
async fn wallet(region: Region, session: &str) -> Result<Value, GatewayError> {
    let payload = client::get_json(region, endpoints::WALLET_PATH, session, "MonkeyCode 钱包查询").await?;
    let data = payload.get("data").cloned().unwrap_or(Value::Null);
    let raw = number(&data, "balance");
    let points = raw.map(|value| value / MILLI_PER_POINT);
    let daily_remaining = number(&data, "daily_token_balance").filter(|value| *value >= 0.0);
    let daily_limit = number(&data, "daily_token_limit").filter(|value| *value >= 0.0);
    Ok(json!({
        "id": public_text(&data, "id", session, 128),
        "balance": points,
        "unit": "积分",
        "balanceRaw": raw,
        "rawUnit": "毫积分",
        "dailyTokens": {
            "remaining": daily_remaining,
            "limit": daily_limit,
            "unit": "tokens",
            "daily": true,
        },
        "readOnly": true,
    }))
}

/// 读一页流水。失败给 `Err`，由 `query_usage` 收敛成 warning。
async fn transactions(region: Region, session: &str) -> Result<(Vec<Value>, Value), GatewayError> {
    let path = format!(
        "{}?page=1&size={LEDGER_PAGE_SIZE}",
        endpoints::WALLET_TRANSACTIONS_PATH
    );
    let payload = client::get_json(region, &path, session, "MonkeyCode 流水查询").await?;
    let data = payload.get("data").cloned().unwrap_or(Value::Null);
    let rows = data
        .get("transactions")
        .and_then(Value::as_array)
        .ok_or_else(|| GatewayError::with_status(502, "MonkeyCode 流水响应缺少 transactions 数组"))?;
    if rows.len() > 1000 || rows.iter().any(|row| !row.is_object()) {
        return Err(GatewayError::with_status(502, "MonkeyCode 流水条目无效或超过大小限制"));
    }
    let items: Vec<Value> = rows
        .iter()
        .enumerate()
        .map(|(index, row)| project_transaction(row, session, 1, index))
        .collect();
    let page = data.get("page").cloned().unwrap_or(Value::Null);
    let has_next = page.get("has_next_page").and_then(Value::as_bool);
    Ok((
        items,
        json!({
            "number": 1,
            "size": LEDGER_PAGE_SIZE,
            "hasNextPage": has_next,
            "nextToken": page.get("next_token").and_then(Value::as_str),
            "totalCount": page.get("total_count").and_then(Value::as_u64),
        }),
    ))
}

/// 读订阅。只映射上游**确实返回**的字段，缺失一律 `null`（不填默认值）。
async fn subscription(region: Region, session: &str) -> Result<Value, GatewayError> {
    let payload = client::get_json(region, endpoints::SUBSCRIPTION_PATH, session, "MonkeyCode 订阅查询").await?;
    let data = payload.get("data").cloned().unwrap_or(Value::Null);
    let plan = public_text(&data, "plan", session, 128);
    let expires = public_text(&data, "expires_at", session, 64);
    let period_end = public_text(&data, "current_period_end", session, 64);
    let mut out = Map::new();
    if !plan.is_empty() {
        out.insert("planName".to_string(), Value::String(plan.clone()));
        out.insert("plan".to_string(), Value::String(plan));
    }
    // 契约要求 `expireAt` 是**毫秒时间戳**；上游给的是 RFC3339 字符串。
    // 转不出来就不填这个键（宁可少一行，不要一行 Invalid Date）。
    if let Some(ms) = parse_rfc3339_ms(&expires) {
        out.insert("expireAt".to_string(), Value::from(ms));
    }
    if !expires.is_empty() {
        out.insert("expiresAt".to_string(), Value::String(expires));
    }
    if !period_end.is_empty() {
        out.insert("currentPeriodEnd".to_string(), Value::String(period_end));
    }
    let status = public_text(&data, "billing_status", session, 64);
    if !status.is_empty() {
        out.insert("status".to_string(), Value::String(status));
    }
    if let Some(auto_renew) = data.get("auto_renew").and_then(Value::as_bool) {
        out.insert("autoRenew".to_string(), Value::Bool(auto_renew));
    }
    out.insert("readOnly".to_string(), Value::Bool(true));
    Ok(Value::Object(out))
}

/// RFC3339 → 毫秒时间戳。解析失败返回 `None`（不抛错：到期时间是附加信息）。
fn parse_rfc3339_ms(text: &str) -> Option<i64> {
    if text.trim().is_empty() {
        return None;
    }
    chrono::DateTime::parse_from_rfc3339(text)
        .ok()
        .map(|at| at.timestamp_millis())
        .filter(|ms| *ms >= 0)
}

/// 余额查询总入口（`Provider::usage` 的实现体）。
pub async fn query_usage(
    ctx: &PluginCtx,
    region: Region,
    account_id: &str,
) -> Result<Value, GatewayError> {
    let record = super::record_of(ctx, region, account_id).await?;
    let credentials = credentials::from_record(record.as_ref())?;
    let session = credentials.session;

    // 钱包是主读数：它失败整次查询就失败（其余两项只是附加）
    let wallet = wallet(region, &session).await?;

    let mut warnings: Vec<Value> = Vec::new();
    let mut errors = Map::new();
    let ledger = match transactions(region, &session).await {
        Ok((items, page)) => json!({ "transactions": items, "page": page }),
        Err(error) => {
            warnings.push(Value::String(error.message.clone()));
            errors.insert("transactions".to_string(), Value::String(error.message));
            Value::Null
        }
    };
    let subscription = match subscription(region, &session).await {
        Ok(value) => value,
        Err(error) => {
            warnings.push(Value::String(error.message.clone()));
            errors.insert("subscription".to_string(), Value::String(error.message));
            Value::Null
        }
    };

    let available = wallet.get("balance").cloned().unwrap_or(Value::Null);
    let daily_remaining = wallet.pointer("/dailyTokens/remaining").cloned().unwrap_or(Value::Null);
    let daily_limit = wallet.pointer("/dailyTokens/limit").cloned().unwrap_or(Value::Null);

    if available.is_null() {
        warnings.push(Value::String("钱包没有返回可识别的积分余额，保留未知值".to_string()));
    }
    if daily_remaining.is_null() || daily_limit.is_null() {
        warnings.push(Value::String(
            "每日免费 Token 读数不完整，未用积分余额或零值代替".to_string(),
        ));
    }

    // 逐份读数（账号页明细列表）：钱包快照 + 每日 Token 两项 + 流水行
    let mut credits = vec![
        json!({ "key": "available", "name": "可用余额", "balance": available, "unit": "积分", "snapshot": true }),
        json!({ "key": "daily-tokens", "name": "每日免费 Token 剩余", "balance": daily_remaining,
                "unit": "tokens", "daily": true, "snapshot": true }),
        json!({ "key": "daily-token-limit", "name": "每日免费 Token 上限", "balance": daily_limit,
                "unit": "tokens", "daily": true, "snapshot": true }),
    ];
    if let Some(rows) = ledger.get("transactions").and_then(Value::as_array) {
        credits.extend(rows.iter().cloned());
    }

    let mut report = json!({
        "available": available,
        "unit": "积分",
        "wallets": [
            { "type": "points", "displayName": "积分余额", "balance": available, "unit": "积分", "snapshot": true },
            { "type": "daily-tokens", "displayName": "每日免费 Token", "balance": daily_remaining,
              "limit": daily_limit, "unit": "tokens", "snapshot": true },
        ],
        "subscription": subscription,
        "credits": credits,
        "transactions": ledger.get("transactions").cloned().unwrap_or(Value::Null),
        "transactionPage": ledger.get("page").cloned().unwrap_or(Value::Null),
        "warnings": warnings,
        "errors": Value::Object(errors),
        "readOnly": true,
        // `ledger` 在本字面量里前面还被 `.get()` 借过；显式 clone 不依赖
        // `json!` 内部的求值顺序（顺序变了就是编译错误，这种脆弱写法不值得赌）。
        "raw": { "wallet": wallet, "ledger": ledger.clone() },
    });
    report["quotaSources"] = sources(&report);
    Ok(report)
}

/// 额度来源声明（宿主按它画「额度从哪来」那一栏）。
fn sources(report: &Value) -> Value {
    let mut rows: Vec<Value> = Vec::new();
    if let Some(remaining) = report.get("available").and_then(Value::as_f64) {
        rows.push(json!({
            "id": "account", "label": "积分余额", "provider": "monkeycode",
            "remaining": remaining, "total": Value::Null, "used": Value::Null,
            "unit": "积分", "unlimited": false,
        }));
    }
    if let Some(remaining) = report.pointer("/raw/wallet/dailyTokens/remaining").and_then(Value::as_f64) {
        rows.push(json!({
            "id": "daily-tokens", "label": "每日免费 Token", "provider": "monkeycode",
            "remaining": remaining,
            "total": report.pointer("/raw/wallet/dailyTokens/limit").cloned().unwrap_or(Value::Null),
            "used": Value::Null, "unit": "tokens", "unlimited": false,
        }));
    }
    Value::Array(rows)
}
