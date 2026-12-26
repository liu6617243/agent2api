//! 记忆中枢（`/api/memory/*`）。
//!
//! ```text
//! GET  /api/memory/config      模块设置 + schema + 一句话状态
//! PUT  /api/memory/config      部分更新（只改传进来的键，扁平点号键）
//! POST /api/memory/config/reset 恢复默认（?keys=a.b,c.d 或全量）
//! GET  /api/memory/list        检索 / 列表（query 为空 = 按时间列；offset+limit 分页）
//! GET  /api/memory/heat        每日写入量（浏览页热力图，?days=365）
//! GET  /api/memory/get         按 id 取全文（?ids=a,b 或 ?id=a）
//! GET  /api/memory/core        核心记忆文本（MCP `memory_core` 的同一份产出）
//! GET  /api/memory/digest      索引概览（≤200 行）
//! GET  /api/memory/inject/preview 请求级注入预览（?q= 一段请求文本 → 会注入什么）
//! GET  /api/memory/timeline    事实演化链（?id=）
//! GET  /api/memory/projects    项目列表（含 l1/l2 计数与注册表字段）
//! GET  /api/memory/status      自检（含表行数、队列积压、设备 id）
//! GET  /api/memory/review      待确认队列（?status=pending&type=dedup）
//! POST /api/memory/review      裁决（{id, approve} / {rejectAll: true} / {autoResolve: true}）
//! GET  /api/memory/calls       内部 LLM 调用台账（?limit=100）
//! GET  /api/memory/auto        自动化：调度器状态 + 11 个任务的节奏与累计统计
//! POST /api/memory/auto/task   改一个任务的开关 / 节奏（返回刷新后的整份状态）
//! POST /api/memory/auto/run    立即执行一个任务（同步等结果）
//! GET  /api/memory/auto/runs   任务执行审计（?limit=100）
//! GET  /api/memory/agents      Agent 心跳（接入页的「最近活跃」）
//! GET  /api/memory/sync        WebDAV 同步状态（含设备、跳过名单、上次结果）
//! POST /api/memory/sync/test   测连接（只读，不写任何文件）
//! POST /api/memory/sync/run    立即同步一次（同步等待结果）
//! GET  /api/memory/sync/conflicts  冲突队列（?module=skills|memory|usage|pool）
//! POST /api/memory/sync/conflicts  裁决冲突（{id, resolution: local|remote|ignore, module?}）
//! GET  /api/memory/sync/log    同步流水
//! GET  /api/memory/sync/preview 本地同步包清单（不下发内容）
//! POST /api/memory/write       写入一条记忆
//! POST /api/memory/update      更新标题/正文/标签/重要度/层/有效期
//! POST /api/memory/promote     人工采纳一条自动抽取草稿（l1 → l2）
//! POST /api/memory/refute      判定一条记忆是错的（保留条目与演化链，撤销可恢复）
//! POST /api/memory/unrefute    撤销「这条错了」的判定
//! POST /api/memory/delete      进回收站
//! POST /api/memory/restore     从回收站恢复
//! POST /api/memory/purge       彻底删除（回收站里再删一次）
//! POST /api/memory/trash/purge 清空过期回收站（?days= 覆盖保留天数）
//! POST /api/memory/rebuild     重建派生索引
//! ```
//!
//! ── 为什么统一挂 protected ──────────────────────────────────
//! 记忆正文是「用户在别处说过的话、项目内部决策、踩坑记录」，敏感度与管理面
//! 同级（与 `/api/config`、`/api/accounts` 一致）。免鉴权会把它们暴露给任何
//! 能连到端口的人。全部端点都要求登录或网关 Key。
//!
//! ── 为什么读接口用 GET 而不是 POST ─────────────────────────
//! 列表/检索是可缓存的纯读，用 GET 才能被浏览器与排障工具按 URL 直接打开
//! （这类「看一眼」的接口最常被贴进 issue）。写入类一律 POST。
//!
//! ── 为什么 `GET /api/memory/config` 连 schema 一起发 ────────
//! 配置有一百多个旋钮，前端要是自己抄一份枚举，每次加旋钮都要改两处、还必然
//! 出现「后端有前端没有」的漂移。把 schema（类型/默认值/范围/分组/层级）
//! 直接下发，前端按 `kind` 渲染控件、按 `tier` 折叠，**永远不需要知道有哪些
//! 旋钮**。

use std::collections::HashMap;

use axum::body::Bytes;
use axum::extract::{Query, State};
use axum::response::Response;
use serde_json::{json, Value};

use crate::server::core::memory::{self, config as memory_config, MemoryKind, MemoryQuery};
use crate::server::errors;
use crate::server::http::{ok_json, parse_body};
use crate::server::ServerState;

fn flag(map: &HashMap<String, String>, key: &str) -> Option<bool> {
    map.get(key).map(|value| {
        let lowered = value.trim().to_ascii_lowercase();
        matches!(lowered.as_str(), "1" | "true" | "yes" | "on")
    })
}

fn number(map: &HashMap<String, String>, key: &str) -> Option<usize> {
    map.get(key).and_then(|value| value.trim().parse::<usize>().ok())
}

/// 有符号整数参数。
///
/// 单独一支是因为 `number()` 只认 `usize`：西半球时区偏移是负数（纽约 -300），
/// 传进来会被 `parse::<usize>` 判失败、静默退回 0 —— 热力图的「今天」就
/// 跑到 UTC 那天上，界面不报错但日期对不上。
fn signed(map: &HashMap<String, String>, key: &str) -> Option<i64> {
    map.get(key).and_then(|value| value.trim().parse::<i64>().ok())
}

fn text(map: &HashMap<String, String>, key: &str) -> Option<String> {
    map.get(key)
        .map(|value| value.trim().to_string())
        .filter(|value| !value.is_empty())
}

pub async fn get_config(State(_state): State<ServerState>) -> Response {
    let settings = memory::config();
    let status = memory::status();
    ok_json(json!({
        "config": settings,
        // 扁平点号键 → 生效值（前端表单直接按它填）
        "values": memory_config::flat(),
        // 整份 schema：前端据此渲染控件、折叠层级
        "schema": memory_config::schema_json(),
        "status": status,
        // 界面上「能选哪些类别」由后端给，避免前端再抄一份枚举
        "kinds": MemoryKind::ALL.iter().map(|kind| json!({
            "value": kind.as_str(),
            "label": kind.label(),
            "prefersL2": kind.prefers_l2(),
        })).collect::<Vec<_>>(),
        // 层级枚举同理
        "layers": [
            { "value": "l1", "label": "原始日常" },
            { "value": "l2", "label": "沉淀结论" },
        ],
    }))
}

pub async fn put_config(State(_state): State<ServerState>, body: Bytes) -> Response {
    let payload = match parse_body(&body) {
        Ok(value) => value,
        Err(error) => return errors::management_error(400, error.message),
    };
    // 允许 `{config: {...}}` / `{values: {...}}` 与直接传补丁对象三种形状
    // （前端三种都发过：早期发 config，配置页发 values，脚本直接发扁平键）
    let patch = payload
        .get("config")
        .or_else(|| payload.get("values"))
        .cloned()
        .unwrap_or(payload);
    match memory::save_config(&patch) {
        Ok(next) => ok_json(json!({
            "config": next,
            "values": memory_config::flat(),
            "status": memory::status(),
        })),
        Err(message) => errors::management_error(400, message),
    }
}

pub async fn post_config_reset(State(_state): State<ServerState>, Query(params): Query<HashMap<String, String>>) -> Response {
    let keys: Vec<String> = text(&params, "keys")
        .map(|joined| joined.split(',').map(|item| item.trim().to_string()).filter(|item| !item.is_empty()).collect())
        .unwrap_or_default();
    match memory_config::reset(&keys) {
        Ok(_) => ok_json(json!({
            "values": memory_config::flat(),
            "config": memory::config(),
        })),
        Err(message) => errors::management_error(400, message),
    }
}

