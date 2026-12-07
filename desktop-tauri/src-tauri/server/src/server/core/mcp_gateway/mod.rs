//! MCP 网关（资源库 → MCP 网关页；对外统一入口 `POST /mcp/gateway`）。
//!
//! 定位：把用户登记的多个下游 MCP（stdio / HTTP / Streamable HTTP / SSE）聚合到
//! 一个稳定入口。AI 工具只配这一个地址，通过少量「网关工具」按需发现并调用
//! 下游能力，不必为每个下游 MCP 各配一次、也不必一次性加载全部工具 schema。
//!
//! 设计借鉴（2026-12-06 分析，见 `.workbuddy/tmp/` 的调研笔记）：
//!   · eraycc/mcp-manager-gateway：渐进披露发现、发现/调用分离、lazy 启动、
//!     失败计数阈值保护上次成功目录、能力预算上限；
//!   · 2Wgmqra4ZuDMex/mcp-proxy-gateway：list/search/get/call 四工具编排、
//!     全量/智能双模式、同名工具多来源的优先级路由。
//! 平台级能力（用户/令牌/OAuth/审计/限流/统计）刻意不做 —— 对 agent2api 太重。
//!
//! 安全边界：
//!   · headers / env 的值落盘前经 `crypto::seal(SecretScope::Accounts)` 加密；
//!     管理 API 只回脱敏预览（`valueHint`），只在真正连下游时在内存解密；
//!   · 下游地址只允许 http / https（禁 file、gopher 等协议）；本机回环地址
//!     不拦 —— 大量 MCP 本身就是 127.0.0.1 上的本地服务，拦了反而不可用；
//!   · 对外 MCP 端点复用网关 Key 鉴权（`model_access::authenticate`，见 tool_runtime）。
//!
//! 配置存 `kv.mcpGateway` 一行（与 `toolServices` 同级，用同样的事务式读改写）。

use std::collections::{BTreeMap, BTreeSet};
use std::sync::OnceLock;

use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};

use crate::server::core::crypto::{self, SecretScope};

/// 本机 AI 工具 MCP 配置扫描（「从已登记 MCP 导入」的第二个数据源）。
pub mod discover;

pub const KEY_MCP_GATEWAY: &str = "mcpGateway";
pub const GW_ID_PREFIX: &str = "gw-";
pub const MAX_DOWNSTREAMS: usize = 100;
/// 子模块 `discover` 导入外部配置时复用同一上限。
pub(crate) const MAX_VALUE_BYTES: usize = 8192;
const MAX_ARGS: usize = 128;
const MAX_KV_ENTRIES: usize = 64;

/// 前缀分隔符：下游工具对外暴露为 `<server_name><SEP><tool_name>`，避免同名冲突。
pub const PREFIX_SEPARATOR: &str = "__";

/// 网关对外暴露的四个工具（渐进式发现，见文件头）。
pub const TOOL_LIST: &str = "gateway_list_tools";
pub const TOOL_SEARCH: &str = "gateway_search_tools";
pub const TOOL_GET: &str = "gateway_get_tool";
pub const TOOL_CALL: &str = "gateway_call_tool";

/// 单次发现默认返回数 / 上限。
pub const DEFAULT_DISCOVERY_LIMIT: usize = 50;
pub const MAX_DISCOVERY_LIMIT: usize = 200;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Transport {
    Http,
    Sse,
    Stdio,
}

impl Transport {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Http => "http",
            Self::Sse => "sse",
            Self::Stdio => "stdio",
        }
    }
    fn parse(raw: &str) -> Self {
        match raw {
            "sse" => Self::Sse,
            "stdio" => Self::Stdio,
            _ => Self::Http,
        }
    }
}

/// 落盘的密钥条目（加密值 + 脱敏提示）。
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct SecretEntry {
    pub key: String,
    pub encrypted_value: String,
    pub value_hint: String,
}

/// 一个下游 MCP 的配置。
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct Downstream {
    pub id: String,
    pub server_name: String,
    pub name: String,
    pub description: String,
    pub transport: Transport,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub url: String,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub headers: Vec<SecretEntry>,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub command: String,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub args: Vec<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub env: Vec<SecretEntry>,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub cwd: String,
    pub timeout_seconds: u64,
    pub enabled: bool,
    /// lazy：第一次真实调用才连；eager：刷新目录时就连。
    pub lifecycle: String,
    pub created_at: i64,
    pub updated_at: i64,
}

impl Default for Downstream {
    fn default() -> Self {
        Self {
            id: String::new(),
            server_name: String::new(),
            name: String::new(),
            description: String::new(),
            transport: Transport::Http,
            url: String::new(),
            headers: Vec::new(),
            command: String::new(),
            args: Vec::new(),
            env: Vec::new(),
            cwd: String::new(),
            timeout_seconds: 30,
            enabled: true,
            lifecycle: "lazy".into(),
            created_at: 0,
            updated_at: 0,
        }
    }
}

