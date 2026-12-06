//! 本机 AI 工具 MCP 配置扫描（MCP 网关「从已登记 MCP 导入」的数据源之一）。
//!
//! 背景：网关自己的 `store` 里只有用户手工加过的下游，很多用户其实已经把 MCP
//! 配在 WorkBuddy / Claude / Cursor / VS Code / Codex 里了，让用户照着再敲一遍
//! 纯属重复劳动。这里只读这些工具自己的配置文件，把里面的 server 列出来供一键导入。
//!
//! 边界：
//!   · 只读，不改任何外部配置；
//!   · 列表接口**不回传密钥值**，env / headers 只给键名（`envKeys`），
//!     真正导入时才在内存里读出来、走 `create()` 的加密落盘路径；
//!   · 文件不存在、JSON 坏了都只记在 `sources[].error` 里，不影响其他来源。

use std::path::{Path, PathBuf};

use serde_json::{json, Map, Value};

use super::{create, downstream_view, DownstreamInput, SecretInput, Transport, MAX_DOWNSTREAMS};

/// 单个扫描来源的形态。
#[derive(Clone, Copy, PartialEq, Eq)]
enum Kind {
    /// JSON 文件，顶层容器键依次尝试（`mcpServers` / `servers`）。
    Json,
    /// Codex 的 `config.toml`：`[mcp_servers.<name>]` 段。
    Toml,
}

struct Source {
    id: &'static str,
    label: &'static str,
    path: Option<PathBuf>,
    kind: Kind,
}

/// 本机所有已知的 MCP 配置位置。路径按平台拼，取不到的来源直接不出现。
fn sources() -> Vec<Source> {
    let home = home_dir();
    let appdata = appdata_dir();
    let mut list = Vec::new();

    let mut push = |id: &'static str, label: &'static str, path: Option<PathBuf>, kind: Kind| {
        if let Some(path) = path {
            list.push(Source { id, label, path: Some(path), kind });
        }
    };

    if let Some(home) = home.as_ref() {
        push("workbuddy", "WorkBuddy", Some(home.join(".workbuddy").join("mcp.json")), Kind::Json);
        push("workbuddy-ai", "WorkBuddy AI", Some(home.join(".workbuddy-ai").join("mcp.json")), Kind::Json);
        push("claude", "Claude Code", Some(home.join(".claude.json")), Kind::Json);
        push("cursor", "Cursor", Some(home.join(".cursor").join("mcp.json")), Kind::Json);
        push("codex", "Codex CLI", Some(home.join(".codex").join("config.toml")), Kind::Toml);
        push("gemini", "Gemini CLI", Some(home.join(".gemini").join("settings.json")), Kind::Json);
        push("qoder", "Qoder", Some(home.join(".qoder").join("mcp.json")), Kind::Json);
    }

    // VS Code 用户级配置在编辑器自己的目录里，三平台位置不同。
    let vscode_user = if cfg!(target_os = "windows") {
        appdata.as_ref().map(|dir| dir.join("Code").join("User"))
    } else if cfg!(target_os = "macos") {
        home.as_ref().map(|dir| dir.join("Library").join("Application Support").join("Code").join("User"))
    } else {
        config_home().map(|dir| dir.join("Code").join("User"))
    };
    push("vscode", "VS Code", vscode_user.map(|dir| dir.join("mcp.json")), Kind::Json);

    // Trae / Windsurf 在 Windows 上跟 VS Code 同构。
    let editor_user = |app: &str| -> Option<PathBuf> {
        appdata.as_ref().map(|dir| dir.join(app).join("User").join("mcp.json"))
    };
    push("trae", "Trae", editor_user("Trae"), Kind::Json);
    push("windsurf", "Windsurf", editor_user("Windsurf"), Kind::Json);

    list
}

fn home_dir() -> Option<PathBuf> {
    std::env::var_os("USERPROFILE")
        .filter(|v| !v.is_empty())
        .or_else(|| std::env::var_os("HOME").filter(|v| !v.is_empty()))
        .map(PathBuf::from)
}

fn appdata_dir() -> Option<PathBuf> {
    std::env::var_os("APPDATA")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
}

fn config_home() -> Option<PathBuf> {
    std::env::var_os("XDG_CONFIG_HOME")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .or_else(|| home_dir().map(|dir| dir.join(".config")))
}

/// 一个从外部配置里读出来的 server（还没转成网关模型）。
struct Found {
    name: String,
    value: Map<String, Value>,
}

/// 单个配置文件的大小上限：`~/.claude.json` 这类文件会带大量会话历史，
/// 太大的直接跳过，免得每次进页面都整份读进来。
const MAX_CONFIG_BYTES: u64 = 8 * 1024 * 1024;

