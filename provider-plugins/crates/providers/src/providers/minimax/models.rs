//! MiniMax 的模型清单：**官方目录优先 + 静态表兜底**。
//!
//! ── 2026-12-15 的重大修正：这里是「有官方目录的」──
//! 本文件原先的结论是「上游没有列模型接口，只能硬编码」，依据是**只找过
//! `agent.minimax.cn` 的 mavis 推理前缀**（`/mavis/api/v1/llm/v1/...`）。
//! 实测推翻了它：Mavis（MiniMax Code）的模型目录在**上一层**，
//!
//! ```text
//!   GET https://agent.minimax.cn/mavis/api/v1/models      ← 公开，免鉴权
//!   → { version, ttlSeconds: 300,
//!       providers: [ { providerId: "minimax", config: {
//!         models: { "<模型id>": { name, limit{context,output}, modalities,
//!                                 reasoning, tool_call, attachment,
//!                                 thinking_config, effort_options, ... } },
//!         model_order: [ ...按官方界面展示顺序... ],
//!         whitelist:   [ ...官方界面真正展示的子集... ] } } ] }
//! ```
//!
//! 它返回的正是 AI SDK 的 provider 配置（`npm: "@ai-sdk/anthropic"`），
//! 带 `ttlSeconds` 说明官方就是设计成「可缓存、可轮询」的动态目录 —— 也就是说
//! 「官方上新 / 下架这边不会跟着变」这个问题**有官方解法**，不必靠猜。
//!
//! 注意鉴权形态是个反直觉的坑：**不带 Authorization 回 200，带无效 Bearer
//! 反而回 401**。所以拉目录时绝不能带上账号令牌（`refresh_uses_account = false`）。
//!
//! ── 兜底静态表怎么来的（2026-12-15 实测，非抄文档）──
//! 用真实账号直接打 `POST /mavis/api/v1/llm/v1/messages`，逐名试出三档：
//!
//! ```text
//!   200  MiniMax-M3.1-Flash / MiniMax-M3.1-Flash-Preview / MiniMax-M3 / M2.7 系
//!   402  MiniMax-M4 / DeepSeek-Flash     ← 认这个名字，但本账号额度不足
//!   400  MiniMax-M4-Highspeed / MiniMax-Internal-Model
//!          invalid params, unknown model '...' (2013)      ← 端点真不认
//! ```
//!
//! `402`（`insufficient balance`）→ `400`（`unknown model`）的顺序至关重要：
//! 上游**先验模型名、后查余额**，所以「402」等于「名字有效」的证明。
//!
//! 据此，官网 `platform.minimax.cn` 列的 6 个语言模型在 mavis 端并非全可用：
//! `MiniMax-M4-Highspeed`（官网写明「仅对按量付费开放」）与
//! `MiniMax-Internal-Model`（内部模型）都不在 mavis 的目录与 whitelist 里。
//!
//! ── 已下线的不再兜底 ────────────────────────────────────────
//! `MiniMax-M2.7` / `MiniMax-M2.7-highspeed` 官网已于 **2026-11-18 正式下线**
//! （mavis 端此刻仍回 200，属于存量兼容入口，随时会没）。兜底表里不留它们：
//! 清单是「给用户选什么」的答案，不是「历史上有什么」的档案。
//!
//! ── 硬约束 ──────────────────────────────────────────────────
//! release 是 `panic=abort`：本文件零 unwrap/expect/panic。

use std::sync::{Mutex, OnceLock};

use agent2api_provider_protocol as proto;
use agent2api_provider_sdk::PluginCtx;
use serde_json::{Map, Value};

use super::endpoints;

/// 自动刷新的进程内 TTL。
///
/// 官方目录自己声明 `ttlSeconds: 300`（5 分钟），但那是**给官方客户端**的轮询
/// 节奏；网关这边没必要跟着这么勤 —— 目录变化是「天」级的，而自动刷新是
/// 「每几分钟被问一次」的。取 10 分钟：既不会漏掉当天的新模型，也不会让一次
/// 会话把同一个公开接口打出几十次。与其余各家的自动路径同档。
const TTL_MS: i64 = 10 * 60 * 1000;

/// 静态兜底表（顺序 = 官方 `model_order` 的顺序，新代在前）。
///
/// ⚠️ 只在**拿不到官方目录**时使用（首次启动且目录接口不可达）。
/// 各字段取自 2026-12-15 实测的官方目录响应，不是抄文档：`context` / `output`
/// 来自 `limit`，`efforts` 来自 `effort_options`，可关思考与否见 `thinking`。
struct Spec {
    /// 上游模型 id（原样转发给 messages 端点）
    id: &'static str,
    /// 展示名
    name: &'static str,
    /// 上下文窗口（token），官方 `limit.context`
    context: i64,
    /// 单次输出上限（token），官方 `limit.output`
    output: i64,
    /// 官方 `effort_options`（空 = 这家没声明档位，网关就不写那两个键）
    efforts: &'static [&'static str],
    /// 官方 `default_effort`
    default_effort: &'static str,
}