// `#[serde(default)]` 让 serde 派生 Deserialize 时要求整个类型实现 Default，
// 缺了它三平台 cargo test 都会报 E0277（本机纯文本预检查不出 trait bound）。
#[derive(Clone, Debug, Default, Deserialize)]
#[serde(default)]
pub struct SecretInput {
    pub key: String,
    pub value: Option<String>,
    #[serde(default)]
    pub keep: bool,
}

#[derive(Clone, Debug, Deserialize)]
#[serde(default)]
pub struct DownstreamInput {
    pub server_name: Option<String>,
    pub name: Option<String>,
    pub description: Option<String>,
    pub transport: Option<String>,
    pub url: Option<String>,
    pub headers: Vec<SecretInput>,
    pub command: Option<String>,
    pub args: Vec<String>,
    pub env: Vec<SecretInput>,
    pub cwd: Option<String>,
    pub timeout_seconds: Option<u64>,
    pub enabled: Option<bool>,
    pub lifecycle: Option<String>,
}

impl Default for DownstreamInput {
    fn default() -> Self {
        Self {
            server_name: None, name: None, description: None, transport: None, url: None,
            headers: Vec::new(), command: None, args: Vec::new(), env: Vec::new(), cwd: None,
            timeout_seconds: None, enabled: None, lifecycle: None,
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct GatewayConfig {
    pub enabled: bool,
    pub downstreams: Vec<Downstream>,
    /// 发现默认返回数。
    pub discovery_limit: usize,
}

impl Default for GatewayConfig {
    fn default() -> Self {
        Self { enabled: true, downstreams: Vec::new(), discovery_limit: DEFAULT_DISCOVERY_LIMIT }
    }
}

fn now_secs() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

fn new_id() -> String {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    format!("{}{:x}", GW_ID_PREFIX, nanos)
}

/* ─── 配置读写（事务式，读改写在配置锁内完成） ─────────────── */

fn parse_config(value: &Value) -> GatewayConfig {
    if value.is_null() {
        return GatewayConfig::default();
    }
    serde_json::from_value::<GatewayConfig>(value.clone())
        .unwrap_or_default()
        .normalized()
}

impl GatewayConfig {
    fn normalized(mut self) -> Self {
        self.discovery_limit = self.discovery_limit.clamp(1, MAX_DISCOVERY_LIMIT);
        if self.downstreams.len() > MAX_DOWNSTREAMS {
            self.downstreams.truncate(MAX_DOWNSTREAMS);
        }
        for d in &mut self.downstreams {
            if d.timeout_seconds < 5 { d.timeout_seconds = 5; }
            if d.timeout_seconds > 600 { d.timeout_seconds = 600; }
            if d.lifecycle.is_empty() { d.lifecycle = "lazy".into(); }
        }
        self
    }
}

pub fn load() -> GatewayConfig {
    crate::server::config::current()
        .raw()
        .get(KEY_MCP_GATEWAY)
        .map(parse_config)
        .unwrap_or_default()
}

fn update(mutate: impl FnOnce(&mut GatewayConfig) -> Result<(), String>) -> Result<GatewayConfig, String> {
    let mut result: Option<GatewayConfig> = None;
    let mut failure: Option<String> = None;
    let saved = crate::server::config::update_raw_field_with(KEY_MCP_GATEWAY, |value| {
        let mut current = parse_config(value);
        if let Err(error) = mutate(&mut current) {
            failure = Some(error);
            return;
        }
        let current = current.normalized();
        // 必须写回 value：update_raw_field_with 只持久化闭包对 value 的改动，
        // 只存进 result 不写回 = 配置改了但没落盘（与 tool_services::try_update 同构）。
        if let Ok(serialized) = serde_json::to_value(&current) {
            *value = serialized;
            result = Some(current);
        }
    });
    if let Some(error) = failure {
        return Err(error);
    }
    match (saved, result) {
        (true, Some(config_value)) => Ok(config_value),
        _ => Err("保存 MCP 网关配置失败".into()),
    }
}

/* ─── 校验与密钥处理 ───────────────────────────────────────── */

fn validate_server_name(raw: &str) -> Result<String, String> {
    let name = raw.trim();
    if name.is_empty() || name.len() > 64 {
        return Err("服务名不能为空且不能超过 64 个字符".into());
    }
    if !name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-') {
        return Err("服务名只能包含字母、数字、下划线和连字符".into());
    }
    Ok(name.to_string())
}

fn validate_url(raw: &str) -> Result<String, String> {
    let value = raw.trim();
    if value.is_empty() { return Err("HTTP/SSE 下游必须填地址".into()); }
    let lower = value.to_ascii_lowercase();
    if !lower.starts_with("http://") && !lower.starts_with("https://") {
        return Err("下游地址只支持 http:// 或 https://".into());
    }
    if value.len() > 2048 { return Err("下游地址过长".into()); }
    Ok(value.to_string())
}

fn seal_secret(value: &str) -> Result<(String, String), String> {
    if value.len() > MAX_VALUE_BYTES || value.contains('\0') {
        return Err("配置值过长或包含非法字符".into());
    }
    let encrypted = crypto::seal(value.as_bytes(), SecretScope::Accounts)
        .map_err(|_| "无法加密 MCP 网关敏感配置".to_string())?;
    Ok((encrypted, crate::server::core::tool_services::key_hint(value)))
}

fn open_secret(entry: &SecretEntry) -> Result<String, String> {
    if entry.encrypted_value.is_empty() { return Ok(String::new()); }
    let bytes = crypto::open(&entry.encrypted_value, SecretScope::Accounts)
        .map_err(|_| format!("无法解密配置项 {}，请重新编辑并保存", entry.key))?;
    String::from_utf8(bytes).map_err(|_| format!("配置项 {} 内容损坏", entry.key))
}

fn prepare_secrets(inputs: &[SecretInput]) -> Result<Vec<SecretEntry>, String> {
    if inputs.len() > MAX_KV_ENTRIES {
        return Err("密钥条目过多".into());
    }
    let mut out = Vec::with_capacity(inputs.len());
    for item in inputs {
        let key = item.key.trim();
        if key.is_empty() || key.len() > 128 {
            return Err("配置项名称不能为空且不能超过 128 个字符".into());
        }
        let (encrypted_value, value_hint) = if item.keep {
            // 保留原密文：调用方需已在旧对象里带上，这里没有旧值上下文，
            // 因此 keep 仅在 update 路径里被单独处理（见 merge_input）。
            (String::new(), String::new())
        } else {
            seal_secret(item.value.as_deref().unwrap_or(""))?
        };
        out.push(SecretEntry { key: key.to_string(), encrypted_value, value_hint });
    }
    Ok(out)
}

fn merge_secrets(old: &[SecretEntry], inputs: &[SecretInput]) -> Result<Vec<SecretEntry>, String> {
    if inputs.len() > MAX_KV_ENTRIES { return Err("密钥条目过多".into()); }
    let mut out = Vec::with_capacity(inputs.len());
    for item in inputs {
        let key = item.key.trim();
        if key.is_empty() || key.len() > 128 { return Err("配置项名称无效".into()); }
        if item.keep {
            let prev = old.iter().find(|e| e.key == key)
                .ok_or_else(|| format!("配置项 {} 无原值可保留", key))?;
            out.push(prev.clone());
        } else {
            let (encrypted_value, value_hint) = seal_secret(item.value.as_deref().unwrap_or(""))?;
            out.push(SecretEntry { key: key.to_string(), encrypted_value, value_hint });
        }
    }
    Ok(out)
}

/// 解密成连下游时用的明文 map（headers / env）。
fn decrypt_map(entries: &[SecretEntry]) -> Result<BTreeMap<String, String>, String> {
    let mut map = BTreeMap::new();
    for entry in entries {
        map.insert(entry.key.clone(), open_secret(entry)?);
    }
    Ok(map)
}

/* ─── 配置 CRUD ────────────────────────────────────────────── */

fn build_downstream(input: DownstreamInput, id: String) -> Result<Downstream, String> {
    let transport = Transport::parse(input.transport.as_deref().unwrap_or("http"));
    let server_name = validate_server_name(input.server_name.as_deref().unwrap_or(""))?;
    let url = if transport == Transport::Stdio {
        if input.command.as_deref().unwrap_or("").trim().is_empty() {
            return Err("stdio 下游必须填命令".into());
        }
        if input.args.len() > MAX_ARGS { return Err("命令参数过多".into()); }
        String::new()
    } else {
        validate_url(input.url.as_deref().unwrap_or(""))?
    };
    let headers = prepare_secrets(&input.headers)?;
    let env = prepare_secrets(&input.env)?;
    let timeout = input.timeout_seconds.unwrap_or(30).clamp(5, 600);
    let lifecycle = match input.lifecycle.as_deref().unwrap_or("lazy") {
        "eager" => "eager".to_string(),
        _ => "lazy".to_string(),
    };
    Ok(Downstream {
        id, server_name,
        name: input.name.unwrap_or_default(),
        description: input.description.unwrap_or_default(),
        transport, url, headers,
        command: input.command.unwrap_or_default(),
        args: input.args, env,
        cwd: input.cwd.unwrap_or_default(),
        timeout_seconds: timeout,
        enabled: input.enabled.unwrap_or(true),
        lifecycle,
        created_at: now_secs(),
        updated_at: now_secs(),
    })
}

pub fn create(input: DownstreamInput) -> Result<Downstream, String> {
    let cfg = load();
    let server_name = validate_server_name(input.server_name.as_deref().unwrap_or(""))?;
    if cfg.downstreams.iter().any(|d| d.server_name == server_name) {
        return Err(format!("服务名 {} 已被占用", server_name));
    }
    if cfg.downstreams.len() >= MAX_DOWNSTREAMS {
        return Err(format!("下游 MCP 数量已达上限 {}", MAX_DOWNSTREAMS));
    }
    let downstream = build_downstream(input, new_id())?;
    update(|cfg| {
        cfg.downstreams.push(downstream.clone());
        Ok(())
    })?;
    invalidate_catalog();
    Ok(downstream)
}

pub fn update_item(id: &str, input: DownstreamInput) -> Result<Downstream, String> {
    let cfg = load();
    let old = cfg.downstreams.iter().find(|d| d.id == id)
        .ok_or_else(|| "未找到该下游 MCP".to_string())?;
    let server_name = validate_server_name(
        input.server_name.as_deref().unwrap_or(&old.server_name)
    )?;
    if cfg.downstreams.iter().any(|d| d.id != id && d.server_name == server_name) {
        return Err(format!("服务名 {} 已被占用", server_name));
    }
    let transport = Transport::parse(input.transport.as_deref().unwrap_or(old.transport.as_str()));
    let url = if transport == Transport::Stdio {
        if input.command.as_deref().unwrap_or(&old.command).trim().is_empty() {
            return Err("stdio 下游必须填命令".into());
        }
        String::new()
    } else {
        validate_url(input.url.as_deref().unwrap_or(&old.url))?
    };
    let headers = if input.headers.is_empty() {
        old.headers.clone()
    } else {
        merge_secrets(&old.headers, &input.headers)?
    };
    let env = if input.env.is_empty() {
        old.env.clone()
    } else {
        merge_secrets(&old.env, &input.env)?
    };
    let lifecycle = match input.lifecycle.as_deref().unwrap_or(&old.lifecycle) {
        "eager" => "eager".to_string(),
        _ => "lazy".to_string(),
    };
    let downstream = Downstream {
        id: id.to_string(),
        server_name,
        name: input.name.unwrap_or_else(|| old.name.clone()),
        description: input.description.unwrap_or_else(|| old.description.clone()),
        transport, url, headers,
        command: input.command.unwrap_or_else(|| old.command.clone()),
        args: if input.args.is_empty() { old.args.clone() } else { input.args },
        env,
        cwd: input.cwd.unwrap_or_else(|| old.cwd.clone()),
        timeout_seconds: input.timeout_seconds.unwrap_or(old.timeout_seconds).clamp(5, 600),
        enabled: input.enabled.unwrap_or(old.enabled),
        lifecycle,
        created_at: old.created_at,
        updated_at: now_secs(),
    };
    update(|cfg| {
        if let Some(slot) = cfg.downstreams.iter_mut().find(|d| d.id == id) {
            *slot = downstream.clone();
        }
        Ok(())
    })?;
    invalidate_catalog();
    Ok(downstream)
}

pub fn set_enabled(id: &str, enabled: bool) -> Result<(), String> {
    update(|cfg| {
        let d = cfg.downstreams.iter_mut().find(|d| d.id == id)
            .ok_or_else(|| "未找到该下游 MCP".to_string())?;
        d.enabled = enabled;
        d.updated_at = now_secs();
        Ok(())
    })?;
    invalidate_catalog();
    Ok(())
}

pub fn delete(id: &str) -> Result<(), String> {
    update(|cfg| {
        let before = cfg.downstreams.len();
        cfg.downstreams.retain(|d| d.id != id);
        if cfg.downstreams.len() == before {
            return Err("未找到该下游 MCP".into());
        }
        Ok(())
    })?;
    invalidate_catalog();
    Ok(())
}

pub fn set_config(enabled: Option<bool>, discovery_limit: Option<usize>) -> Result<GatewayConfig, String> {
    update(|cfg| {
        if let Some(v) = enabled { cfg.enabled = v; }
        if let Some(v) = discovery_limit { cfg.discovery_limit = v.clamp(1, MAX_DISCOVERY_LIMIT); }
        Ok(())
    })
}

/* ─── 展示（脱敏） ─────────────────────────────────────────── */

fn secret_views(entries: &[SecretEntry]) -> Vec<Value> {
    entries.iter().map(|e| json!({
        "key": e.key,
        "valueHint": e.value_hint,
        "keep": true,
    })).collect()
}

pub fn downstream_view(d: &Downstream) -> Value {
    json!({
        "id": d.id,
        "serverName": d.server_name,
        "name": d.name,
        "description": d.description,
        "transport": d.transport.as_str(),
        "url": d.url,
        "command": d.command,
        "args": d.args,
        "cwd": d.cwd,
        "timeoutSeconds": d.timeout_seconds,
        "enabled": d.enabled,
        "lifecycle": d.lifecycle,
        "headers": secret_views(&d.headers),
        "env": secret_views(&d.env),
        "createdAt": d.created_at,
        "updatedAt": d.updated_at,
    })
}

pub fn overview(port: u16) -> Value {
    let cfg = load();
    let total = cfg.downstreams.len();
    let enabled = cfg.downstreams.iter().filter(|d| d.enabled).count();
    let by_transport = {
        let mut m = BTreeMap::new();
        for d in &cfg.downstreams {
            *m.entry(d.transport.as_str()).or_insert(0usize) += 1;
        }
        m
    };
    json!({
        "enabled": cfg.enabled,
        "downstreamCount": total,
        "enabledCount": enabled,
        "byTransport": by_transport,
        "discoveryLimit": cfg.discovery_limit,
        // `endpoint` 是路由路径（挂载点，给内部判断用）；
        // `endpointUrl` 才是**能直接粘进 AI 工具配置**的完整地址 ——
        // 只给 `/mcp/gateway` 这种半截路径，用户根本不知道该填哪个主机和端口。
        "endpoint": "/mcp/gateway",
        "endpointUrl": format!("http://127.0.0.1:{port}/mcp/gateway"),
    })
}

/* ─── 下游 JSON-RPC 客户端 ─────────────────────────────────── */

/// 一次下游调用的明文上下文（仅内存中存在，不落盘）。
struct DownstreamAuth {
    headers: BTreeMap<String, String>,
    env: BTreeMap<String, String>,
}

fn auth_of(d: &Downstream) -> Result<DownstreamAuth, String> {
    Ok(DownstreamAuth {
        headers: decrypt_map(&d.headers)?,
        env: decrypt_map(&d.env)?,
    })
}

/// 解析下游返回的 JSON-RPC 响应：兼容纯 JSON 与 SSE `data:` 帧。
fn parse_rpc_response(body: &str) -> Result<Value, String> {
    let trimmed = body.trim();
    if trimmed.is_empty() { return Err("下游返回空响应".into()); }
    if trimmed.starts_with('{') {
        return serde_json::from_str(trimmed).map_err(|e| format!("下游响应不是合法 JSON：{e}"));
    }
    // SSE：取最后一条 data: 帧里能解析成 JSON-RPC 的
    let mut last = None;
    for line in trimmed.lines() {
        let line = line.trim();
        if let Some(payload) = line.strip_prefix("data:") {
            let payload = payload.trim();
            if payload.starts_with('{') {
                if let Ok(value) = serde_json::from_str::<Value>(payload) {
                    if value.get("jsonrpc").is_some() || value.get("result").is_some() || value.get("error").is_some() {
                        last = Some(value);
                    }
                }
            }
        }
    }
    last.ok_or_else(|| "下游 SSE 响应中没有找到 JSON-RPC 消息".into())
}

/// 向 HTTP / Streamable HTTP 下游发一次 JSON-RPC 调用。
async fn rpc_http(d: &Downstream, auth: &DownstreamAuth, payload: &Value) -> Result<Value, String> {
    let client = reqwest::Client::builder()
        .timeout(std::time::Duration::from_secs(d.timeout_seconds))
        .build()
        .map_err(|e| format!("创建 HTTP 客户端失败：{e}"))?;
    let mut req = client
        .post(&d.url)
        .header("content-type", "application/json")
        .header("accept", "application/json, text/event-stream");
    for (k, v) in &auth.headers {
        req = req.header(k.as_str(), v.as_str());
    }
    let resp = req.json(payload).send().await
        .map_err(|e| format!("下游请求失败：{e}"))?;
    let status = resp.status();
    let body = resp.text().await
        .map_err(|e| format!("读取下游响应失败：{e}"))?;
    if !status.is_success() {
        return Err(format!("下游返回 HTTP {}：{}", status.as_u16(), truncate(&body, 200)));
    }
    parse_rpc_response(&body)
}

/// 传统 SSE 下游：先 POST 消息端点，响应体里通常直接带 JSON-RPC 结果。
/// 与 Streamable HTTP 的差异在 transport 标记；请求形态一致，差异留给
/// 只实现 legacy SSE 的服务端在 URL 里体现（用户填 /messages 端点）。
async fn rpc_sse(d: &Downstream, auth: &DownstreamAuth, payload: &Value) -> Result<Value, String> {
    rpc_http(d, auth, payload).await
}

/// stdio 下游：spawn 子进程，写一行 JSON-RPC，读一行响应。
/// 每次调用启一个进程（简单、无状态共享）；lazy 语义天然满足。
async fn rpc_stdio(d: &Downstream, auth: &DownstreamAuth, payload: &Value) -> Result<Value, String> {
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
    use tokio::process::Command;

    let mut cmd = Command::new(&d.command);
    cmd.args(&d.args)
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .kill_on_drop(true);
    if !d.cwd.is_empty() { cmd.current_dir(&d.cwd); }
    // 合并配置的 env（不继承全部系统环境变量名冲突，仅覆盖显式项）
    for (k, v) in &auth.env {
        cmd.env(k, v);
    }
    let mut child = cmd.spawn()
        .map_err(|e| format!("启动 stdio 下游失败：{e}"))?;
    let mut stdin = child.stdin.take().ok_or_else(|| "无法打开 stdio 下游 stdin".to_string())?;
    let stdout = child.stdout.take().ok_or_else(|| "无法打开 stdio 下游 stdout".to_string())?;
    let mut reader = BufReader::new(stdout);

    let mut line = serde_json::to_string(payload)
        .map_err(|e| format!("序列化请求失败：{e}"))?;
    line.push('\n');
    stdin.write_all(line.as_bytes()).await
        .map_err(|e| format!("写入 stdio 下游失败：{e}"))?;
    stdin.flush().await
        .map_err(|e| format!("刷新 stdio 下游失败：{e}"))?;
    drop(stdin);

    let mut response_line = String::new();
    let read = tokio::time::timeout(
        std::time::Duration::from_secs(d.timeout_seconds),
        reader.read_line(&mut response_line),
    ).await.map_err(|_| "读取 stdio 下游响应超时".to_string())?
     .map_err(|e| format!("读取 stdio 下游响应失败：{e}"))?;
    if read == 0 { return Err("stdio 下游提前关闭，无响应".into()); }
    let _ = child.wait().await;
    parse_rpc_response(&response_line)
}

async fn rpc_call(d: &Downstream, payload: &Value) -> Result<Value, String> {
    let auth = auth_of(d)?;
    match d.transport {
        Transport::Http => rpc_http(d, &auth, payload).await,
        Transport::Sse => rpc_sse(d, &auth, payload).await,
        Transport::Stdio => rpc_stdio(d, &auth, payload).await,
    }
}

fn truncate(s: &str, max: usize) -> String {
    if s.chars().count() <= max { return s.to_string(); }
    s.chars().take(max).collect::<String>() + "…"
}

/// 拉一个下游的工具清单（tools/list）。返回原始 tools 数组。
async fn fetch_tools(d: &Downstream) -> Result<Vec<Value>, String> {
    let payload = json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "tools/list",
        "params": {},
    });
    let resp = rpc_call(d, &payload).await?;
    if let Some(error) = resp.get("error") {
        return Err(format!("下游 tools/list 报错：{}", error));
    }
    let tools = resp.get("result")
        .and_then(|r| r.get("tools"))
        .and_then(|t| t.as_array())
        .cloned()
        .ok_or_else(|| "下游 tools/list 响应缺少 tools 数组".to_string())?;
    Ok(tools)
}

