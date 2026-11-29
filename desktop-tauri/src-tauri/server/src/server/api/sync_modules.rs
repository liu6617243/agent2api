//! 「WebDAV 同步」页的模块根目录与模块同步接口。
//!
//! ```text
//! GET  /api/sync-modules                四个模块的目录 + 上次同步结论
//! PUT  /api/sync-modules/roots          保存目录名（部分更新，返回整份生效值）
//! POST /api/sync-modules/roots/reset    某一格恢复默认（{ id }）
//! POST /api/sync-modules/run            立即同步一个模块（{ id }）
//! ```
//!
//! ── 为什么单独一个文件而不是塞进 `api/memory.rs` ──────────────
//! 记忆那个文件已经 1200 多行，且它的每条路由都只服务「记忆中枢」这一个数据域
//! （`/api/memory/*`）。这四个模块根目录不是记忆的子概念 —— 技能仓库、用量统计、
//! 号池管家跟记忆中枢是平级的四个数据域，共用同一台 WebDAV 服务器。挂在
//! `/api/memory/sync/modules` 下面会让「技能仓库同步」看起来是记忆的一个开关。
//!
//! ── 为什么全部挂 protected ────────────────────────────────────
//! `GET` 会透出四个远端目录名与上次同步的设备名 / 时间 / 行数；`PUT` 改的是
//! 数据落点（改错就会两台机器各写一份互不相干的包）；`run` 会真的往网盘传
//! 技能目录与账号表。三者都是 `/api/config` 级别的敏感动作。
//!
//! ── 为什么 `run` 要 spawn_blocking ───────────────────────────
//! 同步本体是同步 IO（遍历目录、读 SQLite、打 WebDAV），在 async handler 里直接
//! 跑会占住 tokio worker 线程几十秒，期间同进程的其它请求全部排队 —— 表现是
//! 「点同步之后整个界面卡住」。`core::blocking::run` 把这段挪到阻塞线程池。

use axum::body::Bytes;
use axum::extract::State;
use axum::response::Response;
use serde_json::{json, Value};

use crate::server::core::sync_modules;
use crate::server::errors;
use crate::server::http::{ok_json, parse_body};
use crate::server::ServerState;

/// GET /api/sync-modules
pub async fn get_overview(State(_state): State<ServerState>) -> Response {
    ok_json(sync_modules::overview())
}

/// PUT /api/sync-modules/roots
///
/// 请求体是**部分更新**：只写传进来的键，没传的保持原值。
/// 与「整份表单」不同 —— 四个目录框各自保存，不该因为用户只改了技能仓库那一格
/// 就把另外三格按页面上的旧值重写一遍（页面可能已经过期）。
pub async fn put_roots(State(_state): State<ServerState>, body: Bytes) -> Response {
    let payload = match parse_body(&body) {
        Ok(value) => value,
        Err(error) => return errors::management_error(400, error.message),
    };
    // 允许直接传 `{ skills: "..." }`，也允许包一层 `{ roots: {...} }` ——
    // 前端把整份 overview 里的 roots 数组转成对象再发时容易多包一层。
    let patch = match payload.get("roots") {
        Some(inner) => inner.clone(),
        None => payload,
    };
    match sync_modules::save_roots(&patch) {
        Ok(data) => ok_json(data),
        Err(message) => errors::management_error(400, message),
    }
}

/// POST /api/sync-modules/roots/reset
pub async fn post_root_reset(State(_state): State<ServerState>, body: Bytes) -> Response {
    let payload = match parse_body(&body) {
        Ok(value) => value,
        Err(error) => return errors::management_error(400, error.message),
    };
    let Some(id) = payload.get("id").and_then(Value::as_str) else {
        return errors::management_error(400, "缺少 id");
    };
    match sync_modules::reset_root(id) {
        Ok(data) => ok_json(data),
        Err(message) => errors::management_error(400, message),
    }
}

/// POST /api/sync-modules/run
///
/// 同步本体可能跑几十秒（技能目录几百个文件 + 网盘上行），所以：
///   · 丢进阻塞线程池，不占 async worker；
///   · 失败按 502 回（网络 / 网盘问题，重试有意义），配置缺失按 400 回。
pub async fn post_run(State(state): State<ServerState>, body: Bytes) -> Response {
    let payload = match parse_body(&body) {
        Ok(value) => value,
        Err(error) => return errors::management_error(400, error.message),
    };
    let Some(id) = payload.get("id").and_then(Value::as_str).map(str::to_string) else {
        return errors::management_error(400, "缺少 id");
    };
    let db = state.db().cloned();
    let outcome = crate::server::core::blocking::run(move || {
        sync_modules::run(&id, db.as_ref())
    })
    .await;
    match outcome {
        Ok(Ok(data)) => ok_json(data),
        Ok(Err(message)) => {
            if is_config_error(&message) {
                errors::management_error(400, message)
            } else {
                errors::management_error(502, message)
            }
        }
        Err(error) => errors::management_error(500, error.message),
    }
}

/// 这个错误是不是「配置问题」（用户要改设置）而不是「远端问题」（重试即可）。
///
/// 与 `api::cloud_sync::is_config_error` 同口径：本模块对外契约也是
/// `Result<_, String>`，为它引入错误枚举会让 `sync_modules` 的每个函数都改签名。
fn is_config_error(message: &str) -> bool {
    message.contains("还没填 WebDAV 账号")
        || message.contains("目录名不能包含")
        || message.contains("未知模块")
        || message.contains("必须是 JSON 对象")
        || message.contains("目录不存在")
        || message.contains("超过单包上限")
        || message.contains("数据库不可用")
}

/// 供排障用：一句「现在配到哪了」
#[allow(dead_code)]
pub fn describe() -> Value {
    let overview = sync_modules::overview();
    json!({
        "ready": overview.get("ready").cloned().unwrap_or(json!(false)),
        "modules": overview.get("modules").cloned().unwrap_or(json!([])),
        "skillsDir": sync_modules::skills_root().to_string_lossy(),
    })
}
