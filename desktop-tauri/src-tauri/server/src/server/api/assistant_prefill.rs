//! 助手预填开关：`GET/PUT /api/assistant-prefill`。
//!
//! ── 这个开关做什么 ──────────────────────────────────────────
//! 开启后转发层在**首轮**对话的 `messages` 尾部追加一条 assistant 锚定消息
//! （「已经开口」的半截回答），把模型从「我不能…」推到「接着写…」。
//! 注入形态与四条闸门（首轮 / 非思考 / 无工具 / 最后一条是 user）见
//! `core::upstream::prefill` 模块头；`send_body` 的 ①.5 层是唯一实施点。
//!
//! ── 为什么是「一个开关 + 一段文本」两个键 ────────────────────
//! 开关是给「想用但不想编词」的人（缺省锚文本够用）；文本是给「要按题型换锚」
//! 的人（比如首模块的代码头）。两者分开，拨开关不会把自定义文本冲掉。
//! 形态与 `/api/developer-role-compat` 一致 —— GET 读、PUT 写、响应体就是新状态。
//!
//! ── 写盘位置 ────────────────────────────────────────────────
//! `config` 的 `assistantPrefill` / `assistantPrefillText` 键（统一库 `kv` 表里的
//! 配置行），**默认开启**（缺失按 true 读，见 `config::load`）。转发层逐请求读
//! 快照，改完下一个请求立即生效，不重启进程。
//!
//! ── 前台没有卡片（用户 2026-12-30 定）──────────────────────
//! 默认开之后它就是个「自动生效」的层，没必要在网关设置页单独占一张卡（与
//! 判拒重试同一处置）。要关或换锚文本走这个接口：`curl -X PUT
//! http://127.0.0.1:3065/api/assistant-prefill -d '{"assistantPrefill":false}'`
//! （挂 protected，要带面板鉴权头）。

use axum::body::Bytes;
use axum::extract::State;
use axum::response::Response;
use serde_json::{json, Value};

use crate::server::config;
use crate::server::errors;
use crate::server::http::{ok_json, parse_body};
use crate::server::logging;
use crate::server::ServerState;

/// GET /api/assistant-prefill —— 当前开关与锚文本
pub async fn get_assistant_prefill(State(_state): State<ServerState>) -> Response {
    ok_json(assistant_prefill_json())
}

/// PUT /api/assistant-prefill —— body `{assistantPrefill?: bool, assistantPrefillText?: string|null}`
///
/// 两个字段都可单独给（至少给一个）；给 `assistantPrefillText: null` 或空串
/// 表示清掉自定义、回落内置缺省锚文本。写配置，下一个请求立即生效。
pub async fn put_assistant_prefill(State(_state): State<ServerState>, body: Bytes) -> Response {
    let payload = match parse_body(&body) {
        Ok(value) => value,
        Err(error) => return errors::management_error(400, error.message),
    };
    let Some(object) = payload.as_object() else {
        return errors::management_error(400, "请求体必须是 JSON 对象");
    };
    let mut touched = false;
    if let Some(value) = object.get(config::KEY_ASSISTANT_PREFILL) {
        let Some(enabled) = value.as_bool() else {
            return errors::management_error(
                400,
                format!("{} 必须是 true 或 false", config::KEY_ASSISTANT_PREFILL),
            );
        };
        if !config::set_assistant_prefill(enabled) {
            logging::log("[Config]", "⚠️  助手预填开关写入失败，本次运行内仍生效");
        }
        touched = true;
    }
    if let Some(value) = object.get(config::KEY_ASSISTANT_PREFILL_TEXT) {
        let text = match value {
            Value::Null => None,
            Value::String(text) => Some(text.clone()),
            _ => {
                return errors::management_error(
                    400,
                    format!("{} 必须是字符串或 null", config::KEY_ASSISTANT_PREFILL_TEXT),
                );
            }
        };
        if !config::set_assistant_prefill_text(text) {
            logging::log("[Config]", "⚠️  助手预填锚文本写入失败，本次运行内仍生效");
        }
        touched = true;
    }
    if !touched {
        return errors::management_error(
            400,
            format!(
                "缺少 {} 或 {}",
                config::KEY_ASSISTANT_PREFILL, config::KEY_ASSISTANT_PREFILL_TEXT
            ),
        );
    }
    let snapshot = config::current();
    logging::log(
        "[Config]",
        if snapshot.assistant_prefill_enabled() {
            "助手预填已开启：首轮对话会在 messages 尾部追加一条 assistant 锚定消息"
        } else {
            "助手预填已关闭：请求体不再追加锚定消息"
        },
    );
    ok_json(assistant_prefill_json())
}

/// 开关状态（GET 与 PUT 共用，前端直接用响应刷新界面）
fn assistant_prefill_json() -> Value {
    let snapshot = config::current();
    json!({
        config::KEY_ASSISTANT_PREFILL: snapshot.assistant_prefill_enabled(),
        config::KEY_ASSISTANT_PREFILL_TEXT: snapshot.assistant_prefill_text_raw().unwrap_or(""),
    })
}