/* ─── 聚合工具目录（进程内缓存，含失败计数保护） ──────────── */

/// 一条聚合后的工具：带上游归属与对外名。
#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AggregatedTool {
    /// 对外名 = `<server_name>__<tool_name>`
    pub external_name: String,
    /// 下游原始工具名
    pub tool_name: String,
    /// 下游 id
    pub downstream_id: String,
    /// 下游服务名
    pub server_name: String,
    /// 描述
    pub description: String,
    /// 完整定义（含 inputSchema 等）
    pub definition: Value,
}

#[derive(Clone, Debug, Default)]
struct CatalogState {
    tools: Vec<AggregatedTool>,
    /// 每个下游的连续失败次数（低于阈值保留上次成功目录）
    failures: BTreeMap<String, u32>,
    /// 上次成功刷新时间（unix secs）
    refreshed_at: i64,
    /// 是否至少成功刷新过一次
    ever_ok: bool,
}

/// 连续失败阈值：低于阈值时保留上次成功目录，达到阈值才清空（借鉴 mcp-manager）。
const FAILURE_THRESHOLD: u32 = 3;

static CATALOG: OnceLock<tokio::sync::RwLock<CatalogState>> = OnceLock::new();

fn catalog_lock() -> &'static tokio::sync::RwLock<CatalogState> {
    CATALOG.get_or_init(|| tokio::sync::RwLock::new(CatalogState::default()))
}