const MODELS: &[Spec] = &[
    Spec {
        id: "MiniMax-M4",
        name: "MiniMax M4",
        context: 400_000,
        output: 128_000,
        efforts: &["low", "medium", "high", "xhigh", "max", "default"],
        default_effort: "default",
    },
    Spec {
        id: "DeepSeek-Flash",
        name: "DeepSeek-Flash-1214",
        context: 400_000,
        output: 128_000,
        efforts: &["low", "medium", "high", "xhigh", "max", "default"],
        default_effort: "default",
    },
    Spec {
        id: "MiniMax-M3.1-Flash",
        name: "MiniMax M3.1 Flash",
        context: 512_000,
        output: 128_000,
        efforts: &["default", "low", "medium", "high", "xhigh", "max"],
        default_effort: "default",
    },
    Spec {
        id: "MiniMax-M3",
        name: "MiniMax M3",
        context: 512_000,
        output: 128_000,
        // 官方只给了 thinking 开关（switchable），没给 effort_options
        efforts: &[],
        default_effort: "",
    },
];

/// 一条静态兜底 → 网关认识的记录形态。
fn spec_record(spec: &Spec) -> Value {
    let mut record = Map::new();
    record.insert("id".to_string(), Value::String(spec.id.to_string()));
    record.insert("name".to_string(), Value::String(spec.name.to_string()));
    // M 系列在官方客户端里靠工具调用跑 agent 循环，Anthropic tool_use 实测可用
    record.insert("supportsToolCall".to_string(), Value::Bool(true));
    // M4 / M3.1 / DeepSeek-Flash 都是思考模型（官方目录 reasoning: true）
    record.insert("supportsReasoning".to_string(), Value::Bool(true));
    // 官方目录里这三家都声明 image 输入（M3 系还有 video）
    record.insert("supportsImages".to_string(), Value::Bool(true));
    record.insert("maxInputTokens".to_string(), Value::from(spec.context));
    record.insert("maxOutputTokens".to_string(), Value::from(spec.output));
    if !spec.efforts.is_empty() {
        record.insert(
            "reasoningLevels".to_string(),
            Value::Array(
                spec.efforts
                    .iter()
                    .map(|level| Value::String((*level).to_string()))
                    .collect(),
            ),
        );
        if !spec.default_effort.is_empty() {
            record.insert(
                "reasoningDefaultLevel".to_string(),
                Value::String(spec.default_effort.to_string()),
            );
        }
    }
    Value::Object(record)
}

/// 进程内缓存：拿到了官方目录就用它，没拿到就退回静态表。
struct CatalogState {
    models: Vec<Value>,
    fetched_at: i64,
    /// 这份清单是不是远程拉回来的（界面「来源」列的判据）
    remote: bool,
}

static STATE: OnceLock<Mutex<Option<CatalogState>>> = OnceLock::new();

fn state() -> &'static Mutex<Option<CatalogState>> {
    STATE.get_or_init(|| Mutex::new(None))
}

fn with_state<R>(f: impl FnOnce(&mut Option<CatalogState>) -> R) -> R {
    let mutex = state();
    let mut guard = mutex
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    f(&mut guard)
}

/// 静态兜底清单（永远可用的那一份）。
fn static_models() -> Vec<Value> {
    MODELS.iter().map(spec_record).collect()
}

/// 当前清单：远程拉过就用远程的，否则用静态兜底。
///
/// 这个函数**不发网络请求** —— trait 的 `models` 是纯读路径（界面刷新时会问），
/// 把它做成会出网的会拖慢页面；拉取单独由 `refresh` 负责。
pub fn list() -> Vec<Value> {
    with_state(|slot| match slot.as_ref() {
        Some(state) if !state.models.is_empty() => state.models.clone(),
        _ => static_models(),
    })
}

/// 这份清单是否来自远程拉取（界面「来源」列 / `CatalogMeta.remote`）。
pub fn remote_refreshed() -> bool {
    with_state(|slot| slot.as_ref().map(|state| state.remote).unwrap_or(false))
}

/// 最近一次成功刷新的时刻（毫秒；没刷过为 0）。
pub fn last_refreshed_at() -> i64 {
    with_state(|slot| slot.as_ref().map(|state| state.fetched_at).unwrap_or(0))
}

