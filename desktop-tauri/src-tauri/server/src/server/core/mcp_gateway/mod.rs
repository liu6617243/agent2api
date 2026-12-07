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

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::sync::atomic::{AtomicI64, AtomicU64, Ordering};
use std::sync::{Arc, OnceLock};

use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};

use crate::server::core::crypto::{self, SecretScope};
use crate::server::core::tool_services::{self, McpRequestContext, McpServerKind};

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

/* ─── 自带服务（内置，不是下游） ───────────────────────────── */

/// 一条内置 MCP 服务：由本进程直接提供，不走下游 HTTP 转发。
///
/// 为什么不「预置一条下游」：
///   · `/mcp/*` 端点强制鉴权（`mcp_post` 里先 `model_access::authenticate`），
///     安装时用户还没建 Key，预置出来的下游行必然 401；
///   · 走 HTTP 自环等于网关调自己，白多一跳 socket，还得在 headers 里存一把 Key；
///   · 它本来就不是「下游」—— 不需要导入、不需要删除，也不该出现在下游列表。
///
/// 现在只登记记忆中枢一个（`agent2api-memory`，与「一键接入」写进客户端配置的
/// 服务名一致）。以后要加，在表里补一行即可。
pub struct BuiltinServer {
    /// 对外名前缀，与客户端配置里那条 MCP 的服务名保持一致
    pub server_name: &'static str,
    pub kind: McpServerKind,
    /// `tool_services` 里的服务 id。内置化不等于绕过「工具服务」页的开关：
    /// 用户在设置里关掉记忆中枢后，网关这边也得跟着不可用（与 `/mcp/memory`
    /// 端点同一判据），否则「关掉了却还能调」比关不掉更让人困惑。
    pub service: &'static str,
    /// 目录里的 `downstream_id`；带 `builtin:` 前缀，永不与真实下游 id 撞
    pub id: &'static str,
}

pub const BUILTIN_SERVERS: &[BuiltinServer] = &[BuiltinServer {
    server_name: "agent2api-memory",
    kind: McpServerKind::Memory,
    service: tool_services::MEMORY_SERVICE_ID,
    id: "builtin:memory",
}];

/// 内置服务当前是否可用（「工具服务」页的开关）。
fn builtin_available(server: &BuiltinServer) -> Result<(), String> {
    if tool_services::is_enabled(server.service, "mcp") {
        Ok(())
    } else {
        Err(format!("内置服务 {} 已在「工具服务」里关闭", server.server_name))
    }
}

/// 这个服务名是不是被内置服务占着（`create` / `update` 用来拒绝撞名）。
pub fn is_builtin_name(server_name: &str) -> bool {
    BUILTIN_SERVERS.iter().any(|s| s.server_name == server_name)
}

fn builtin_by_id(id: &str) -> Option<&'static BuiltinServer> {
    BUILTIN_SERVERS.iter().find(|s| s.id == id)
}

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
    /// 调用时的进程策略（**不影响目录刷新** —— 刷新一律拉全部启用的下游，
    /// 否则「刷新」就看不到全貌了）：
    ///   · `lazy`（默认）：每次调用新建进程、用完即退。省内存，适合无状态下游；
    ///   · `eager`：首次调用后常驻复用，空闲 10 分钟回收。适合有进程内状态的
    ///     下游（浏览器实例、会话、缓存），或一次会话里会被连续调用的下游。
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
    if is_builtin_name(&server_name) {
        return Err(format!("服务名 {} 是内置服务占用的，换一个", server_name));
    }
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
    // 只拦「改成内置占用的名字」。历史导入的那条同名下游本身（`server_name`
    // 没变）要放行 —— 否则用户既改不了它、也留不住它，只能删，而它可能还挂着
    // 一把别人在用的 Key。
    if is_builtin_name(&server_name) && server_name != old.server_name {
        return Err(format!("服务名 {} 是内置服务占用的，换一个", server_name));
    }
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
        // 这条下游的服务名已被内置服务占用 → 目录里会忽略它，工具走内置那一份。
        // 只做提示，不自动删：删用户自己配的条目得他自己点。
        "shadowedByBuiltin": is_builtin_name(&d.server_name),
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
        // 内置服务：装完就有，不占下游配额、没有地址和密钥要填。前端据此在页面上
        // 说明「这些不是下游」，而不是让用户以为少导入了什么。
        "builtinServers": BUILTIN_SERVERS.iter()
            .map(|s| json!({ "serverName": s.server_name, "id": s.id }))
            .collect::<Vec<_>>(),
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

/* ─── HTTP session 缓存（Streamable HTTP 的 initialize 握手）──── */

/// 一个 HTTP 下游的 session 状态。
#[derive(Clone)]
struct HttpSession {
    /// `Mcp-Session-Id` 响应头。`None` 表示服务端是无状态模式、不认 initialize
    /// 或初始化失败 —— 后续请求不带这个头（保持旧行为）。
    id: Option<String>,
    /// 握手时的 URL。用户在配置里改了地址就重新握手。
    url: String,
}

static HTTP_SESSIONS: OnceLock<std::sync::Mutex<HashMap<String, HttpSession>>> = OnceLock::new();

fn http_session_lock() -> std::sync::MutexGuard<'static, HashMap<String, HttpSession>> {
    HTTP_SESSIONS
        .get_or_init(|| std::sync::Mutex::new(HashMap::new()))
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// 清空 HTTP session 缓存（停机时调用；MCP 规范里另有 DELETE 终止，但服务端
/// session 都有 TTL，进程退出后留着也会自然过期，这里只清内存）。
pub fn clear_http_sessions() {
    http_session_lock().clear();
}

