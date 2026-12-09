//! AutoClaw 2.6 连续签到卡片（`/asset-operation/api/v1/checkin/{card,claim}`）。
//!
//! ── 为什么这是一条**独立于** `daily_signin` 的链路 ────────────────
//! `checkin.rs` 那份打的是 `autoclaw-task-complete`（`task_id = daily_signin`），
//! 那是「完成客户端任务」的通用入口，每天固定发一份积分。本模块打的是
//! **连续签到**：服务端下发一张「连签 N 天」的卡片，按周期累计发奖。
//!
//! 两者**发的是不同的积分**，不是新旧替代关系。上游 `checkin.rs` 模块头写
//! 「2.6 连续签到卡片 + 旧版 daily_signin **双链路并行领取**」—— 砍掉任何
//! 一条都会少领一份。所以 `checkin.rs` 的编排是两条都跑、结果合并。
//!
//! ── 幂等：`client_request_id` 必须**先落盘再发请求** ──────────────
//! 上游这个接口没有幂等键，重复提交就可能重复领奖（或至少拿到不一致的
//! 业务码）。所以顺序被固定成：
//!
//! ```text
//! 读卡（GET）→ 拿到 biz_date
//!   → 台账里同 biz_date 有 requestId 就复用，否则生成新的
//!   → **先写台账（phase: submitting）**
//!   → 才 POST claim
//! ```
//!
//! 中途崩溃 / 超时 / 5xx 都**不重发**：台账停在 `submitting`，下次同
//! `biz_date` 会复用同一个 `requestId`，服务端按这个 id 判重。
//!
//! ── 八态与协议六档的对不上，怎么折 ─────────────────────────────
//! 本模块的 [`CardPart`] 有八种（上游 `CardPart` 同构），协议
//! `CheckinOutcome` 只有六档（`claimed` / `done` / `ineligible` /
//! `inactive` / `captcha` / `failed`）。映射见 `mod.rs::checkin_report_of`，
//! 关键是两条**不能丢**的语义：
//!   - `DayNotTurned`（服务端还没跨日）→ `Done`，**不是** `Failed`。
//!     这是「今天额度已用完」，报失败会让用户去怀疑接口坏了。
//!   - `Pending`（发放中）→ `Inactive` + message 说明。协议没有 Pending 档，
//!     归到 `Failed` 会让界面飘红并触发 30 分钟重试，而归到 `Inactive`
//!     至少是「今天没有新东西可领」的中性语义。
//!
//! ── 为什么不做余额/流水二次核对 ───────────────────────────────
//! 上游 `checkin_observe.rs`（222 行）在领取后再读一次钱包与积分流水，
//! 用「流水指纹去重」算出本次实际入账。本模块只做到**回读卡片确认**
//! （重读 `card` 看 `claim_status` 是否变 `claimed`）—— 那已经覆盖了
//! 「服务端认为领到了没有」。余额核对是第二层保险，依赖流水分页与指纹
//! 去重（上游 `entry_fingerprint` + `diff_income_points`），复杂度高而
//! 收益边际。**代价是诚实的**：message 里不写「已核对积分到账」，只写
//! 「已确认领取」，用户若发现余额没动，文案没有骗他。
//!
//! ── 接口存在性（2026-12-09 实测，不消耗 token）───────────────
//! 在 `autoglm-acceleration-api.zhipuai.cn` 上：
//! ```text
//! 不存在的路径 → nginx 404 HTML
//! /asset-operation/api/v1/checkin/card → {"code":410000,"msg":"用户未登录…"}
//! ```
//! 后者说明路由真实存在、只是缺登录态 —— 与上游 wasm 的 `endpoints::ORIGIN`
//! 完全一致。

use std::time::Duration;

use serde_json::{json, Value};

use agent2api_provider_sdk::PluginCtx;

use crate::errors::GatewayError;
use crate::ids::uuid_v4;
use crate::logging;

use super::balance::{userapi_get, userapi_post};
use super::credentials::{self, AutoClawCredentials};
use super::region::Region;

/// 读卡（只读，不发奖）。
const CARD_PATH: &str = "/asset-operation/api/v1/checkin/card";

/// 领卡（写，带 `client_request_id`）。
const CLAIM_PATH: &str = "/asset-operation/api/v1/checkin/claim";

/// 不满足领取条件（活动没开 / 账号不在名单里）。
const CODE_NOT_ELIGIBLE: i64 = 650_301;

/// 奖励发放中（异步结算，不是失败）。
const CODE_PROCESSING: i64 = 650_302;

