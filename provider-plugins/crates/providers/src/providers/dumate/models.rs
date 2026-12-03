//! 百度搭子的模型清单。
//!
//! ── 三层来源（照参考实现 magpie-dumate 的顺序）──────────────
//! 1. **本机客户端配置**（权威）：
//!    `<userData>/qianfan_desk_xdg/<激活账号>/config/opencode/opencode.json`
//!    —— 这是「这个账号被下发了哪些入口」的真实元数据。
//!    账号目录由 `auth.json` 的 `activeProfileId → accountProfiles[].bceAccountId`
//!    决定；没有激活档案时**只在只有一个账号目录时**才猜（多账号绝不猜）。
//! 2. **快照**（`<userData>/dumate-models.snapshot.json`）：上次成功读到的清单。
//!    重新过一遍同样的过滤 —— 快照也是外部输入，不能直接信。
//! 3. **内置清单**（本文件的 [`DEFAULT_MODELS`]）：与参考实现的
//!    `models.default.json` 同源（22 个，2026-10-26 观测）。
//!
//! ── 为什么不再只放两个路由别名 ────────────────────────────────
//! 上一版只申报 `model-text` 与 `dm-auto-model/text.L0`，注释理由是「清单存在
//! ≠ 有调用权限」。但那只说明「不要伪造权限」，不等于「只报两个就对了」——
//! 参考实现把整份清单报上去，用户至少能看到自己能选什么。
//!
//! ── 过滤规则（与参考实现一致）──────────────────────────────
//! 剔掉：`model-*` 内部路由（`model-text` 除外）、embedding / reranker / ocr /
//! mock / 图片生成；要求 `limit.context` 与 `limit.output` 是正整数、
//! `modalities.input` 含 `text`。
//!
//! ── 硬约束 ──────────────────────────────────────────────────
//! release 是 `panic=abort`：本文件零 unwrap/expect/panic。

use std::path::{Path, PathBuf};

use serde_json::{json, Value};

use super::desktop;

/// 内置清单的一项。
struct Spec {
    id: &'static str,
    context: i64,
    output: i64,
    tool: bool,
    reasoning: bool,
    attach: bool,
    video: bool,
}

/// 内置清单：与参考实现 `models.default.json` 同源（22 个）。
const DEFAULT_MODELS: &[Spec] = &[
    Spec { id: "deepseek-v4-flash-0731", context: 200_000, output: 32_000, tool: true, reasoning: false, attach: false, video: false },
    Spec { id: "deepseek-v4-pro", context: 1_000_000, output: 384_000, tool: true, reasoning: false, attach: false, video: false },
    Spec { id: "deepseek-v41-flash", context: 1_000_000, output: 384_000, tool: true, reasoning: true, attach: true, video: false },
    Spec { id: "dm-auto-model/mm.L0", context: 1_000_000, output: 384_000, tool: true, reasoning: false, attach: true, video: false },
    Spec { id: "dm-auto-model/mm.L1", context: 1_000_000, output: 384_000, tool: true, reasoning: false, attach: true, video: false },
    Spec { id: "dm-auto-model/mm.L2", context: 1_000_000, output: 384_000, tool: true, reasoning: false, attach: true, video: false },
    Spec { id: "dm-auto-model/text.L0", context: 1_000_000, output: 384_000, tool: true, reasoning: false, attach: true, video: false },
    Spec { id: "dm-auto-model/text.L1", context: 1_048_576, output: 1_048_576, tool: true, reasoning: false, attach: true, video: true },
    Spec { id: "dm-auto-model/text.L2", context: 983_000, output: 128_000, tool: true, reasoning: false, attach: true, video: true },
    Spec { id: "doubao-seed-2-0-pro", context: 200_000, output: 32_000, tool: true, reasoning: false, attach: false, video: false },
    Spec { id: "ernie-4.5-turbo-vl-32k", context: 200_000, output: 32_000, tool: true, reasoning: false, attach: false, video: false },
    Spec { id: "glm-53", context: 1_000_000, output: 128_000, tool: true, reasoning: false, attach: false, video: false },
    Spec { id: "glm-53-flash", context: 1_000_000, output: 128_000, tool: true, reasoning: false, attach: true, video: true },
    Spec { id: "kimi-k3", context: 1_048_576, output: 1_048_576, tool: true, reasoning: false, attach: true, video: true },
    Spec { id: "kimi-k31", context: 1_048_576, output: 1_048_576, tool: true, reasoning: false, attach: true, video: true },
    Spec { id: "model-text", context: 1_000_000, output: 384_000, tool: true, reasoning: false, attach: true, video: false },
    Spec { id: "qwen2.5-vl-32b-instruct", context: 200_000, output: 32_000, tool: true, reasoning: false, attach: false, video: false },
    Spec { id: "qwen3.5-27b", context: 200_000, output: 32_000, tool: true, reasoning: false, attach: false, video: false },
    Spec { id: "qwen3.5-35b-a3b", context: 200_000, output: 32_000, tool: true, reasoning: false, attach: false, video: false },
    Spec { id: "qwen3.5-397b-a17b", context: 200_000, output: 32_000, tool: true, reasoning: false, attach: false, video: false },
    Spec { id: "qwen3.8-max", context: 983_000, output: 128_000, tool: true, reasoning: false, attach: true, video: true },
    Spec { id: "qwen38-flash", context: 983_000, output: 128_000, tool: true, reasoning: false, attach: true, video: true },
];

