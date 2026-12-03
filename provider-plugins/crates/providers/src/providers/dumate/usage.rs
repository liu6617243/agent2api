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
    // 余额列之外再给一份逐笔明细，界面才能显示「每笔积分各什么时候到期」。
    //
    // ── 字段来源（抓包实测，`/api/dumate/points/quota_overview`）──
    // `incremental[]` / `subscription[]` 每一项形如：
    // ```text
    //   {"packageId":"…","usedPoints":"0.00","totalPoints":"500.00",
    //    "startDate":1796227200,"expireDate":1798905599,
    //    "packageType":"grant_point","source":"login_bonus","status":"active"}
    // ```
    // 三个要点：
    //   1. **上游没有 `name`** —— 人话名字只能从 `source` / `packageType` 映射；
    //   2. **上游没有 `remain`** —— 它是 `totalPoints - usedPoints`；
    //   3. `expireDate` 是**秒**且可能是 `null`；`4102415940`（2100 年）是
    //      「长期有效」的哨兵值，不能当普通日期显示成「还有 70 年」。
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
            let total = number_of(pack, "totalPoints");
            let used = number_of(pack, "usedPoints");
            let remain = (total - used).max(0.0);
            // 已经烧完的包不占「最先到期」那一格（前端也是这么筛的）。
            if remain <= 0.0 {
                continue;
            }
            // ── 长期包**不进** `credits[]` ──────────────────────────
            // 「有效期」列的取法是「**最先**到期的有效批次」，`creditExpiryLabel`
            // 会把任何未来时刻渲染成「N 天后到期」。2100 年的哨兵值进去会变成
            // 「还有 25691 天」，既不是用户能用的信息，又会挤掉真正快到期的那笔。
            //
            // 它没有「到期」这件事，就不该出现在到期列表里。这笔余额照样计入
            // 顶层 `available` / `total`，只是不参与「哪天作废」的展示。
            if seconds >= LONG_LIVED_SECONDS {
                continue;
            }
            credits.push(json!({
                "name": pack_label(pack, key),
                "total": total,
                "used": used,
                "remain": remain,
                "expireAt": seconds.saturating_mul(1000),
                "unit": "积分",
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

/// 「长期有效」的判据。
///
/// 上游用 **`4102415940`** 当哨兵值 —— 换算成本地时间是
/// **2099-12-31 23:59:00**（UTC 是 2099-12-31 15:59）。抓包里那笔 5000 分的
/// 活动奖励就是它（`source: event_bonus`, `product: comate`），语义是「不回收」。
///
/// 阈值取 **2099-01-01**（`4070908800`）而不是 2100：哨兵值本身就在 2099 年末，
/// 卡在 2100 会漏掉它（第一版就是这么错的，模拟时那笔 5000 分仍被算成
/// 「2099-12-31 到期」）。留一年余量，也能兜住上游将来把哨兵挪到别处。
const LONG_LIVED_SECONDS: i64 = 4_070_908_800;

/// 给一笔积分包起个人话名字。
///
/// 上游**没有 `name` 字段**，能用的线索只有 `source`（发放来源）与
/// `packageType`（包类型）。映射表按抓包实测的取值建立，未知取值原样透出
/// —— 宁可显示 `some_new_source` 也不要显示「积分包」那种什么都说了等于
/// 什么都没说的名字。
fn pack_label(pack: &Value, bucket: &str) -> String {
    if let Some(name) = pack.get("name").and_then(Value::as_str) {
        let trimmed = name.trim();
        if !trimmed.is_empty() {
            return trimmed.to_string();
        }
    }
    let source = pack.get("source").and_then(Value::as_str).unwrap_or("");
    let label = match source {
        "login_bonus" => "连续签到奖励",
        "daily_login_grant" => "每日登录赠送",
        "growth_plan_2026_bonus" => "成长计划奖励",
        "event_bonus" => "活动奖励",
        "" => "",
        other => other,
    };
    if !label.is_empty() {
        return label.to_string();
    }
    // 没有 source：退到包类型，再退到分桶名。
    match pack.get("packageType").and_then(Value::as_str) {
        Some("grant_point") => "赠送积分".to_string(),
        Some("event_bonus") => "活动积分".to_string(),
        Some("subscription") => "订阅积分".to_string(),
        Some(other) if !other.trim().is_empty() => other.trim().to_string(),
        _ => {
            if bucket == "subscription" {
                "订阅积分".to_string()
            } else {
                "赠送积分".to_string()
            }
        }
    }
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