/// 向 Streamable HTTP 下游发 `initialize`，取回 `Mcp-Session-Id`。
///
/// 这是 **best-effort**：老服务端可能不认 initialize（METHOD_NOT_FOUND），或无
/// 状态模式根本不发 session id。两种都缓存成 `None`（= 无需 session），后续调用
/// 照旧单次 POST —— 保证加握手不会让原本能用的下游坏掉。
async fn http_initialize(
    client: &reqwest::Client,
    d: &Downstream,
    auth: &DownstreamAuth,
) -> HttpSession {
    let payload = json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "initialize",
        "params": {
            "protocolVersion": "2025-06-18",
            "capabilities": {},
            "clientInfo": { "name": "agent2api-mcp-gateway", "version": "1.0.0" },
        },
    });
    let mut req = client
        .post(&d.url)
        .header("content-type", "application/json")
        .header("accept", "application/json, text/event-stream");
    for (k, v) in &auth.headers {
        req = req.header(k.as_str(), v.as_str());
    }
    let sid = match req.json(&payload).send().await {
        Ok(resp) => {
            let id = resp
                .headers()
                .get("mcp-session-id")
                .and_then(|v| v.to_str().ok())
                .map(|s| s.to_string());
            // 规范要求 initialize 之后发一条 initialized 通知。best-effort：
            // 有些服务端不认它（400/405），忽略即可，不阻塞后续调用。
            if id.is_some() {
                let notification = json!({ "jsonrpc": "2.0", "method": "notifications/initialized" });
                let mut nreq = client
                    .post(&d.url)
                    .header("content-type", "application/json")
                    .header("accept", "application/json, text/event-stream");
                for (k, v) in &auth.headers {
                    nreq = nreq.header(k.as_str(), v.as_str());
                }
                if let Some(ref sid) = id {
                    nreq = nreq.header("mcp-session-id", sid.as_str());
                }
                let _ = nreq.json(&notification).send().await;
            }
            id
        }
        // 握手失败当作无状态：后续请求照旧发，让真正的业务调用去报告错误。
        Err(_) => None,
    };
    HttpSession { id: sid, url: d.url.clone() }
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
///
/// Streamable HTTP 规范要求先 `initialize` 拿 `Mcp-Session-Id`，后续请求带上。
/// 这里做一次握手并缓存；session 失效（404 / 400 且正文提到 session）时清缓存、
/// 重握手、重试一次。无状态服务端（initialize 没给 session id）保持旧的
/// 单次 POST 行为。
async fn rpc_http(
    d: &Downstream,
    auth: &DownstreamAuth,
    payload: &Value,
    handshake: bool,
) -> Result<Value, String> {
    let client = reqwest::Client::builder()
        .timeout(std::time::Duration::from_secs(d.timeout_seconds))
        .build()
        .map_err(|e| format!("创建 HTTP 客户端失败：{e}"))?;

    // `handshake = false`（传统 SSE 端点）直接单次 POST —— 它没有 session 概念，
    // 白做一次 initialize 只会多一个必然失败的请求。
    if !handshake {
        return rpc_http_once(&client, d, auth, payload, None)
            .await
            .map_err(|e| http_call_error_text(&e));
    }

    // 缓存命中且 URL 没变就直接用；握手放在锁外做，避免 await 时把其他下游
    // 的 session 读写一起卡住。
    let mut session = {
        let guard = http_session_lock();
        guard.get(&d.id).filter(|s| s.url == d.url).cloned()
    };
    if session.is_none() {
        let fresh = http_initialize(&client, d, auth).await;
        http_session_lock().insert(d.id.clone(), fresh.clone());
        session = Some(fresh);
    }
    let mut session = session.expect("缓存刚写入");

    // 最多两次：第一次正常发；session 失效时重握手后再试一次。
    for attempt in 0..2 {
        let result = rpc_http_once(&client, d, auth, payload, session.id.as_deref()).await;
        match result {
            Ok(value) => return Ok(value),
            Err(HttpCallError::Transport(e)) => return Err(e),
            Err(HttpCallError::Http { status, body }) => {
                // session 失效指纹：404（服务端已忘掉这个 session），或 400 且
                // 正文提到 session（有些实现回 400 而不是 404）。`session.id`
                // 为 None 时本来就没带头，重试无意义，直接把错误抛给调用方。
                let session_lost = status == 404
                    || (status == 400 && body.to_ascii_lowercase().contains("session"));
                if session_lost && attempt == 0 && session.id.is_some() {
                    http_session_lock().remove(&d.id);
                    let fresh = http_initialize(&client, d, auth).await;
                    http_session_lock().insert(d.id.clone(), fresh.clone());
                    session = fresh;
                    continue;
                }
                return Err(format!("下游返回 HTTP {status}：{}", truncate(&body, 200)));
            }
        }
    }
    unreachable!("循环最多两次，第二次无论成败都会 return")
}

/// 一次 HTTP POST 的结果。`Http` 分支保留状态码与正文，供上层判断是否 session 失效。
enum HttpCallError {
    Transport(String),
    Http { status: u16, body: String },
}

/// 把细粒度错误压回上层统一用的 `String`（与 session 失效分支的错误文案同源）。
fn http_call_error_text(e: &HttpCallError) -> String {
    match e {
        HttpCallError::Transport(s) => s.clone(),
        HttpCallError::Http { status, body } => format!("下游返回 HTTP {status}：{}", truncate(body, 200)),
    }
}