/// 界面用的清单：先试本机配置，再试快照，最后用内置表。
///
/// 三层都失败时**不返回空** —— 空清单会让界面显示「没有可用模型」，
/// 而内置表至少能让用户选。这是「永不降级到不可用」的口径。
pub fn list() -> Vec<Value> {
    if let Some(models) = from_desktop_config() {
        return models;
    }
    if let Some(models) = from_snapshot() {
        return models;
    }
    default_models()
}

/// 内置表 → 界面形态。
fn default_models() -> Vec<Value> {
    DEFAULT_MODELS
        .iter()
        .map(|spec| {
            let mut item = json!({
                "id": spec.id,
                "name": spec.id,
                "contextLength": spec.context,
                "maxOutputTokens": spec.output,
                "supportsToolCall": spec.tool,
                "supportsReasoning": spec.reasoning,
                "supportsImages": spec.attach,
            });
            if spec.video {
                item["supportsVideo"] = json!(true);
            }
            item
        })
        .collect()
}

/// 从本机客户端配置读清单（多个数据目录候选逐个试）。
fn from_desktop_config() -> Option<Vec<Value>> {
    for root in desktop::desktop_roots() {
        if let Some(models) = read_config_at(&root) {
            return Some(models);
        }
    }
    None
}

/// 在一个数据目录下找 `qianfan_desk_xdg/<账号>/config/opencode/opencode.json`。
fn read_config_at(root: &Path) -> Option<Vec<Value>> {
    let xdg = root.join("qianfan_desk_xdg");
    if !xdg.is_dir() {
        return None;
    }
    let account = active_account(root).or_else(|| single_account_dir(&xdg))?;
    let config = xdg
        .join(&account)
        .join("config")
        .join("opencode")
        .join("opencode.json");
    let text = std::fs::read_to_string(&config).ok()?;
    let parsed: Value = serde_json::from_str(&text).ok()?;
    let models = import_catalog(&parsed);
    if models.is_empty() {
        return None;
    }
    Some(models)
}

/// 从 `auth.json` 找激活账号的 `bceAccountId`。
fn active_account(root: &Path) -> Option<String> {
    let text = std::fs::read_to_string(root.join("auth.json")).ok()?;
    let parsed: Value = serde_json::from_str(&text).ok()?;
    let active_id = parsed.get("activeProfileId").and_then(Value::as_str)?;
    let profiles = parsed.get("accountProfiles").and_then(Value::as_array)?;
    profiles
        .iter()
        .find(|profile| profile.get("profileId").and_then(Value::as_str) == Some(active_id))
        .and_then(|profile| profile.get("bceAccountId").and_then(Value::as_str))
        .map(str::to_string)
}

/// 没有激活档案时：**只有一个**账号目录才敢用（多账号绝不猜）。
fn single_account_dir(xdg: &Path) -> Option<String> {
    let entries = std::fs::read_dir(xdg).ok()?;
    let mut found: Option<String> = None;
    for entry in entries.flatten() {
        if !entry.path().is_dir() {
            continue;
        }
        let name = entry.file_name().to_string_lossy().to_string();
        // 客户端会在账号目录旁边建这两个非账号目录（参考实现同样排除）。
        if name == "global" || name == "data" || !safe_account(&name) {
            continue;
        }
        if found.is_some() {
            // 多个账号：不猜。
            return None;
        }
        found = Some(name);
    }
    found
}

/// 账号目录名只允许字母数字下划线连字符（防路径穿越）。
fn safe_account(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 160
        && name
            .chars()
            .all(|ch| ch.is_ascii_alphanumeric() || ch == '_' || ch == '-')
}

