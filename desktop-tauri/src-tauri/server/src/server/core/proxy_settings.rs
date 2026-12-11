//! 网络代理的全局设置：节点监听端口范围 + 出口连通性测试网址。
//!
//! ── 为什么端口范围在这里而不是内核模块里 ────────────────────
//! 内核（`sub_kernel::runtime`）给订阅节点分配本地监听端口时要读它，但
//! 「端口范围」是用户可见的设置，与测试网址同属「网络代理」页的弹窗 ——
//! 放内核模块里会让「设置」这个概念散落在两个模块。内核只是**消费者**。
//!
//! `listenerPortBase` / `listenerPortEnd`：默认 19101-19200 是**编译期常量的
//! 历史值** —— 节点多的大订阅（几百个节点）会把这个区间用尽，启动报
//! 「没有可用的节点端口」；现在范围可调，改完重启内核即生效。已注册的
//! 端口（内核的 `kernel-state.json`）即使超出新范围也沿用 —— 注册表是
//! 「账号引用不漂移」的承诺，改范围不该把既有端口作废，新分配才受范围约束。
//!
//! `testUrl` 为空时沿用网关默认目标。
//!
//! `autoTestAfterSync`：订阅同步后是否自动测速待测节点（默认开，见
//! [`DEFAULT_AUTO_TEST_AFTER_SYNC`]）。2026-12-10 加，起因是「每次重启 / 刷新
//! 订阅都会攒一批未检测」，详见 `sub_kernel::mod` 里 `spawn_auto_test` 的说明。

use std::sync::OnceLock;

use serde_json::{json, Value};

use crate::server::db::Db;

pub const KV_KEY: &str = "proxySettings";
pub const DEFAULT_TEST_URL: &str = "https://www.google.com/generate_204";

/// 节点监听端口范围的默认值（与历史编译期常量一致，迁移语义：没存过 = 默认）
pub const DEFAULT_LISTENER_PORT_BASE: u16 = 19101;
pub const DEFAULT_LISTENER_PORT_END: u16 = 19200;

/// 「订阅同步后自动测速新节点」的默认值（没存过 = 开）。
///
/// ── 为什么默认开 ────────────────────────────────────────────
/// 新节点同步进池时 `lastTest` 是 null（见 `proxy_pool::sync_subscription_nodes`
/// 的新增分支），界面显示「未检测」。不自动测的话，每次内核重启 / 订阅刷新都会
/// 攒下一批「未检测」，只能手动点一键测速 —— 2026-12-10 实测一次重启就攒了
/// 152 条（14 + 138），用户的原话是「又变成未检测了」。
///
/// 关掉它的场景：机场节点很多（几百条）且用户只想按需测，或者出口流量按量
/// 计费、不想为测速白跑。
pub const DEFAULT_AUTO_TEST_AFTER_SYNC: bool = true;
const MAX_URL_LENGTH: usize = 2048;
static DB: OnceLock<Option<Db>> = OnceLock::new();

pub fn install(db: Option<Db>) {
    let _ = DB.set(db);
}

fn read_raw() -> Value {
    let Some(db) = DB.get().and_then(Option::as_ref) else {
        return json!({});
    };
    db.with(|conn| {
        conn.query_row("SELECT value FROM kv WHERE key = ?1", [KV_KEY], |row| {
            row.get::<_, String>(0)
        }).ok()
    })
    .flatten()
    .and_then(|text| serde_json::from_str::<Value>(&text).ok())
    .filter(Value::is_object)
    .unwrap_or_else(|| json!({}))
}

fn write_raw(value: &Value) -> Result<(), String> {
    let Some(db) = DB.get().and_then(Option::as_ref) else {
        return Err("设置数据库不可用".to_string());
    };
    let text = serde_json::to_string(value).map_err(|error| format!("编码代理设置失败: {error}"))?;
    db.with(|conn| {
        conn.execute(
            "INSERT INTO kv (key, value) VALUES (?1, ?2)
             ON CONFLICT(key) DO UPDATE SET value = excluded.value",
            rusqlite::params![KV_KEY, text],
        )
        .map(|_| ())
        .map_err(|error| format!("保存代理设置失败: {error}"))
    })
    .ok_or_else(|| "设置数据库不可用".to_string())??;
    crate::server::core::cloud_sync::auto_sync::notify_change();
    Ok(())
}

/// 端口字段 → 合法的 u16（数字或数字字符串；与 proxy_pool 的 port 判定同口径）
fn port_of(value: Option<&Value>) -> Option<u16> {
    let number = match value {
        Some(Value::Number(number)) => number.as_f64()?,
        Some(Value::String(text)) => text.trim().parse::<f64>().ok()?,
        _ => return None,
    };
    if !number.is_finite() || number.fract() != 0.0 || !(1.0..=65535.0).contains(&number) {
        return None;
    }
    Some(number as u16)
}