async fn rpc_http_once(
    client: &reqwest::Client,
    d: &Downstream,
    auth: &DownstreamAuth,
    payload: &Value,
    session_id: Option<&str>,
) -> Result<Value, HttpCallError> {
    let mut req = client
        .post(&d.url)
        .header("content-type", "application/json")
        .header("accept", "application/json, text/event-stream");
    for (k, v) in &auth.headers {
        req = req.header(k.as_str(), v.as_str());
    }
    if let Some(id) = session_id {
        req = req.header("mcp-session-id", id);
    }
    let resp = req.json(payload).send().await
        .map_err(|e| HttpCallError::Transport(format!("下游请求失败：{e}")))?;
    let status = resp.status().as_u16();
    let body = resp.text().await
        .map_err(|e| HttpCallError::Transport(format!("读取下游响应失败：{e}")))?;
    if status >= 200 && status < 300 {
        parse_rpc_response(&body).map_err(HttpCallError::Transport)
    } else {
        Err(HttpCallError::Http { status, body })
    }
}

/// 传统 SSE 下游：先 POST 消息端点，响应体里通常直接带 JSON-RPC 结果。
/// 与 Streamable HTTP 的差异在 transport 标记；请求形态一致，差异留给
/// 只实现 legacy SSE 的服务端在 URL 里体现（用户填 /messages 端点）。
/// legacy SSE 没有 `Mcp-Session-Id` 概念，不做 initialize 握手。
async fn rpc_sse(d: &Downstream, auth: &DownstreamAuth, payload: &Value) -> Result<Value, String> {
    rpc_http(d, auth, payload, false).await
}

/// stdio 下游（`lifecycle = lazy`，默认）：每次调用启一个进程，写一行、读一行、
/// 等它退出。无状态共享、省内存；代价是每次调用都要付进程启动开销（Node 类
/// 下游 0.5–2 秒），且进程内状态（浏览器、会话、缓存）每次都会清零。
/// 需要复用的下游走 `rpc_stdio_pooled`。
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

/* ─── stdio 常驻池（lifecycle = eager）────────────────────── */

/// 空闲回收时长。10 分钟覆盖一次典型会话里对同一下游的连续调用（模型往往
/// 连着调 `memory_core` → `memory_search` → `memory_write`），又不至于让
/// 「用过一次就再没碰」的进程一直赖着。
const POOL_IDLE_MS: i64 = 10 * 60 * 1000;
/// 同时常驻的进程上限。超过按最久未用淘汰 —— 内存占用因此有上界，
/// 不随用户配了多少下游线性增长。
const POOL_MAX: usize = 4;

/// 一个常驻 stdio 下游。
struct PooledStdio {
    /// 子进程。取走 `None` 表示已交给 `wait()` 收尾。
    child: Arc<tokio::sync::Mutex<Option<tokio::process::Child>>>,
    stdin: tokio::process::ChildStdin,
    /// 请求 id → 等待者。后台读循环按 id 分发响应。
    ///
    /// 单独一把锁、而不是嵌在槽位锁里：调用方写完请求就释放槽位锁、只等
    /// oneshot；若 `pending` 也被槽位锁保护，后台读循环要拿槽位锁才能分发，
    /// 而调用方正在等它的分发结果 —— 直接死锁。
    pending: Arc<tokio::sync::Mutex<HashMap<u64, tokio::sync::oneshot::Sender<Value>>>>,
    /// 最近一次使用（unix 毫秒）。回收任务据此判断空闲。
    last_used: Arc<AtomicI64>,
    /// 请求 id 自增。原子量取号不需要锁，也就不会跟槽位锁纠缠。
    next_id: Arc<AtomicU64>,
}

type Slot = Arc<tokio::sync::Mutex<PooledStdio>>;

static POOL: OnceLock<std::sync::Mutex<HashMap<String, Slot>>> = OnceLock::new();
static REAPER: OnceLock<()> = OnceLock::new();

fn pool_lock() -> std::sync::MutexGuard<'static, HashMap<String, Slot>> {
    POOL.get_or_init(|| std::sync::Mutex::new(HashMap::new()))
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// 起一个常驻进程：后台读循环负责把响应按 id 分发给等待者，进程退出时让所有
/// 在途请求立刻失败（而不是各自挂到超时）。
fn spawn_pooled(d: &Downstream, auth: &DownstreamAuth) -> Result<Slot, String> {
    use tokio::io::AsyncBufReadExt;

    let mut cmd = tokio::process::Command::new(&d.command);
    cmd.args(&d.args)
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .kill_on_drop(true);
    if !d.cwd.is_empty() { cmd.current_dir(&d.cwd); }
    for (k, v) in &auth.env { cmd.env(k, v); }

    let mut child = cmd.spawn().map_err(|e| format!("启动 stdio 下游失败：{e}"))?;
    let stdin = child.stdin.take().ok_or_else(|| "无法打开 stdio 下游 stdin".to_string())?;
    let stdout = child.stdout.take().ok_or_else(|| "无法打开 stdio 下游 stdout".to_string())?;

    let pending: Arc<tokio::sync::Mutex<HashMap<u64, tokio::sync::oneshot::Sender<Value>>>> =
        Arc::new(tokio::sync::Mutex::new(HashMap::new()));
    let last_used = Arc::new(AtomicI64::new(crate::server::logging::now_ms()));
    let next_id = Arc::new(AtomicU64::new(1));
    let child_slot: Arc<tokio::sync::Mutex<Option<tokio::process::Child>>> =
        Arc::new(tokio::sync::Mutex::new(Some(child)));

    let pending_reader = pending.clone();
    let child_reader = child_slot.clone();
    crate::spawn_task(async move {
        let mut lines = tokio::io::BufReader::new(stdout).lines();
        loop {
            match lines.next_line().await {
                Ok(Some(line)) => {
                    let Ok(value) = serde_json::from_str::<Value>(&line) else { continue };
                    // 通知消息（无 id）不参与配对，直接丢。
                    let Some(id) = value.get("id").and_then(Value::as_u64) else { continue };
                    if let Some(tx) = pending_reader.lock().await.remove(&id) {
                        let _ = tx.send(value);
                    }
                }
                // EOF 或读错误 = 进程结束（崩溃、被 kill、自己退出）。
                _ => break,
            }
        }
        let waiting: Vec<_> = pending_reader.lock().await.drain().map(|(_, tx)| tx).collect();
        for tx in waiting {
            let _ = tx.send(json!({ "error": { "code": -32000, "message": "stdio 下游进程已退出" } }));
        }
        let mut child_guard = child_reader.lock().await;
        if let Some(mut child) = child_guard.take() {
            let _ = child.wait().await;   // 收僵尸
        }
    });

    Ok(Arc::new(tokio::sync::Mutex::new(PooledStdio {
        child: child_slot,
        stdin,
        pending,
        last_used,
        next_id,
    })))
}