/// 读取一个来源里的全部 server。
fn read_source(source: &Source) -> Result<Vec<Found>, String> {
    let path = source.path.as_deref().ok_or_else(|| "路径不可用".to_string())?;
    if let Ok(meta) = std::fs::metadata(path) {
        if meta.len() > MAX_CONFIG_BYTES {
            return Err(format!("配置文件过大（{} MB），已跳过", meta.len() / 1024 / 1024));
        }
    }
    let text = std::fs::read_to_string(path).map_err(|e| format!("读取失败：{e}"))?;
    match source.kind {
        Kind::Json => read_json(&text),
        Kind::Toml => read_toml(&text),
    }
}

fn read_json(text: &str) -> Result<Vec<Found>, String> {
    let raw: Value = serde_json::from_str(text).map_err(|e| format!("JSON 解析失败：{e}"))?;
    // 已知容器键：WorkBuddy / Claude / Cursor 用 mcpServers，VS Code 用 servers。
    let mut container = None;
    for key in ["mcpServers", "servers", "mcp", "mcp_servers"] {
        if let Some(obj) = raw.get(key).and_then(Value::as_object) {
            container = Some(obj);
            break;
        }
    }
    let container = container.ok_or_else(|| "没有 mcpServers / servers 段".to_string())?;
    let mut out = Vec::new();
    for (name, value) in container {
        if let Some(obj) = value.as_object() {
            out.push(Found { name: name.clone(), value: obj.clone() });
        }
    }
    Ok(out)
}

fn read_toml(text: &str) -> Result<Vec<Found>, String> {
    let raw: toml::Value = toml::from_str(text).map_err(|e| format!("TOML 解析失败：{e}"))?;
    let table = raw
        .get("mcp_servers")
        .and_then(toml::Value::as_table)
        .ok_or_else(|| "没有 mcp_servers 段".to_string())?;
    let mut out = Vec::new();
    for (name, value) in table {
        if let toml::Value::Table(tbl) = value {
            let mut obj = Map::new();
            for (key, val) in tbl {
                obj.insert(key.clone(), toml_to_json(val));
            }
            out.push(Found { name: name.clone(), value: obj });
        }
    }
    Ok(out)
}

fn toml_to_json(value: &toml::Value) -> Value {
    match value {
        toml::Value::String(v) => Value::String(v.clone()),
        toml::Value::Integer(v) => json!(v),
        toml::Value::Float(v) => json!(v),
        toml::Value::Boolean(v) => json!(v),
        toml::Value::Datetime(v) => Value::String(format!("{v:?}")),
        toml::Value::Array(items) => Value::Array(items.iter().map(toml_to_json).collect()),
        toml::Value::Table(tbl) => {
            let mut map = Map::new();
            for (key, val) in tbl {
                map.insert(key.clone(), toml_to_json(val));
            }
            Value::Object(map)
        }
    }
}

/* ─── 规范化 ─────────────────────────────────────────────── */

fn as_str(value: &Map<String, Value>, key: &str) -> String {
    value.get(key).and_then(Value::as_str).unwrap_or("").trim().to_string()
}

fn string_list(value: &Map<String, Value>, key: &str) -> Vec<String> {
    value
        .get(key)
        .and_then(Value::as_array)
        .map(|items| items.iter().filter_map(|v| v.as_str().map(str::to_string)).collect())
        .unwrap_or_default()
}

/// env / headers 的键值对（值只用于导入，列表接口不外传）。
fn kv_pairs(value: &Map<String, Value>, key: &str) -> Vec<(String, String)> {
    let Some(obj) = value.get(key).and_then(Value::as_object) else {
        return Vec::new();
    };
    obj.iter()
        .filter_map(|(k, v)| v.as_str().map(|s| (k.clone(), s.to_string())))
        .collect()
}

fn detect_transport(value: &Map<String, Value>) -> Transport {
    match as_str(value, "type").to_ascii_lowercase().as_str() {
        "stdio" => return Transport::Stdio,
        "sse" => return Transport::Sse,
        "http" | "streamable-http" | "streamable_http" => return Transport::Http,
        _ => {}
    }
    if !as_str(value, "command").is_empty() {
        return Transport::Stdio;
    }
    let url = as_str(value, "url");
    if url.to_ascii_lowercase().contains("/sse") {
        Transport::Sse
    } else {
        Transport::Http
    }
}

fn is_disabled(value: &Map<String, Value>) -> bool {
    value.get("disabled").and_then(Value::as_bool).unwrap_or(false)
}

