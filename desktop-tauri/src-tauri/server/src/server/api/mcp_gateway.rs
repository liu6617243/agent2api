//! MCP 网关管理接口（`/api/mcp-gateway/*`）。
//!
//! GET  /api/mcp-gateway/overview      概览（下游数 / 开关 / 端点）
//! GET  /api/mcp-gateway/downstreams   下游清单（脱敏）
//! POST /api/mcp-gateway/downstreams   新增下游
//! GET  /api/mcp-gateway/downstream/{id}  单个下游
//! PUT  /api/mcp-gateway/downstream/{id}  更新下游
//! DELETE /api/mcp-gateway/downstream/{id} 删除下游
//! POST /api/mcp-gateway/downstream/{id}/toggle  启停
//! POST /api/mcp-gateway/refresh       刷新聚合目录
//! GET  /api/mcp-gateway/tools         当前聚合工具目录
//! POST /api/mcp-gateway/call          管理台试调用
//! GET  /api/mcp-gateway/config        配置
//! PUT  /api/mcp-gateway/config        更新配置
//! POST /api/mcp-gateway/import        从已登记的自定义 MCP 导入
//! GET  /api/mcp-gateway/discover      扫描本机 AI 工具的 MCP 配置（只读，不回传密钥值）
//! POST /api/mcp-gateway/import/discovered  从扫描结果导入一个 server

use axum::body::Bytes;
use axum::extract::{Path, Query, State};
use axum::http::HeaderMap;
use axum::response::Response;
use std::collections::HashMap;

use serde_json::{json, Value};

use crate::server::core::mcp_gateway as gw;
use crate::server::core::tool_services::{custom_mcp, McpRequestContext};
use crate::server::errors;
use crate::server::http::{ok_json, parse_body};
use crate::server::ServerState;

fn bad(error: String) -> Response {
    errors::management_error(400, error)
}

fn not_found() -> Response {
    errors::management_error(404, "未找到该下游 MCP")
}

/// 管理台的请求上下文。
///
/// 管理面走管理员会话鉴权，没有 API Key、通常也没有 `X-Agent`。内置服务只要有
/// ctx 就能跑 `tools/list`；`agent` 为空只影响管理台「试调用」写记忆的落点
/// （会进 `l1/mcp/`）—— 正常客户端经 `/mcp/gateway` 调用时那个头是安装器写进
/// 配置的，不经过这里。
///
/// `scope: None` 表示不受限，与管理员权限一致；`key_source: None` 同理。
fn admin_context(state: &ServerState, headers: &HeaderMap) -> McpRequestContext {
    let agent = headers
        .get("x-agent")
        .and_then(|value| value.to_str().ok())
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_string);
    McpRequestContext {
        base_url: format!("http://127.0.0.1:{}", state.port),
        store: state.store().clone(),
        scope: None,
        key_source: None,
        state: state.clone(),
        source: crate::server::request_stats::RequestSource::default(),
        owner: String::new(),
        agent,
    }
}

/* ─── 概览 / 配置 ─────────────────────────────────────────── */

pub async fn get_overview(State(state): State<ServerState>) -> Response {
    // 端口要带上：前端那张「统一入口」卡片要显示能直接粘进 AI 工具的完整地址，
    // 只给 `/mcp/gateway` 用户不知道该配哪个主机和端口。
    ok_json(gw::overview(state.port))
}

pub async fn get_config() -> Response {
    let cfg = gw::load();
    ok_json(json!({
        "enabled": cfg.enabled,
        "discoveryLimit": cfg.discovery_limit,
    }))
}

pub async fn put_config(body: Bytes) -> Response {
    let payload = match parse_body(&body) {
        Ok(v) => v,
        Err(e) => return bad(e.message),
    };
    let enabled = payload.get("enabled").and_then(Value::as_bool);
    let discovery_limit = payload.get("discoveryLimit").and_then(Value::as_u64).map(|n| n as usize);
    match gw::set_config(enabled, discovery_limit) {
        Ok(_) => ok_json(json!({ "ok": true })),
        Err(e) => bad(e),
    }
}

/* ─── 下游 CRUD ───────────────────────────────────────────── */

pub async fn list_downstreams() -> Response {
    let cfg = gw::load();
    let items: Vec<Value> = cfg.downstreams.iter().map(gw::downstream_view).collect();
    ok_json(json!({ "downstreams": items }))
}

pub async fn create_downstream(body: Bytes) -> Response {
    let payload = match parse_body(&body) {
        Ok(v) => v,
        Err(e) => return bad(e.message),
    };
    let input: gw::DownstreamInput = match serde_json::from_value(payload) {
        Ok(v) => v,
        Err(e) => return bad(format!("下游参数无效：{e}")),
    };
    match gw::create(input) {
        Ok(d) => ok_json(gw::downstream_view(&d)),
        Err(e) => bad(e),
    }
}

pub async fn get_downstream(Path(id): Path<String>) -> Response {
    let cfg = gw::load();
    match cfg.downstreams.iter().find(|d| d.id == id) {
        Some(d) => ok_json(gw::downstream_view(d)),
        None => not_found(),
    }
}