fn parse_rpc_response_value(value: Value) -> Result<Value, String> {
    if let Some(error) = value.get("error") {
        return Err(format!("下游报错：{error}"));
    }
    value.get("result").cloned().ok_or_else(|| "下游响应缺少 result".to_string())
}

/// 在常驻进程上发一个请求：写一行、等按 id 路由回来的那一条。
async fn call_on_slot(slot: &Slot, payload: &Value, timeout_seconds: u64) -> Result<Value, String> {
    use tokio::io::AsyncWriteExt;

    let mut guard = slot.lock().await;
    let id = guard.next_id.fetch_add(1, Ordering::Relaxed);
    guard.last_used.store(crate::server::logging::now_ms(), Ordering::Relaxed);

    // 请求 id 换成我们分配的：调用方给的 id 可能重复（批量、重试），复用它会让
    // 两个在途请求抢同一个响应。
    let mut request = payload.clone();
    if let Some(object) = request.as_object_mut() {
        object.insert("id".into(), json!(id));
    }

    let (tx, rx) = tokio::sync::oneshot::channel();
    guard.pending.lock().await.insert(id, tx);

    let mut line = serde_json::to_string(&request).map_err(|e| format!("序列化请求失败：{e}"))?;
    line.push('\n');
    guard.stdin.write_all(line.as_bytes()).await
        .map_err(|e| format!("写入 stdio 下游失败：{e}"))?;
    guard.stdin.flush().await
        .map_err(|e| format!("刷新 stdio 下游失败：{e}"))?;
    // 写完就放锁：同一下游的并发请求可以接着写，响应由读循环按 id 分发。
    drop(guard);

    match tokio::time::timeout(std::time::Duration::from_secs(timeout_seconds), rx).await {
        Ok(Ok(value)) => parse_rpc_response_value(value),
        Ok(Err(_)) => Err("stdio 下游连接已断开".to_string()),
        Err(_) => Err(format!("读取 stdio 下游响应超时（{timeout_seconds}s）")),
    }
}

async fn kill_slot(slot: Slot) {
    let guard = slot.lock().await;
    let mut child_guard = guard.child.lock().await;
    if let Some(mut child) = child_guard.take() {
        let _ = child.start_kill();
        let _ = child.wait().await;
    }
}

async fn remove_slot(downstream_id: &str) {
    let slot = pool_lock().remove(downstream_id);
    if let Some(slot) = slot {
        kill_slot(slot).await;
    }
}

/// 停掉全部常驻进程。从**同步上下文**调用（停机路径），杀进程交给后台任务。
pub fn kill_pool() {
    let slots: Vec<Slot> = {
        let mut map = pool_lock();
        map.drain().map(|(_, slot)| slot).collect()
    };
    // HTTP 下游的 session 也要清：留着不会杀任何进程，但会让下次启动后的
    // 第一次调用带一个已经过期的 id，白跑一次「404 → 重握手 → 重试」。
    clear_http_sessions();
    if slots.is_empty() { return; }
    crate::spawn_task(async move {
        for slot in slots {
            kill_slot(slot).await;
        }
    });
}

async fn reap_idle() {
    let now = crate::server::logging::now_ms();
    let expired: Vec<String> = {
        let map = pool_lock();
        map.iter()
            .filter(|(_, slot)| match slot.try_lock() {
                // 锁被占 = 有请求在途，不回收。
                Err(_) => false,
                Ok(guard) => now.saturating_sub(guard.last_used.load(Ordering::Relaxed)) > POOL_IDLE_MS,
            })
            .map(|(id, _)| id.clone())
            .collect()
    };
    for id in expired {
        remove_slot(&id).await;
    }
}

fn ensure_reaper() {
    REAPER.get_or_init(|| {
        crate::spawn_task(async move {
            loop {
                tokio::time::sleep(std::time::Duration::from_secs(60)).await;
                reap_idle().await;
            }
        });
    });
}

