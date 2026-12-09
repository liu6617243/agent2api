//! AutoClaw 兑换码兑换（`POST /agent-assetmgr/api/v1/autoglm-codes/redeem`）。
//!
//! ── 上游是什么（wasm 版 `campaigns.rs::redeem`）────────────────
//! ```text
//! POST {origin}/agent-assetmgr/api/v1/autoglm-codes/redeem
//! body: {"biz_app_id":"autoclaw","code":"<兑换码>"}
//! → {"code":0,"data":{…}}                       兑换成功
//! → {"code":650101,…}                          该兑换码已使用
//! → {"code":650102,…}                          兑换码已过期
//! ```
//!
//! ── 为什么必须带幂等台账（本模块的核心，别简化掉）──────────────
//! 兑换接口**没有幂等键**：同一个 code 重复提交，上游可能回「已使用」，
//! 也可能在「已入账但响应丢了」时被误判成失败。一旦把「超时」当成「失败」
//! 让用户重试，用户的兑换码就白扔了。
//!
//! 所以这里照上游做了一套三态台账（`ctx.ledger_get/put`，`kind` = `REDEEM_LEDGER`）：
//!
//! ```text
//!   （无记录）──提交前先落盘──▶ confirming ──HTTP 2xx 且 code==0──▶ succeeded
//!                                  │
//!                                  ├──明确的业务拒绝（4xx / code!=0）──▶ 记录删除（可重试）
//!                                  └──超时 / 5xx / 结构异常──────▶ 停在 confirming
//! ```
//!
//! **停在 `confirming` 是刻意的**：那是「结果未知」，下次再兑同一个码会直接
//! 回「上次结果待确认，请先核对积分明细」，**不会重复提交**。用户核对完
//! 积分确实没到，可以换个码，或由官方明细确认后自行处理 —— 但本模块永不
//! 替用户赌第二次。
//!
//! ── 台账的两道上限 ────────────────────────────────────────
//!   - `REDEEM_RETENTION_MS = 90 天`：`succeeded` 记录只留这么久（上游同值）。
//!     过期后同一个码再兑，会重新走一遍 —— 但那时上游自己会回「已使用」。
//!   - `REDEEM_MAX_CODES = 120`：台账条目上限（上游同值）。到顶就拒绝新增，
//!     **不做自动清理** —— 悄悄删掉旧记录等于把「已兑过」这件事忘掉，
//!     用户会以为可以再兑一次。
//!
//! ── 与 `checkin.rs` 的分工 ────────────────────────────────
//! 本模块只管兑换码，不碰签到。签到仍是 `checkin.rs` 的 `daily_signin` 链路。
//!
//! ── 硬约束 ──────────────────────────────────────────────────
//! release 是 `panic=abort`：本文件零 unwrap/expect/panic。

use serde_json::{json, Value};

use agent2api_provider_sdk::PluginCtx;

use crate::errors::GatewayError;
use crate::logging;

use super::balance::userapi_post;
use super::credentials;
use super::region::Region;

/// 兑换接口路径（与上游 `campaigns.rs::REDEEM_PATH` 逐字一致）
const REDEEM_PATH: &str = "/agent-assetmgr/api/v1/autoglm-codes/redeem";

/// `biz_app_id` 固定值：上游按它认「这是 AutoClaw 的兑换码」
const BIZ_APP_ID: &str = "autoclaw";

/// 台账键名（`ctx.ledger_get/put` 的 `kind`）
const REDEEM_LEDGER: &str = "autoclawRedemption";

/// `succeeded` 记录的保留期（90 天，与上游同值）
const REDEEM_RETENTION_MS: i64 = 90 * 86_400_000;

/// 台账条目上限（120 条，与上游同值）
const REDEEM_MAX_CODES: usize = 120;

/// 兑换码长度上限（超长直接拒，不发请求）
const CODE_MAX_LEN: usize = 64;

/// 业务码：兑换码已被使用
const CODE_ALREADY_USED: i64 = 650_101;
/// 业务码：兑换码已过期
const CODE_EXPIRED: i64 = 650_102;