/// 服务名只能 `[A-Za-z0-9_-]`，外部配置可能带点、空格、中文，这里清洗。
/// 纯中文名清洗后往往只剩 `pro` 这种残片，补 `mcp-` 前缀避免撞名和歧义。
fn sanitize_name(raw: &str) -> String {
    let has_non_ascii = raw.chars().any(|c| !c.is_ascii());
    let cleaned: String = raw
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() || c == '_' || c == '-' { c } else { '-' })
        .collect();
    let trimmed = cleaned.trim_matches('-').to_string();
    let base = if has_non_ascii && trimmed.len() < 4 {
        format!("mcp-{trimmed}")
    } else {
        trimmed
    };
    let trimmed = base.trim_matches('-').to_string();
    if trimmed.is_empty() {
        "mcp".to_string()
    } else {
        trimmed.chars().take(56).collect()
    }
}

fn unique_name(base: &str, used: &mut std::collections::BTreeSet<String>) -> String {
    if used.insert(base.to_string()) {
        return base.to_string();
    }
    for n in 2..1000 {
        let candidate = format!("{base}-{n}");
        if used.insert(candidate.clone()) {
            return candidate;
        }
    }
    format!("{base}-{}", used.len())
}

/* ─── 对外：扫描 ─────────────────────────────────────────── */

/// 列出所有来源与其中的 server。密钥值不外传，只给键名。
pub fn scan() -> Value {
    let cfg = super::load();
    let existing: std::collections::BTreeSet<String> =
        cfg.downstreams.iter().map(|d| d.server_name.clone()).collect();

    let mut sources_out = Vec::new();
    let mut servers_out = Vec::new();

    for source in sources() {
        let path_text = source.path.as_deref().map(|p| p.display().to_string()).unwrap_or_default();
        let exists = source.path.as_deref().map(Path::is_file).unwrap_or(false);
        if !exists {
            sources_out.push(json!({
                "id": source.id,
                "label": source.label,
                "path": path_text.clone(),
                "exists": false,
                "count": 0,
            }));
            continue;
        }
        match read_source(&source) {
            Ok(found) => {
                sources_out.push(json!({
                    "id": source.id,
                    "label": source.label,
                    "path": path_text.clone(),
                    "exists": true,
                    "count": found.len(),
                }));
                for item in found {
                    let transport = detect_transport(&item.value);
                    let server_name = sanitize_name(&item.name);
                    let env_keys: Vec<String> =
                        kv_pairs(&item.value, "env").into_iter().map(|(k, _)| k).collect();
                    let header_keys: Vec<String> =
                        kv_pairs(&item.value, "headers").into_iter().map(|(k, _)| k).collect();
                    // 先算完再进 json!：json! 会按序把 server_name move 走。
                    let imported = existing.contains(&server_name);
                    servers_out.push(json!({
                        "source": source.id,
                        "sourceLabel": source.label,
                        "path": path_text.clone(),
                        "name": item.name,
                        "serverName": server_name,
                        "transport": transport.as_str(),
                        "url": as_str(&item.value, "url"),
                        "command": as_str(&item.value, "command"),
                        "args": string_list(&item.value, "args"),
                        "envKeys": env_keys,
                        "headerKeys": header_keys,
                        "disabled": is_disabled(&item.value),
                        "imported": imported,
                    }));
                }
            }
            Err(error) => {
                sources_out.push(json!({
                    "id": source.id,
                    "label": source.label,
                    "path": path_text.clone(),
                    "exists": true,
                    "count": 0,
                    "error": error,
                }));
            }
        }
    }

    json!({ "sources": sources_out, "servers": servers_out })
}

/* ─── 对外：导入 ─────────────────────────────────────────── */

/// 外部配置的 env / headers 转成网关的密钥输入。
/// 空键名丢弃；超长或含 NUL 的值不适合加密落盘，跳过但如实记进 `skippedSecrets`。
fn to_secrets(pairs: Vec<(String, String)>, group: &str, skipped: &mut Vec<String>) -> Vec<SecretInput> {
    let mut out = Vec::new();
    for (key, value) in pairs {
        if key.is_empty() {
            continue;
        }
        if value.contains('\0') || value.len() > super::MAX_VALUE_BYTES {
            skipped.push(format!("{group}.{key}"));
            continue;
        }
        out.push(SecretInput { key, value: Some(value), keep: false });
    }
    out
}

