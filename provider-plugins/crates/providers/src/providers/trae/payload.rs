//! Trae 聊天请求体：**新通道 `create_agent_task`** 的任务信封。
//!
//! ── 为什么不是旧的 `llm_utils_chat` 白名单信封 ────────────────
//! 旧通道自 2026-12 起恒回 `event: error` + `code:4011`（文案写「请求超出限流」，
//! 实际是通道级拒绝：换 token / 换 function / 换模型名 / 换 host 都不变，
//! 2026-12-22 复测仍然如此）。官方客户端 3.4.42 的抓包里也已经**没有**这个
//! 端点 —— 聊天改走 `workflow/start` + `chat_sessions/{id}/messages` +
//! `solo_hub` 轮询。
//!
//! 新通道 `create_agent_task` 是同一条 SOLO agent 链路的服务端直调形态：
//! 同一账号、同一模型实测 200 出流、`token_usage` 正常、多轮与 system prompt
//! 都生效。2026-12-22 的实测结论（照抄，不做推断）：
//!
//! * `function` 字段上游**不看**（填一个不存在的值照样 200）—— 这里照旧填
//!   目录路由的 function，只为排障时日志里有个人类能读的字段；
//! * `model_name` 是**物理模型名**（`X__dev` / `X__max` 档位），
//!   `config_name` 是目录里的配置名，两者取自同一条目录路由；
//!   **两者都要对**：不给 `model_name` → HTTP 400；给了 config_name
//!   （没有档位后缀）→ 4001 "model config is empty for model name"；
//!   `config_name` 错 → 4001 "config item is empty"；
//! * 历史靠 `missing_history` 传：一段 **JSON 字符串**，内含 `raw_messages`
//!   （`role` + `content[]`）、`raw_user_input` 与 `mode: "FunctionCall"`；
//! * 内容块只认 `text` 与 `image_url` 两种（`type:"image"` 会被上游 4001 拒）；
//! * 客户端自己传的 `tools` 上游**不采纳**（顶层与 `user_message_context`
//!   两个位置都试过，模型照旧用自己的内置工具集），所以带 tools 的请求
//!   剔除声明并留痕，不装作支持（报 400 会让 agentic 客户端全灭）。
//!   模型仍会在**正文里按 DSML 方言**写出工具调用（标记见 `dsml.rs` 的
//!   `CALLS_OPEN`），
//!   由 `stream.rs` / `dsml.rs` 拆回 OpenAI `tool_calls`；客户端执行后回传的
//!   `assistant.tool_calls` 与 `role:"tool"` 消息在下面历史转换里要保住 ——
//!   否则下一轮模型看不到自己调过什么（`tool_calls` 用上游 protojson 的
//!   `function_call` 形，实测 2026-12-22）。
//!
//! ── 为什么 `conversation_id` 稳定、`session_id` 每轮换 ──────────
//! 与官方客户端同形：`conversation_id` 是「一次对话」，`session_id` 是
//! 「一轮消息」（真实抓包里 `session_id == message_id`）。网关每次都把完整
//! 历史塞进 `missing_history`，所以上游不需要记住我们 —— 稳定的是会话身份，
//! 每轮变的是消息身份。

use serde_json::{json, Value};

use super::catalog::Route;
use super::models::legacy_target;
use crate::errors::GatewayError;

/// 上游按 `(agent_type, config_name)` 组合查配置表（实测 2026-12-22）。
///
/// 每个 chat function（`chat_v3` / `solo_agent` / `solo_coder` …）各有自己的
/// config 表：只在 `chat_v3` 下的模型（如 `deepseek-v4.1-flash-1214`）若传
/// `agent_type: "solo_agent"`，上游直接回 `4001 config item is empty for
/// config opt: {"Function":"solo_agent","ConfigName":...}`（回显的 `Function`
/// 取自 `agent_type`，不是顶层 `function` 字段）。所以 `agent_type` / `agent_id`
/// 必须跟路由真实所属的 function 一致；拿不准时回落 `PRIMARY_FUNCTION`。
fn agent_type(route: &Route) -> &str {
    let function = route.function.trim();
    if function.is_empty() {
        PRIMARY_FUNCTION
    } else {
        function
    }
}