/// `lifecycle = eager` 的 stdio 下游：复用常驻进程。
///
/// 与 `rpc_stdio` 的差别只在「进程活多久」：这里首次调用拉起后留在池里，
/// 后续调用复用，空闲 10 分钟或被淘汰时回收。请求/响应仍是一条 JSON-RPC 行。
async fn rpc_stdio_pooled(
    d: &Downstream,
    auth: &DownstreamAuth,
    payload: &Value,
) -> Result<Value, String> {
    ensure_reaper();

    let slot = {
        let mut map = pool_lock();
        match map.get(&d.id) {
            Some(slot) => slot.clone(),
            None => {
                // 淘汰放在锁内：两个并发请求同时判定「没超上限」会各建一个，
                // 上限就形同虚设。
                while map.len() >= POOL_MAX {
                    // 找最久未用的；在用的（锁被占）给 i64::MAX，不会被选中。
                    let victim = map.iter()
                        .min_by_key(|(_, slot)| match slot.try_lock() {
                            Ok(guard) => guard.last_used.load(Ordering::Relaxed),
                            Err(_) => i64::MAX,
                        })
                        .map(|(id, _)| id.clone());
                    let Some(victim) = victim else { break };
                    if let Some(old) = map.remove(&victim) {
                        crate::spawn_task(async move { kill_slot(old).await; });
                    }
                }
                let slot = spawn_pooled(d, auth)?;
                map.insert(d.id.clone(), slot.clone());
                slot
            }
        }
    };

    match call_on_slot(&slot, payload, d.timeout_seconds).await {
        Ok(value) => Ok(value),
        Err(error) => {
            // 任何失败都丢掉槽位重建：超时说明进程可能卡死，断开说明进程已退出，
            // 两种情况下请求-响应配对都不可信了 —— 留着只会让后续请求继续失败，
            // 或收到错位的响应。
            remove_slot(&d.id).await;
            Err(error)
        }
    }
}