/// 配置变更后让缓存失效（下次发现会重新拉）。
pub fn invalidate_catalog() {
    if let Some(lock) = CATALOG.get() {
        if let Ok(mut state) = lock.try_write() {
            state.tools.clear();
            state.failures.clear();
            state.ever_ok = false;
        }
    }
}

/// 刷新聚合目录：并发拉所有启用的下游 tools/list，按 server_name 加前缀。
/// 单个下游失败不影响其他下游；失败计数达阈值才丢弃该下游上次的工具。
pub async fn refresh_catalog() -> Value {
    let cfg = load();
    let enabled: Vec<Downstream> = cfg.downstreams.into_iter()
        .filter(|d| d.enabled)
        .collect();

    let mut results: BTreeMap<String, Vec<Value>> = BTreeMap::new();
    let mut errors: BTreeMap<String, String> = BTreeMap::new();
    for d in &enabled {
        match fetch_tools(d).await {
            Ok(tools) => { results.insert(d.id.clone(), tools); }
            Err(error) => { errors.insert(d.id.clone(), error); }
        }
    }

    let mut state = catalog_lock().write().await;
    let mut merged: Vec<AggregatedTool> = Vec::new();
    let mut seen_names: BTreeMap<String, usize> = BTreeMap::new();

    // 保留上次成功的工具，按 downstream_id 分组，失败未达阈值时复用
    let prior_by_downstream: BTreeMap<String, Vec<AggregatedTool>> = {
        let mut m: BTreeMap<String, Vec<AggregatedTool>> = BTreeMap::new();
        for tool in &state.tools {
            m.entry(tool.downstream_id.clone()).or_default().push(tool.clone());
        }
        m
    };

    for d in &enabled {
        if let Some(tools) = results.get(&d.id) {
            state.failures.insert(d.id.clone(), 0);
            let mut names = BTreeSet::new();
            for raw in tools {
                let tool_name = raw.get("name").and_then(Value::as_str).unwrap_or("").to_string();
                if tool_name.is_empty() { continue; }
                let external_name = format!("{}{}{}", d.server_name, PREFIX_SEPARATOR, tool_name);
                if names.contains(&tool_name) { continue; }
                names.insert(tool_name.clone());
                let description = raw.get("description").and_then(Value::as_str).unwrap_or("").to_string();
                let entry = AggregatedTool {
                    external_name, tool_name,
                    downstream_id: d.id.clone(),
                    server_name: d.server_name.clone(),
                    description,
                    definition: raw.clone(),
                };
                merged.push(entry);
            }
        } else {
            // 拉失败：连续失败未达阈值时保留该下游上次成功的工具。
            let count = state.failures.entry(d.id.clone()).or_insert(0);
            *count += 1;
            if *count < FAILURE_THRESHOLD {
                if let Some(prior) = prior_by_downstream.get(&d.id) {
                    merged.extend(prior.clone());
                }
            }
        }
    }

    // 去掉同名前缀冲突（不同下游 server_name 被用户配成一样时，后者让位）
    merged.retain(|tool| {
        let count = seen_names.entry(tool.external_name.clone()).or_insert(0);
        *count += 1;
        *count == 1
    });

    state.tools = merged;
    let ok_count = results.len();
    if ok_count > 0 || enabled.is_empty() {
        state.ever_ok = true;
        state.refreshed_at = now_secs();
    }
    let total = state.tools.len();
    let failures = state.failures.clone();
    drop(state);

    json!({
        "ok": true,
        "downstreamCount": enabled.len(),
        "reachedCount": ok_count,
        "toolCount": total,
        "failures": failures,
        "errors": errors,
        "refreshedAt": now_secs(),
    })
}