/// 身份暂不可用（服务端风控/身份服务抖动）。
const CODE_IDENTITY_UNAVAILABLE: i64 = 650_303;

/// 今天已经领过了。
const CODE_ALREADY_CLAIMED: i64 = 650_304;

/// 台账 kind —— **与上游 wasm 版同名**，从 wasm 切回 native 时能接上
/// 已存的 `requestId`，不会因为换实现而重复提交一次。
const LEDGER_KIND: &str = "autoclawDailySignin";

/// 领取成功后、回读卡片前的等待。
///
/// 上游写 800ms：服务端把 `claim_status` 从 `unclaimed` 翻成 `claimed` 有
/// 一次异步结算，立刻读会读到旧值。只在**首次回读仍是未领取**时才等，
/// 正常路径不多花这 800ms。
const VERIFY_SETTLE_MS: u64 = 800;

/// 连续签到卡片的读取结果（内部形态，比对外八态更细）。
///
/// `Unclaimed` 携带 `biz_date` 与 `streak`，因为领取请求需要前者、回退
/// 文案需要后者；其余分支不需要这两样，所以不放进统一结构。
enum CardRead {
    /// 服务端不给看这张卡（活动下线 / 未开放）。
    Hidden,
    /// 服务端业务日还没翻到本地今天 —— 今天额度已用完。
    DayNotTurned(String),
    /// 今天已领。
    Claimed {
        credit: Option<i64>,
        streak: Option<u32>,
    },
    /// 奖励发放中。
    Processing,
    /// 可领。
    Unclaimed {
        biz_date: String,
        streak: Option<u32>,
    },
    /// 不满足条件。
    Ineligible(String),
    /// 读取失败（网络/格式/未知业务码）。
    Failed(String),
}

/// 对外的八态（与上游 `CardPart` 同构）。
#[derive(Clone, Debug)]
pub(super) enum CardPart {
    /// 刚领到（`server_verified` = 回读确认过 `claim_status` 已变）。
    Claimed {
        credit: Option<i64>,
        streak: Option<u32>,
        server_verified: bool,
    },
    /// 今天已经领过。
    Done {
        credit: Option<i64>,
        streak: Option<u32>,
    },
    /// 不满足领取条件。
    Ineligible { message: String },
    /// 服务端不给看这张卡。
    Inactive,
    /// 发放中 / 结果待确认。
    Pending { message: String },
    /// 服务端业务日还没翻页。
    DayNotTurned { biz_date: String },
    /// 真失败。
    Failed { message: String },
}

impl CardPart {
    /// 本次是否**真的领到了**（与 `Done` 区分：后者是「今天早领过了」）。
    pub(super) fn is_claimed(&self) -> bool {
        matches!(self, Self::Claimed { .. })
    }

    /// 本次领到多少积分（`Done` 也算，因为它代表今天的那一份）。
    pub(super) fn credit(&self) -> Option<i64> {
        match self {
            Self::Claimed { credit, .. } | Self::Done { credit, .. } => *credit,
            _ => None,
        }
    }

    /// 连签天数（`Claimed` / `Done` 才有意义）。
    pub(super) fn streak(&self) -> Option<u32> {
        match self {
            Self::Claimed { streak, .. } | Self::Done { streak, .. } => *streak,
            _ => None,
        }
    }

