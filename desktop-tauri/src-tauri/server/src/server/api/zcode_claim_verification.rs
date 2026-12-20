//! 领取验证的账号管理入口；WASM 仅使用宿主绑定的短通道，旧原生保持受控兼容。
use axum::body::Bytes;
use axum::extract::State;
use axum::response::Response;
use serde_json::{json, Value};

use crate::server::core::plugin_host::{self, wasm::verification as bridge};
use crate::server::core::providers::{adapter, zcode};
use crate::server::errors::management_error;
use crate::server::http::{ok_json, parse_body};
use crate::server::ServerState;

fn unsupported() -> Response { ok_json(json!({ "supported": false, "active": false, "task": null })) }

/// 每日领取（`raccoon`）走的是「领取验证」这条独立通道，不经过签到任务，
/// 所以这里必须自己把「今日已签」写进账本 —— 否则上游确实入账了，签到中心
/// 刷新后仍显示「待签」，界面与事实分叉。
///
/// 只对 `raccoon` 生效：`zcode` 的领取验证是「领套餐」，不是每日签到，
/// 给它写 `dailyCheckin` 会把套餐领取错标成当天已签。
///
/// 口径与签到任务一致（见 `plugin_host/rpc.rs` 的同名构造）：`completed` 必须
/// 与 `status` 同为成功态，且 `completedCount == totalCount > 0` +
/// `sourcesComplete`，否则 `checkin_state::apply` 会直接拒收。
fn record_daily_claim(
    store: &crate::server::core::account_store::AccountStore,
    provider: &str,
    account: &str,
    value: &mut Value,
) {
    if provider != "raccoon" || account.is_empty() { return; }
    let Some(result) = value.get("result").filter(|result| result.is_object()) else { return; };
    let success = result.get("success").and_then(Value::as_bool) == Some(true)
        || result.get("alreadyCompleted").and_then(Value::as_bool) == Some(true);
    if !success { return; }
    let message = result.get("msg").and_then(Value::as_str).map(str::trim)
        .filter(|text| !text.is_empty()).unwrap_or("已领取").to_string();
    let daily = json!({
        "at": crate::server::logging::now_ms(),
        "completed": true, "completedCount": 1, "totalCount": 1,
        "sourcesComplete": true, "status": "claimed", "message": message,
    });
    if let Err(error) = store.plugin_set_ledger(account, "dailyCheckin", &daily) {
        crate::server::logging::verbose("[Claim]", &format!("今日领取状态未能落盘：{error}"));
    }
    // 签到中心「签到记录」也要补这一行 —— 兑奖走的是这条独立通道，
    // 不经过 `run_checkin`，不补的话台账里只留着签到任务那条「需要人工验证」，
    // 用户看到的是「明明成功了却显示没领」（§201）。
    let name = store
        .public_account_snapshot(account)
        .and_then(|snapshot| snapshot.get("displayName").and_then(Value::as_str).map(str::to_string))
        .unwrap_or_default();
    crate::server::core::checkin_records::record_claim_verification(provider, account, &name, result);
    if let Some(object) = value.as_object_mut() {
        object.insert("dailyCheckin".to_string(), daily);
    }
}

pub async fn verification(State(state): State<ServerState>, body: Bytes) -> Response {
    if body.len() > bridge::MAX_MESSAGE { return management_error(413, "领取验证请求超过大小限制"); }
    let mut payload = match parse_body(&body) {
        Ok(value) if value.is_object() => value,
        Ok(_) => return management_error(400, "请求体必须是 JSON 对象"),
        Err(error) => return management_error(400, error.message),
    };
    let complete = match payload.get("action").and_then(Value::as_str) {
        Some("pending") => return ok_json(json!({ "targets": bridge::waiting_targets() })),
        Some("poll") => false,
        Some("complete") => true,
        _ => return management_error(400, "领取验证操作无效"),
    };
    let account = payload["accountId"].as_str().unwrap_or("").to_string();
    let supplied_provider = payload["provider"].as_str().unwrap_or("").to_string();
    let provider = if account.is_empty() {
        if complete || payload.get("accountId").is_some() || payload.get("provider").is_some() {
            return management_error(400, "领取验证必须明确所属账号与提供商");
        }
        if !bridge::legacy_global_allowed() { return management_error(400, "WASM 领取验证不能使用旧空账号轮询"); }
        let Some(provider) = zcode::region::Region::ALL.into_iter().map(|region| region.provider_id())
            .find(|provider| bridge::legacy_native(provider)) else { return unsupported(); };
        provider.to_string()
    } else if !supplied_provider.is_empty() {
        let allowed = zcode::region::Region::from_provider_id(&supplied_provider).is_some()
            || plugin_host::wasm::has_capability(&supplied_provider, bridge::CLAIM_CAPABILITY)
            // 原生插件（非 script、无 wasm）：能力由 `native_claim` 在插件侧
            // 用 `claim.verification.capabilities` 确认，这里只放行到那一步。
            // 不放行的话，小浣熊这类原生家的滑块永远送不进插件。
            || bridge::legacy_native(&supplied_provider);
        if !allowed {
            return if complete {
                management_error(400, "领取验证提供商无效")
            } else {
                unsupported()
            };
        }
        supplied_provider
    } else {
        // 只有确实属于旧原生的完整旧回传允许省略 provider；WASM 后续仍强制检查。
        if payload.get("provider").is_some() || payload.get("configId").is_some() {
            return management_error(400, "领取验证包含不完整的账号配置绑定");
        }
        let Some(provider) = state.store().account_provider_of(&account) else { return management_error(404, "领取账号已不存在"); };
        // 只要该账号所属的 provider 是能走领取验证桥的家（wasm 能力，或原生
        // 非 script）就允许按账号反查 —— 不再要求它一定是 zcode 的 region。
        // 界面回传时本来就会带 provider，这条只是兼容省略 provider 的老调用。
        let resolvable = bridge::legacy_native(&provider)
            || plugin_host::wasm::has_capability(&provider, bridge::CLAIM_CAPABILITY);
        if !resolvable {
            return management_error(400, "WASM 领取验证缺少 provider");
        }
        provider
    };
    let wasm = plugin_host::wasm::owns(&provider);
    if !wasm {
        if !bridge::legacy_native(&provider) { return unsupported(); }
        if !account.is_empty() {
            if !complete && payload["provider"].as_str().is_none_or(|provider| provider.is_empty()) {
                return management_error(400, "定向领取轮询必须明确提供商");
            }
            if let Err((status, message)) = super::zcode_captcha::account_provider(&state, &account, Some(&provider)) {
                return management_error(status, message);
            }
        }
        if payload.get("configId").is_some() { return management_error(400, "旧原生领取验证不接受部分新配置绑定"); }
    }
    let Some(adapter) = adapter::adapter_by_id(&provider) else { return unsupported(); };
    if let Some(fields) = payload.as_object_mut() { fields.remove("action"); }
    match adapter.claim_verification_action(state.store(), &account, complete, &payload).await {
        Ok(mut value) => {
            // 兑奖成功 = 今天确实领到了，状态必须跟着变，不能只回一句成功文案
            if complete { record_daily_claim(state.store(), &provider, &account, &mut value); }
            ok_json(value)
        }
        Err(error) if !complete && error.status_code == 501 => unsupported(),
        Err(error) => management_error(error.status_code, error.message),
    }
}