/// 只读拿当前目录（不触发刷新）。
async fn current_tools() -> Vec<AggregatedTool> {
    catalog_lock().read().await.tools.clone()
}

/// 管理台视图：当前聚合工具目录（序列化为 camelCase）。
pub async fn list_tools_view() -> Vec<AggregatedTool> {
    current_tools().await
}

/* ─── 网关工具编排 ─────────────────────────────────────────── */

fn gateway_tool_specs() -> Vec<Value> {
    vec![
        json!({
            "name": TOOL_LIST,
            "title": "List downstream MCPs",
            "description": "第一步·发现：列出已聚合的下游 MCP 及其工具数量。选定后用 gateway_search_tools 找具体工具。",
            "inputSchema": { "type": "object", "properties": {} },
        }),
        json!({
            "name": TOOL_SEARCH,
            "title": "Search tools",
            "description": "发现：按关键词搜索可用工具（名称或描述命中），返回对外名与简述。找到后用 gateway_get_tool 取完整参数，再用 gateway_call_tool 调用。",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "query": { "type": "string", "description": "关键词，多个用空格分隔", "minLength": 1 },
                    "limit": { "type": "integer", "description": "返回条数", "minimum": 1, "maximum": 200 },
                },
                "required": ["query"],
            },
        }),
        json!({
            "name": TOOL_GET,
            "title": "Get tool definition",
            "description": "第二步·取定义：按对外名取工具的完整定义（含 inputSchema）。调用前必须先确认参数格式。",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "name": { "type": "string", "description": "工具的对外名，来自 list/search", "minLength": 1 },
                },
                "required": ["name"],
            },
        }),
        json!({
            "name": TOOL_CALL,
            "title": "Call a tool",
            "description": "第三步·执行：按对外名调用工具。name 必须来自 list/search，arguments 必须符合 get 返回的 inputSchema。",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "name": { "type": "string", "description": "工具对外名", "minLength": 1 },
                    "arguments": { "type": "object", "description": "传给下游工具的参数" },
                },
                "required": ["name"],
            },
        }),
    ]
}

