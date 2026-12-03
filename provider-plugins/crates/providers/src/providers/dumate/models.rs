//! 百度搭子的模型清单。
//!
//! ── 为什么是固定表 ──────────────────────────────────────────
//! gateway **没有** `/models` 端点。官方客户端的清单来自本机
//! `qianfan-desktop-app/.../opencode.json`（按激活账号分目录），那是「这个
//! 账号被下发了哪些入口」的元数据，不是 API。插件跑在网关进程里读那份文件
//! 也能读，但：路径随三平台/多账号/自定义目录变化，且**清单存在 ≠ 有调用
//! 权限**。所以这一版只放两个客户端自己也在用的入口：
//!
//! ```text
//!   model-text            智能路由（桌面端默认，服务端挑上游）
//!   dm-auto-model/text.L0 Auto L0 路由
//! ```
//!
//! 两个都是路由别名：上游回包里的 `model` 恒定是 `model-text`，真实上游被
//! 隐藏。想看具体模型得等上游开口子，这里不编。
//!
//! ── 硬约束 ──────────────────────────────────────────────────
//! release 是 `panic=abort`：本文件零 unwrap/expect/panic。

use serde_json::{json, Value};

struct Spec {
    id: &'static str,
    name: &'static str,
    context: i64,
    output: i64,
}

const MODELS: &[Spec] = &[
    Spec { id: "model-text", name: "DuMate Auto（智能路由）", context: 192_000, output: 128_000 },
    Spec { id: "dm-auto-model/text.L0", name: "DuMate Auto L0", context: 192_000, output: 128_000 },
];

/// 界面用的清单。
pub fn list() -> Vec<Value> {
    MODELS
        .iter()
        .map(|spec| {
            json!({
                "id": spec.id,
                "name": spec.name,
                "contextLength": spec.context,
                "maxOutputTokens": spec.output,
                "supportsToolCall": true,
            })
        })
        .collect()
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