/// agent 版本（新通道是 v3 形态）。
const AGENT_VERSION: &str = "v3";
/// 插件渠道标记（与官方客户端一致）。
const PLUGIN_CHANNEL: &str = "icube-ai";
/// IDE 版本号（上游按它选流程）。
const IDE_VERSION: &str = "1.107.1";
/// mode_type：2 = 普通对话。
const MODE_TYPE: i64 = 2;
/// 目录里没有窗口读数时的兜底上下文长度。
const DEFAULT_PROMPT_WINDOW: i64 = 200_000;
/// 客户端没给思考档位时的默认档（上游认 `high`）。
const DEFAULT_EFFORT: &str = "high";

/// 无目录路由时只使用既有兼容通道，不为未知模型猜物理模型名。
pub const DEFAULT_CONFIG_NAME: &str = "glm-5.2";

/// 兜底通道名。上游不看 `function`，这里只是让日志里有个可读字段。
pub const PRIMARY_FUNCTION: &str = "chat_v3";

/// 只在目录查不到请求名时用于兜底：剥掉历史 `<id>-solo` / `<id>-solo-max` 后缀，
/// 不拆含 / 的上游 config，也不剥裸模型的 `-max`（那是上游真名的一部分）。
pub fn sanitize_model_name(model: &str) -> String {
    let name = model.trim();
    legacy_target(name)
        .map(|(base, _)| base.to_string())
        .unwrap_or_else(|| name.to_string())
}

pub fn is_max_variant(model: &str) -> bool {
    legacy_target(model.trim()).is_some_and(|(_, is_max)| is_max)
}

/// 24 位小写 hex：上游的 `conversation_id` / `session_id` / `history_id`
/// 都是这个长度（实测 24 位 hex 即可）。
fn hex24() -> String {
    let full = crate::ids::hex_32();
    full.chars().take(24).collect()
}

/// 会话身份：同一个客户端会话 → 同一个上游 `conversation_id`。
fn conversation_id(session: &str) -> String {
    use sha2::{Digest, Sha256};
    let digest = format!("{:x}", Sha256::digest(session.trim().as_bytes()));
    digest.chars().take(24).collect()
}

/// epoch 秒 → `YYYY-MM-DD`（UTC）。上游只在 `user_message_date` 里看个日期，
/// 差一天不影响内容，但格式要对。
fn date_string(epoch_seconds: i64) -> String {
    let days = epoch_seconds.div_euclid(86_400);
    let (year, month, day) = civil_from_days(days);
    format!("{year:04}-{month:02}-{day:02}")
}

/// Howard Hinnant 的 `civil_from_days`（UTC）。
fn civil_from_days(days: i64) -> (i64, u32, u32) {
    let shifted = days + 719_468;
    let era = if shifted >= 0 {
        shifted
    } else {
        shifted - 146_096
    } / 146_097;
    let day_of_era = (shifted - era * 146_097) as i64;
    let year_of_era =
        (day_of_era - day_of_era / 1_460 + day_of_era / 36_524 - day_of_era / 146_096) / 365;
    let year = year_of_era + era * 400;
    let day_of_year = day_of_era - (365 * year_of_era + year_of_era / 4 - year_of_era / 100);
    let month_prime = (5 * day_of_year + 2) / 153;
    let day = (day_of_year - (153 * month_prime + 2) / 5 + 1) as u32;
    let month = if month_prime < 10 {
        month_prime + 3
    } else {
        month_prime - 9
    } as u32;
    (year + i64::from(month <= 2), month, day)
}