    /// 合并时的状态名（`checkin.rs` 的 `merge` 按这个排优先级）。
    pub(super) fn state(&self) -> &'static str {
        match self {
            Self::Failed { .. } => "failed",
            Self::Pending { .. } => "pending",
            Self::Claimed { .. } => "claimed",
            Self::Done { .. } => "done",
            Self::Ineligible { .. } => "ineligible",
            Self::Inactive | Self::DayNotTurned { .. } => "inactive",
        }
    }

    /// 给用户看的一句话（`checkin.rs` 合并文案时拼进去）。
    pub(super) fn summary(&self) -> Option<String> {
        match self {
            Self::Claimed { credit, streak, .. } => {
                let mut text = match credit {
                    Some(points) if *points > 0 => format!("连续签到 +{points}"),
                    _ => "连续签到已领取".to_string(),
                };
                if let Some(days) = streak.filter(|days| *days > 0) {
                    text.push_str(&format!(" · 连签 {days} 天"));
                }
                Some(text)
            }
            Self::Done { credit, streak } => {
                let mut text = match credit {
                    Some(points) if *points > 0 => format!("连续签到已领（+{points}）"),
                    _ => "连续签到今日已领".to_string(),
                };
                if let Some(days) = streak.filter(|days| *days > 0) {
                    text.push_str(&format!(" · 连签 {days} 天"));
                }
                Some(text)
            }
            Self::Ineligible { message }
            | Self::Pending { message }
            | Self::Failed { message } => Some(message.clone()),
            Self::DayNotTurned { biz_date } => {
                Some(format!("连续签到尚未跨日（服务端日期 {biz_date}）"))
            }
            Self::Inactive => None,
        }
    }

    /// 塞进返回体的明细（排查用，界面不读）。
    pub(super) fn to_detail(&self) -> Value {
        match self {
            Self::Claimed {
                credit,
                streak,
                server_verified,
            } => json!({
                "outcome": "claimed",
                "credit": credit,
                "streak": streak,
                "serverVerified": server_verified,
            }),
            Self::Done { credit, streak } => json!({
                "outcome": "done",
                "credit": credit,
                "streak": streak,
            }),
            Self::Ineligible { message } => json!({ "outcome": "ineligible", "msg": message }),
            Self::Inactive => json!({ "outcome": "inactive" }),
            Self::Pending { message } => json!({ "outcome": "pending", "msg": message }),
            Self::DayNotTurned { biz_date } => {
                json!({ "outcome": "day_not_turned", "bizDate": biz_date })
            }
            Self::Failed { message } => json!({ "outcome": "failed", "msg": message }),
        }
    }
}

/// 业务信封：`{code, msg, data}` 的三分法。
enum Envelope {
    /// `code == 0`，取 `data`。
    Ok(Value),
    /// 上游明确拒绝（业务码非 0）。
    Refused(i64, String),
    /// 格式不认识（缺 code / data 不是对象）。
    Invalid(String),
}

/// 今天（本地自然日，`YYYY-MM-DD`）。
///
/// 与服务端 `biz_date` 比较时必须是同一个时区的自然日。AutoClaw 的
/// `biz_date` 按服务端（北京时间）算，而本机绝大多数就在这个时区；
/// 用 `Local` 而不是硬编码 +8，是为了让国际版用户也按自己的自然日判断
/// —— 上游 wasm 的 `util::day()` 同样是本地日。
fn today() -> String {
    chrono::Local::now().format("%Y-%m-%d").to_string()
}

fn now_ms() -> i64 {
    chrono::Utc::now().timestamp_millis()
}

/// 取整数（上游同一字段可能给数字也可能给字符串）。
fn as_i64(value: &Value) -> Option<i64> {
    value
        .as_i64()
        .or_else(|| value.as_str()?.trim().parse::<i64>().ok())
}

fn as_f64(value: &Value) -> Option<f64> {
    value
        .as_f64()
        .or_else(|| value.as_str()?.trim().parse::<f64>().ok())
}

/// 正整数积分（字符串 / 浮点都接受，非正数一律 `None`）。
///
/// 与上游 `positive_points` 同口径：**0 不是「领到 0 分」，是「没领到」**。
/// 这个区分决定了 `Claimed` 与 `Failed` 的分界。
fn positive_points(value: &Value) -> Option<i64> {
    as_i64(value)
        .filter(|points| *points > 0)
        .or_else(|| {
            as_f64(value)
                .filter(|points| *points > 0.0 && *points <= i64::MAX as f64)
                .map(|points| points.round() as i64)
                .filter(|points| *points > 0)
        })
}

fn positive_u32(value: &Value) -> Option<u32> {
    as_i64(value)
        .filter(|days| *days > 0)
        .and_then(|days| u32::try_from(days).ok())
}

fn text(value: &Value, key: &str) -> String {
    value
        .get(key)
        .and_then(Value::as_str)
        .map(str::trim)
        .unwrap_or("")
        .to_string()
}

/// 取嵌套字段，缺省给 `Value::Null`（避免每处都写 `if let Some`）。
fn nested<'a>(value: &'a Value, path: &str) -> &'a Value {
    value.pointer(path).unwrap_or(&Value::Null)
}

/// `YYYY-MM-DD` 形态校验（长度 + 两个横线位置 + 其余全数字）。
fn valid_iso_day(text: &str) -> bool {
    let bytes = text.as_bytes();
    bytes.len() == 10
        && bytes[4] == b'-'
        && bytes[7] == b'-'
        && bytes
            .iter()
            .enumerate()
            .all(|(index, byte)| index == 4 || index == 7 || byte.is_ascii_digit())
}

/// 是否属于「换凭证也没用」的致命错误（401 登录态 / 403 封禁）。
fn is_fatal(error: &GatewayError) -> bool {
    matches!(error.status_code, 401 | 403)
}