/// 把官方目录里的一个 provider config 摊成网关的记录清单。
///
/// ── 顺序与范围怎么定（2026-12-15 实测校准）───────────────────
/// 官方目录有三个相关字段，含义并不重叠：
///
/// ```text
///   models       { id → 能力详情 }        字典，真正的事实来源
///   model_order  [ id, ... ]              官方界面的**展示顺序**
///   whitelist    [ id, ... ]              只列了 3 项，且**不含 DeepSeek-Flash**
/// ```
///
/// ⚠️ 起初我以为 `whitelist` 是「官方界面可见子集」，照它收窄了 —— 结果
/// `DeepSeek-Flash`（`model_order` 里排第 2）被筛掉，清单只剩 3 条。
/// 但实测打 messages 端点它对 `DeepSeek-Flash` 回的是 **402 额度不足**（不是
/// 404/400 未知模型），说明这个名字**完全有效** —— 所以 `whitelist` 不是
/// 「可见性开关」，拿它筛模型是错的。
///
/// 现在口径是：**顺序**取 `model_order` 优先、`whitelist` 补漏，**范围**取
/// 这两个列表的并集在 `models` 里能查到的那些；两者皆空时才退回字典自身的键。
/// 这样既有官方排序，又不会漏掉官方确实在提供、只是没进 `whitelist` 的模型。
fn records_from_config(config: &Value) -> Vec<Value> {
    let Some(models) = config.get("models").and_then(Value::as_object) else {
        return Vec::new();
    };
    let listed = |key: &str| -> Vec<String> {
        config
            .get(key)
            .and_then(Value::as_array)
            .map(|items| {
                items
                    .iter()
                    .filter_map(Value::as_str)
                    .map(str::to_string)
                    .collect()
            })
            .unwrap_or_default()
    };
    let order = listed("model_order");
    let whitelist = listed("whitelist");

    // 顺序：model_order 优先，whitelist 补上它没提到的（官方将来只改一边时
    // 不至于把新模型整个漏掉），去重后再按「字典里真的有」过滤。
    let mut ids: Vec<String> = Vec::new();
    for id in order.iter().chain(whitelist.iter()) {
        if models.contains_key(id) && !ids.iter().any(|seen| seen == id) {
            ids.push(id.clone());
        }
    }
    // 两个列表都缺失（防御）：退回字典自身的键顺序
    if ids.is_empty() {
        ids = models.keys().cloned().collect();
    }

    ids.iter()
        .filter_map(|id| models.get(id).map(|entry| record_from_entry(id, entry)))
        .collect()
}

/// 官方目录里的一条 → 网关记录形态。
fn record_from_entry(id: &str, entry: &Value) -> Value {
    let mut record = Map::new();
    record.insert("id".to_string(), Value::String(id.to_string()));
    if let Some(name) = entry.get("name").and_then(Value::as_str) {
        if !name.trim().is_empty() {
            record.insert("name".to_string(), Value::String(name.trim().to_string()));
        }
    }
    let text = |key: &str| entry.get(key).and_then(Value::as_bool).unwrap_or(false);
    // `tool_call` / `reasoning` 是 AI SDK 的蛇形位，网关认的是驼峰位
    record.insert("supportsToolCall".to_string(), Value::Bool(text("tool_call")));
    record.insert("supportsReasoning".to_string(), Value::Bool(text("reasoning")));
    // `attachment: true` 在官方目录里等于「可传图/视频附件」
    record.insert("supportsImages".to_string(), Value::Bool(text("attachment")));

    if let Some(limit) = entry.get("limit") {
        if let Some(context) = limit.get("context").and_then(Value::as_i64) {
            record.insert("maxInputTokens".to_string(), Value::from(context));
        }
        if let Some(output) = limit.get("output").and_then(Value::as_i64) {
            record.insert("maxOutputTokens".to_string(), Value::from(output));
        }
    }

    // 思考档位：官方给的是 `effort_options` / `default_effort`，网关认的是
    // `reasoningLevels` / `reasoningDefaultLevel`（见 `models::shape` 的键映射表）。
    // 两家对「档位」的叫法不同，但语义一一对应，照搬即可。
    //   MiniMax-M4 / M3.1-Flash / DeepSeek-Flash：low..max，default
    //   MiniMax-M3：官方没给 effort_options（只有开关），于是不写这两个键
    if let Some(levels) = entry.get("effort_options").and_then(Value::as_array) {
        let levels: Vec<Value> = levels
            .iter()
            .filter_map(Value::as_str)
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(|value| Value::String(value.to_string()))
            .collect();
        if !levels.is_empty() {
            record.insert("reasoningLevels".to_string(), Value::Array(levels));
            if let Some(default) = entry
                .get("default_effort")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|value| !value.is_empty())
            {
                record.insert(
                    "reasoningDefaultLevel".to_string(),
                    Value::String(default.to_string()),
                );
            }
        }
    }

    Value::Object(record)
}