/// 目录路由没带物理名时的兜底推导：`config_name` + `__dev`。
///
/// ── 这个推导**不是**普遍规律 ─────────────────────────────────
/// 目录 492 条 config 里只有 354 条的 dev 档物理名正好是 `config_name__dev`；
/// 其余 138 条是别名（`glm-5.2_advisor_doubao` → `glm-5.2__dev`、
/// `qwen3-coder` → `openai_qwen3-coder-plus__dev`、custom_model 一族 →
/// `custom_model_placeholder__dev`）。所以这个推导只在**目录没刷出来**、
/// 路由没带物理名时用：命中不命中交给上游判（不命中就是 4001，路由回退
/// 耗尽后报错）。目录正常时路由一定带真实物理名，走不到这里。
fn derive_model_name(config_name: &str) -> String {
    let name = config_name.trim();
    if name.is_empty() {
        return String::new();
    }
    // 已经是物理名（带档位后缀）就原样用，别再叠一层。
    if name.contains("__") {
        return name.to_string();
    }
    format!("{name}__dev")
}

/// 一条上游历史消息（`raw_messages` 的元素）。
///
/// `tool_calls` 只在 assistant 消息上非空（见 [`upstream_tool_calls`]）；
/// 其它消息沿用 `[]`（与抓包里官方客户端的形状一致）。
fn raw_message(
    role: &str,
    content: Vec<Value>,
    tool_call_id: Option<&str>,
    tool_calls: Vec<Value>,
) -> Value {
    json!({
        "role": role,
        "content": content,
        "name": Value::Null,
        "tool_call_id": tool_call_id.map(|id| json!(id)).unwrap_or(Value::Null),
        "tool_calls": tool_calls,
        "extra_info": Value::Null,
    })
}

/// OpenAI `assistant.tool_calls` → 上游 `LLMRawMessage.tool_calls` 的 protojson 形态。
///
/// ── 为什么是 `function_call` 而不是 OpenAI 的 `function` ─────────
/// 上游是 protobuf（`idecopilot.LLMRawMessage` 字段 5 `ToolCalls`），元素
/// `ToolCall` 的字段 4 是 `FunctionCall{name, arguments}`。2026-12-22 实测：
/// 原样传 OpenAI 的 `"function":{...}` 会被当未知字段忽略 → 上游报
/// `3003 ... required field Name is not set`；换成
/// `{"id": …, "function_call":{"name": …, "arguments": "<JSON 串>"}}`
/// 后 200，且模型正确引用了工具结果（探针 p17 变体 E）。
/// `arguments` 必须是字符串：OpenAI 本来就是字符串，非字符串时兜底序列化。
fn upstream_tool_calls(value: Option<&Value>) -> Vec<Value> {
    let Some(Value::Array(calls)) = value else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for call in calls {
        let function = call.get("function");
        let Some(name) = function
            .and_then(|function| function.get("name"))
            .or_else(|| call.get("name"))
            .and_then(Value::as_str)
            .filter(|name| !name.is_empty())
        else {
            continue;
        };
        let arguments = function
            .and_then(|function| function.get("arguments"))
            .or_else(|| call.get("arguments"))
            .cloned()
            .unwrap_or_else(|| json!("{}"));
        let arguments = match arguments {
            Value::String(text) => text,
            other => other.to_string(),
        };
        let mut entry = serde_json::Map::new();
        if let Some(id) = call
            .get("id")
            .and_then(Value::as_str)
            .filter(|id| !id.is_empty())
        {
            entry.insert("id".to_string(), json!(id));
        }
        entry.insert(
            "function_call".to_string(),
            json!({"name": name, "arguments": arguments}),
        );
        out.push(Value::Object(entry));
    }
    out
}

/// 一个文本内容块（上游 raw 消息里的形状）。
fn text_block(text: &str) -> Value {
    json!({
        "type": "text",
        "text": text,
        "image_url": Value::Null,
        "cache_control": Value::Null,
        "video_url": Value::Null,
        "tool_name": Value::Null,
    })
}

/// 一个图片内容块。上游只认 `type:"image_url"`（`type:"image"` 会 4001）。
fn image_block(url: &str) -> Value {
    json!({
        "type": "image_url",
        "image_url": {"url": url},
    })
}