/// 处理网关工具调用，返回 JSON-RPC result（不含 jsonrpc/id 外壳，由调用方包）。
async fn dispatch_gateway_tool(name: &str, arguments: &Value, limit: usize) -> Result<Value, String> {
    match name {
        TOOL_LIST => {
            let tools = current_tools().await;
            let mut by_server: BTreeMap<String, usize> = BTreeMap::new();
            for t in &tools {
                *by_server.entry(t.server_name.clone()).or_insert(0) += 1;
            }
            let servers: Vec<Value> = by_server.iter()
                .map(|(k, v)| json!({ "server": k, "toolCount": v }))
                .collect();
            Ok(json!({
                "downstreams": servers,
                "totalTools": tools.len(),
                "hint": "用 gateway_search_tools 搜索具体工具，或列出后用 gateway_get_tool 取定义。",
            }))
        }
        TOOL_SEARCH => {
            let query = arguments.get("query").and_then(Value::as_str).unwrap_or("").trim().to_ascii_lowercase();
            if query.is_empty() { return Err("query 不能为空".into()); }
            let terms: Vec<&str> = query.split_whitespace().collect();
            let req_limit = arguments.get("limit").and_then(Value::as_u64)
                .map(|n| (n as usize).clamp(1, MAX_DISCOVERY_LIMIT))
                .unwrap_or(limit);
            let tools = current_tools().await;
            // 命中任意 term 即入选，按命中数排序
            let mut scored: Vec<(usize, &AggregatedTool)> = tools.iter().filter_map(|t| {
                let hay = format!("{} {}", t.external_name, t.description).to_ascii_lowercase();
                let score = terms.iter().filter(|term| hay.contains(**term)).count();
                if score > 0 { Some((score, t)) } else { None }
            }).collect();
            scored.sort_by(|a, b| b.0.cmp(&a.0));
            let page: Vec<Value> = scored.into_iter().take(req_limit)
                .map(|(_, t)| json!({
                    "name": t.external_name,
                    "description": t.description,
                    "server": t.server_name,
                }))
                .collect();
            Ok(json!({
                "tools": page,
                "hint": if page.is_empty() { "没有匹配的工具，可改用 gateway_list_tools 浏览。" } else { "用 gateway_get_tool 取完整参数后再调用。" },
            }))
        }
        TOOL_GET => {
            let name = arguments.get("name").and_then(Value::as_str).unwrap_or("");
            let tools = current_tools().await;
            let Some(tool) = tools.iter().find(|t| t.external_name == name) else {
                return Err(format!("未找到工具 {}，请先用 list/search 确认对外名", name));
            };
            Ok(json!({
                "name": tool.external_name,
                "description": tool.definition.get("description").cloned().unwrap_or(json!(tool.description)),
                "inputSchema": tool.definition.get("inputSchema").cloned().unwrap_or(json!({ "type": "object" })),
            }))
        }
        TOOL_CALL => {
            let name = arguments.get("name").and_then(Value::as_str).unwrap_or("");
            let args = arguments.get("arguments").cloned().unwrap_or_else(|| json!({}));
            let tools = current_tools().await;
            let Some(tool) = tools.iter().find(|t| t.external_name == name) else {
                return Err(format!("未找到工具 {}，请先用 list/search 确认对外名", name));
            };
            let cfg = load();
            let Some(d) = cfg.downstreams.iter().find(|d| d.id == tool.downstream_id) else {
                return Err("工具对应的下游已不存在，请刷新目录".into());
            };
            if !d.enabled { return Err("工具对应的下游已停用".into()); }
            let payload = json!({
                "jsonrpc": "2.0",
                "id": 2,
                "method": "tools/call",
                "params": { "name": tool.tool_name, "arguments": args },
            });
            let resp = rpc_call(d, &payload).await?;
            if let Some(error) = resp.get("error") {
                return Err(format!("下游工具调用失败：{}", error));
            }
            Ok(resp.get("result").cloned().unwrap_or(resp))
        }
        _ => Err(format!("未知的网关工具：{}", name)),
    }
}

