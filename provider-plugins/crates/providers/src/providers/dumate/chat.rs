//! 百度搭子的模型调用：**OpenAI 兼容**，网关可以直接发流。
//!
//! ── 为什么这家最简单 ────────────────────────────────────────
//! 对话端点是标准的 `POST /chat/completions`（OpenAI 形状），SSE 也是标准
//! `choices[].delta` + `[DONE]`。所以插件只负责两件事：
//!   1. 把 model 前缀去掉（`dumate/model-text` → `model-text`）；
//!   2. 把 Cookie 换来的 gateway token 放进 `Authorization`。
//! 帧解析、工具调用合并、用量记账全部交给网关的 `UpstreamKind::Chat`。
//!
//! ── 安全边界 ────────────────────────────────────────────────
//! 对话面只带 `Authorization: Bearer`，**不带 Cookie**：账号凭据（BDUSS /
//! STOKEN）不该发到业务域名上。参考实现同样只把 token 给 gateway。
//!
//! ── 硬约束 ──────────────────────────────────────────────────
//! release 是 `panic=abort`：本文件零 unwrap/expect/panic。

use agent2api_provider_protocol as proto;
use agent2api_provider_sdk::ChatPlan;
use serde_json::Value;

use crate::errors::GatewayError;

use super::accounts;
use super::models;

/// 组装一次对话请求。
pub fn build(token: &str, body: &Value) -> Result<ChatPlan, GatewayError> {
    if token.trim().is_empty() {
        return Err(GatewayError::with_status(
            401,
            "百度搭子缺少 gateway token，请刷新账号或重新登录",
        ));
    }
    let requested = body
        .get("model")
        .and_then(Value::as_str)
        .map(str::trim)
        .unwrap_or("");
    if requested.is_empty() {
        return Err(GatewayError::with_status(
            400,
            "百度搭子请求缺少 model 字段（可用 model-text 智能路由）",
        ));
    }
    let mut payload = body.clone();
    if let Some(object) = payload.as_object_mut() {
        object.insert(
            "model".to_string(),
            Value::String(models::upstream_model_id(requested)),
        );
    }
    Ok(ChatPlan {
        url: format!("{}{}", accounts::GATEWAY_BASE, accounts::CHAT_PATH),
        headers: accounts::chat_headers(token),
        body: payload,
        upstream: proto::UpstreamKind::Chat,
    })
}