/// 把一条 OpenAI 风格消息的内容转成上游的内容块数组。
fn content_blocks(content: Option<&Value>) -> Vec<Value> {
    match content {
        Some(Value::String(text)) => {
            if text.is_empty() {
                Vec::new()
            } else {
                vec![text_block(text)]
            }
        }
        Some(Value::Array(parts)) => {
            let mut blocks = Vec::new();
            for part in parts {
                let Some(kind) = part.get("type").and_then(Value::as_str) else {
                    continue;
                };
                match kind {
                    "text" | "input_text" => {
                        if let Some(text) = part.get("text").and_then(Value::as_str) {
                            if !text.is_empty() {
                                blocks.push(text_block(text));
                            }
                        }
                    }
                    "image_url" | "input_image" => {
                        let url = part
                            .get("image_url")
                            .and_then(|value| value.get("url"))
                            .and_then(Value::as_str)
                            .or_else(|| part.get("image_url").and_then(Value::as_str))
                            .or_else(|| part.get("url").and_then(Value::as_str));
                        if let Some(url) = url.filter(|url| !url.is_empty()) {
                            blocks.push(image_block(url));
                        }
                    }
                    _ => {}
                }
            }
            blocks
        }
        _ => Vec::new(),
    }
}

/// OpenAI 角色 → 上游角色。`developer` 与 `system` 同义，都当 system。
fn upstream_role(role: &str) -> &str {
    match role {
        "system" | "developer" => "system",
        "user" => "user",
        "assistant" => "assistant",
        "tool" | "function" => "tool",
        _ => "user",
    }
}

/// 出站信封 + 降级留痕。
///
/// ── 为什么是「剔除 + 留痕」而不是直接 400 ─────────────────────
/// 上游不采纳客户端自定义的 `tools`（顶层与 `user_message_context` 两个位置
/// 都实测无效，2026-12-22）。但 agentic 客户端（WorkBuddy / Claude Code 这类）
/// 几乎一定会带 `tools` —— 直接 400 会让本家在它们面前完全不可用。
/// 所以按仓库既有范式（`anthropic/native_tool.rs` 的 `Downgrade`）剔除声明、
/// 留一句可读的原因交给调用方写日志：**能力缺失是可见的，请求本身还能跑完**。
#[derive(Debug)]
pub struct Prepared {
    /// 实际发往上游的请求体。
    pub body: Value,
    /// 被剔除的能力与原因（没有就是 None）。
    pub downgrade: Option<String>,
}