/// 节点监听端口的分配范围 `(base, end)`（含端点）。内核分配端口时读它。
///
/// 存量非法（被外部工具改坏 / 范围倒挂）时整体回落默认 —— 与 proxyPool 的
/// 「解析失败按空表处理」同一恢复哲学：用户界面上的表现是「回到默认范围」，
/// 而不是内核起不来。
pub fn listener_port_range() -> (u16, u16) {
    let raw = read_raw();
    let base = port_of(raw.get("listenerPortBase"));
    let end = port_of(raw.get("listenerPortEnd"));
    match (base, end) {
        (Some(base), Some(end)) if base <= end => (base, end),
        _ => (DEFAULT_LISTENER_PORT_BASE, DEFAULT_LISTENER_PORT_END),
    }
}

pub fn test_url() -> Option<String> {
    let text = read_raw().get("testUrl").and_then(Value::as_str)
        .unwrap_or("").trim().to_string();
    (!text.is_empty()).then_some(text)
}

/// 订阅同步后是否自动测速新节点（见 [`DEFAULT_AUTO_TEST_AFTER_SYNC`]）。
///
/// 只认布尔值：被外部工具改成 `"false"` 这类字符串时回落默认（开）—— 与端口
/// 范围「解析不了就回默认」同一套恢复哲学，不让一个坏值把功能静默关掉。
pub fn auto_test_after_sync() -> bool {
    read_raw()
        .get("autoTestAfterSync")
        .and_then(Value::as_bool)
        .unwrap_or(DEFAULT_AUTO_TEST_AFTER_SYNC)
}

pub fn get() -> Value {
    let (base, end) = listener_port_range();
    json!({
        "listenerPortBase": base,
        "listenerPortEnd": end,
        "testUrl": read_raw().get("testUrl").and_then(Value::as_str).unwrap_or(""),
        "autoTestAfterSync": auto_test_after_sync(),
        "defaults": {
            "listenerPortBase": DEFAULT_LISTENER_PORT_BASE,
            "listenerPortEnd": DEFAULT_LISTENER_PORT_END,
            "testUrl": DEFAULT_TEST_URL,
            "autoTestAfterSync": DEFAULT_AUTO_TEST_AFTER_SYNC,
        },
    })
}

pub fn save(input: &Value) -> Result<Value, String> {
    if !input.is_object() {
        return Err("代理设置必须是对象".to_string());
    }
    let mut next = read_raw();
    // 端口范围：先校验后写入，且两项互相参照（只提交其中一项时另一项取存量）
    if let Some(base_value) = input.get("listenerPortBase") {
        let base = port_of(Some(base_value))
            .ok_or_else(|| "端口范围必须是 1-65535 的整数".to_string())?;
        let end = port_of(next.get("listenerPortEnd")).unwrap_or(DEFAULT_LISTENER_PORT_END);
        if base > end {
            return Err("起始端口不能大于结束端口".to_string());
        }
        next["listenerPortBase"] = json!(base);
    }
    if let Some(end_value) = input.get("listenerPortEnd") {
        let end = port_of(Some(end_value))
            .ok_or_else(|| "端口范围必须是 1-65535 的整数".to_string())?;
        let base = port_of(next.get("listenerPortBase")).unwrap_or(DEFAULT_LISTENER_PORT_BASE);
        if base > end {
            return Err("起始端口不能大于结束端口".to_string());
        }
        next["listenerPortEnd"] = json!(end);
    }
    if let Some(value) = input.get("testUrl") {
        let text = value.as_str().ok_or_else(|| "测试网址必须是字符串".to_string())?.trim();
        if !text.is_empty() {
            let url = url::Url::parse(text).map_err(|_| "测试网址无效".to_string())?;
            if !matches!(url.scheme(), "http" | "https") || url.host_str().is_none() {
                return Err("测试网址要以 http:// 或 https:// 开头".to_string());
            }
            if text.chars().count() > MAX_URL_LENGTH {
                return Err("测试网址过长".to_string());
            }
        }
        next["testUrl"] = json!(text);
    }
    if let Some(value) = input.get("autoTestAfterSync") {
        let flag = value
            .as_bool()
            .ok_or_else(|| "自动测速开关必须是 true 或 false".to_string())?;
        next["autoTestAfterSync"] = json!(flag);
    }
    write_raw(&next)?;
    crate::server::logging::log("[Proxies]", "✅ 已更新连通性测试设置");
    Ok(get())
}