/// 兑换码兑换（`admin_action` 的 `"redeem"` 分支实现体）。
///
/// `payload` 字段：
///   - `code`（必填）：兑换码
///   - `confirmed`（可选，默认视为已确认）：显式传 `false` 时拒绝 ——
///     与上游一致，让前端有能力做一次二次确认。
pub async fn redeem(
    ctx: &PluginCtx,
    region: Region,
    account_id: &str,
    payload: &Value,
) -> Result<Value, GatewayError> {
    // ── 1. 参数校验 ─────────────────────────────────────────
    if payload.get("confirmed").and_then(Value::as_bool) == Some(false) {
        return Err(GatewayError::with_status(
            400,
            "请确认将兑换码积分兑换到当前 AutoClaw 账号",
        ));
    }
    let code = payload
        .get("code")
        .and_then(Value::as_str)
        .map(str::trim)
        .unwrap_or("");
    if code.is_empty() {
        return Err(GatewayError::with_status(400, "请填写 AutoClaw 兑换码"));
    }
    if code.chars().count() > CODE_MAX_LEN {
        return Err(GatewayError::with_status(
            400,
            format!("AutoClaw 兑换码过长（上限 {CODE_MAX_LEN} 个字符）"),
        ));
    }
    if code.chars().any(char::is_control) {
        return Err(GatewayError::with_status(
            400,
            "AutoClaw 兑换码含有非法字符",
        ));
    }

    // ── 2. 取凭证（与积分查询 / 签到同一条链）──────────────
    let account_key = resolve_account_id(ctx, region, account_id).await?;
    let record = super::balance::record_for(region, ctx, account_id).await?;
    if !account_id.is_empty() && record.is_none() {
        return Err(GatewayError::with_status(
            404,
            format!(
                "AutoClaw {}账号 {account_id} 不存在或不属于该地区",
                region.label()
            ),
        ));
    }
    let credentials = credentials::snapshot_for(record.as_ref(), region)?;
    if credentials.token.trim().is_empty() {
        return Err(GatewayError::with_status(
            401,
            "该账号没有可用凭证，无法兑换",
        ));
    }
    let key = code_key(code);

    // ── 3. 读台账，判「已兑过 / 待确认」────────────────────
    let mut ledger = load_ledger(ctx, &account_key).await;
    match ledger
        .pointer(&format!("/codes/{key}/state"))
        .and_then(Value::as_str)
    {
        Some("succeeded") => {
            return Ok(json!({
                "outcome": "already_claimed",
                "message": "该兑换码已在当前账号兑换过",
            }))
        }
        Some("confirming") => {
            return Ok(json!({
                "outcome": "confirming",
                "message": "上次兑换结果待确认，请先核对官方积分明细；不会重复提交",
            }))
        }
        _ => {}
    }
    let existing = ledger
        .get("codes")
        .and_then(Value::as_object)
        .map(|map| map.len())
        .unwrap_or(0);
    if existing >= REDEEM_MAX_CODES {
        return Err(GatewayError::with_status(
            409,
            format!(
                "AutoClaw 兑换记录过多（{existing} 条，上限 {REDEEM_MAX_CODES}），请稍后再试"
            ),
        ));
    }

    // ── 4. 提交前先落盘 confirming（顺序不能反）────────────
    // 先写台账再发请求：万一进程在请求途中被杀，「已提交过」这件事仍然留在
    // 账上，下次不会当成全新兑换再发一遍。这是整套幂等的地基。
    set_state(&mut ledger, &key, "confirming");
    prune_expired(&mut ledger);
    save_ledger(ctx, &account_key, &ledger).await?;

    // ── 5. 发请求 ───────────────────────────────────────────
    let body = json!({ "biz_app_id": BIZ_APP_ID, "code": code });
    let reply = userapi_post(&credentials, REDEEM_PATH, &body, "兑换码兑换").await;

    match reply {
        Ok(payload) => {
            let business = payload.get("code").and_then(Value::as_i64);
            // ⚠️ 登录态失效在上游是 **HTTP 200 + 业务码**（`410000` 未登录 /
            // `400000`），`check_userapi_response` 只拦 HTTP 401，拦不住它。
            // 不先判这一条，用户会看到「兑换码兑换失败」而去怀疑自己的码，
            // 实际要做的是重新登录。清记录后按 401 透出。
            if let Some(code) = business {
                if super::balance::is_auth_expired_code(code) {
                    remove_state(&mut ledger, &key);
                    save_ledger(ctx, &account_key, &ledger).await?;
                    return Err(GatewayError::with_status(
                        401,
                        "登录态已过期，无法兑换（请重新登录后再试）",
                    ));
                }
            }
            if business == Some(0) {
                // 成功：转 succeeded 并刷新时间戳
                set_state(&mut ledger, &key, "succeeded");
                save_ledger(ctx, &account_key, &ledger).await?;
                return Ok(json!({
                    "outcome": "claimed",
                    "message": "AutoClaw 兑换码兑换成功",
                    // 只回末 4 位：兑换码是凭证类信息，日志/界面都不该出现明文
                    "code": masked(code),
                }));
            }
            // 明确的业务拒绝：上游给了结论，这个码在本次可以重试
            let message = match business {
                Some(CODE_ALREADY_USED) => "该兑换码已使用".to_string(),
                Some(CODE_EXPIRED) => "兑换码已过期".to_string(),
                _ => {
                    let detail = upstream_detail(&payload);
                    if detail.is_empty() {
                        "AutoClaw 兑换码兑换失败".to_string()
                    } else {
                        format!("AutoClaw 兑换码兑换失败：{detail}")
                    }
                }
            };
            remove_state(&mut ledger, &key);
            save_ledger(ctx, &account_key, &ledger).await?;
            logging::verbose(
                "[AutoClaw]",
                &format!("兑换码业务拒绝（code={business:?}）：{message}"),
            );
            Ok(json!({ "outcome": "failed", "message": message }))
        }
        Err(error) => {
            // ── 6. 失败分档：这一步决定台账的去留 ───────────────
            if is_definite_rejection(&error) {
                // 4xx（除 408/429）＝上游明确拒绝，码本身有问题，允许重试
                remove_state(&mut ledger, &key);
                save_ledger(ctx, &account_key, &ledger).await?;
                return Err(error);
            }
            if error.status_code == 401 {
                // 登录态失效：不是「码有问题」，是账号问题 → 清记录后透出，
                // 让用户重新登录再兑（不清的话会一直卡在 confirming）
                remove_state(&mut ledger, &key);
                save_ledger(ctx, &account_key, &ledger).await?;
                return Err(error);
            }
            // 其余（超时 / 5xx / 网络）：结果未知 → **保留 confirming**，
            // 下次兑换同一个码不会再提交。这是本模块最关键的一条分支。
            logging::verbose(
                "[AutoClaw]",
                &format!(
                    "兑换码结果未知（HTTP {}，{}），台账保留 confirming 以防重复提交",
                    error.status_code, error.message
                ),
            );
            Ok(json!({
                "outcome": "confirming",
                "message": "兑换请求未获确认结果，请核对官方积分明细；不会重复提交",
            }))
        }
    }
}