/// 构造新通道的出站信封。
pub fn prepare_body(
    source: &Value,
    route: &Route,
    session: &str,
    uid: &str,
) -> Result<Prepared, GatewayError> {
    let Value::Object(body) = source else {
        return Err(GatewayError::with_status(
            400,
            "Trae 请求体必须是 JSON 对象",
        ));
    };
    let messages = body
        .get("messages")
        .and_then(Value::as_array)
        .filter(|messages| !messages.is_empty())
        .ok_or_else(|| {
            GatewayError::with_status(400, "Trae 请求必须包含非空 messages 数组")
        })?;
    // 客户端自定义工具：上游不采纳（实测顶层与 `user_message_context` 两种
    // 位置都无效，模型照旧用自己的内置工具集）。这里**剔除**而不是报错 ——
    // agentic 客户端必然带 `tools`，报 400 等于把本家在这些客户端前全灭。
    // 剔除的事实写进 `downgrade`，由调用方留痕，不做静默降级。
    let downgrade = body
        .get("tools")
        .and_then(Value::as_array)
        .filter(|tools| !tools.is_empty())
        .map(|tools| {
            format!(
                "⚠ 剔除客户端自定义工具声明 {} 条：Trae 新通道只认上游自己的内置工具集，客户端传入的 tools 会被上游忽略（实测 2026-12-22：顶层与 user_message_context 两种位置均无效）",
                tools.len()
            )
        });

    let mut raw_messages: Vec<Value> = Vec::new();
    let mut last_user_text = String::new();
    let mut last_text = String::new();
    for message in messages {
        let role = message
            .get("role")
            .and_then(Value::as_str)
            .unwrap_or_default();
        let upstream = upstream_role(role);
        let blocks = content_blocks(message.get("content"));
        let tool_calls = if upstream == "assistant" {
            upstream_tool_calls(message.get("tool_calls"))
        } else {
            Vec::new()
        };
        // assistant 的 tool_calls 消息常把 `content` 置空（OpenAI 流式收尾即如此）：
        // 不能因为 blocks 为空就把整条消息丢掉，否则下一轮模型看不到自己调过什么。
        if blocks.is_empty() && tool_calls.is_empty() {
            continue;
        }
        let joined = blocks
            .iter()
            .filter_map(|block| block.get("text").and_then(Value::as_str))
            .collect::<Vec<_>>()
            .join("");
        if !joined.is_empty() {
            last_text = joined.clone();
        }
        if upstream == "user" && !joined.is_empty() {
            last_user_text = joined.clone();
        }
        let tool_call_id = message
            .get("tool_call_id")
            .and_then(Value::as_str)
            .filter(|id| !id.is_empty());
        raw_messages.push(raw_message(upstream, blocks, tool_call_id, tool_calls));
    }
    if raw_messages.is_empty() {
        return Err(GatewayError::with_status(
            400,
            "Trae 请求的消息没有可发送的文本内容",
        ));
    }
    // 最后一轮的用户输入：优先最后一条 user；没有 user 就用最后一条有文本的消息。
    let user_input = if last_user_text.is_empty() {
        last_text
    } else {
        last_user_text
    };
    if user_input.is_empty() {
        return Err(GatewayError::with_status(
            400,
            "Trae 请求没有可用的用户输入",
        ));
    }

    let now = crate::logging::now_ms() / 1000;
    let conversation = conversation_id(session);
    let message_id = hex24();
    let history_id = hex24();
    let history_messages = serde_json::to_string(&json!({
        "raw_messages": raw_messages,
        "raw_user_input": user_input,
        "mode": "FunctionCall",
        "agent_mode": "default",
        "user_message_date": date_string(now),
    }))
    .map_err(|error| {
        GatewayError::with_status(500, format!("Trae 历史序列化失败：{error}"))
    })?;

    let history = json!({
        "history_id": history_id,
        "conversation_id": conversation,
        "session_id": message_id,
        "task_id": super::oauth::uuid_v4().map_err(GatewayError::new)?,
        "agent_run_id": super::oauth::uuid_v4().map_err(GatewayError::new)?,
        "messages": history_messages,
        "token_usage": 0,
        "summary": "",
        "created_at": now,
        "updated_at": now,
        "source": "user_input",
        "agent_type": agent_type(route),
        "item_summary": "",
        "item_token_usage": 0,
        "history_source": "server",
        "summarized_above": false,
        "micro_compacted": false,
        "update_history_id": message_id,
        "parent_run_id": "",
        "micro_compact_strategy": "",
        "extra_info": "{}",
        "is_deleted": false,
        "user_id": uid,
    });

    // 上游的 `model_name` 必须是**物理名**（`X__dev` / `X__max`）—— 实测
    // 2026-12-22：不给 → HTTP 400；给 config_name（没有档位后缀）→ 4001
    // "model config is empty for model name"；给乱填的 → 同样 4001。
    // 所以目录路由带物理名时照用；没带（目录没刷出来）才按后缀推导。
    let model_name = route
        .model_name
        .clone()
        .filter(|name| !name.is_empty())
        .unwrap_or_else(|| derive_model_name(&route.config_name));
    let window = route.max_window.unwrap_or(DEFAULT_PROMPT_WINDOW);
    let effort = body
        .get("reasoning_effort")
        .and_then(Value::as_str)
        .or_else(|| {
            body.get("reasoning")
                .and_then(|value| value.get("effort"))
                .and_then(Value::as_str)
        })
        .and_then(|effort| route.reasoning_effort(effort))
        .unwrap_or(DEFAULT_EFFORT)
        .to_string();

    let model_info = json!({
        "provider": "",
        "config_source": 1,
        "is_preset": true,
        "config_name": route.config_name,
        "model_name": model_name,
        "display_model_name": route.config_name,
        "use_remote_service": true,
        "multimodal": true,
        "prompt_max_tokens": window,
        "reasoning_effort_level": effort,
        "ak": "",
        "base_url": "",
    });

    Ok(Prepared {
        body: json!({
            "conversation_id": conversation,
            "session_id": message_id,
            "user_id": uid,
            "device_id": uid,
            "ide_version": IDE_VERSION,
            "agent_type": agent_type(route),
            "agent_id": agent_type(route),
            "mode_type": MODE_TYPE,
            "model_name": model_name,
            "config_name": route.config_name,
            "plugin_channel": PLUGIN_CHANNEL,
            "agent_version": AGENT_VERSION,
            "is_remote_req": true,
            "access_type": 0,
            "config_source": 1,
            "is_custom_model": false,
            "provider": "",
            "function": route.function,
            "reasoning_effort": effort,
            "user_input": {
                "id": message_id,
                "query": [{"type": "text", "data": {"content": user_input}}],
            },
            "user_message_context": {"model_info": model_info},
            "missing_history": [history],
            "history_id_list": [history_id],
            "history_message_limit": raw_messages.len().max(1),
        }),
        downgrade,
    })
}