pub async fn get_list(State(_state): State<ServerState>, Query(params): Query<HashMap<String, String>>) -> Response {
    let query = MemoryQuery {
        text: text(&params, "query").or_else(|| text(&params, "q")).unwrap_or_default(),
        project: text(&params, "project"),
        agent: text(&params, "agent"),
        kind: text(&params, "type").or_else(|| text(&params, "kind")),
        layer: text(&params, "layer"),
        tag: text(&params, "tag"),
        starred: flag(&params, "starred"),
        pinned: flag(&params, "pinned"),
        include_superseded: flag(&params, "includeSuperseded").unwrap_or(false),
        include_deleted: flag(&params, "includeDeleted").unwrap_or(false),
        include_expired: flag(&params, "includeExpired").unwrap_or(false),
        // 自动抽取的候选默认不出现在列表里（它们是草稿，不是记忆）。浏览页要
        // 看得见才能确认，所以那边显式传 `includeCandidates=1`。
        include_candidates: flag(&params, "includeCandidates").unwrap_or(false),
        // 被判定为错的条目默认不出现在列表里。浏览页要看得见才能撤销，
        // 所以那边显式传 `includeRefuted=1`，并在行上打红色标记。
        include_refuted: flag(&params, "includeRefuted").unwrap_or(false),
        limit: number(&params, "limit").unwrap_or_else(|| memory_config::usize_of("ui.pageSize").max(1)),
        // 分页偏移。不传 = 第一页；传了也由 `search_page` 自己夹到 [0, total]，
        // 页面数变少后停在末页不会拿到空表以外的错误。
        offset: number(&params, "offset").unwrap_or(0),
        // 写入时间窗（毫秒）。热力图点某天 → 拉那一天的清单。
        // 端点由前端按**本地日历**算好传过来，服务端不再自己切天，
        // 免得跨零点那条被切到错的一天。
        created_from: signed(&params, "from"),
        created_to: signed(&params, "to"),
        // 界面列表**不**截候选：`total` 要拿去算页数，在打分前截断会让第 N 页
        // 之后永远空着。配置项 `search.recallTopK` 只作用于 MCP 的
        // `memory_search`（一次给模型一屏，没有翻页概念）。
        recall: None,
    };
    ok_json(memory::list(&query))
}

/// `GET /api/memory/heat?days=365&tz=480` —— 浏览页热力图视图的日粒度写入量。
///
/// `tz` 是「本地时间比 UTC 快多少分钟」（东八区 = 480），由前端从
/// `-new Date().getTimezoneOffset()` 直接取，这样热力图的「今天」与用户日历一致。
pub async fn get_heat(State(_state): State<ServerState>, Query(params): Query<HashMap<String, String>>) -> Response {
    let days = number(&params, "days").unwrap_or(365);
    let tz = signed(&params, "tz").unwrap_or(0);
    ok_json(memory::heat(days, tz))
}

pub async fn get_one(State(_state): State<ServerState>, Query(params): Query<HashMap<String, String>>) -> Response {
    let ids: Vec<String> = text(&params, "ids")
        .map(|joined| {
            joined
                .split(',')
                .map(|item| item.trim().to_string())
                .filter(|item| !item.is_empty())
                .collect()
        })
        .or_else(|| text(&params, "id").map(|id| vec![id]))
        .unwrap_or_default();
    if ids.is_empty() {
        return errors::management_error(400, "缺少 id");
    }
    let limit = number(&params, "bodyLimit").unwrap_or(6000);
    ok_json(memory::get(&ids, limit))
}

pub async fn get_core(State(_state): State<ServerState>, Query(params): Query<HashMap<String, String>>) -> Response {
    let project = text(&params, "project");
    let tokens = number(&params, "maxTokens").unwrap_or_else(|| memory::config().core_max_tokens);
    ok_json(memory::core_text(project.as_deref(), tokens))
}

pub async fn get_digest(State(_state): State<ServerState>, Query(params): Query<HashMap<String, String>>) -> Response {
    // 与 MCP `memory_digest` 同一个默认值来源（`agents.digestMaxLines`）。
    // 两条入口口径不一致时，同一台机器上「界面导出的概览」和「Agent 拿到的
    // 概览」会长短不同，用户很难理解为什么。
    let lines = number(&params, "maxLines").unwrap_or_else(|| memory::config().digest_max_lines);
    ok_json(memory::digest_text(lines))
}

/// `GET /api/memory/inject/preview?q=<一段请求文本>` —— 这次会注入什么。
///
/// ── 为什么这个端点必须存在 ──────────────────────────────────
/// 请求级注入是「用户看不见的动作」：他改了 `inject.maxTokens`、钉了一条记忆、
/// 写下一条避坑，都只能靠「模型行为好像变了」来猜有没有生效。猜不出就会来问，
/// 而回答「应该生效了」没有任何说服力。
///
/// 这个端点把整条链路摊开给他看：抽出了哪些线索、命中了哪几条、拼出来的原文
/// 长什么样、占多少 token。前端把它挂在注入开关下面当「试一下」用。
///
/// 传空 `q` 时用一句占位文本（只为了看到「必须遵守」那一段），不报错 ——
/// 「看看现在钉了什么」本身就是常见用法。
pub async fn get_inject_preview(
    State(_state): State<ServerState>,
    Query(params): Query<HashMap<String, String>>,
) -> Response {
    let query = text(&params, "q").unwrap_or_default();
    // 预览要走一遍全量匹配（冷启动还要解析记忆文件），放到阻塞池里跑 ——
    // 这条接口是用户在界面上手点的，不值得让它占住一个 async worker。
    let preview = crate::server::core::blocking::in_place(|| memory::inject::preview(&query));
    ok_json(preview)
}

pub async fn get_timeline(State(_state): State<ServerState>, Query(params): Query<HashMap<String, String>>) -> Response {
    let Some(id) = text(&params, "id") else {
        return errors::management_error(400, "缺少 id");
    };
    ok_json(memory::timeline(&id))
}

pub async fn get_projects(State(_state): State<ServerState>) -> Response {
    ok_json(memory::projects())
}

/// `GET /api/memory/status` —— 自检快照。
///
/// `?tables=1` 才会附上各表行数：那一段对 10 张表各跑一次 `COUNT(*)`，其中
/// `mem_link` 在老库上可达千万行。首屏（`/config` 里嵌的 `status`）与仪表盘
/// 都不读 `tables`，所以默认不算 —— 需要排障时显式要。
pub async fn get_status(State(_state): State<ServerState>, Query(params): Query<HashMap<String, String>>) -> Response {
    ok_json(memory::status_with(flag(&params, "tables").unwrap_or(false)))
}

/// `GET /api/memory/governance` —— 全库只读体检，不写正文、队列或归档状态。
pub async fn get_governance(State(_state): State<ServerState>) -> Response {
    let result = crate::server::core::blocking::run(memory::governance::report).await;
    match result {
        Ok(value) => ok_json(value),
        Err(error) => errors::management_error(500, error.message),
    }
}

pub async fn get_review(State(_state): State<ServerState>, Query(params): Query<HashMap<String, String>>) -> Response {
    let status = text(&params, "status");
    let kind = text(&params, "type").or_else(|| text(&params, "kind"));
    ok_json(memory::review_list(
        status.as_deref(),
        kind.as_deref(),
        number(&params, "limit").unwrap_or(200),
    ))
}

pub async fn post_review(State(_state): State<ServerState>, body: Bytes) -> Response {
    let payload = match parse_body(&body) {
        Ok(value) => value,
        Err(error) => return errors::management_error(400, error.message),
    };
    // 批量拒绝（「全部忽略」）：不提供批量批准 —— 一批建议里几乎必然有一条是错的
    if payload.get("rejectAll").and_then(Value::as_bool).unwrap_or(false) {
        let kind = payload.get("type").and_then(Value::as_str);
        return ok_json(memory::review_reject_all(kind));
    }
    // 批量裁决队列（「按判据全量裁决」）：跑的是和后台 tick 同一条 `auto_resolve`，
    // 不是「全批准」。每一行都由判据给出终局（落地 / 连边 / 作废），所以跑完队列
    // 里剩下的只可能是「这一类自动裁决被关掉了」。
    if payload.get("autoResolve").and_then(Value::as_bool).unwrap_or(false) {
        let limit = payload.get("limit").and_then(Value::as_i64).unwrap_or(200).clamp(1, 500) as usize;
        return ok_json(memory::auto_resolve(limit));
    }
    let Some(id) = payload.get("id").and_then(Value::as_i64) else {
        return errors::management_error(400, "缺少 id");
    };
    let approve = payload.get("approve").and_then(Value::as_bool).unwrap_or(false);
    match memory::review_resolve(id, approve) {
        Ok(value) => ok_json(value),
        Err(message) => errors::management_error(400, message),
    }
}

