//! 百度搭子的每日签到（`loginBonusInfo` → `loginBonus`）。
//!
//! ── 判定顺序 ────────────────────────────────────────────────
//! 1. 先读 `loginBonusInfo`：`hasIssued == true` → 今天已经领过 → `Done`
//! 2. 否则 POST `loginBonus`（要 `csrftoken` 头，取自 `bce-user-info` Cookie）
//! 3. 再读一次 `loginBonusInfo`：
//!    · `hasIssued == true` → `Claimed`，积分差 = 领前领后的 `totalPoints` 差
//!    · 仍是 false → `Inactive`（请求被接受但账没到，别硬说成功）
//!
//! ── 为什么不看 POST 的返回就当成功 ──────────────────────────
//! 这个接口幂等，且「POST 成功」与「积分到账」是两件事 —— 上游可能延迟入账。
//! 把 200 当成功会给用户一个假绿点，台账也会记错。
//!
//! ── 硬约束 ──────────────────────────────────────────────────
//! release 是 `panic=abort`：本文件零 unwrap/expect/panic。

use serde_json::Value;

use agent2api_provider_protocol as proto;
use agent2api_provider_sdk::PluginCtx;

use crate::errors::GatewayError;

use super::accounts;

/// 跑一次签到。
pub async fn run(ctx: &PluginCtx, account: &str) -> Result<proto::CheckinReport, GatewayError> {
    let (_, secret) = crate::store::secret(ctx, super::ID, account).await?;
    let credentials = accounts::Credentials::from_secret(&secret)?;
    let cookie = credentials.cookie;

    let before = accounts::console_get(&cookie, accounts::BONUS_INFO_PATH).await?;
    let has_issued = before
        .get("hasIssued")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let total_times = before
        .get("totalTimes")
        .and_then(Value::as_i64)
        .and_then(|value| u32::try_from(value).ok());
    if has_issued {
        return Ok(proto::CheckinReport {
            outcome: proto::CheckinOutcome::Done,
            credit: None,
            streak: total_times,
            message: Some("今日已签到".to_string()),
        });
    }

    let before_points = before
        .get("totalPoints")
        .and_then(|value| {
            value
                .as_f64()
                .or_else(|| value.as_str().and_then(|text| text.trim().parse::<f64>().ok()))
        })
        .unwrap_or(0.0);

    accounts::console_post(&cookie, accounts::BONUS_CLAIM_PATH).await?;

    let after = accounts::console_get(&cookie, accounts::BONUS_INFO_PATH).await?;
    let issued_now = after
        .get("hasIssued")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let streak = after
        .get("totalTimes")
        .and_then(Value::as_i64)
        .and_then(|value| u32::try_from(value).ok())
        .or(total_times);
    if issued_now {
        let after_points = after
            .get("totalPoints")
            .and_then(|value| {
                value
                    .as_f64()
                    .or_else(|| value.as_str().and_then(|text| text.trim().parse::<f64>().ok()))
            })
            .unwrap_or(before_points);
        let delta = (after_points - before_points).max(0.0).round();
        return Ok(proto::CheckinReport {
            outcome: proto::CheckinOutcome::Claimed,
            credit: if delta > 0.0 {
                Some(format!("+{delta} 积分"))
            } else {
                None
            },
            streak,
            message: if delta > 0.0 {
                None
            } else {
                Some("签到成功（积分数额未变化）".to_string())
            },
        });
    }

    // 请求被接受但账没到：如实标 Inactive，宿主当天会再问一次。
    Ok(proto::CheckinReport {
        outcome: proto::CheckinOutcome::Inactive,
        credit: None,
        streak,
        message: Some("签到请求已提交，但今日积分尚未到账（可能延迟）".to_string()),
    })
}