#[cfg(test)]
mod agent_task_tests {
    use super::*;

    fn route() -> Route {
        Route {
            config_name: "deepseek-v4.1-flash".to_string(),
            function: "chat_v3".to_string(),
            model_name: Some("deepseek-v4.1-flash__dev".to_string()),
            max_tokens: Some(32_000),
            max_window: Some(200_000),
            reasoning: vec!["low".to_string(), "high".to_string()],
        }
    }

    fn history_of(body: &Value) -> Value {
        let raw = body["missing_history"][0]["messages"]
            .as_str()
            .unwrap_or_default()
            .to_string();
        serde_json::from_str(&raw).expect("历史应是 JSON 字符串")
    }

    /// 取信封本体（测试里只关心 body）。
    fn prepare(source: &Value, session: &str, uid: &str) -> Value {
        prepare_body(source, &route(), session, uid)
            .expect("应能构造信封")
            .body
    }

    #[test]
    fn body_carries_task_envelope() {
        let source = json!({"messages": [{"role": "user", "content": "Say OK."}]});
        let body = prepare(&source, "session-1", "2825107465835248");
        assert_eq!(body["config_name"], json!("deepseek-v4.1-flash"));
        assert_eq!(body["model_name"], json!("deepseek-v4.1-flash__dev"));
        assert_eq!(body["user_id"], json!("2825107465835248"));
        assert_eq!(body["function"], json!("chat_v3"));
        // 夹具路由的 function 是 chat_v3：agent_type / agent_id 必须跟着它，
        // 不能写死 solo_agent（上游按 (agent_type, config_name) 查表）。
        assert_eq!(body["agent_type"], json!("chat_v3"));
        assert_eq!(body["agent_id"], json!("chat_v3"));
        assert_eq!(body["missing_history"][0]["agent_type"], json!("chat_v3"));
        assert_eq!(body["missing_history"][0]["source"], json!("user_input"));
        let messages = history_of(&body);
        assert_eq!(messages["mode"], json!("FunctionCall"));
        assert_eq!(messages["raw_messages"][0]["role"], json!("user"));
        assert_eq!(
            messages["raw_messages"][0]["content"][0]["text"],
            json!("Say OK.")
        );
        assert_eq!(messages["raw_user_input"], json!("Say OK."));
    }