pub async fn get_calls(State(_state): State<ServerState>, Query(params): Query<HashMap<String, String>>) -> Response {
    let limit = number(&params, "limit").unwrap_or(100);
    let rows = crate::server::core::memory::index::global().recent_llm(limit);
    ok_json(json!({
        "items": rows,
        "tokensToday": crate::server::core::memory::index::global().tokens_today(),
        "dailyLimit": memory_config::usize_of("auto.dailyTokenLimit"),
    }))
}

/// 任务执行审计的「展开」数据。`status()` 已带 10 条预览，这个接口只服务展开，
/// 默认给 50 条（`schedule::EXPANDED_RUNS`）；`?limit=N` 可覆盖，上限 500。
pub async fn get_auto_runs(State(_state): State<ServerState>, Query(params): Query<HashMap<String, String>>) -> Response {
    let limit = number(&params, "limit").unwrap_or(memory::schedule::EXPANDED_RUNS);
    ok_json(memory::schedule::runs(limit))
}

pub async fn get_agents(State(_state): State<ServerState>) -> Response {
    // 接入页要的是「卡片 + 心跳」一整套，不再是单纯的心跳列表：
    // 每张卡都要能回答「装了吗 / 配置在哪 / 写进去了吗 / 提示词块还在吗」。
    //
    // ── 为什么必须搬进 spawn_blocking ─────────────────────────
    // 这一坨是纯同步读盘：PATH 上逐个目录 stat 可执行文件（Windows 上带实时
    // 防护就是几十毫秒级）、解析每个客户端的配置文件、读提示词文件。直接写在
    // async fn 里会**占住 tokio 的 worker 线程**，于是「正在读取…」那几百毫秒
    // 里连状态接口都跟着变慢，用户看到的是整页发木。搬进阻塞池之后，慢的只有
    // 这一个请求，别的页签照常出数。
    match crate::server::core::blocking::run(memory::agents::list).await {
        Ok(value) => ok_json(value),
        Err(error) => errors::management_error(500, error.message),
    }
}

/// 一键接入：往选中的客户端写 MCP 条目 + 提示词受控块。
pub async fn post_agents_install(State(state): State<ServerState>, headers: axum::http::HeaderMap, body: Bytes) -> Response {
    let payload = match parse_body(&body) {
        Ok(value) => value,
        Err(error) => return errors::management_error(400, error.message),
    };
    let Some(object) = payload.as_object() else {
        return errors::management_error(400, "请求体必须是 JSON 对象");
    };
    let clients: Vec<String> = object
        .get("clients")
        .and_then(Value::as_array)
        .map(|items| items.iter().filter_map(Value::as_str).map(str::to_string).collect())
        .unwrap_or_default();
    if clients.is_empty() {
        return errors::management_error(400, "请至少选择一个客户端");
    }
    // 写进客户端的是「客户端访问网关」的地址，不是本进程视角的地址。
    let base = gateway_base(&headers, &state);
    let key = match plain_key(object.get("api_key_id").and_then(Value::as_str).unwrap_or("")) {
        Ok(key) => key,
        // 前端要能就地显示「最后用了哪把 key」—— 留空时是我们替他挑的，不讲清楚
        // 就等于把一次隐式决策藏起来了。
        Err(message) => return errors::management_error(400, message),
    };
    // 明文只进闭包（写进客户端配置），名字与 id 留在外面回给前端 —— 明文不出网关。
    // 用解构而不是逐个 `.clone()`：`text` 是明文，多克隆一份就多一份它可能被
    // 顺手带进日志 / 响应的机会；这里直接把它交给闭包，作用域里不留第二份。
    let PickedKey { id: key_id, name: key_name, text: key_text, picked: key_picked } = key;
    let outcome = crate::server::core::blocking::run(move || {
        memory::agents::install(&clients, &base, &key_text)
    })
    .await;
    match outcome {
        Ok(mut value) => {
            // 把「这次写进客户端的是哪把 key」带回前端：只有 id / 名字 / 是否代选，
            // **没有明文也没有掩码** —— 掩码只对「还没选过、需要辨认」的场景有用，
            // 这里前端刚从上拉框里选过，再把指纹回显一遍只会多一处可泄漏的字段。
            if let Some(object) = value.as_object_mut() {
                let used = json!({ "id": key_id, "name": key_name, "picked": key_picked });
                object.insert("apiKey".into(), used);
            }
            ok_json(value)
        }
        Err(error) => errors::management_error(500, error.message),
    }
}

pub async fn post_agents_uninstall(State(_state): State<ServerState>, body: Bytes) -> Response {
    let payload = match parse_body(&body) {
        Ok(value) => value,
        Err(error) => return errors::management_error(400, error.message),
    };
    let clients: Vec<String> = payload
        .get("clients")
        .and_then(Value::as_array)
        .map(|items| items.iter().filter_map(Value::as_str).map(str::to_string).collect())
        .unwrap_or_default();
    if clients.is_empty() {
        return errors::management_error(400, "请至少选择一个客户端");
    }
    let outcome = crate::server::core::blocking::run(move || memory::agents::uninstall(&clients)).await;
    match outcome {
        Ok(value) => ok_json(value),
        Err(error) => errors::management_error(500, error.message),
    }
}

/// 校验：读配置 + 真发一次 MCP 握手。
///
/// 不再走 `blocking::run`：探活本身是异步 HTTP，塞进 `spawn_blocking` 里要么
/// 得开 `reqwest::blocking`（多一条 feature），要么得自己搭 runtime。直接在
/// handler 里 `await` 更直接 —— 探活是 I/O 等待，本来就不该占线程。
pub async fn post_agents_verify(State(_state): State<ServerState>, body: Bytes) -> Response {
    let payload = parse_body(&body).unwrap_or(Value::Null);
    let clients: Vec<String> = payload
        .get("clients")
        .and_then(Value::as_array)
        .map(|items| items.iter().filter_map(Value::as_str).map(str::to_string).collect())
        .unwrap_or_default();
    ok_json(memory::agents::verify(&clients).await)
}

/// 配置片段：给自定义客户端 / 手动粘贴用。
pub async fn get_agents_snippet(State(state): State<ServerState>, headers: axum::http::HeaderMap) -> Response {
    ok_json(memory::agents::snippet(&gateway_base(&headers, &state)))
}

/// 加一条自定义 Agent（扩展位）。同名覆盖。
pub async fn post_agents_custom_add(State(_state): State<ServerState>, body: Bytes) -> Response {
    let payload = match parse_body(&body) {
        Ok(value) => value,
        Err(error) => return errors::management_error(400, error.message),
    };
    let text = |key: &str| payload.get(key).and_then(Value::as_str).unwrap_or("").to_string();
    let (name, config_path, format, instruction_path) = (
        text("name"),
        text("configPath"),
        text("format"),
        text("instructionPath"),
    );
    let outcome = crate::server::core::blocking::run(move || {
        memory::agents::add_custom(&name, &config_path, &format, &instruction_path)
    })
    .await;
    match outcome {
        Ok(Ok(value)) => ok_json(value),
        Ok(Err(message)) => errors::management_error(400, message),
        Err(error) => errors::management_error(500, error.message),
    }
}

/// 删一条自定义 Agent。
pub async fn post_agents_custom_remove(State(_state): State<ServerState>, body: Bytes) -> Response {
    let payload = parse_body(&body).unwrap_or(Value::Null);
    let name = payload.get("name").and_then(Value::as_str).unwrap_or("").to_string();
    let outcome = crate::server::core::blocking::run(move || memory::agents::remove_custom(&name)).await;
    match outcome {
        Ok(Ok(value)) => ok_json(value),
        Ok(Err(message)) => errors::management_error(400, message),
        Err(error) => errors::management_error(500, error.message),
    }
}