pub async fn update_downstream(Path(id): Path<String>, body: Bytes) -> Response {
    let payload = match parse_body(&body) {
        Ok(v) => v,
        Err(e) => return bad(e.message),
    };
    let input: gw::DownstreamInput = match serde_json::from_value(payload) {
        Ok(v) => v,
        Err(e) => return bad(format!("下游参数无效：{e}")),
    };
    match gw::update_item(&id, input) {
        Ok(d) => ok_json(gw::downstream_view(&d)),
        Err(e) => if e.contains("未找到") { not_found() } else { bad(e) },
    }
}

pub async fn delete_downstream(Path(id): Path<String>) -> Response {
    match gw::delete(&id) {
        Ok(()) => ok_json(json!({ "ok": true })),
        Err(e) => if e.contains("未找到") { not_found() } else { bad(e) },
    }
}

pub async fn toggle_downstream(Path(id): Path<String>, body: Bytes) -> Response {
    let payload = parse_body(&body).unwrap_or(Value::Null);
    let enabled = payload.get("enabled").and_then(Value::as_bool).unwrap_or(true);
    match gw::set_enabled(&id, enabled) {
        Ok(()) => ok_json(json!({ "ok": true, "enabled": enabled })),
        Err(e) => if e.contains("未找到") { not_found() } else { bad(e) },
    }
}

/* ─── 目录 / 试调用 ───────────────────────────────────────── */

pub async fn refresh(State(state): State<ServerState>, headers: HeaderMap) -> Response {
    // 必须带 ctx：内置服务（记忆中枢）要靠它在进程内拉 tools/list。没有 ctx 时
    // 内置那份拉不到，目录里就只剩下游工具 —— 用户会以为「装完就有」的那份丢了。
    let context = admin_context(&state, &headers);
    ok_json(gw::refresh_catalog(Some(&context)).await)
}

pub async fn list_tools() -> Response {
    // 不主动刷新：首次进页面若目录为空，前端会调 refresh。
    let tools = gw::list_tools_view().await;
    ok_json(json!({ "tools": tools }))
}

pub async fn call_tool(
    State(state): State<ServerState>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    let payload = match parse_body(&body) {
        Ok(v) => v,
        Err(e) => return bad(e.message),
    };
    let name = payload.get("name").and_then(Value::as_str).unwrap_or("");
    let args = payload.get("arguments").cloned().unwrap_or_else(|| json!({}));
    let context = admin_context(&state, &headers);
    match gw::try_call(name, &args, Some(&context)).await {
        Ok(result) => ok_json(json!({ "ok": true, "result": result })),
        Err(e) => ok_json(json!({ "ok": false, "error": e })),
    }
}

/* ─── 从自定义 MCP 导入 ───────────────────────────────────── */

pub async fn import_from_custom(Query(query): Query<HashMap<String, String>>) -> Response {
    let id = query.get("id").map(String::as_str).unwrap_or("");
    let server = match custom_mcp::find(id) {
        Some(s) => s,
        None => return not_found(),
    };
    // 复用自定义 MCP 的 server_name / url / transport，密钥条目需重新加密到网关域。
    // 这里只导入结构（不含密钥值），密钥由用户在网关页补填 —— 避免跨作用域明文解密。
    let input = gw::DownstreamInput {
        server_name: Some(server.server_name.clone()),
        name: Some(server.name.clone()),
        description: Some(server.description.clone()),
        transport: Some(server.transport.as_str().to_string()),
        url: Some(server.url.clone()),
        headers: Vec::new(),
        command: Some(server.command.clone()),
        args: server.args.clone(),
        env: Vec::new(),
        cwd: Some(server.cwd.clone()),
        timeout_seconds: Some(server.timeout_seconds),
        enabled: Some(server.enabled),
        lifecycle: Some("lazy".into()),
    };
    match gw::create(input) {
        Ok(d) => ok_json(gw::downstream_view(&d)),
        Err(e) => bad(e),
    }
}

/* ─── 从本机 AI 工具配置导入 ─────────────────────────────── */

/// 扫描 `~/.workbuddy/mcp.json`、`~/.claude.json`、`~/.cursor/mcp.json`、
/// VS Code / Trae / Windsurf 的 `mcp.json`、Codex 的 `config.toml` 等。
/// 只读，且**不回传密钥值**（env / headers 只给键名）。
pub async fn discover() -> Response {
    ok_json(gw::discover::scan())
}

pub async fn import_discovered(body: Bytes) -> Response {
    let payload = match parse_body(&body) {
        Ok(v) => v,
        Err(e) => return bad(e.message),
    };
    let source = payload.get("source").and_then(Value::as_str).unwrap_or("").trim();
    let name = payload.get("name").and_then(Value::as_str).unwrap_or("").trim();
    if source.is_empty() || name.is_empty() {
        return bad("需要指定 source 和 name".into());
    }
    match gw::discover::import(source, name) {
        Ok(view) => ok_json(view),
        Err(e) => bad(e),
    }
}