    #[test]
    fn agent_type_follows_route_function() {
        // 上游按 (agent_type, config_name) 组合查配置表：只在 chat_v3 下的
        // 模型（如 deepseek-v4.1-flash-1214）传 solo_agent 会 4001。
        let source = json!({"messages": [{"role": "user", "content": "hi"}]});
        let mut chat = route();
        chat.config_name = "deepseek-v4.1-flash-1214".to_string();
        chat.function = "chat_v3".to_string();
        let body = prepare_body(&source, &chat, "s", "42")
            .expect("应能构造信封")
            .body;
        assert_eq!(body["agent_type"], json!("chat_v3"));
        assert_eq!(body["agent_id"], json!("chat_v3"));
        assert_eq!(body["missing_history"][0]["agent_type"], json!("chat_v3"));

        // 其它通道（solo_agent / solo_coder / solo_agent_lite …）同样走
        // 路由自己的 function，不再统一写死 solo_agent。
        for function in ["solo_agent", "solo_coder", "solo_agent_lite", "chat_v3"] {
            let mut routed = route();
            routed.function = function.to_string();
            let body = prepare_body(&source, &routed, "s", "42")
                .expect("应能构造信封")
                .body;
            assert_eq!(body["agent_type"], json!(function), "function={function}");
            assert_eq!(body["agent_id"], json!(function), "function={function}");
            assert_eq!(
                body["missing_history"][0]["agent_type"],
                json!(function),
                "function={function}"
            );
        }

        // function 为空（手工构造的兜底路由）时回落 PRIMARY_FUNCTION，不发空串。
        let mut empty = route();
        empty.function = "  ".to_string();
        let body = prepare_body(&source, &empty, "s", "42")
            .expect("应能构造信封")
            .body;
        assert_eq!(body["agent_type"], json!(PRIMARY_FUNCTION));
        assert_eq!(body["agent_id"], json!(PRIMARY_FUNCTION));
    }

    #[test]
    fn conversation_id_is_stable_per_session() {
        let source = json!({"messages": [{"role": "user", "content": "hi"}]});
        let first = prepare(&source, "session-x", "42");
        let second = prepare(&source, "session-x", "42");
        let other = prepare(&source, "session-y", "42");
        assert_eq!(first["conversation_id"], second["conversation_id"]);
        assert_ne!(first["conversation_id"], other["conversation_id"]);
        // `session_id` 是「一轮消息」，每轮换。
        assert_ne!(first["session_id"], second["session_id"]);
    }

    #[test]
    fn system_and_history_are_kept_in_order() {
        let source = json!({"messages": [
            {"role": "system", "content": "You are a pirate."},
            {"role": "user", "content": "My name is Alice."},
            {"role": "assistant", "content": "Hello Alice!"},
            {"role": "user", "content": "What is my name?"},
        ]});
        let body = prepare(&source, "session-2", "42");
        let messages = history_of(&body);
        let roles: Vec<&str> = messages["raw_messages"]
            .as_array()
            .map(|list| {
                list.iter()
                    .filter_map(|item| item.get("role").and_then(Value::as_str))
                    .collect()
            })
            .unwrap_or_default();
        assert_eq!(roles, vec!["system", "user", "assistant", "user"]);
        assert_eq!(messages["raw_user_input"], json!("What is my name?"));
    }

    #[test]
    fn image_parts_use_image_url_shape() {
        let source = json!({"messages": [{"role": "user", "content": [
            {"type": "text", "text": "describe"},
            {"type": "image_url", "image_url": {"url": "data:image/png;base64,AAAA"}},
        ]}]});
        let body = prepare(&source, "session-3", "42");
        let messages = history_of(&body);
        let parts = messages["raw_messages"][0]["content"]
            .as_array()
            .expect("内容应是数组");
        assert_eq!(parts[0]["type"], json!("text"));
        assert_eq!(parts[1]["type"], json!("image_url"));
        assert_eq!(
            parts[1]["image_url"]["url"],
            json!("data:image/png;base64,AAAA")
        );
    }