/// 「客户端要访问的网关地址」。
///
/// 面板端口与网关端口可能不同：客户端连的是网关端口，所以有面板端口时要把
/// Host 里的端口换回网关端口，否则写进客户端的是一个连不上的地址。
fn gateway_base(headers: &axum::http::HeaderMap, state: &ServerState) -> String {
    let host = headers
        .get(axum::http::header::HOST)
        .and_then(|value| value.to_str().ok())
        .filter(|value| !value.is_empty())
        .map(str::to_string)
        .unwrap_or_else(|| format!("127.0.0.1:{}", state.port));
    let host = if state.panel_port.is_some() {
        replace_port(&host, state.port)
    } else {
        host
    };
    let scheme = headers
        .get("x-forwarded-proto")
        .and_then(|value| value.to_str().ok())
        .filter(|value| *value == "https")
        .unwrap_or("http");
    format!("{scheme}://{host}")
}

fn replace_port(host: &str, port: u16) -> String {
    if let Some(stripped) = host.strip_prefix('[') {
        if let Some(end) = stripped.find(']') {
            return format!("[{}]:{port}", &stripped[..end]);
        }
    }
    match host.rsplit_once(':') {
        Some((name, tail)) if !name.is_empty() && tail.chars().all(|ch| ch.is_ascii_digit()) => {
            format!("{name}:{port}")
        }
        _ => format!("{host}:{port}"),
    }
}

/// 这次写进客户端的 key。
///
/// `text` 是明文，只该往「写进客户端配置」这条路上走；回给前端的那份 JSON 里
/// 绝不能带上它 —— 接口响应会被 UI 缓存、日志、错误上报一路抄下去。
struct PickedKey {
    id: String,
    name: String,
    text: String,
    /// true = 前端没指定，是我们按清单顺序替他挑的第一把
    picked: bool,
}

/// 「用哪一把」的纯决策：给定可用 key 的 id 清单，选出下标。
///
/// 抽成纯函数是为了能测 —— `ApiKeyEntry` 的降级标记是私有字段，测试里造不出来；
/// 而这条规则（空 = 第一把、非空 = 精确匹配）恰恰是最容易写错、又最影响用户的那部分。
fn pick_index(available: &[String], key_id: &str) -> Result<(usize, bool), String> {
    let key_id = key_id.trim();
    if key_id.is_empty() {
        if available.is_empty() {
            // 一把都没有时说的必须是「怎么建」，不是「key 不存在」：用户此刻在
            // 接入页，最需要知道的是下一步点哪里。
            return Err("还没有可用的 API Key —— 先到「账号与密钥 → API Key」建一把，再回来接入".into());
        }
        return Ok((0, true));
    }
    available
        .iter()
        .position(|id| id == key_id)
        .map(|index| (index, false))
        .ok_or_else(|| "所选 API Key 不存在、已停用或不可用".to_string())
}

/// 取要写进客户端的那把 key。
///
/// ── 为什么空值要落到「第一把可用 key」而不是报错 ─────────────
/// 界面上的占位文案一直写着「留空 = 默认」，但旧实现把空串直接拿去按 id 查，
/// 必然查不到（id 只可能是 `legacy` 或 uuid）→ 一律 400。用户照着文案留空，
/// 得到「所选 API Key 不存在」—— 文案在骗人，功能也走不通。
///
/// 「默认」的合理含义就是清单里第一把能用的：用户没表达偏好时，用哪把都一样
/// 能连通，挑第一把是唯一不需要额外决策的选择。把挑中的名字一起返回，前端才能
/// 把这次隐式决策变成一个可见的事实。
fn plain_key(key_id: &str) -> Result<PickedKey, String> {
    let usable: Vec<_> = crate::server::core::api_keys::list()
        .into_iter()
        .filter(crate::server::core::api_keys::ApiKeyEntry::is_usable)
        .collect();
    let ids: Vec<String> = usable.iter().map(|entry| entry.id.clone()).collect();
    let (index, picked) = pick_index(&ids, key_id)?;
    // 用 `get` 而不是 `remove` / `nth`：`pick_index` 已经保证了下标合法，但
    // release 构建是 `panic=abort` —— 任何一处越界 panic 都会让整个网关退出。
    // 为一个「理论上不可能」的分支押上整个进程不划算，宁可多一次 clone。
    let entry = usable
        .get(index)
        .cloned()
        .ok_or_else(|| "读取 API Key 清单时顺序发生变化，请重试".to_string())?;
    Ok(PickedKey { id: entry.id, name: entry.name, text: entry.key, picked })
}

pub async fn post_write(State(_state): State<ServerState>, body: Bytes) -> Response {
    let payload = match parse_body(&body) {
        Ok(value) => value,
        Err(error) => return errors::management_error(400, error.message),
    };
    let input = memory::WriteInput {
        content: payload.get("content").and_then(Value::as_str).unwrap_or("").to_string(),
        title: payload.get("title").and_then(Value::as_str).map(str::to_string),
        kind: payload.get("type").and_then(Value::as_str).map(str::to_string),
        layer: payload.get("layer").and_then(Value::as_str).map(str::to_string),
        project: payload.get("project").and_then(Value::as_str).map(str::to_string),
        agent: Some(
            payload
                .get("agent")
                .and_then(Value::as_str)
                .unwrap_or("manual")
                .to_string(),
        ),
        tags: strings(payload.get("tags")),
        importance: payload.get("importance").and_then(Value::as_f64),
        files: strings(payload.get("files")),
        supersedes: strings(payload.get("supersedes")),
        pinned: payload.get("pinned").and_then(Value::as_bool),
        starred: payload.get("starred").and_then(Value::as_bool),
        cwd: payload.get("cwd").and_then(Value::as_str).map(str::to_string),
        session: payload.get("session").and_then(Value::as_str).map(str::to_string),
        // 允许补录历史条目时带上原始发生时刻（毫秒）
        created_at: payload
            .get("createdAt")
            .and_then(Value::as_i64)
            .filter(|stamp| *stamp > 0)
            .or_else(|| payload.get("created_at").and_then(Value::as_i64).filter(|stamp| *stamp > 0)),
        valid_to: payload.get("validTo").and_then(Value::as_i64).filter(|stamp| *stamp > 0),
        evidence: strings(payload.get("evidence")),
    };
    match memory::write(input) {
        Ok(value) => ok_json(value),
        Err(message) => errors::management_error(400, message),
    }
}

pub async fn post_update(State(_state): State<ServerState>, body: Bytes) -> Response {
    let payload = match parse_body(&body) {
        Ok(value) => value,
        Err(error) => return errors::management_error(400, error.message),
    };
    let Some(id) = payload.get("id").and_then(Value::as_str) else {
        return errors::management_error(400, "缺少 id");
    };
    match memory::update(id, &payload) {
        Ok(value) => ok_json(value),
        Err(message) => errors::management_error(400, message),
    }
}

pub async fn post_delete(State(_state): State<ServerState>, body: Bytes) -> Response {
    with_id(body, memory::remove)
}

/// `POST /api/memory/promote` —— 人工采纳一条自动抽取草稿，直接升成 l2。
///
/// 与 `update` 的区别见 `memory::promote_draft` 的注释：这是「这条我认了」这
/// 一个语义，不是通用字段改写。单开一个端点，界面才能给一个说得清的按钮。
pub async fn post_promote(State(_state): State<ServerState>, body: Bytes) -> Response {
    with_id(body, memory::promote_draft)
}

/// `POST /api/memory/refute` —— 人判定「这条记忆是错的」。
///
/// ── 为什么不是 `delete`、不是「降层」、不是 `superseded` ──────
/// 删掉会把原文和演化链一起埋掉，用户想回顾「当年为什么会信这条」就没得看；
/// 降成 l1 更糟 —— l1 是蒸馏素材池，错误结论下一轮就被重新抽出来，错误复活；
/// `superseded` 讲的是「事实变了」（旧结论当年是对的），而这里是「当年就错了」。
/// 所以它是正交的一条轴：条目留着、位置不动、原文不删，只是所有「拿它当事实」
/// 的出口一律跳过它。撤销就是把字段清掉，天然可恢复。
pub async fn post_refute(State(_state): State<ServerState>, body: Bytes) -> Response {
    let payload = match parse_body(&body) {
        Ok(value) => value,
        Err(error) => return errors::management_error(400, error.message),
    };
    let Some(id) = payload.get("id").and_then(Value::as_str) else {
        return errors::management_error(400, "缺少 id");
    };
    // 理由允许为空（人能一键否掉一条明显胡说，但懒得写原因），
    // 接替条目可选：大多数纠错场景里「新结论」还没写出来。
    let reason = payload.get("reason").and_then(Value::as_str).unwrap_or("");
    let replacement = payload
        .get("replacementId")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|id| !id.is_empty());
    match memory::refute_entry(id, reason, replacement) {
        Ok(value) => ok_json(value),
        Err(message) => errors::management_error(400, message),
    }
}