/// 台账归属的账号 id。
///
/// `account_id` 为空串时（界面没指定账号）走 `store::record` 的「队首账号」
/// 语义，把真实 id 取出来 —— 台账必须挂在**具体账号**上，否则多账号时
/// 「A 兑过的码」会被「B 再兑一次」误判成已兑过。
async fn resolve_account_id(
    ctx: &PluginCtx,
    region: Region,
    account_id: &str,
) -> Result<String, GatewayError> {
    if !account_id.is_empty() {
        return Ok(account_id.to_string());
    }
    let record = crate::store::record(ctx, region.provider_id(), "").await?;
    record
        .get("id")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|id| !id.is_empty())
        .map(str::to_string)
        .ok_or_else(|| {
            GatewayError::with_status(
                401,
                format!("AutoClaw {}没有可用账号，无法兑换", region.label()),
            )
        })
}

/// 兑换码 → 台账键。
///
/// 用哈希而不是原文：兑换码本身是凭证类信息，台账落盘后不该有明文可读。
/// FNV-1a 64 位对「用户手输的短码」碰撞概率可以忽略，且不引入新依赖。
fn code_key(code: &str) -> String {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for byte in code.as_bytes() {
        hash ^= u64::from(*byte);
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    format!("{hash:016x}")
}

/// 上游错误细节（`msg` → `message` 兜底），去掉控制字符、截断到 512 字符
fn upstream_detail(payload: &Value) -> String {
    payload
        .get("msg")
        .and_then(Value::as_str)
        .or_else(|| payload.get("message").and_then(Value::as_str))
        .map(str::trim)
        .unwrap_or("")
        .chars()
        .filter(|ch| !ch.is_control())
        .take(512)
        .collect()
}

/// 这个错误是不是「上游明确拒绝了这次请求，可以安全重试」。
///
/// 4xx 里 408（超时）与 429（限流）**不算**：这两个上游并没有看内容，
/// 重试是合理的，但结果未知，必须停在 confirming 让用户先核对。
fn is_definite_rejection(error: &GatewayError) -> bool {
    (400..500).contains(&error.status_code)
        && error.status_code != 408
        && error.status_code != 429
        && error.status_code != 401
}

/// 读台账（读失败当空台账继续 —— 台账损坏不该阻塞一次真兑换）
async fn load_ledger(ctx: &PluginCtx, account: &str) -> Value {
    match ctx.ledger_get(account, REDEEM_LEDGER).await {
        Ok(value) if value.is_object() => value,
        Ok(_) => json!({ "codes": {} }),
        Err(error) => {
            logging::verbose(
                "[AutoClaw]",
                &format!("兑换台账读取失败（按空台账处理）：{error}"),
            );
            json!({ "codes": {} })
        }
    }
}

/// 写台账。**失败要冒泡** —— 幂等的全部保证都建立在这份记录落盘上。
async fn save_ledger(ctx: &PluginCtx, account: &str, ledger: &Value) -> Result<(), GatewayError> {
    ctx.ledger_put(account, REDEEM_LEDGER, ledger)
        .await
        .map_err(|error| {
            GatewayError::with_status(500, format!("AutoClaw 兑换台账写入失败：{error}"))
        })
}

/// 台账里把某个码置成指定状态（`{state, at}`）
fn set_state(ledger: &mut Value, key: &str, state: &str) {
    if !ledger.get("codes").is_some_and(Value::is_object) {
        ledger["codes"] = json!({});
    }
    let Some(codes) = ledger.get_mut("codes").and_then(Value::as_object_mut) else {
        return;
    };
    codes.insert(
        key.to_string(),
        json!({ "state": state, "at": crate::logging::now_ms() }),
    );
}

/// 从台账删掉某个码（明确拒绝 / 登录失效时用）
fn remove_state(ledger: &mut Value, key: &str) {
    if let Some(codes) = ledger.get_mut("codes").and_then(Value::as_object_mut) {
        codes.remove(key);
    }
}

/// 清掉超过保留期的 `succeeded` 记录。
///
/// **只清 `succeeded`** —— `confirming` 是「结果未知」，它不随时间长河变得
/// 可知，清掉等于允许重复提交，那是本模块存在的意义的反面。
fn prune_expired(ledger: &mut Value) {
    let now = crate::logging::now_ms();
    let Some(codes) = ledger.get_mut("codes").and_then(Value::as_object_mut) else {
        return;
    };
    let stale: Vec<String> = codes
        .iter()
        .filter(|(_, entry)| {
            if entry.get("state").and_then(Value::as_str) != Some("succeeded") {
                return false;
            }
            let at = entry.get("at").and_then(Value::as_i64).unwrap_or(0);
            now.saturating_sub(at) > REDEEM_RETENTION_MS
        })
        .map(|(key, _)| key.clone())
        .collect();
    for key in stale {
        codes.remove(&key);
    }
}

/// 兑换码的公开视图（给界面回显用：不返回原文，只回显末 4 位）。
///
/// 兑换码是凭证类信息，日志与界面都不该出现明文。
pub fn masked(code: &str) -> String {
    let chars: Vec<char> = code.chars().collect();
    if chars.len() <= 4 {
        return "****".to_string();
    }
    let tail: String = chars[chars.len() - 4..].iter().collect();
    format!("****{tail}")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn code_key_is_stable_and_hides_plaintext() {
        let key = code_key("ABCD-1234-EFGH");
        assert_eq!(key, code_key("ABCD-1234-EFGH"));
        assert_ne!(key, code_key("ABCD-1234-EFGI"));
        assert!(!key.contains("ABCD"));
        assert_eq!(key.len(), 16);
    }

    #[test]
    fn masked_keeps_only_tail() {
        assert_eq!(masked("ABCD1234"), "****1234");
        assert_eq!(masked("ABC"), "****");
    }

    #[test]
    fn prune_only_drops_expired_succeeded() {
        let now = crate::logging::now_ms();
        let mut ledger = json!({ "codes": {
            "old-ok":   { "state": "succeeded",  "at": now - REDEEM_RETENTION_MS - 1 },
            "new-ok":   { "state": "succeeded",  "at": now },
            "stale-wait": { "state": "confirming", "at": now - REDEEM_RETENTION_MS - 1 },
        }});
        prune_expired(&mut ledger);
        let codes = ledger["codes"].as_object().cloned().unwrap_or_default();
        assert!(!codes.contains_key("old-ok"));
        assert!(codes.contains_key("new-ok"));
        // confirming 就算再老也不能清
        assert!(codes.contains_key("stale-wait"));
    }

    #[test]
    fn definite_rejection_excludes_unknown_outcomes() {
        let of = |status: i32| GatewayError::with_status(status, "x");
        assert!(is_definite_rejection(&of(400)));
        assert!(is_definite_rejection(&of(409)));
        assert!(!is_definite_rejection(&of(408)));
        assert!(!is_definite_rejection(&of(429)));
        assert!(!is_definite_rejection(&of(401)));
        assert!(!is_definite_rejection(&of(500)));
        assert!(!is_definite_rejection(&of(504)));
    }
}