/// 从目录响应里挑出自家那一段配置。
///
/// 目录是「一个端点多家 provider」的形态（`providers[]`），按 `providerId`
/// 找 `minimax`；找不到就取第一条 —— 这条接口今天只服务 Mavis 一家。
fn minimax_config(payload: &Value) -> Option<Value> {
    let providers = payload.get("providers").and_then(Value::as_array)?;
    let picked = providers
        .iter()
        .find(|item| {
            item.get("providerId")
                .and_then(Value::as_str)
                .map(|id| id.eq_ignore_ascii_case("minimax"))
                .unwrap_or(false)
        })
        .or_else(|| providers.first())?;
    picked.get("config").cloned()
}

/// 拉一次官方模型目录（匿名 GET，不消耗账号额度）。
///
/// ── 为什么不带 Authorization ────────────────────────────────
/// 这个接口**匿名可读**，而带上无效 Bearer 会被拒（实测：无头 200 / 带坏令牌
/// 401）。带上账号令牌只有坏处 —— 令牌一过期，一块本来能用的公开目录反而
/// 拉不到了。所以这里刻意不带任何鉴权头，`refresh_uses_account` 也申报 false。
/// ── 为什么参数里留着 `PluginCtx` 却不用 ──────────────────────
/// 目录接口是公开的：不取账号、不刷令牌、不落库（缓存只在进程内，网关负责
/// 持久化它拿到的清单）。签名保留 `ctx` 是为了与其余各家的刷新路径同形，
/// 将来若发现某天它开始要鉴权，签名不用改。
pub async fn refresh(_ctx: &PluginCtx, force: bool) -> proto::RefreshOutcome {
    let now = crate::logging::now_ms();
    if !force {
        let fresh = with_state(|slot| {
            slot.as_ref()
                .map(|state| state.remote && !state.models.is_empty() && now - state.fetched_at < TTL_MS)
                .unwrap_or(false)
        });
        if fresh {
            return proto::RefreshOutcome::unchanged();
        }
    }

    let url = endpoints::models_url();
    let headers: Vec<(String, String)> = vec![(
        "Accept".to_string(),
        "application/json".to_string(),
    )];
    let response = match crate::http::send_raw("GET", &url, None, &headers, None, Some(20_000)).await
    {
        Ok(response) => response,
        Err(error) => {
            let reason = if error.is_timeout() {
                "MiniMax 模型目录查询超时".to_string()
            } else {
                format!("MiniMax 模型目录查询失败：{}", crate::http::describe(&error))
            };
            crate::logging::log(
                "[MiniMax]",
                &format!(
                    "模型目录拉取失败，继续使用现有的 {} 条清单：{reason}",
                    list().len()
                ),
            );
            return proto::RefreshOutcome::failed(reason);
        }
    };
    if !response.ok {
        let reason = format!(
            "MiniMax 模型目录返回 HTTP {}（保留现有清单）",
            response.status
        );
        crate::logging::log("[MiniMax]", &reason);
        return proto::RefreshOutcome::failed(reason);
    }

    let payload = response.payload.unwrap_or(Value::Null);
    let config = match minimax_config(&payload) {
        Some(config) => config,
        None => {
            let reason = "MiniMax 模型目录里找不到 minimax 这一段（保留现有清单）".to_string();
            crate::logging::log("[MiniMax]", &reason);
            return proto::RefreshOutcome::failed(reason);
        }
    };
    let models = records_from_config(&config);
    if models.is_empty() {
        // 空目录不清空已有清单：与「远端 [] = 不知道，不是没有」同一条纪律。
        let reason = "MiniMax 模型目录为空或格式不认识（保留现有清单）".to_string();
        crate::logging::log("[MiniMax]", &reason);
        return proto::RefreshOutcome::failed(reason);
    }

    let count = models.len();
    let ttl = payload
        .get("ttlSeconds")
        .and_then(Value::as_i64)
        .unwrap_or(0);
    with_state(|slot| {
        *slot = Some(CatalogState {
            models,
            fetched_at: now,
            remote: true,
        })
    });
    crate::logging::log(
        "[MiniMax]",
        &format!("模型目录已更新：{count} 条（上游 ttl={ttl}s）"),
    );
    proto::RefreshOutcome::refreshed(count)
}

/// 客户端可能带不同大小写：命中清单时归一到上游字面值，未知名原样透传
/// （让上游自己报「模型不存在」，比我们改写成别的名字更诚实）。
///
/// 归一化对照的是**当前生效清单**（远程优先），不只是静态表 —— 否则官方
/// 上新之后，大小写不敏感的便利只对旧模型有效。
pub fn upstream_model_id(requested: &str) -> String {
    let needle = requested.trim().to_ascii_lowercase();
    let hit = list()
        .into_iter()
        .filter_map(|item| {
            item.get("id")
                .and_then(Value::as_str)
                .map(str::to_string)
        })
        .find(|id| id.to_ascii_lowercase() == needle);
    hit.unwrap_or_else(|| requested.trim().to_string())
}