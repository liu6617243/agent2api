//! 百度搭子的积分余额（`/api/dumate/points/quota_overview`）。
//!
//! ── 字段 ────────────────────────────────────────────────────
//! ```text
//!   result.totalPoints          总积分（含赠送包）
//!   result.usedPoints           已用
//!   result.subscription[]       订阅制包（status / totalPoints / expireDate）
//!   result.incremental[]        活动赠送包
//! ```
//! `expireDate` 是**秒**，且可能为 `null`（永不过期）—— 拿它乘 1000 之前
//! 必须先判空，否则会造出一个 1970 年的假过期时间。
//!
//! ── 硬约束 ──────────────────────────────────────────────────
//! release 是 `panic=abort`：本文件零 unwrap/expect/panic。

use serde_json::{json, Value};

use agent2api_provider_sdk::PluginCtx;

use crate::errors::GatewayError;

use super::accounts;

/// 查一次积分，组装成网关认的用量报告。
pub async fn query_usage(ctx: &PluginCtx, account: &str) -> Result<Value, GatewayError> {
    let (_, secret) = crate::store::secret(ctx, super::ID, account).await?;
    let credentials = accounts::Credentials::from_secret(&secret)?;
    let result = accounts::console_get(&credentials.cookie, accounts::QUOTA_PATH).await?;
    let total = number_of(&result, "totalPoints");
    let used = number_of(&result, "usedPoints");
    let mut report = json!({
        "available": (total - used).max(0.0),
        "total": total,
        "used": used,
        "unit": "积分",
        "raw": result,
    });
    // 余额列之外再给一份“最近会过期的赠送包”，界面才能提示哪天到期。
    let mut credits: Vec<Value> = Vec::new();
    for key in ["subscription", "incremental"] {
        let packs = result.get(key).and_then(Value::as_array);
        for pack in packs.into_iter().flatten() {
            if pack.get("status").and_then(Value::as_str) != Some("active") {
                continue;
            }
            let Some(seconds) = pack.get("expireDate").and_then(Value::as_i64) else {
                continue;
            };
            if seconds <= 0 {
                continue;
            }
            credits.push(json!({
                "name": pack.get("name").and_then(Value::as_str).unwrap_or("积分包"),
                "total": number_of(pack, "totalPoints"),
                "expireAt": seconds.saturating_mul(1000),
            }));
        }
    }
    credits.sort_by_key(|item| item.get("expireAt").and_then(Value::as_i64).unwrap_or(0));
    if !credits.is_empty() {
        if let Some(object) = report.as_object_mut() {
            object.insert("credits".to_string(), Value::Array(credits));
        }
    }
    Ok(report)
}

fn number_of(container: &Value, key: &str) -> f64 {
    container
        .get(key)
        .and_then(|value| {
            value
                .as_f64()
                .or_else(|| value.as_str().and_then(|text| text.trim().parse::<f64>().ok()))
        })
        .unwrap_or(0.0)
}