/// 把某个来源里的某个 server 导入成网关下游。
///
/// `server_name` 冲突时自动加 `-2`、`-3` 后缀，不覆盖已有下游；
/// 真正导入才读密钥值，交给 `create()` 加密落盘。
pub fn import(source_id: &str, server_name: &str) -> Result<Value, String> {
    let source = sources()
        .into_iter()
        .find(|s| s.id == source_id)
        .ok_or_else(|| format!("未知来源：{source_id}"))?;

    let found = read_source(&source)?
        .into_iter()
        .find(|f| f.name == server_name || sanitize_name(&f.name) == sanitize_name(server_name))
        .ok_or_else(|| format!("「{server_name}」不在 {} 的配置里", source.label))?;

    let cfg = super::load();
    if cfg.downstreams.len() >= MAX_DOWNSTREAMS {
        return Err(format!("下游 MCP 数量已达上限 {MAX_DOWNSTREAMS}"));
    }
    let mut used: std::collections::BTreeSet<String> =
        cfg.downstreams.iter().map(|d| d.server_name.clone()).collect();
    let final_name = unique_name(&sanitize_name(&found.name), &mut used);

    let transport = detect_transport(&found.value);
    let command = as_str(&found.value, "command");
    let url = as_str(&found.value, "url");
    if transport == Transport::Stdio && command.is_empty() {
        return Err(format!("「{server_name}」是 stdio 但没有 command，配置不完整"));
    }
    if transport != Transport::Stdio && url.is_empty() {
        return Err(format!("「{server_name}」是远程 MCP 但没有 url，配置不完整"));
    }

    let mut skipped: Vec<String> = Vec::new();
    let input = DownstreamInput {
        server_name: Some(final_name.clone()),
        name: Some(found.name.clone()),
        description: Some(format!("从 {} 导入", source.label)),
        transport: Some(transport.as_str().to_string()),
        url: Some(url),
        headers: to_secrets(kv_pairs(&found.value, "headers"), "headers", &mut skipped),
        command: Some(command),
        args: string_list(&found.value, "args"),
        env: to_secrets(kv_pairs(&found.value, "env"), "env", &mut skipped),
        cwd: Some(as_str(&found.value, "cwd")),
        timeout_seconds: None,
        enabled: Some(!is_disabled(&found.value)),
        lifecycle: Some("lazy".into()),
    };

    let downstream = create(input)?;
    let mut view = downstream_view(&downstream);
    if let Value::Object(map) = &mut view {
        map.insert("importedFrom".into(), json!(source.label));
        if final_name != sanitize_name(&found.name) {
            map.insert("renamedFrom".into(), json!(sanitize_name(&found.name)));
        }
        map.insert("skippedSecrets".into(), json!(skipped));
    }
    Ok(view)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sanitize_keeps_ascii_and_replaces_others() {
        assert_eq!(sanitize_name("ida-pro-mcp"), "ida-pro-mcp");
        assert_eq!(sanitize_name("foo.bar baz"), "foo-bar-baz");
        assert_eq!(sanitize_name("中文"), "mcp");
        // 中文名清洗后只剩短残片，补前缀避免歧义
        assert_eq!(sanitize_name("算法助手pro"), "mcp-pro");
    }

    #[test]
    fn unique_name_appends_suffix_on_conflict() {
        let mut used = std::collections::BTreeSet::new();
        used.insert("dup".to_string());
        assert_eq!(unique_name("dup", &mut used), "dup-2");
        assert_eq!(unique_name("dup", &mut used), "dup-3");
        assert_eq!(unique_name("fresh", &mut used), "fresh");
    }

    #[test]
    fn json_container_keys_are_recognised() {
        let a = read_json(r#"{"mcpServers":{"a":{"command":"x"}}}"#).unwrap();
        assert_eq!(a.len(), 1);
        let b = read_json(r#"{"servers":{"b":{"url":"http://127.0.0.1:1/mcp"}}}"#).unwrap();
        assert_eq!(b.len(), 1);
        assert!(read_json(r#"{"nothing":{}}"#).is_err());
    }

    #[test]
    fn transport_detection_prefers_explicit_type() {
        let mut m = Map::new();
        m.insert("type".into(), json!("sse"));
        m.insert("url".into(), json!("http://x/mcp"));
        assert_eq!(detect_transport(&m), Transport::Sse);

        let mut m = Map::new();
        m.insert("command".into(), json!("npx"));
        assert_eq!(detect_transport(&m), Transport::Stdio);

        let mut m = Map::new();
        m.insert("url".into(), json!("http://x/sse"));
        assert_eq!(detect_transport(&m), Transport::Sse);
    }

    #[test]
    fn toml_section_is_recognised() {
        let text = r#"
[mcp_servers.github]
command = "npx"
args = ["-y", "server-github"]
"#;
        let found = read_toml(text).unwrap();
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].name, "github");
        assert_eq!(string_list(&found[0].value, "args").len(), 2);
    }
}