/// `POST /api/memory/unrefute` —— 撤销「这条错了」的判定。
pub async fn post_unrefute(State(_state): State<ServerState>, body: Bytes) -> Response {
    with_id(body, memory::unrefute_entry)
}

pub async fn post_restore(State(_state): State<ServerState>, body: Bytes) -> Response {
    with_id(body, memory::restore)
}

pub async fn post_purge(State(_state): State<ServerState>, body: Bytes) -> Response {
    with_id(body, memory::purge)
}

pub async fn post_trash_purge(State(_state): State<ServerState>, Query(params): Query<HashMap<String, String>>) -> Response {
    // `?days=` 覆盖保留天数：接口不提供「无条件全清」，那是不可恢复的误操作入口
    if let Some(days) = number(&params, "days") {
        memory_config::patch(&json!({ "storage.trashKeepDays": days })).ok();
    }
    ok_json(memory::purge_trash())
}

/// `GET /api/memory/trash` —— 回收站文件清单（删除时间 / 原路径 / 体积 / 剩余天数）。
///
/// 与 `GET /api/memory/list?includeDeleted=1` 是两种口径：那条走记忆索引按
/// 相关度排序，这条直接读 `trash/` 目录按删除时间倒序 —— 见 `memory::trash_list`。
pub async fn get_trash(State(_state): State<ServerState>) -> Response {
    ok_json(memory::trash_list())
}

/// `GET /api/memory/dismissed` —— 否决黑名单清单（用户否掉 / 删掉的内容）。
pub async fn get_dismissed(State(_state): State<ServerState>) -> Response {
    ok_json(memory::dismissed_list())
}

/// `POST /api/memory/dismissed/forget` —— 按句柄移除一条否决记录（{handle}）。
pub async fn post_dismissed_forget(State(_state): State<ServerState>, body: Bytes) -> Response {
    let payload = match parse_body(&body) {
        Ok(value) => value,
        Err(error) => return errors::management_error(400, error.message),
    };
    let Some(handle) = payload.get("handle").and_then(Value::as_str) else {
        return errors::management_error(400, "缺少 handle");
    };
    ok_json(memory::dismissed_forget(handle))
}

/// `POST /api/memory/dismissed/clear` —— 清空整份否决清单。
pub async fn post_dismissed_clear(State(_state): State<ServerState>) -> Response {
    ok_json(memory::dismissed_clear())
}

pub async fn post_rebuild(State(_state): State<ServerState>) -> Response {
    match memory::rebuild() {
        Ok(count) => ok_json(json!({ "rebuilt": count, "status": memory::status() })),
        Err(message) => errors::management_error(500, message),
    }
}

// ── 自动化 ───────────────────────────────────────────────────

/// 自动化页顶部：调度线程状态 + 11 个任务的节奏与上次执行。
pub async fn get_auto(State(_state): State<ServerState>) -> Response {
    ok_json(memory::schedule::status())
}

/// 改一个任务的开关 / 节奏，返回刷新后的整份自动化状态。
///
/// ── 为什么单独一个端点，而不是让页面 PUT `auto.tasks` ─────────
/// 页面自己拼嵌套 Map 有两条已知的错法：发扁平子键（`auto.tasks.extract`）
/// 会被 `find()` 判成未知键**静默丢掉**（开关点了刷新又弹回去，且没有报错）；
/// 发深合并形状则删不掉旧节奏字段（从「每天 11:00」改成「每隔 30 分钟」后，
/// `daily` 残留，`next_due` 仍然按天跑）。两条都是「页面看不见的坏状态」，
/// 交给调度器自己收口最省事。
///
/// 返回整份 `status()`：页面拿到就能直接替换，不用再发一次 GET（两次请求
/// 之间调度器可能刚好跑了一轮，先 G 后 G 会看到跳变）。
pub async fn post_auto_task(State(_state): State<ServerState>, body: Bytes) -> Response {
    let payload = match parse_body(&body) {
        Ok(value) => value,
        Err(error) => return errors::management_error(400, error.message),
    };
    match memory::schedule::apply_task(&payload) {
        Ok(next) => {
            // 与 `save_config` 同口径：改了配置就 +1 版本号，别的页面据此知道
            // 手里那份过期了。绕过去会出现「改了开关，配置页还显示旧值」。
            memory::bump_revision();
            ok_json(next)
        }
        Err(message) => errors::management_error(400, message),
    }
}

/// 手动执行一个任务。**同步等待结果**：用户点了「立即执行」就想看它跑成什么样，
/// 返回一个 taskId 让他再刷新一次是多余的一步。
pub async fn post_auto_run(State(_state): State<ServerState>, body: Bytes) -> Response {
    let payload = match parse_body(&body) {
        Ok(value) => value,
        Err(error) => return errors::management_error(400, error.message),
    };
    let Some(task) = payload.get("task").and_then(Value::as_str) else {
        return errors::management_error(400, "缺少 task");
    };
    if !memory::schedule::TASKS.contains(&task) {
        return errors::management_error(
            400,
            format!("未知任务：{task}（可选 {}）", memory::schedule::TASKS.join(" / ")),
        );
    }
    let project = payload.get("project").and_then(Value::as_str).map(str::to_string);
    // 任务里可能同步等模型（最长 60s×N 次），不能在异步上下文里直接阻塞
    let task_owned = task.to_string();
    let outcome = crate::server::core::blocking::run(move || {
        memory::schedule::run_now(&task_owned, project.as_deref())
    })
    .await;
    match outcome {
        Ok(outcome) => ok_json(json!({ "task": task, "outcome": outcome.to_json() })),
        Err(error) => errors::management_error(500, error.message),
    }
}

// ── 画像 ─────────────────────────────────────────────────────

/// 画像页：现有画像条目 + 生成门槛状态。
pub async fn get_profile(State(_state): State<ServerState>) -> Response {
    ok_json(memory::profile_view())
}

/// 强制重生成画像（不等门槛）。同步等待模型。
///
/// 请求体可选：`{"sub": "technical"}` 表示只重算这一类。四类是正交的，改一类
/// 结论时不该把另外三类也洗一遍（模型每次措辞都不同，无谓地重算只会让用户
/// 已经满意的结论变得陌生）。
pub async fn post_profile_build(State(_state): State<ServerState>, body: Bytes) -> Response {
    let payload = match parse_body(&body) {
        Ok(value) => value,
        Err(error) => return errors::management_error(400, error.message),
    };
    // 空 `sub` / 空体 / 不认识的 key 一律当「全量」：见 `memory::profile_sub`
    // 的兜底说明 —— 猜错的代价是少刷一类，报 400 的代价是按钮点了没反应。
    let sub = payload
        .get("sub")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_string);
    let outcome = crate::server::core::blocking::run(move || {
        memory::schedule::run_profile_now(sub.as_deref())
    })
    .await;
    match outcome {
        Ok(outcome) => ok_json(json!({ "outcome": outcome.to_json(), "profile": memory::profile_view() })),
        Err(error) => errors::management_error(500, error.message),
    }
}

/// 置顶 / 取消置顶一条画像结论（重生成时保留）。
///
/// 与通用 `POST /api/memory/update` 的差别只在语义：这个入口专门给画像页的
/// 置顶开关用，额外把 `PROFILE_PIN_TAG` 打上/摘掉，好让下一次重生成认得出
/// 「这是用户的钉子」。走通用 update 也能生效（`update()` 里有同样的分支），
/// 但前端要为此知道这个标记的存在 —— 那是磁盘格式细节，不该泄进页面。
pub async fn post_profile_pin(State(_state): State<ServerState>, body: Bytes) -> Response {
    let payload = match parse_body(&body) {
        Ok(value) => value,
        Err(error) => return errors::management_error(400, error.message),
    };
    let Some(id) = payload.get("id").and_then(Value::as_str) else {
        return errors::management_error(400, "缺少 id");
    };
    let pinned = payload.get("pinned").and_then(Value::as_bool).unwrap_or(true);
    match memory::update(id, &json!({ "pinned": pinned })) {
        Ok(value) => ok_json(json!({
            "entry": value.get("entry").cloned().unwrap_or(Value::Null),
            "profile": memory::profile_view(),
        })),
        Err(message) => errors::management_error(400, message),
    }
}