async fn rpc_call(d: &Downstream, payload: &Value) -> Result<Value, String> {
    let auth = auth_of(d)?;
    match d.transport {
        // Streamable HTTP 才握手拿 session；legacy SSE 没有 session 概念。
        Transport::Http => rpc_http(d, &auth, payload, true).await,
        Transport::Sse => rpc_sse(d, &auth, payload).await,
        // `eager`：常驻复用（有进程内状态的下游必须这样，否则每次重启等于状态
        // 清零）；`lazy`：每次新建、用完即退，省内存。
        Transport::Stdio => {
            if d.lifecycle == "eager" {
                rpc_stdio_pooled(d, &auth, payload).await
            } else {
                rpc_stdio(d, &auth, payload).await
            }
        }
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
    /// 是否内置服务提供的工具（不经下游转发，装完就有）
    pub builtin: bool,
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

/// 拉一个内置服务的工具清单：进程内直调 `tool_services::mcp_dispatch`，
/// 不走 HTTP、不需要 Key（调用方的身份由 `ctx` 带进来）。
async fn fetch_builtin_tools(
    server: &BuiltinServer,
    ctx: Option<&McpRequestContext>,
) -> Result<Vec<Value>, String> {
    builtin_available(server)?;
    let Some(ctx) = ctx else {
        return Err("内置服务需要请求上下文（缺 ctx）".into());
    };
    let payload = json!({ "jsonrpc": "2.0", "id": 1, "method": "tools/list", "params": {} });
    let resp = tool_services::mcp_dispatch(&payload, server.kind, ctx)
        .await
        .ok_or_else(|| "内置服务没有返回 tools/list 结果".to_string())?;
    if let Some(error) = resp.get("error") {
        return Err(format!("内置服务 tools/list 报错：{}", error));
    }
    resp.get("result")
        .and_then(|r| r.get("tools"))
        .and_then(Value::as_array)
        .cloned()
        .ok_or_else(|| "内置服务 tools/list 响应缺少 tools 数组".to_string())
}

/// 调一个内置服务的工具：进程内直调，不走 HTTP、不查下游条目、不看 `enabled`。
///
/// 返回的是 MCP 的 `result` 对象（含 `content` / `isError`），与下游 `rpc_call`
/// 的返回值同形，所以调用方不必区分工具来自内置还是下游。
///
/// `ctx` 不能省：记忆工具靠 `ctx.agent` 决定 `l1/<agent>/` 落哪个目录、心跳记给
/// 谁。缺 ctx 时宁可报错，也不要用一个空身份把记忆写进 `l1/mcp/` —— 那种数据
/// 事后分不清来源，比调用失败更难收拾。
async fn call_builtin(
    server: &BuiltinServer,
    tool_name: &str,
    arguments: &Value,
    ctx: Option<&McpRequestContext>,
) -> Result<Value, String> {
    builtin_available(server)?;
    let Some(ctx) = ctx else {
        return Err("内置服务需要请求上下文（缺 ctx）".into());
    };
    let payload = json!({
        "jsonrpc": "2.0",
        "id": 2,
        "method": "tools/call",
        "params": { "name": tool_name, "arguments": arguments },
    });
    let resp = tool_services::mcp_dispatch(&payload, server.kind, ctx)
        .await
        .ok_or_else(|| "内置服务没有返回结果".to_string())?;
    if let Some(error) = resp.get("error") {
        return Err(format!("内置工具调用失败：{}", error));
    }
    Ok(resp.get("result").cloned().unwrap_or(resp))
}

/// 把一份原始 tools 数组折进目录。
///
/// **内置服务用裸名，下游带前缀** —— 这不是随意的区别：
///   · 内置服务（`agent2api-memory`）的 17 个工具在 `tools/list` 里直接可见
///     （见 `mcp_dispatch`），与直连 `/mcp/memory` 暴露的名字完全一致。提示词块
///     （`agents.rs::INSTRUCTION_BLOCK`）按 `memory_core` 这类裸名写，裸名才能让
///     它继续命中；加前缀就得连提示词一起改，还会让模型多一次「找工具」。
///   · 下游必须带 `<server_name>__` 前缀：不同下游出现同名工具是常态（`search`、
///     `create`），不带前缀会互相覆盖，且无法定位该转发给谁。
///
/// 下游与内置服务共用这一个函数 —— 两边各写一份映射必然走样（比如一边去重、
/// 一边不去重，或者 `builtin` 标记只在其中一边写）。
fn aggregate_into(
    merged: &mut Vec<AggregatedTool>,
    server_name: &str,
    downstream_id: &str,
    tools: &[Value],
) {
    let builtin = builtin_by_id(downstream_id).is_some();
    let mut names = BTreeSet::new();
    for raw in tools {
        let tool_name = raw.get("name").and_then(Value::as_str).unwrap_or("").to_string();
        if tool_name.is_empty() || !names.insert(tool_name.clone()) { continue; }
        // 裸名会与网关四个 meta 工具同处一个命名空间，撞上就分不清是「调网关
        // 自己」还是「调内置工具」。目前不可能（`memory_*` vs `gateway_*`），
        // 但以后加内置服务时这条能挡住手滑。
        if builtin && gateway_tool_specs().iter().any(|s| s.get("name").and_then(Value::as_str) == Some(tool_name.as_str())) {
            continue;
        }
        let description = raw.get("description").and_then(Value::as_str).unwrap_or("").to_string();
        let external_name = if builtin {
            tool_name.clone()
        } else {
            format!("{}{}{}", server_name, PREFIX_SEPARATOR, tool_name)
        };
        merged.push(AggregatedTool {
            external_name,
            tool_name,
            downstream_id: downstream_id.to_string(),
            server_name: server_name.to_string(),
            description,
            definition: raw.clone(),
            builtin,
        });
    }
}

/// 内置服务当前目录里的工具定义（原样给 `tools/list` 用）。
///
/// 从目录取而不是每次现拉：目录已经由 `refresh_catalog` 维护，重复拉一次只会
/// 多一次进程内调用，还可能和目录里的版本不一致（一次拉到 17 个、一次 16 个）。
async fn builtin_tool_defs() -> Vec<Value> {
    current_tools()
        .await
        .iter()
        .filter(|tool| tool.builtin)
        .map(|tool| {
            let mut definition = tool.definition.clone();
            // `definition` 是下游原始定义，`name` 可能和对外名不一致（内置目前
            // 一致，但这条保证改名后不会悄悄失效）。
            if let Some(object) = definition.as_object_mut() {
                object.insert("name".into(), json!(tool.external_name));
            }
            definition
        })
        .collect()
}

/// 判断一个值是否已经是标准 MCP tool result（`content` 数组，元素带 `type`）。
///
/// 用来避免把内置服务的返回值再包一层 —— 双重包装会让模型读到一段被 JSON
/// 转义的字符串，而不是可以直接理解的内容。
fn is_mcp_tool_result(value: &Value) -> bool {
    value
        .get("content")
        .and_then(Value::as_array)
        .map(|items| !items.is_empty() && items.iter().all(|item| item.get("type").is_some()))
        .unwrap_or(false)
}

/// 刷新聚合目录：内置服务 + 所有启用的下游，按 server_name 加前缀。
///
/// 内置服务先折进目录（同名冲突时它们优先 —— 那份才是「装完就有」的），
/// 单个下游失败不影响其他下游；失败计数达阈值才丢弃该下游上次的工具。
///
/// `ctx` 只有内置服务用得上；纯下游场景传 `None` 也照常工作。
pub async fn refresh_catalog(ctx: Option<&McpRequestContext>) -> Value {
    let cfg = load();
    // 与内置服务同名的下游一律忽略：内置版本不需要 Key、不多一跳，两者并存只会
    // 产出两份同名工具。用户可自行删掉那条下游（`create` / `update` 已不允许
    // 再建同名的）。
    let mut shadowed: Vec<String> = Vec::new();
    let enabled: Vec<Downstream> = cfg.downstreams.into_iter()
        // `lifecycle = disabled` 是编辑表单里「停用」那一项。它以前只是存下来、
        // 没有任何地方读 —— 用户选了停用、工具却照样出现在目录里。与 `enabled`
        // 同一效果，两个开关都要认。
        .filter(|d| d.enabled && d.lifecycle != "disabled")
        .filter(|d| {
            if is_builtin_name(&d.server_name) {
                shadowed.push(d.server_name.clone());
                false
            } else { true }
        })
        .collect();

    let mut results: BTreeMap<String, Vec<Value>> = BTreeMap::new();
    let mut errors: BTreeMap<String, String> = BTreeMap::new();
    for d in &enabled {
        match fetch_tools(d).await {
            Ok(tools) => { results.insert(d.id.clone(), tools); }
            Err(error) => { errors.insert(d.id.clone(), error); }
        }
    }

    // 内置服务也在锁外拉：`fetch_builtin_tools` 是 async，持着写锁等它会把整条
    // 网关的 tools/call 一起卡住（写锁是全局的）。
    let mut builtins: Vec<(&'static BuiltinServer, Result<Vec<Value>, String>)> =
        Vec::with_capacity(BUILTIN_SERVERS.len());
    for server in BUILTIN_SERVERS {
        builtins.push((server, fetch_builtin_tools(server, ctx).await));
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

    // ① 内置服务先折进目录 —— 排在前面，后面同名的下游条目会在 ③ 的去重里让位。
    //    它们**不吃** `FAILURE_THRESHOLD`：进程内直调失败只有「缺 ctx」和「服务被
    //    关掉」两种，都不是临时故障，重试三次也不会变好。
    //      · 被关掉 → 直接从目录里去掉（「关掉了却还能调」比关不掉更让人困惑）；
    //      · 其它失败 → 沿用上次清单，绝不清空 —— 否则后台一次无 ctx 的刷新就能
    //        让「装完就有」的工具凭空消失。
    let mut builtin_ok = 0usize;
    for (server, outcome) in builtins {
        let switched_off = !tool_services::is_enabled(server.service, "mcp");
        match outcome {
            Ok(tools) => {
                builtin_ok += 1;
                aggregate_into(&mut merged, server.server_name, server.id, &tools);
            }
            Err(error) => {
                errors.insert(server.id.to_string(), error);
                if !switched_off {
                    if let Some(prior) = prior_by_downstream.get(server.id) {
                        merged.extend(prior.clone());
                    }
                }
            }
        }
    }

    // ② 下游
    for d in &enabled {
        if let Some(tools) = results.get(&d.id) {
            state.failures.insert(d.id.clone(), 0);
            aggregate_into(&mut merged, &d.server_name, &d.id, tools);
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

    // ③ 去掉同名前缀冲突：不同下游把 server_name 配成一样时后者让位；与内置同名
    //    的下游在 ① 已排前面，所以留下来的永远是内置那一份。
    merged.retain(|tool| {
        let count = seen_names.entry(tool.external_name.clone()).or_insert(0);
        *count += 1;
        *count == 1
    });

    state.tools = merged;
    let ok_count = results.len();
    if ok_count > 0 || builtin_ok > 0 || enabled.is_empty() {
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
        // 内置服务数（当前恒为 1：agent2api-memory）。前端据此说明「装完就有」，
        // 不把它算进下游数 —— 它不占用户的下游配额，也没有地址/密钥要填。
        "builtinCount": builtin_ok,
        "toolCount": total,
        "failures": failures,
        "errors": errors,
        // 被内置服务取代、因而被忽略的同名下游。只报告不自动删：删用户数据得他自己点。
        "shadowed": shadowed,
        "refreshedAt": now_secs(),
    })
}

/// 只读拿当前目录（不触发刷新）。
async fn current_tools() -> Vec<AggregatedTool> {
    catalog_lock().read().await.tools.clone()
}

/// 发现/调用路径用的工具视图：目录里没有内置工具时现拉一次补上。
///
/// 内置服务是「装完就有」的，不该因为用户没在管理页点过「刷新目录」就从
/// list/search/get/call 里凭空消失。`tools/list` 早就有这段兜底（就地拉内置），
/// 但四个 meta 工具和管理台试调用只认 `current_tools()` —— 于是出现「工具在
/// 列表里看得见、用 gateway_call_tool 却报未找到」的割裂。这里统一口径。
///
/// 只补内置：**不碰下游**。下游数量不定（可能几百个），现拉会等网络、还可能
/// 把几百个工具一次灌进上下文 —— 那正是渐进式发现要避免的。下游必须走刷新。
/// `ctx` 不能省：`fetch_builtin_tools` 靠它带身份，缺 ctx 时内网工具直接报错。
async fn effective_tools(ctx: Option<&McpRequestContext>) -> Vec<AggregatedTool> {
    let tools = current_tools().await;
    if tools.iter().any(|t| t.builtin) {
        return tools;
    }
    let mut merged = tools;
    for server in BUILTIN_SERVERS {
        if let Ok(list) = fetch_builtin_tools(server, ctx).await {
            aggregate_into(&mut merged, server.server_name, server.id, &list);
        }
    }
    merged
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

/// 裸名工具是否属于某个内置服务（返回该服务）。
///
/// `tools/list` 已把内置工具用裸名直接暴露，所以 `tools/call` 收到裸名时必须在
/// 四个 meta 工具的分发表**之前**把它拦下来 —— 否则会掉进「未知的网关工具」。
/// 判据是现拉内置清单比对真实存在的工具名，不依赖目录是否刷新过；网关自己的
/// meta 名优先排除，防止以后内置服务撞名。
async fn builtin_for_tool_name(
    name: &str,
    ctx: Option<&McpRequestContext>,
) -> Option<&'static BuiltinServer> {
    if gateway_tool_specs().iter().any(|s| s.get("name").and_then(Value::as_str) == Some(name)) {
        return None;
    }
    for server in BUILTIN_SERVERS {
        if let Ok(list) = fetch_builtin_tools(server, ctx).await {
            if list.iter().any(|t| t.get("name").and_then(Value::as_str) == Some(name)) {
                return Some(server);
            }
        }
    }
    None
}

/// 处理网关工具调用，返回 JSON-RPC result（不含 jsonrpc/id 外壳，由调用方包）。
async fn dispatch_gateway_tool(
    name: &str,
    arguments: &Value,
    limit: usize,
    ctx: Option<&McpRequestContext>,
) -> Result<Value, String> {
    match name {
        TOOL_LIST => {
            let tools = effective_tools(ctx).await;
            let mut by_server: BTreeMap<String, (usize, bool)> = BTreeMap::new();
            for t in &tools {
                let entry = by_server.entry(t.server_name.clone()).or_insert((0, t.builtin));
                entry.0 += 1;
            }
            let servers: Vec<Value> = by_server.iter()
                .map(|(name, (count, builtin))| json!({
                    "server": name,
                    "toolCount": count,
                    "builtin": builtin,
                    // 内置工具已经在 `tools/list` 里直接可见，这里提示一句，
                    // 免得模型为它们白跑一次 search。
                    "note": if *builtin { "工具已在 tools/list 直接可见，无需搜索" } else { "" },
                }))
                .collect();
            Ok(json!({
                "downstreams": servers,
                "totalTools": tools.len(),
                "hint": "内置服务的工具已直接可见；其余用 gateway_search_tools 搜索，再用 gateway_get_tool 取定义。",
            }))
        }
        TOOL_SEARCH => {
            let query = arguments.get("query").and_then(Value::as_str).unwrap_or("").trim().to_ascii_lowercase();
            if query.is_empty() { return Err("query 不能为空".into()); }
            let terms: Vec<&str> = query.split_whitespace().collect();
            let req_limit = arguments.get("limit").and_then(Value::as_u64)
                .map(|n| (n as usize).clamp(1, MAX_DISCOVERY_LIMIT))
                .unwrap_or(limit);
            let tools = effective_tools(ctx).await;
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
            let tools = effective_tools(ctx).await;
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
            let tools = effective_tools(ctx).await;
            let Some(tool) = tools.iter().find(|t| t.external_name == name) else {
                return Err(format!("未找到工具 {}，请先用 list/search 确认对外名", name));
            };
            // 内置服务先分流：它没有下游条目可查，也没有 enabled 开关 ——
            // 登记表里有就是可用，登记表里没有就不是内置工具。
            if let Some(server) = builtin_by_id(&tool.downstream_id) {
                return call_builtin(server, &tool.tool_name, &args, ctx).await;
            }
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
///
/// `ctx` 由 HTTP 层按本次请求的头构造（API Key 的 scope、`X-Agent`、`base_url`…）。
/// 只有内置服务的调用用得上它；纯下游场景传 `None` 也能工作。
pub async fn mcp_dispatch(payload: &Value, ctx: Option<&McpRequestContext>) -> Option<Value> {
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
                "instructions": "这是一个 MCP 聚合网关。内置服务的工具（如 agent2api-memory 的记忆工具）已直接列在 tools/list 里，可直接调用；其余下游工具先用 gateway_list_tools / gateway_search_tools 发现，再用 gateway_get_tool 取参数，最后用 gateway_call_tool 调用。",
            },
        })),
        "notifications/initialized" | "ping" => None,
        "tools/list" => {
            let mut tools = gateway_tool_specs();
            // 内置服务的工具直接列出，不走渐进式发现：数量固定（记忆 17 个）、
            // 调用高频，模型一眼看到就能一步调 —— 与直连 `/mcp/memory` 的体验
            // 一致。外部下游仍走「list/search → get → call」，避免几百个工具
            // 一次灌进上下文。
            let mut builtin = builtin_tool_defs().await;
            if builtin.is_empty() {
                // 目录还没建过（首次连接、用户没点过「刷新」）：就地拉一次。
                // 只拉内置服务 —— 进程内直调，不碰网络，毫秒级返回。
                for server in BUILTIN_SERVERS {
                    if let Ok(list) = fetch_builtin_tools(server, ctx).await {
                        builtin.extend(list);
                    }
                }
            }
            tools.extend(builtin);
            Some(json!({
                "jsonrpc": "2.0", "id": id,
                "result": { "tools": tools },
            }))
        }
        "tools/call" => {
            let params = payload.get("params").unwrap_or(&Value::Null);
            let name = params.get("name").and_then(Value::as_str).unwrap_or("");
            let args = params.get("arguments").cloned().unwrap_or_else(|| json!({}));
            // 内置工具的裸名直接进 tools/list，必须在 meta 分发表之前拦下来：
            // 它不在四个 gateway_* 里，交给 dispatch_gateway_tool 只会得到「未知工具」。
            let result = if let Some(server) = builtin_for_tool_name(name, ctx).await {
                call_builtin(server, name, &args, ctx).await
            } else {
                dispatch_gateway_tool(name, &args, cfg.discovery_limit, ctx).await
            };
            match result {
                Ok(result) => {
                    // 内置服务返回的已经是标准 MCP tool result（`content` 数组 +
                    // `structuredContent`）。再包一层会让模型读到一段被 JSON 转义
                    // 的字符串，而不是能直接理解的内容 —— 原样透传。
                    let body = if is_mcp_tool_result(&result) {
                        result
                    } else {
                        json!({
                            "content": [{ "type": "text", "text": serde_json::to_string(&result).unwrap_or_default() }],
                            "structuredContent": result,
                        })
                    };
                    Some(json!({ "jsonrpc": "2.0", "id": id, "result": body }))
                }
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
pub async fn try_call(
    name: &str,
    arguments: &Value,
    ctx: Option<&McpRequestContext>,
) -> Result<Value, String> {
    // 与 tools/call 同一套：裸名内置工具先拦，再看聚合目录（未刷新时兜底现拉）。
    if let Some(server) = builtin_for_tool_name(name, ctx).await {
        return call_builtin(server, name, arguments, ctx).await;
    }
    let tools = effective_tools(ctx).await;
    let Some(tool) = tools.iter().find(|t| t.external_name == name) else {
        return Err(format!("未找到工具 {}", name));
    };
    // 与 `dispatch_gateway_tool` 同一套分流：内置的不查下游表。
    if let Some(server) = builtin_by_id(&tool.downstream_id) {
        return call_builtin(server, &tool.tool_name, arguments, ctx).await;
    }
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