    #[test]
    fn tools_are_stripped_and_recorded() {
        let source = json!({
            "messages": [{"role": "user", "content": "hi"}],
            "tools": [{"type": "function", "function": {"name": "x"}}],
        });
        let prepared = prepare_body(&source, &route(), "session-4", "42")
            .expect("带 tools 的请求应能构造（剔除而不是报错）");
        // 剔除的事实要留痕，不做静默降级。
        let note = prepared
            .downgrade
            .as_deref()
            .expect("剔除工具必须留痕");
        assert!(note.contains("tools"), "留痕要说明剔除了工具：{note}");
        // 信封里不能出现 tools（上游不采纳，发过去只是噪声）。
        assert!(prepared.body.get("tools").is_none());
    }

    #[test]
    fn empty_messages_are_rejected() {
        let source = json!({"messages": []});
        let error =
            prepare_body(&source, &route(), "session-5", "42").expect_err("空消息应被拒");
        assert_eq!(error.status_code, 400);
    }

    #[test]
    fn date_string_formats_utc_days() {
        assert_eq!(date_string(0), "1970-01-01");
        assert_eq!(date_string(1_767_225_600), "2026-01-01");
    }

    #[test]
    fn physical_model_name_is_derived_when_route_lacks_it() {
        // 目录路由带物理名时照用。
        let source = json!({"messages": [{"role": "user", "content": "hi"}]});
        let body = prepare(&source, "s", "42");
        assert_eq!(body["model_name"], json!("deepseek-v4.1-flash__dev"));
        // 没带时按 `config_name__dev` 推导；已经是物理名的别再叠一层。
        assert_eq!(
            derive_model_name("deepseek-v4.1-flash"),
            "deepseek-v4.1-flash__dev"
        );
        assert_eq!(derive_model_name("X__max"), "X__max");
        assert_eq!(derive_model_name("  "), "");
    }

    /// 多轮工具循环：assistant 的 tool_calls（content 为 null）与 `role:"tool"`
    /// 结果必须保住，且 tool_calls 用上游 protojson 认的 `function_call` 形态
    /// （实测 2026-12-22，p17 变体 E）。
    #[test]
    fn assistant_tool_calls_and_tool_result_stay_in_history() {
        let source = json!({"messages": [
            {"role": "system", "content": "You are a CLI assistant."},
            {"role": "user", "content": "列出目录"},
            {"role": "assistant", "content": null, "tool_calls": [{
                "id": "call_dsml_1",
                "type": "function",
                "function": {"name": "Bash", "arguments": "{\"command\":\"ls -la\"}"}
            }]},
            {"role": "tool", "tool_call_id": "call_dsml_1", "content": "total 4\n修改清单.md"},
        ]});
        let body = prepare(&source, "session-tools", "42");
        let messages = history_of(&body);
        let raw = messages["raw_messages"]
            .as_array()
            .expect("raw_messages 应为数组");
        // 4 条都要在：assistant 的空 content 消息不能因为 blocks 为空被丢掉。
        assert_eq!(raw.len(), 4, "{raw:?}");
        let assistant = &raw[2];
        assert_eq!(assistant["role"], json!("assistant"));
        let calls = assistant["tool_calls"]
            .as_array()
            .expect("assistant 应带 tool_calls");
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0]["id"], json!("call_dsml_1"));
        // 上游 protojson 的键是 `function_call`（`function` 会被当未知字段忽略 → 3003）。
        assert!(calls[0].get("function").is_none());
        assert_eq!(calls[0]["function_call"]["name"], json!("Bash"));
        let arguments = calls[0]["function_call"]["arguments"]
            .as_str()
            .expect("arguments 应为字符串");
        let parsed: Value = serde_json::from_str(arguments).expect("arguments 应是 JSON 串");
        assert_eq!(parsed["command"], json!("ls -la"));
        let tool = &raw[3];
        assert_eq!(tool["role"], json!("tool"));
        assert_eq!(tool["tool_call_id"], json!("call_dsml_1"));
        assert_eq!(tool["content"][0]["text"], json!("total 4\n修改清单.md"));
        // tool 消息不算 user：最后一轮 user 仍是原始问题。
        assert_eq!(messages["raw_user_input"], json!("列出目录"));
    }
}