/// 业务码判定：把 HTTP 200 的三种含义拆开。
///
/// `userapi_get/post` 只拦 HTTP 401 与非 2xx（见 `balance::check_userapi_response`），
/// **拦不住「HTTP 200 + 业务码 410000（未登录）」** —— 那是 AutoClaw 的第二种
/// 失败通道。所以这里必须自己判，否则「登录失效」会被当成「业务拒绝」，
/// 用户会去怀疑自己的账号状态。
fn inspect(payload: &Value, action: &str) -> Result<Envelope, GatewayError> {
    let Some(code) = payload.get("code").and_then(Value::as_i64) else {
        return Ok(Envelope::Invalid(format!(
            "连续签到{action}缺少业务状态码"
        )));
    };
    if code == 410_004 {
        return Err(GatewayError::with_status(
            403,
            format!("AutoClaw 账号已被封禁，无法{action}"),
        ));
    }
    if super::balance::is_auth_expired_code(code) {
        return Err(GatewayError::with_status(
            401,
            format!("登录态已过期，无法{action}"),
        ));
    }
    if code == 0 {
        return Ok(Envelope::Ok(
            payload.get("data").cloned().unwrap_or(Value::Null),
        ));
    }
    Ok(Envelope::Refused(code, detail_of(payload)))
}

fn detail_of(payload: &Value) -> String {
    payload
        .get("msg")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|text| !text.is_empty())
        .unwrap_or("")
        .to_string()
}

/// 业务码 → 八态。`label` 是「卡片读取」/「领取」这类名词短语。
fn map_refusal(code: i64, detail: &str, label: &str) -> CardPart {
    match code {
        CODE_NOT_ELIGIBLE => CardPart::Ineligible {
            message: if detail.is_empty() {
                "连续签到不可领".to_string()
            } else {
                format!("连续签到不可领（{detail}）")
            },
        },
        CODE_PROCESSING => CardPart::Pending {
            message: "连续签到奖励发放中，稍后再查".to_string(),
        },
        CODE_IDENTITY_UNAVAILABLE => CardPart::Failed {
            message: if detail.is_empty() {
                "连续签到身份暂不可用，稍后再试".to_string()
            } else {
                format!("连续签到身份暂不可用（{detail}）")
            },
        },
        CODE_ALREADY_CLAIMED => CardPart::Done {
            credit: None,
            streak: None,
        },
        _ => CardPart::Failed {
            message: if detail.is_empty() {
                format!("连续签到{label}失败（业务码 {code}）")
            } else {
                format!("连续签到{label}失败：{detail}（{code}）")
            },
        },
    }
}

/// 解析一次读卡的返回。
///
/// 判定顺序不能换：**先判 `biz_date` 是否落后于本地今天**，再判可见性与
/// 领取状态。反过来的话，服务端还没跨日时卡片可能仍显示「已领」，我们会
/// 误报 `Done`（其实是昨天那份），用户以为今天已经签过了。
fn parse_card(payload: &Value, today: &str) -> Result<CardRead, GatewayError> {
    match inspect(payload, "读取连续签到卡片")? {
        Envelope::Ok(data) => {
            if !data.is_object() {
                return Ok(CardRead::Failed("连续签到卡片缺少有效数据".to_string()));
            }
            let biz_date = text(&data, "biz_date");
            if biz_date.is_empty() {
                return Ok(CardRead::Failed("连续签到卡片缺少业务日期".to_string()));
            }
            if valid_iso_day(&biz_date) && biz_date.as_str() < today {
                return Ok(CardRead::DayNotTurned(biz_date));
            }
            if data.get("card_visible").and_then(Value::as_bool) != Some(true) {
                return Ok(CardRead::Hidden);
            }
            let status = text(&data, "claim_status").to_ascii_lowercase();
            let streak = positive_u32(nested(&data, "/daily/streak/current_streak_days"));
            match status.as_str() {
                "claimed" => Ok(CardRead::Claimed {
                    credit: positive_points(nested(&data, "/claimed_amount")),
                    streak,
                }),
                "processing" => Ok(CardRead::Processing),
                _ => Ok(CardRead::Unclaimed { biz_date, streak }),
            }
        }
        Envelope::Refused(code, detail) => Ok(match map_refusal(code, &detail, "卡片读取") {
            CardPart::Done { credit, streak } => CardRead::Claimed { credit, streak },
            CardPart::Ineligible { message } => CardRead::Ineligible(message),
            CardPart::Pending { .. } => CardRead::Processing,
            CardPart::Failed { message } => CardRead::Failed(message),
            _ => CardRead::Failed("连续签到卡片读取异常".to_string()),
        }),
        Envelope::Invalid(message) => Ok(CardRead::Failed(message)),
    }
}