/// 快照路径（`<第一个数据目录>/dumate-models.snapshot.json`）。
fn snapshot_path() -> Option<PathBuf> {
    desktop::desktop_roots()
        .into_iter()
        .next()
        .map(|root| root.join("dumate-models.snapshot.json"))
}

/// 从快照读清单（**重新过滤**，快照也是外部输入）。
fn from_snapshot() -> Option<Vec<Value>> {
    let path = snapshot_path()?;
    let text = std::fs::read_to_string(&path).ok()?;
    let parsed: Value = serde_json::from_str(&text).ok()?;
    let models = import_catalog(&parsed);
    if models.is_empty() {
        return None;
    }
    Some(models)
}

/// 把客户端 `opencode.json` 里的 `provider.QianfanPersonalQuota.models`
/// 转成界面清单。过滤规则与参考实现一致。
fn import_catalog(config: &Value) -> Vec<Value> {
    let Some(source) = config
        .get("provider")
        .and_then(|provider| provider.get("QianfanPersonalQuota"))
        .and_then(|quota| quota.get("models"))
        .and_then(Value::as_object)
    else {
        return Vec::new();
    };
    let mut models: Vec<Value> = Vec::new();
    for (key, value) in source {
        let id = value.get("id").and_then(Value::as_str).unwrap_or(key);
        if !valid_id(key) || !valid_id(id) {
            continue;
        }
        // 内部任务路由、embedding、reranker、ocr、mock、图片生成不是对话入口。
        let lower = key.to_ascii_lowercase();
        if (key.starts_with("model-") && key != "model-text")
            || lower.contains("embedding")
            || lower.contains("reranker")
            || lower.contains("ocr")
            || lower == "llm-mock"
            || lower.starts_with("dumate-image")
        {
            continue;
        }
        // 显示别名指向自己那条真实入口 → 重复。
        if key != id && source.contains_key(id) {
            continue;
        }
        let limit = value.get("limit");
        let context = limit
            .and_then(|limit| limit.get("context").or_else(|| limit.get("input")))
            .and_then(Value::as_i64);
        let output = limit
            .and_then(|limit| limit.get("output"))
            .and_then(Value::as_i64);
        let (Some(context), Some(output)) = (context, output) else {
            continue;
        };
        if context <= 0 || output <= 0 {
            continue;
        }
        let input = value
            .get("modalities")
            .and_then(|modalities| modalities.get("input"))
            .and_then(Value::as_array);
        let inputs: Vec<&str> = input
            .map(|list| list.iter().filter_map(Value::as_str).collect())
            .unwrap_or_else(|| vec!["text"]);
        if !inputs.contains(&"text") {
            continue;
        }
        let attach = inputs.iter().any(|kind| *kind != "text");
        let video = inputs.contains(&"video");
        let reasoning = value.get("reasoning").and_then(Value::as_bool) == Some(true)
            || value
                .get("capabilities")
                .and_then(|capabilities| capabilities.get("reasoning"))
                .and_then(Value::as_bool)
                == Some(true);
        let tool = value.get("tool_call").and_then(Value::as_bool) != Some(false);
        let mut item = json!({
            "id": id,
            "name": if key == id { id.to_string() } else { format!("{key} (API: {id})") },
            "contextLength": context,
            "maxOutputTokens": output,
            "supportsToolCall": tool,
            "supportsReasoning": reasoning,
            "supportsImages": attach,
        });
        if video {
            item["supportsVideo"] = json!(true);
        }
        models.push(item);
    }
    models
}

/// 模型 id 的字符白名单（与参考实现一致：字母数字开头，160 字符内）。
fn valid_id(id: &str) -> bool {
    if id.is_empty() || id.len() > 160 {
        return false;
    }
    let mut chars = id.chars();
    let Some(first) = chars.next() else {
        return false;
    };
    if !first.is_ascii_alphanumeric() {
        return false;
    }
    id.chars()
        .all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '.' | '_' | '/' | '-'))
}

/// 去掉客户端可能带的前缀（`dumate/` / `baidu/`）。
pub fn upstream_model_id(requested: &str) -> String {
    let trimmed = requested.trim();
    let stripped = trimmed
        .strip_prefix("dumate/")
        .or_else(|| trimmed.strip_prefix("baidu/"))
        .unwrap_or(trimmed);
    if stripped.is_empty() {
        "model-text".to_string()
    } else {
        stripped.to_string()
    }
}