/// 解除**全部**画像置顶（批量出口）。
///
/// 对应画像页顶部「已置顶 N 条」旁边那个按钮：置顶会让条目逃过重生成，
/// 一旦某一整批都被钉住，四类条数就定型在同一个数字上（见
/// `memory::unpin_all_profile` 的说明）。逐条取消要点十几次，所以给一次性的
/// 批量入口 —— 它不做任何「该不该解」的判断，解不解除由用户点。
pub async fn post_profile_unpin_all(State(_state): State<ServerState>) -> Response {
    match memory::unpin_all_profile() {
        Ok(value) => ok_json(value),
        Err(message) => errors::management_error(500, message),
    }
}

// ── 项目卡操作 ───────────────────────────────────────────────
/// 改一张项目卡（重命名 / 置顶 / 归档）。只动登记表，不动记忆文件。
pub async fn post_project_update(State(_state): State<ServerState>, body: Bytes) -> Response {
    let payload = match parse_body(&body) {
        Ok(value) => value,
        Err(error) => return errors::management_error(400, error.message),
    };
    let Some(slug) = payload.get("slug").and_then(Value::as_str) else {
        return errors::management_error(400, "缺少 slug");
    };
    match memory::update_project(slug, &payload) {
        Ok(value) => ok_json(value),
        Err(message) => errors::management_error(400, message),
    }
}

/// 把 `from` 合并进 `into`。会逐条改写记忆的 frontmatter 与落盘路径，
/// 所以同步等待 —— 用户点完就想看到「迁移了多少条」。
pub async fn post_project_merge(State(_state): State<ServerState>, body: Bytes) -> Response {
    let payload = match parse_body(&body) {
        Ok(value) => value,
        Err(error) => return errors::management_error(400, error.message),
    };
    let from = payload.get("from").and_then(Value::as_str).unwrap_or("").to_string();
    let into = payload.get("into").and_then(Value::as_str).unwrap_or("").to_string();
    if from.is_empty() || into.is_empty() {
        return errors::management_error(400, "缺少 from / into");
    }
    let outcome = crate::server::core::blocking::run(move || memory::merge_project(&from, &into)).await;
    match outcome {
        Ok(Ok(value)) => ok_json(value),
        Ok(Err(message)) => errors::management_error(400, message),
        Err(error) => errors::management_error(500, error.message),
    }
}

// ── 导入 ─────────────────────────────────────────────────────

/// 导入页：来源清单 + 上次结果 + 扫描统计。
pub async fn get_import(State(_state): State<ServerState>) -> Response {
    let result = crate::server::core::blocking::run(memory::import::view).await;
    match result {
        Ok(value) => ok_json(value),
        Err(error) => errors::management_error(500, error.message),
    }
}

/// 干跑预览：**只读文件，不写任何东西**（除了「刚预览过」这个时间戳）。
///
/// 单独一个端点而不是给 `run` 加参数，是因为它必须在权限与审计上明显不同 ——
/// 「这个动作不会改数据」应该是端点级的承诺，不是请求体里的一个布尔。
pub async fn post_import_preview(State(_state): State<ServerState>, body: Bytes) -> Response {
    let payload = parse_body(&body).unwrap_or(Value::Null);
    let only = payload.get("path").and_then(Value::as_str).map(str::to_string);
    let limit = payload.get("limit").and_then(Value::as_u64).unwrap_or(60) as usize;
    let result = crate::server::core::blocking::run(move || memory::import::preview(only.as_deref(), limit)).await;
    match result {
        Ok(value) => ok_json(value),
        Err(error) => errors::management_error(500, error.message),
    }
}

/// 上一次干跑的结果缓存（30 分钟内有效）。
///
/// ── 为什么要有这个端点 ──────────────────────────────────────
/// 页签是条件渲染：切走就把导入组件连同 `preview` 一起卸载，回来只剩一张空表，
/// 用户只能再点一次「导入全部来源」重扫全盘。而干跑结果本来就有 30 分钟有效期
/// （真导入的门槛就按这个 TTL 放行），在有效期内它依然是这份预览。
/// 所以结果留在后端，页面重挂载时查这里把清单接回来。
pub async fn get_import_preview_last(State(_state): State<ServerState>) -> Response {
    ok_json(memory::import::last_preview())
}

/// 真导入。强制先预览（`import.dryRunFirst`），同步等待结果 ——
/// 用户点了就想知道「写进去多少条、跳过多少条」。
///
/// ⚠️ 这是**同步**端点，页面已经不用它了（改走 `start` + `status`）。
/// 保留它是因为脚本 / curl 直接调很方便；但它有两个固有毛病：请求挂着不返回
/// 就没有进度，且桌面壳 60 秒超时之后界面会报错而后台还在写。
/// 所以这里拒绝与后台任务并发：两份导入同时写 l1 容器会互相覆盖。
pub async fn post_import_run(State(_state): State<ServerState>, body: Bytes) -> Response {
    if memory::import::is_running() {
        return errors::management_error(409, "已有导入在进行中，去导入页看进度".to_string());
    }
    let payload = parse_body(&body).unwrap_or(Value::Null);
    let only = payload.get("path").and_then(Value::as_str).map(str::to_string);
    let result = crate::server::core::blocking::run(move || memory::import::run(only.as_deref())).await;
    match result {
        Ok(Ok(summary)) => ok_json(json!({ "summary": summary, "view": memory::import::view() })),
        Ok(Err(message)) => errors::management_error(400, message),
        Err(error) => errors::management_error(500, error.message),
    }
}

/// 启动后台导入。**立刻返回**，真跑在独立线程里。
///
/// ── 为什么必须有这个端点 ────────────────────────────────────
/// 页面切页签会把导入组件卸载掉，同步请求的结果就没人接收了；而几千条的导入
/// 一定超过桌面壳 60 秒的请求超时。两件事叠加，用户看到的就是「切换到别的
/// 页签，导入好像被中断了」。改成后台任务之后，界面切走再回来只要再查一次
/// `status` 就能接上，进度与结果都不会丢。
pub async fn post_import_start(State(_state): State<ServerState>, body: Bytes) -> Response {
    let payload = parse_body(&body).unwrap_or(Value::Null);
    let only = payload.get("path").and_then(Value::as_str).map(str::to_string);
    match memory::import::start(only) {
        Ok(status) => ok_json(status),
        Err(message) => errors::management_error(400, message),
    }
}

/// 后台导入的当前状态。不读盘，界面轮询用。
pub async fn get_import_status(State(_state): State<ServerState>) -> Response {
    ok_json(memory::import::status())
}

/// 增删改导入来源。整体替换而不是逐条增删：来源只有几条，整体替换让
/// 「前端删一条、后端留一条」这类不一致无从发生。
pub async fn post_import_sources(State(_state): State<ServerState>, body: Bytes) -> Response {
    let payload = match parse_body(&body) {
        Ok(value) => value,
        Err(error) => return errors::management_error(400, error.message),
    };
    let rows = payload
        .get("sources")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let mut items: Vec<memory::import::Source> = Vec::new();
    for row in &rows {
        // 接受两种形状：裸字符串（配置里的原始形态）与对象（页面表单）
        let raw = match row {
            Value::String(text) => text.clone(),
            Value::Object(map) => {
                let path = map.get("path").and_then(Value::as_str).unwrap_or("").trim();
                if path.is_empty() {
                    continue;
                }
                let format = map.get("format").and_then(Value::as_str).unwrap_or("md");
                let enabled = map.get("enabled").and_then(Value::as_bool).unwrap_or(true);
                let priority = map.get("priority").and_then(Value::as_i64).unwrap_or(0);
                format!("{path}|{format}|{enabled}|{priority}")
            }
            _ => continue,
        };
        if let Some(source) = memory::import::Source::parse(&raw) {
            items.push(source);
        }
    }
    match memory::import::save_sources(&items) {
        Ok(()) => ok_json(json!({ "view": memory::import::view() })),
        Err(message) => errors::management_error(400, message),
    }
}