/// 对外 MCP 端点的 JSON-RPC 分发（tools/list / tools/call / initialize / ping）。
pub async fn mcp_dispatch(payload: &Value) -> Option<Value> {
    let id = payload.get("id").cloned().unwrap_or(Value::Null);
    let method = payload.get("method").and_then(Value::as_str).unwrap_or("");
    let cfg = load();
    if !cfg.enabled {
        return Some(json!({
            "jsonrpc": "2.0", "id": id,
            "error": { "code": -32000, "message": "MCP 网关已停用" },
        }));
    }
    match method {
        "initialize" => Some(json!({
            "jsonrpc": "2.0", "id": id,
            "result": {
                "protocolVersion": "2025-06-18",
                "capabilities": { "tools": {} },
                "serverInfo": { "name": "agent2api-mcp-gateway", "version": "1.0.0" },
                "instructions": "这是一个 MCP 聚合网关。先用 gateway_list_tools / gateway_search_tools 发现能力，再用 gateway_get_tool 取参数，最后用 gateway_call_tool 调用。",
            },
        })),
        "notifications/initialized" | "ping" => None,
        "tools/list" => Some(json!({
            "jsonrpc": "2.0", "id": id,
            "result": { "tools": gateway_tool_specs() },
        })),
        "tools/call" => {
            let params = payload.get("params").unwrap_or(&Value::Null);
            let name = params.get("name").and_then(Value::as_str).unwrap_or("");
            let args = params.get("arguments").cloned().unwrap_or_else(|| json!({}));
            match dispatch_gateway_tool(name, &args, cfg.discovery_limit).await {
                Ok(result) => Some(json!({
                    "jsonrpc": "2.0", "id": id,
                    "result": { "content": [{ "type": "text", "text": serde_json::to_string(&result).unwrap_or_default() }], "structuredContent": result },
                })),
                Err(error) => Some(json!({
                    "jsonrpc": "2.0", "id": id,
                    "result": { "content": [{ "type": "text", "text": error }], "isError": true },
                })),
            }
        }
        _ => Some(json!({
            "jsonrpc": "2.0", "id": id,
            "error": { "code": -32601, "message": format!("不支持的方法：{}", method) },
        })),
    }
}

/// 管理台试调用：直接按对外名调一个下游工具（不走网关四工具封装）。
pub async fn try_call(name: &str, arguments: &Value) -> Result<Value, String> {
    let tools = current_tools().await;
    let Some(tool) = tools.iter().find(|t| t.external_name == name) else {
        return Err(format!("未找到工具 {}", name));
    };
    let cfg = load();
    let Some(d) = cfg.downstreams.iter().find(|d| d.id == tool.downstream_id) else {
        return Err("下游已不存在".into());
    };
    let payload = json!({
        "jsonrpc": "2.0", "id": 3,
        "method": "tools/call",
        "params": { "name": tool.tool_name, "arguments": arguments },
    });
    let resp = rpc_call(d, &payload).await?;
    Ok(resp)
}