/// 读一次卡。网络/格式问题**降级成 `CardRead::Failed`**（不抛错），
/// 只有 401/403 才上抛 —— 那两种换多少种读法都没用，必须让用户重新登录。
///
/// **404 单独处理成 `Hidden`**：某些地区（或上游还没放量的账号）根本没有
/// 这个路由，nginx 会回 404 HTML。若按 `Failed` 走，合并时会以「更差状态」
/// 压过旧链路的成功，用户看到「签到失败」而实际每日积分已经领到了 ——
/// 一条不存在的链路不该拖累一条存在的。
async fn fetch_card(
    credentials: &AutoClawCredentials,
    today: &str,
) -> Result<CardRead, GatewayError> {
    let payload = match userapi_get(credentials, CARD_PATH, "读取连续签到卡片").await {
        Ok(payload) => payload,
        Err(error) if is_fatal(&error) => return Err(error),
        Err(error) if error.status_code == 404 => return Ok(CardRead::Hidden),
        Err(error) => {
            return Ok(CardRead::Failed(format!(
                "连续签到卡片无响应（{}）",
                error.message
            )))
        }
    };
    parse_card(&payload, today)
}

/// 台账归属：账号记录的 `id` 优先，其次调用方给的 id，最后 `default`。
///
/// 与 `redeem.rs` 的 `resolve_account_id` 同一取向：台账按**账号记录**归属，
/// 不按 `displayName` 或空串 —— 否则两个空 id 的账号会共用一份幂等台账，
/// 一个的 `requestId` 会把另一个的提交顶掉。
fn ledger_owner(record: Option<&Value>, account_id: &str) -> String {
    if let Some(id) = record
        .and_then(|record| record.get("id"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|id| !id.is_empty())
    {
        return id.to_string();
    }
    if !account_id.trim().is_empty() {
        return account_id.trim().to_string();
    }
    "default".to_string()
}

/// 把台账里的 `card.phase` 改成新值并落盘（失败只记日志，不中断签到）。
async fn mark_phase(ctx: &PluginCtx, account_key: &str, ledger: &mut Value, phase: &str) {
    if let Some(card) = ledger
        .as_object_mut()
        .and_then(|object| object.get_mut("card"))
        .and_then(Value::as_object_mut)
    {
        card.insert("phase".to_string(), json!(phase));
    }
    if let Err(error) = ctx.ledger_put(account_key, LEDGER_KIND, ledger).await {
        logging::verbose(
            "[AutoClaw]",
            &format!("账号 {account_key} 签到台账更新失败: {error:?}"),
        );
    }
}

/// 结果未知（超时 / 5xx / 格式坏）时的**唯一**补救：回读卡片。
///
/// 绝不重发 claim —— 上游没有幂等键，重发的代价可能是重复领奖。回读能
/// 区分「其实已经领到」与「确实没领到」，这是唯一不冒风险的信息来源。
async fn reconcile(
    ctx: &PluginCtx,
    credentials: &AutoClawCredentials,
    account_key: &str,
    ledger: &mut Value,
    streak_before: Option<u32>,
    reason: &str,
) -> Result<CardPart, GatewayError> {
    let day = today();
    match fetch_card(credentials, &day).await? {
        CardRead::Claimed { credit, streak } => {
            mark_phase(ctx, account_key, ledger, "claimed").await;
            Ok(CardPart::Claimed {
                credit,
                streak: streak.or(streak_before),
                server_verified: true,
            })
        }
        CardRead::Processing => Ok(CardPart::Pending {
            message: "连续签到奖励发放中，稍后再查".to_string(),
        }),
        _ => Ok(CardPart::Failed {
            message: format!("{reason}，请稍后重试"),
        }),
    }
}

/// 领取成功后的回读确认。
///
/// 为什么必须回读：`code: 0` + `result: "success"` 只说明「服务端收到了」，
/// 不说明「奖励真的发了」。上游专门为此设计了 650301~650304 这组业务码，
/// 说明「假成功」是真实发生过的。回读 `claim_status` 变 `claimed` 才算数。
async fn verify_after_claim(
    ctx: &PluginCtx,
    credentials: &AutoClawCredentials,
    account_key: &str,
    ledger: &mut Value,
    amount: Option<i64>,
    streak: Option<u32>,
    all_replayed: bool,
) -> Result<CardPart, GatewayError> {
    let day = today();
    let mut after = fetch_card(credentials, &day).await?;
    if matches!(after, CardRead::Unclaimed { .. }) {
        // 服务端结算有异步延迟，等一拍再读一次；只等一次，不循环。
        tokio::time::sleep(Duration::from_millis(VERIFY_SETTLE_MS)).await;
        after = fetch_card(credentials, &day).await?;
    }
    match after {
        CardRead::Claimed {
            credit,
            streak: after_streak,
        } => {
            mark_phase(ctx, account_key, ledger, "claimed").await;
            let final_credit = credit.or(amount);
            let final_streak = after_streak.or(streak);
            if all_replayed {
                // 全部是重放（服务端把我们上次的提交又算了一遍），那不是
                // 「本次新领到」，按 `Done` 报才不会让用户以为又拿了一份。
                Ok(CardPart::Done {
                    credit: final_credit,
                    streak: final_streak,
                })
            } else {
                Ok(CardPart::Claimed {
                    credit: final_credit,
                    streak: final_streak,
                    server_verified: true,
                })
            }
        }
        CardRead::Processing => Ok(CardPart::Pending {
            message: "连续签到已提交，奖励发放中，稍后再查".to_string(),
        }),
        CardRead::Unclaimed { .. } => Ok(CardPart::Failed {
            message: "连续签到提交后复核卡片仍为未领取，请稍后重试".to_string(),
        }),
        _ => {
            // 回读本身失败（网络/格式）时不否定这次领取：`result: success`
            // 仍是一个正面信号，只是没被二次确认。
            if all_replayed {
                Ok(CardPart::Done {
                    credit: amount,
                    streak,
                })
            } else {
                Ok(CardPart::Claimed {
                    credit: amount,
                    streak,
                    server_verified: false,
                })
            }
        }
    }
}

/// 提交领取。**先落盘再发请求**，超时绝不重发。
async fn claim_card(
    ctx: &PluginCtx,
    credentials: &AutoClawCredentials,
    account_key: &str,
    biz_date: &str,
    streak_before: Option<u32>,
) -> Result<CardPart, GatewayError> {
    let mut ledger = ctx
        .ledger_get(account_key, LEDGER_KIND)
        .await
        .unwrap_or(Value::Null);
    if !ledger.is_object() {
        ledger = json!({});
    }

    // 同 biz_date 复用旧 requestId：这是「上次提交结果未知」时唯一能保证
    // 不重复领的东西。换了 biz_date（跨天）才生成新的。
    let existing = ledger
        .pointer("/card/bizDate")
        .and_then(Value::as_str)
        .filter(|date| *date == biz_date)
        .and(ledger.pointer("/card/requestId"))
        .and_then(Value::as_str)
        .map(str::to_string)
        .filter(|id| !id.is_empty());
    let request_id = existing.unwrap_or_else(uuid_v4);

    if let Some(object) = ledger.as_object_mut() {
        object.insert(
            "card".to_string(),
            json!({
                "bizDate": biz_date,
                "requestId": request_id,
                "phase": "submitting",
                "at": now_ms(),
            }),
        );
    }
    // 落盘失败也要继续：宁可少一层幂等，也不能因为写台账失败就不签到。
    if let Err(error) = ctx.ledger_put(account_key, LEDGER_KIND, &ledger).await {
        logging::verbose(
            "[AutoClaw]",
            &format!("账号 {account_key} 签到台账写入失败: {error:?}"),
        );
    }

    let body = json!({ "client_request_id": request_id });
    let payload = match userapi_post(credentials, CLAIM_PATH, &body, "领取连续签到奖励").await {
        Ok(payload) => payload,
        Err(error) if is_fatal(&error) => return Err(error),
        Err(error) => {
            logging::verbose(
                "[AutoClaw]",
                &format!(
                    "账号 {account_key} 连续签到领取无响应（不重发，改回读）: {}",
                    error.message
                ),
            );
            return reconcile(
                ctx,
                credentials,
                account_key,
                &mut ledger,
                streak_before,
                "连续签到领取无响应",
            )
            .await;
        }
    };

    match inspect(&payload, "领取连续签到奖励")? {
        Envelope::Ok(data) => {
            if !data.is_object() {
                return reconcile(
                    ctx,
                    credentials,
                    account_key,
                    &mut ledger,
                    streak_before,
                    "连续签到领取结果格式无效",
                )
                .await;
            }
            let result = text(&data, "result");
            let amount = positive_points(nested(&data, "/claimed_amount"));
            let streak =
                positive_u32(nested(&data, "/streak/current_streak_days")).or(streak_before);
            if result == "partial_success" {
                // 部分到账：不能报成功（用户会以为全领了），也不该报「失败」
                // 让他去重试 —— 重试会重复提交。文案说清「其余稍后重试」。
                let message = match amount {
                    Some(points) => format!("连续签到部分到账 +{points}，其余稍后重试"),
                    None => "连续签到部分到账，其余稍后重试".to_string(),
                };
                return Ok(CardPart::Failed { message });
            }
            if result != "success" {
                return Ok(CardPart::Failed {
                    message: format!(
                        "连续签到领取未成功（{}）",
                        if result.is_empty() { "无结果" } else { &result }
                    ),
                });
            }
            let all_replayed = data
                .get("items")
                .and_then(Value::as_array)
                .is_some_and(|list| {
                    !list.is_empty()
                        && list
                            .iter()
                            .all(|item| item.get("replayed").and_then(Value::as_bool) == Some(true))
                });
            verify_after_claim(
                ctx,
                credentials,
                account_key,
                &mut ledger,
                amount,
                streak,
                all_replayed,
            )
            .await
        }
        Envelope::Refused(CODE_ALREADY_CLAIMED, _) => {
            // 已领：再读一次卡片把积分/连签补上，读不到就用「已领」兜底。
            let (credit, streak) = match fetch_card(credentials, &today()).await? {
                CardRead::Claimed { credit, streak } => (credit, streak.or(streak_before)),
                _ => (None, streak_before),
            };
            mark_phase(ctx, account_key, &mut ledger, "done").await;
            Ok(CardPart::Done { credit, streak })
        }
        Envelope::Refused(CODE_NOT_ELIGIBLE, detail) => {
            // 不满足条件不是「本次失败」，清掉台账免得下次误复用 requestId。
            if let Some(object) = ledger.as_object_mut() {
                object.remove("card");
            }
            if let Err(error) = ctx.ledger_put(account_key, LEDGER_KIND, &ledger).await {
                logging::verbose(
                    "[AutoClaw]",
                    &format!("账号 {account_key} 签到台账清理失败: {error:?}"),
                );
            }
            Ok(map_refusal(CODE_NOT_ELIGIBLE, &detail, "领取"))
        }
        Envelope::Refused(CODE_PROCESSING, _) => Ok(CardPart::Pending {
            message: "连续签到奖励发放中，稍后再查".to_string(),
        }),
        Envelope::Refused(code, detail) => {
            // 未知业务码：可能服务端已经领了、只是回了个我们不认识的码。
            // 回读一次再决定，别直接判失败。
            let fallback = map_refusal(code, &detail, "领取");
            match fetch_card(credentials, &today()).await? {
                CardRead::Claimed { credit, streak } => {
                    mark_phase(ctx, account_key, &mut ledger, "claimed").await;
                    Ok(CardPart::Claimed {
                        credit,
                        streak: streak.or(streak_before),
                        server_verified: true,
                    })
                }
                CardRead::Processing => Ok(CardPart::Pending {
                    message: "连续签到奖励发放中，稍后再查".to_string(),
                }),
                _ => Ok(fallback),
            }
        }
        Envelope::Invalid(message) => {
            reconcile(
                ctx,
                credentials,
                account_key,
                &mut ledger,
                streak_before,
                &message,
            )
            .await
        }
    }
}

/// 本家的连续签到入口（`checkin.rs` 编排里「卡片」那一条）。
///
/// 读卡决定走哪条分支：
/// - 读不到 / 不可见 / 已领 / 发放中 / 不满足条件 → **不发写请求**，直接返回对应状态；
/// - 可领 → 走 [`claim_card`]。
pub(super) async fn run(
    ctx: &PluginCtx,
    region: Region,
    account_id: &str,
) -> Result<CardPart, GatewayError> {
    let record = super::balance::record_for(region, ctx, account_id).await?;
    if !account_id.is_empty() && record.is_none() {
        return Ok(CardPart::Failed {
            message: format!(
                "AutoClaw {}账号 {account_id} 不存在或不属于该地区",
                region.label()
            ),
        });
    }
    let credentials = match credentials::snapshot_for(record.as_ref(), region) {
        Ok(credentials) => credentials,
        Err(error) => return Ok(CardPart::Failed { message: error.message }),
    };
    if credentials.token.trim().is_empty() {
        return Ok(CardPart::Failed {
            message: "该账号没有可用凭证，无法连续签到".to_string(),
        });
    }
    let account_key = ledger_owner(record.as_ref(), account_id);
    let day = today();

    let (biz_date, streak_before) = match fetch_card(&credentials, &day).await? {
        CardRead::Hidden => return Ok(CardPart::Inactive),
        CardRead::DayNotTurned(biz_date) => return Ok(CardPart::DayNotTurned { biz_date }),
        CardRead::Claimed { credit, streak } => return Ok(CardPart::Done { credit, streak }),
        CardRead::Processing => {
            return Ok(CardPart::Pending {
                message: "连续签到奖励发放中，稍后再查".to_string(),
            })
        }
        CardRead::Ineligible(message) => return Ok(CardPart::Ineligible { message }),
        CardRead::Failed(message) => return Ok(CardPart::Failed { message }),
        CardRead::Unclaimed { biz_date, streak } => (biz_date, streak),
    };

    claim_card(ctx, &credentials, &account_key, &biz_date, streak_before).await
}

#[cfg(test)]
mod tests {
    use super::*;

    fn reply(body: Value) -> Value {
        body
    }

    #[test]
    fn detects_hidden_day_not_turned_and_claimed_card() {
        let hidden = parse_card(
            &reply(json!({ "code": 0, "data": { "card_visible": false, "biz_date": "2026-12-01" } })),
            "2026-12-01",
        )
        .expect("解析不应失败");
        assert!(matches!(hidden, CardRead::Hidden));

        let yesterday = parse_card(
            &reply(json!({ "code": 0, "data": { "card_visible": true, "biz_date": "2026-11-30", "claim_status": "claimed" } })),
            "2026-12-01",
        )
        .expect("解析不应失败");
        assert!(matches!(yesterday, CardRead::DayNotTurned(date) if date == "2026-11-30"));

        let claimed = parse_card(
            &reply(json!({
                "code": 0,
                "data": {
                    "card_visible": true,
                    "biz_date": "2026-12-01",
                    "claim_status": "claimed",
                    "claimed_amount": 300,
                    "daily": { "streak": { "current_streak_days": 3 } }
                }
            })),
            "2026-12-01",
        )
        .expect("解析不应失败");
        assert!(matches!(
            claimed,
            CardRead::Claimed {
                credit: Some(300),
                streak: Some(3)
            }
        ));
    }

    #[test]
    fn propagates_auth_and_ban_errors() {
        let auth = parse_card(
            &reply(json!({ "code": 410000, "msg": "用户未登录" })),
            "2026-12-01",
        );
        assert!(auth.is_err());
        assert_eq!(auth.err().map(|error| error.status_code), Some(401));

        let banned = parse_card(
            &reply(json!({ "code": 410004, "msg": "banned" })),
            "2026-12-01",
        );
        assert!(banned.is_err());
        assert_eq!(banned.err().map(|error| error.status_code), Some(403));
    }

    #[test]
    fn maps_refusal_codes_honestly() {
        assert!(matches!(
            map_refusal(CODE_NOT_ELIGIBLE, "未命中活动", "领取"),
            CardPart::Ineligible { .. }
        ));
        assert!(matches!(
            map_refusal(CODE_PROCESSING, "", "领取"),
            CardPart::Pending { .. }
        ));
        assert!(matches!(
            map_refusal(CODE_ALREADY_CLAIMED, "", "领取"),
            CardPart::Done { .. }
        ));
    }

    #[test]
    fn rejects_malformed_business_days() {
        assert!(valid_iso_day("2026-12-01"));
        assert!(!valid_iso_day("2026-12-1"));
        assert!(!valid_iso_day("2026/12/01"));
        assert!(!valid_iso_day("20261201x"));
        assert!(!valid_iso_day(""));
    }

    #[test]
    fn positive_points_treats_zero_as_absent() {
        assert_eq!(positive_points(&json!(0)), None);
        assert_eq!(positive_points(&json!(-5)), None);
        assert_eq!(positive_points(&json!(300)), Some(300));
        assert_eq!(positive_points(&json!("300")), Some(300));
        assert_eq!(positive_points(&json!(299.6)), Some(300));
        assert_eq!(positive_points(&Value::Null), None);
    }

    #[test]
    fn account_key_prefers_record_id() {
        let record = json!({ "id": "user-42" });
        assert_eq!(account_key(Some(&record), "ignored"), "user-42");
        assert_eq!(account_key(None, "given"), "given");
        assert_eq!(account_key(None, ""), "default");
        assert_eq!(account_key(Some(&json!({})), "  "), "default");
    }
}