// ── 导入来源清册 ─────────────────────────────────────────────

/// 12 个内置来源的探测结果。
///
/// 这个端点会**真的去读盘**（开 sqlite、递归数文件），所以它比 `/import` 贵。
/// 页面在两个时机拉它：进页签时、以及任何一个来源被启停/改路径之后。
pub async fn get_import_registry(State(_state): State<ServerState>) -> Response {
    let result = crate::server::core::blocking::run(memory::import_registry::view).await;
    match result {
        Ok(value) => ok_json(value),
        Err(error) => errors::management_error(500, error.message),
    }
}

/// 启用一个内置来源（写进 `import.sources`，现有导入链路就会读它）。
pub async fn post_import_registry_enable(State(_state): State<ServerState>, body: Bytes) -> Response {
    let payload = parse_body(&body).unwrap_or(Value::Null);
    let Some(id) = payload.get("id").and_then(Value::as_str).map(str::to_string) else {
        return errors::management_error(400, "缺少 id".to_string());
    };
    let result = crate::server::core::blocking::run(move || memory::import_registry::enable(&id)).await;
    match result {
        Ok(Ok(value)) => ok_json(value),
        Ok(Err(message)) => errors::management_error(400, message),
        Err(error) => errors::management_error(500, error.message),
    }
}

/// 停用一个内置来源（从 `import.sources` 移除 + 记进忽略名单）。
pub async fn post_import_registry_disable(State(_state): State<ServerState>, body: Bytes) -> Response {
    let payload = parse_body(&body).unwrap_or(Value::Null);
    let Some(id) = payload.get("id").and_then(Value::as_str).map(str::to_string) else {
        return errors::management_error(400, "缺少 id".to_string());
    };
    let result = crate::server::core::blocking::run(move || memory::import_registry::disable(&id)).await;
    match result {
        Ok(Ok(value)) => ok_json(value),
        Ok(Err(message)) => errors::management_error(400, message),
        Err(error) => errors::management_error(500, error.message),
    }
}

/// 改一个内置来源的路径（写 `import.overrides`，并把新路径同步进 `import.sources`）。
pub async fn post_import_registry_path(State(_state): State<ServerState>, body: Bytes) -> Response {
    let payload = parse_body(&body).unwrap_or(Value::Null);
    let Some(id) = payload.get("id").and_then(Value::as_str).map(str::to_string) else {
        return errors::management_error(400, "缺少 id".to_string());
    };
    let path = payload.get("path").and_then(Value::as_str).unwrap_or("").to_string();
    let result = crate::server::core::blocking::run(move || memory::import_registry::set_path(&id, &path)).await;
    match result {
        Ok(Ok(value)) => ok_json(value),
        Ok(Err(message)) => errors::management_error(400, message),
        Err(error) => errors::management_error(500, error.message),
    }
}

/// 加一条自定义来源。走「追加」而不是整体替换，页面就不必知道全部行。
pub async fn post_import_registry_add(State(_state): State<ServerState>, body: Bytes) -> Response {
    let payload = parse_body(&body).unwrap_or(Value::Null);
    let path = payload.get("path").and_then(Value::as_str).unwrap_or("").to_string();
    let format = payload.get("format").and_then(Value::as_str).unwrap_or("").to_string();
    let priority = payload.get("priority").and_then(Value::as_i64).unwrap_or(0);
    let result = crate::server::core::blocking::run(move || {
        memory::import_registry::add(&path, &format, priority)
    })
    .await;
    match result {
        Ok(Ok(value)) => ok_json(value),
        Ok(Err(message)) => errors::management_error(400, message),
        Err(error) => errors::management_error(500, error.message),
    }
}

// ── 去重巡检 ─────────────────────────────────────────────────

/// 全库去重巡检。同步等结果 —— 它只产建议不写记忆，但会读全库。
pub async fn post_dedup_scan(State(_state): State<ServerState>) -> Response {
    let result = crate::server::core::blocking::run(memory::dedup_scan).await;
    match result {
        Ok(value) => ok_json(value),
        Err(error) => errors::management_error(500, error.message),
    }
}

// ── WebDAV 同步 ──────────────────────────────────────────────

/// 同步页顶部：配置摘要 + 设备 + 冲突计数 + 上次结果。
pub async fn get_sync(State(_state): State<ServerState>) -> Response {
    let mut payload = memory::sync::status();
    if let Some(map) = payload.as_object_mut() {
        map.insert("devices".into(), memory::sync::devices());
        map.insert("skippedPaths".into(), memory::sync::skip_list());
    }
    ok_json(payload)
}

/// 测连接。**只读**：不做 MKCOL、不传包，避免「点一下测试就在远端留下目录」。
///
/// ── 为什么带一个可选 body ──────────────────────────────────
/// 配置页的「测连接」坐在三个输入框旁边，用户想「用刚填的值先验一下再保存」。
/// 带 body 就用 body 里的值（空的字段沿用已保存的），不带就测已保存的那份 ——
/// 「同步状态」卡里那个「测连接」发的正是空 body。
pub async fn post_sync_test(State(_state): State<ServerState>, body: Bytes) -> Response {
    let probe = if body.is_empty() {
        None
    } else {
        match parse_body(&body) {
            Ok(value) if value.is_null() || value.as_object().map(|map| map.is_empty()).unwrap_or(false) => None,
            Ok(value) => match serde_json::from_value::<memory::sync::Probe>(value) {
                Ok(probe) => Some(probe),
                Err(error) => return errors::management_error(400, format!("测试请求格式不对：{error}")),
            },
            Err(error) => return errors::management_error(400, error.message),
        }
    };
    let result = match probe {
        Some(probe) => {
            crate::server::core::blocking::run(move || memory::sync::test_connection_with(probe)).await
        }
        None => crate::server::core::blocking::run(memory::sync::test_connection).await,
    };
    match result {
        Ok(value) => ok_json(value),
        Err(error) => errors::management_error(500, error.message),
    }
}

/// 「保存设置」：同步页那张凭据卡 + 模块目录卡的统一保存入口。
///
/// ── 为什么单独一个端点，而不是让它走 `PUT /api/memory/config` ────
/// 那张卡片的语义是「这一组字段一起保存」，不参与配置页的草稿层（配置页是
/// 「改一堆、最后统一保存」）。若走同一个端点，用户点完这里配置页的草稿会被
/// 顶上来的新值覆盖，而配置页还以为自己没保存 —— 两个正交的界面互相打架。
///
/// ── 接受哪些键 ────────────────────────────────────────────
/// **只接受 `sync.` 开头的旋钮**（清单从 schema 里现取，不在这里抄一份）。
/// 于是加一个同步旋钮时这个端点自动跟上，而它永远不可能变成「任意写配置」
/// 的后门。秘密字段（密码 / 口令）沿用 `config::apply_one` 的空串语义：
/// 空串 = 保留库里那份，界面从不下发原文。
pub async fn post_sync_setup(State(_state): State<ServerState>, body: Bytes) -> Response {
    let payload = match parse_body(&body) {
        Ok(value) => value,
        Err(error) => return errors::management_error(400, error.message),
    };
    let Some(object) = payload.as_object() else {
        return errors::management_error(400, "请求体必须是 JSON 对象");
    };
    let mut patch = serde_json::Map::new();
    for (key, value) in object {
        if !key.starts_with("sync.") {
            return errors::management_error(400, format!("{key} 不属于同步设置"));
        }
        if memory_config::find(key).is_none() {
            return errors::management_error(400, format!("未知的同步配置项：{key}"));
        }
        // 远端目录名会被直接拼进 URL 路径，`../` 能跑出远端目录 —— 在入口
        // 拦住比在拼 URL 处拦更早，且错误信息能指到具体字段。
        if key.ends_with("remoteDir") {
            if let Some(text) = value.as_str() {
                if text.contains("..") || text.contains('\\') {
                    return errors::management_error(400, format!("{key} 不能包含 .. 或反斜杠"));
                }
            }
        }
        patch.insert(key.clone(), value.clone());
    }
    if patch.is_empty() {
        return errors::management_error(400, "没有要保存的字段");
    }
    // 走 `memory::save_config` 而不是裸 `config::patch`：它是配置写入的唯一
    // 入口，除了落盘还会把内存版本号 +1 —— 页面据此判断「手里这份是不是过期了」。
    // 在这里绕过去，配置改了但版本号不动，页面就不会重取 schema / status。
    match memory::save_config(&Value::Object(patch)) {
        Ok(_) => ok_json(json!({
            "values": memory_config::flat(),
            "status": memory::sync::status(),
        })),
        Err(message) => errors::management_error(400, message),
    }
}

/// 「清除配置」：把 `sync.` 下的自定义值全部恢复默认（凭据一起清掉）。
///
/// 只动 `sync.*`：清除同步配置不该顺手把记忆的检索权重、自动化节奏一起重置。
/// 已同步的数据与远端包**不动** —— 这个按钮清的是「怎么连」，不是「同步过什么」。
pub async fn post_sync_reset(State(_state): State<ServerState>) -> Response {
    let keys: Vec<String> = memory_config::schema()
        .iter()
        .filter(|knob| knob.key.starts_with("sync."))
        .map(|knob| knob.key.to_string())
        .collect();
    match memory_config::reset(&keys) {
        Ok(_) => ok_json(json!({
            "values": memory_config::flat(),
            "status": memory::sync::status(),
        })),
        Err(message) => errors::management_error(400, message),
    }
}

/// 立即同步。同步等待：用户点「立即同步」就想看到下行/上行/冲突的条数。
pub async fn post_sync_run(State(_state): State<ServerState>) -> Response {
    let outcome = crate::server::core::blocking::run(|| memory::sync::run(true)).await;
    match outcome {
        Ok(outcome) => ok_json(json!({
            "outcome": outcome.to_json(),
            "status": memory::sync::status(),
        })),
        Err(error) => errors::management_error(500, error.message),
    }
}

/// 冲突队列。`?module=skills` / `?module=memory` 只看那一个模块；不传 = 全部。
///
/// ── 为什么加参数（2026-12-10）────────────────────────────────
/// 冲突裁决从 WebDAV 同步页搬回各自模块的页面之后，同一份队列有两个读者：
/// 技能仓库页只要技能、记忆中枢「待确认」只要记忆。两页都读全量再前端过滤是
/// 错的 —— 后端有 `LIMIT 200`，第 201 条起目标模块的条目会被静默丢掉，
/// 界面数字（`count`）却照旧报全量，看起来像「显示 5 条、实际还有 300 条没列」。
///
/// 认不出的模块名按「全部」处理而不是报错：筛选条件来自 URL，旧前端或手改的
/// 链接不该让整块变成错误框（口径同 `get_sync_log`）。
pub async fn get_sync_conflicts(
    State(_state): State<ServerState>,
    Query(params): Query<HashMap<String, String>>,
) -> Response {
    let module = params
        .get("module")
        .map(String::as_str)
        .filter(|module| !module.is_empty() && *module != "all");
    ok_json(memory::sync::conflicts(module))
}

/// 裁决一条冲突。三种裁决的语义见 `sync::resolve_conflict` 的注释。
pub async fn post_sync_conflict(State(_state): State<ServerState>, body: Bytes) -> Response {
    let payload = match parse_body(&body) {
        Ok(value) => value,
        Err(error) => return errors::management_error(400, error.message),
    };
    let Some(id) = payload.get("id").and_then(Value::as_i64) else {
        return errors::management_error(400, "缺少 id");
    };
    let resolution = payload
        .get("resolution")
        .and_then(Value::as_str)
        .unwrap_or("local");
    if !matches!(resolution, "local" | "remote" | "ignore") {
        return errors::management_error(
            400,
            format!("未知的裁决方式：{resolution}（可选 local / remote / ignore）"),
        );
    }
    let resolution = resolution.to_string();
    // 裁决完回哪一份队列：调用方可以带 `module`（技能仓库页带 `skills`、记忆页
    // 带 `memory`），不带就回全量。不按「那条冲突自己的模块」去猜 —— 猜对了
    // 是运气，猜错了前端会用一个它不认识的队列覆盖自己那一栏。
    let module = payload
        .get("module")
        .and_then(Value::as_str)
        .filter(|module| !module.is_empty() && *module != "all")
        .map(str::to_string);
    let outcome = crate::server::core::blocking::run(move || {
        memory::sync::resolve_conflict(id, &resolution)
    })
    .await;
    match outcome {
        Ok(Ok(())) => ok_json(json!({
            "ok": true,
            "conflicts": memory::sync::conflicts(module.as_deref()),
        })),
        Ok(Err(message)) => errors::management_error(400, message),
        Err(error) => errors::management_error(500, error.message),
    }
}

pub async fn get_sync_log(State(_state): State<ServerState>, Query(params): Query<HashMap<String, String>>) -> Response {
    // `module` 可选：不传 = 四模块合计（页面标题行），传了 = 只看那一条通道。
    // 认不出模块名时按「全部」处理而不是报错：筛选条件来自 URL，旧前端或手改
    // 的链接不该让整张卡变成错误框。
    let module = params
        .get("module")
        .map(String::as_str)
        .filter(|module| !module.is_empty() && *module != "all");
    ok_json(memory::sync::log_entries(
        number(&params, "limit").unwrap_or(100),
        module,
    ))
}

/// 同步预览：本地会打进包的文件清单（不含内容）。
pub async fn get_sync_preview(State(_state): State<ServerState>) -> Response {
    ok_json(memory::sync::local_snapshot())
}

fn with_id(body: Bytes, handler: fn(&str) -> Result<Value, String>) -> Response {
    let payload = match parse_body(&body) {
        Ok(value) => value,
        Err(error) => return errors::management_error(400, error.message),
    };
    let Some(id) = payload.get("id").and_then(Value::as_str) else {
        return errors::management_error(400, "缺少 id");
    };
    match handler(id) {
        Ok(value) => ok_json(value),
        Err(message) => errors::management_error(400, message),
    }
}

fn strings(value: Option<&Value>) -> Vec<String> {
    value
        .and_then(Value::as_array)
        .map(|items| {
            items
                .iter()
                .filter_map(|item| item.as_str().map(str::to_string))
                .collect()
        })
        .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::pick_index;

    fn ids(items: &[&str]) -> Vec<String> {
        items.iter().map(|item| item.to_string()).collect()
    }

    /// 留空 = 第一把可用 key，并且标为「替用户挑的」。
    ///
    /// 这条守的是界面那句文案：旧实现把空串当 id 查，必然 400，用户照着
    /// 「留空 = 默认」操作只会得到「所选 API Key 不存在」。
    #[test]
    fn blank_falls_back_to_the_first_key() {
        let available = ids(&["legacy", "k-2"]);
        assert_eq!(pick_index(&available, "").unwrap(), (0, true));
        // 前后空白也算留空 —— 输入框里粘进来的值经常带空格
        assert_eq!(pick_index(&available, "   ").unwrap(), (0, true));
    }

    /// 一把都没有时必须告诉他去哪建，而不是「不存在」。
    #[test]
    fn blank_with_no_keys_says_how_to_create_one() {
        let error = pick_index(&[], "").unwrap_err();
        assert!(error.contains("API Key"), "{error}");
        assert!(error.contains("建"), "错误里要给出下一步动作：{error}");
    }

    /// 指定了 id 就是精确匹配，不做前缀 / 模糊匹配。
    ///
    /// 模糊匹配在这里是危险的：`k-1` 和 `k-11` 都会命中前者，用户选了 B 却写进
    /// 客户端 A 的 key —— 界面上完全看不出来（两者都能连通）。
    #[test]
    fn explicit_id_matches_exactly() {
        let available = ids(&["k-1", "k-11"]);
        assert_eq!(pick_index(&available, "k-11").unwrap(), (1, false));
        assert_eq!(pick_index(&available, "k-1").unwrap(), (0, false));
    }

    /// 指定的 id 不在可用清单里（停用 / 已删 / 手改配置）→ 报错，不静默换成别的。
    ///
    /// 静默回落会让「我明明选了 B，怎么客户端用的是 A」变成无法排查的问题。
    #[test]
    fn unknown_id_is_rejected() {
        let available = ids(&["k-1"]);
        assert!(pick_index(&available, "k-2").is_err());
        assert!(pick_index(&[], "k-1").is_err());
    }
}
