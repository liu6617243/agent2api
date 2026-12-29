//! 命名代理池：手动地址、代理客户端（Clash Verge / EasyClash）端点、订阅节点镜像按 `{source:'pool', proxyId}` 引用。
//! 条目与最近一次测试结果存于 kv 的 `proxyPool` 保留键。
//!
//! ── 三种来源 ──────────────────────────────────────────────
//!   manual        手填 `{protocol, host, port, username, password}`；
//!   clash         **从代理客户端同步进来**的镜像记录 `{listenerUid}`：名称 / 端口 /
//!                 启用状态全部跟随客户端（端口实时读取，见 `core::clash`），因此
//!                 名称与端口**本地不可改不可删**；
//!   subscription  **订阅节点镜像**（内核拉到订阅后同步进来，见 `core::sub_kernel`）：
//!                 条目存 `{providerId, node, port}`，地址是内核起的本地监听器
//!                 （http://127.0.0.1:端口），端口注册表持久在内核目录里、重启不漂移。
//!                 与 clash 同为**只读镜像** —— 名称 / 端口跟随订阅与内核，本地不可改。
//!                 但可以从本页**本地隐藏**（删除本地条目 + 墓碑，下次同步不再重建）；
//!                 订阅内容与内核配置一概不动，页头可一键恢复（见 `HIDDEN_KV_KEY`）。
//!
//! ── `localDisabled`：镜像条目的本地开关（启用列不再只读）────────
//! 名称与端口必须跟随来源侧，但**「这条本端用不用」是用户自己的事**：某条节点
//! 常年不通、或只是暂时不想用它，用户要能在「网络代理」页把它关掉。所以镜像
//! 条目多一个可选字段：
//!   · `localDisabled: true` = 本页禁用。它**只在本端生效**：有效启用为
//!     「来源侧启用 ∧ 非本地禁用」（`is_enabled`）；
//!   · 为什么不直接改写 `enabled`：那个字段是来源侧的镜像值，下一次同步就会
//!     被写回来，开关会自己弹回去；
//!   · 禁用一条**订阅节点**会连带收掉它的本地监听端口：内核不再为被禁用的节点
//!     开监听器 —— 禁用的语义就是「这个端口不再听着」。

use std::sync::{Mutex, MutexGuard, OnceLock};

use serde_json::{json, Value};

use crate::server::core::proxies::{resolve_account_proxy, ProxyResolution};
use crate::server::db::Db;
use crate::server::logging;

pub mod usage;
mod import;

pub const KV_KEY: &str = "proxyPool";
/// 本地隐藏的订阅节点墓碑键（`<订阅id>::<节点名>`）。
///
/// 删除订阅镜像条目后必须留一个「下次别再同步回来」的记号：内核同步按
/// `providerId + node` upsert，没记号的话用户删完下一次同步就原样重建。
/// 与池条目分开存 —— 墓碑是「本机愿不愿意显示」，不是池条目的一个字段，
/// 这样订阅侧和内核配置一概不动，真正做到「只删本地」。
pub const HIDDEN_KV_KEY: &str = "proxyPoolHidden";

/// Clash 镜像的墓碑键（与订阅分开存，键形态不同不必硬塞进同一张表）。
///
/// 2026-12-05 起 Clash 条目也能从本机池里删掉：删的同样只是**本地显示**，
/// `{服务端}` 里的监听器、名称、端口一律不动；下次同步按 `listenerUid` 命中
/// 墓碑就不再重建。
pub const CLASH_HIDDEN_KV_KEY: &str = "proxyPoolHiddenClash";

const CLASH_READONLY_HINT: &str = "该代理来自客户端同步，请到客户端中修改名称或端口；本页可启停、测试、从本地列表移除";
const SUBSCRIPTION_READONLY_HINT: &str = "该代理来自订阅节点镜像，请到「订阅管理」操作；本页可启停和测试";
const SUBSCRIPTION_SYNCING_REMOVE_HINT: &str = "该代理正在与订阅同步，不能删除（请在「订阅管理」里删订阅或节点；也可在本页关闭启用）";

const MAX_NAME_LENGTH: usize = 60;
const MAX_LABEL_LENGTH: usize = 100;

static DB: OnceLock<Option<Db>> = OnceLock::new();
static MUTATIONS: Mutex<()> = Mutex::new(());

fn mutation_lock() -> MutexGuard<'static, ()> {
    MUTATIONS.lock().unwrap_or_else(|error| error.into_inner())
}

pub fn install(db: Option<Db>) {
    let _ = DB.set(db);
}

fn database() -> Result<&'static Db, String> {
    DB.get()
        .and_then(Option::as_ref)
        .ok_or_else(|| "代理池数据库不可用".to_string())
}

fn read_items() -> Vec<Value> {
    let Some(db) = DB.get().and_then(Option::as_ref) else {
        return Vec::new();
    };
    db.with(|conn| {
        conn.query_row("SELECT value FROM kv WHERE key = ?1", [KV_KEY], |row| {
            row.get::<_, String>(0)
        })
        .ok()
    })
    .flatten()
    .and_then(|text| serde_json::from_str::<Value>(&text).ok())
    .and_then(|value| value.get("items").and_then(Value::as_array).cloned())
    .unwrap_or_default()
}

/// 墓碑键，形态与内核端口注册表的 `node_key` 一致（同订阅同节点必同键）。
fn hidden_key(provider_id: &str, node: &str) -> String {
    format!("{provider_id}::{node}")
}

/// 读一张墓碑表。订阅与 Clash 两张表形态相同（`{"keys":[...]}`），只是键名不同。
fn read_hidden_keys(key: &str) -> std::collections::HashSet<String> {
    let Some(db) = DB.get().and_then(Option::as_ref) else {
        return std::collections::HashSet::new();
    };
    db.with(|conn| {
        conn.query_row("SELECT value FROM kv WHERE key = ?1", [key], |row| {
            row.get::<_, String>(0)
        })
        .ok()
    })
    .flatten()
    .and_then(|text| serde_json::from_str::<Value>(&text).ok())
    .and_then(|value| value.get("keys").and_then(Value::as_array).cloned())
    .map(|keys| {
        keys.into_iter()
            .filter_map(|value| value.as_str().map(str::to_string))
            .collect()
    })
    .unwrap_or_default()
}

fn write_hidden_keys(
    key: &str,
    keys: &std::collections::HashSet<String>,
    label: &str,
) -> Result<(), String> {
    let db = database()?;
    let mut sorted: Vec<&String> = keys.iter().collect();
    sorted.sort();
    let text = serde_json::to_string(&json!({ "keys": sorted }))
        .map_err(|error| format!("编码{label}失败: {error}"))?;
    db.with(|conn| {
        conn.execute(
            "INSERT INTO kv (key, value) VALUES (?1, ?2)
             ON CONFLICT(key) DO UPDATE SET value = excluded.value",
            rusqlite::params![key, text],
        )
        .map(|_| ())
        .map_err(|error| format!("保存{label}失败: {error}"))
    })
    .ok_or_else(|| "代理池数据库不可用".to_string())?
}

fn read_hidden() -> std::collections::HashSet<String> {
    read_hidden_keys(HIDDEN_KV_KEY)
}

fn write_hidden(keys: &std::collections::HashSet<String>) -> Result<(), String> {
    write_hidden_keys(HIDDEN_KV_KEY, keys, "隐藏节点")
}

fn read_hidden_clash() -> std::collections::HashSet<String> {
    read_hidden_keys(CLASH_HIDDEN_KV_KEY)
}

fn write_hidden_clash(keys: &std::collections::HashSet<String>) -> Result<(), String> {
    write_hidden_keys(CLASH_HIDDEN_KV_KEY, keys, "隐藏的客户端条目")
}

/// 本地隐藏节点数（页头「恢复隐藏」按钮用；订阅与 Clash 都算）。
pub fn hidden_count() -> usize {
    read_hidden().len() + read_hidden_clash().len()
}

/// 从本页移除一条订阅镜像：**不动订阅内容与内核配置**。
///
/// 先写墓碑再删条目：反过来万一中途失败，条目没了而墓碑没落下，下一次同步
/// 就会把节点原样重建（用户看到「删了又回来」）。墓碑多留一条而条目还在，
/// 最多是这条不显示，不会丢数据。
pub fn hide_subscription(id: &str) -> Result<String, String> {
    let _guard = mutation_lock();
    let mut items = read_items();
    let Some(index) = items
        .iter()
        .position(|item| item.get("id").and_then(Value::as_str) == Some(id))
    else {
        return Err(format!("代理「{id}」不存在"));
    };
    if !is_subscription(&items[index]) {
        return Err("只有订阅节点能在这里本地隐藏".to_string());
    }
    let provider_id = items[index]
        .get("providerId")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    let node = items[index]
        .get("node")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    if provider_id.is_empty() || node.is_empty() {
        return Err("这条订阅节点缺少归属信息，不能本地隐藏".to_string());
    }
    let mut hidden = read_hidden();
    hidden.insert(hidden_key(&provider_id, &node));
    write_hidden(&hidden)?;
    let removed = items.remove(index);
    write_items(&items)?;
    let name = text_of(&removed, "name");
    logging::log(
        "[Proxies]",
        &format!("🗑️ 本地隐藏订阅节点「{name}」（订阅内容与内核配置未改动）"),
    );
    Ok(name)
}

/// 从本页移除一条 Clash 镜像：**不动客户端里的监听器**。
///
/// 与 `hide_subscription` 同一套「只删本地」语义：先写墓碑（按 `listenerUid`）
/// 再删条目，下次同步命中墓碑就不再重建。客户端侧的名称、端口、启用状态一概不动。
///
/// 客户端里**已经不存在**这个 listener 的残留条目（`contains_listener` 为假）直接
/// 物理删除 —— 它不会再被同步，留墓碑只会让「恢复隐藏」永远挂着一个点了也不出现
/// 的读数。客户端没开时无法判断，一律保守写墓碑（见下方分支说明）。
pub fn hide_clash(id: &str) -> Result<String, String> {
    let snapshot = crate::server::core::clash::clash_snapshot_with(true);
    let _guard = mutation_lock();
    let mut items = read_items();
    let Some(index) = items
        .iter()
        .position(|item| item.get("id").and_then(Value::as_str) == Some(id))
    else {
        return Err(format!("代理「{id}」不存在"));
    };
    if !is_clash(&items[index]) {
        return Err("这条不是客户端同步来的条目".to_string());
    }
    let uid = text_of(&items[index], "listenerUid");
    // 三种情形：
    //   · 客户端开着、listener 还在  → 必须写墓碑，否则下次同步立刻重建；
    //   · 客户端开着、listener 已经没了 → 不会再被同步，直接物理删（留墓碑只会
    //     让「恢复隐藏」挂一个永远点不出来的读数）；
    //   · 客户端没开（快照不可用）→ **无法判断**，保守写墓碑：宁可多重启一次，
    //     也不能让用户看到「删了又回来」。
    let should_tombstone = if snapshot.available {
        snapshot.contains_listener(&uid)
    } else {
        true
    };
    if should_tombstone && !uid.is_empty() {
        let mut hidden = read_hidden_clash();
        hidden.insert(uid);
        write_hidden_clash(&hidden)?;
    }
    let removed = items.remove(index);
    write_items(&items)?;
    let name = text_of(&removed, "name");
    logging::log(
        "[Proxies]",
        &format!("🗑️ 从本地列表移除客户端条目「{name}」（客户端监听器未改动）"),
    );
    Ok(name)
}

/// 清空两张墓碑表，让隐藏过的条目重新回到池里。
///
/// 订阅节点靠内核重启重新镜像，Clash 条目靠调用方再同步一次（见 api 层）。
pub fn restore_hidden_items() -> Result<usize, String> {
    let _guard = mutation_lock();
    let subscriptions = read_hidden().len();
    let clash = read_hidden_clash().len();
    let count = subscriptions + clash;
    if count == 0 {
        return Ok(0);
    }
    write_hidden(&std::collections::HashSet::new())?;
    write_hidden_clash(&std::collections::HashSet::new())?;
    logging::log(
        "[Proxies]",
        &format!("♻️ 已恢复 {subscriptions} 个本地隐藏的订阅节点、{clash} 个客户端同步条目"),
    );
    Ok(count)
}

fn is_manual(item: &Value) -> bool {
    matches!(item.get("source").and_then(Value::as_str), None | Some("" | "manual" | "custom"))
}

fn is_clash(item: &Value) -> bool {
    item.get("source").and_then(Value::as_str) == Some("clash")
}

/// 订阅节点镜像（内核同步进来的只读条目）。
fn is_subscription(item: &Value) -> bool {
    item.get("source").and_then(Value::as_str) == Some("subscription")
}

/// 池内**会被展示与解析**的来源。三种之外的一律当历史脏数据丢弃。
fn is_supported(item: &Value) -> bool {
    is_manual(item) || is_clash(item) || is_subscription(item)
}

pub(crate) fn raw_items() -> Vec<Value> {
    read_items().into_iter().filter(is_supported).collect()
}

fn write_items(items: &[Value]) -> Result<(), String> {
    let _usage_guard = crate::server::core::usage_query::config::lock();
    let db = database()?;
    let text = serde_json::to_string(&json!({ "items": items }))
        .map_err(|error| format!("编码代理池失败: {error}"))?;
    let written = db
        .with(|conn| {
            conn.execute(
                "INSERT INTO kv (key, value) VALUES (?1, ?2)
                 ON CONFLICT(key) DO UPDATE SET value = excluded.value",
                rusqlite::params![KV_KEY, text],
            )
            .map(|_| ())
            .map_err(|error| format!("保存代理池失败: {error}"))
        })
        .ok_or_else(|| "代理池数据库不可用".to_string())?;
    written?;
    crate::server::core::panel_events::notify(crate::server::core::panel_events::Change::Proxies);
    crate::server::core::cloud_sync::auto_sync::notify_change();
    Ok(())
}

fn clean_string(value: Option<&Value>, max: usize) -> String {
    let Some(Value::String(text)) = value else {
        return String::new();
    };
    text.trim().chars().take(max).collect()
}

fn valid_port(value: Option<&Value>) -> Option<u16> {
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

fn text_of(value: &Value, key: &str) -> String {
    value.get(key).and_then(Value::as_str).unwrap_or("").to_string()
}

fn normalize_item(input: &Value, existing: Option<&Value>) -> Result<Value, String> {
    let Some(object) = input.as_object() else {
        return Err("代理条目必须是对象".to_string());
    };
    if is_clash(input) {
        return Err("同步来的代理由「同步」按钮自动导入，不能手工新建".to_string());
    }
    if is_subscription(input) {
        return Err("订阅节点镜像由内核同步产生，不能手工新建（请在「订阅管理」里加订阅）".to_string());
    }
    if !is_manual(input) {
        return Err("代理来源不支持手工新建".to_string());
    }
    let name = clean_string(object.get("name"), MAX_NAME_LENGTH);
    if name.is_empty() {
        return Err("请填写代理名称".to_string());
    }
    let protocol = clean_string(object.get("protocol"), 10).to_lowercase();
    let protocol = if protocol.is_empty() { "http".to_string() } else { protocol };
    if protocol != "http" && protocol != "socks5" {
        return Err("代理协议只支持 http 或 socks5".to_string());
    }
    let host = crate::server::core::proxies::normalize_host(object.get("host").and_then(Value::as_str).unwrap_or(""))?;
    let non_direct = crate::server::core::proxies::normalize_non_direct(
        object.get("nonDirect").or_else(|| existing.and_then(|item| item.get("nonDirect"))),
    )?;
    let Some(port) = valid_port(object.get("port")) else {
        return Err("代理端口必须是 1-65535 的整数".to_string());
    };
    let now = logging::now_ms();
    let id = existing.map(|item| text_of(item, "id")).unwrap_or_default();
    let id = if id.is_empty() { new_id() } else { id };
    let created_at = existing
        .and_then(|item| item.get("createdAt"))
        .and_then(Value::as_i64)
        .unwrap_or(now);
    // 测试结果保留为历史事实，时刻由界面显示，不参与实际选路。
    let last_test = existing
        .and_then(|item| item.get("lastTest"))
        .cloned()
        .unwrap_or(Value::Null);
    Ok(json!({
        "id": id,
        "name": name,
        "source": "manual",
        "enabled": !matches!(object.get("enabled"), Some(Value::Bool(false))),
        "protocol": protocol,
        "host": host,
        "port": port,
        "username": crate::server::core::proxies::normalize_credential(object.get("username"))?,
        "password": crate::server::core::proxies::normalize_credential(object.get("password"))?,
        "nonDirect": non_direct,
        "createdAt": created_at,
        "updatedAt": now,
        "lastTest": last_test,
    }))
}

fn new_id() -> String {
    use std::hash::{BuildHasher, Hasher};
    let mut hasher = std::collections::hash_map::RandomState::new().build_hasher();
    hasher.write_u64(logging::now_ms() as u64);
    hasher.write_u64(std::process::id() as u64);
    let suffix = (hasher.finish() & 0xffff_ffff) as u32;
    format!("px_{}_{suffix:08x}", logging::now_ms())
}

pub fn is_enabled(item: &Value) -> bool {
    is_supported(item)
        && !matches!(item.get("enabled"), Some(Value::Bool(false)))
        && !matches!(item.get("localDisabled"), Some(Value::Bool(true)))
}

/// 来源侧启用位（给前端的 `sourceEnabled`）。
///
/// 订阅节点没有节点级来源开关（订阅被停用 / 删除时整条从池里摘掉），恒 true；
/// Clash 条目才按客户端快照的镜像值（`enabled: false` = 客户端里停用）。
fn source_enabled(item: &Value) -> bool {
    is_subscription(item) || !matches!(item.get("enabled"), Some(Value::Bool(false)))
}

/// **subscription 分支不经过账号代理那条链**：节点地址是内核起的本地监听器
/// （http://127.0.0.1:端口），端口存在条目自身里（内核的端口注册表在同步时
/// 写进来的），直接构造 Resolved —— 不查内核状态（内核停了时条目照常显示，
/// 转发层的「连接被拒」错误自然会冒出来）；节点从订阅里消失（同步摘掉端口）
/// 才是 Failed。
pub fn resolve_item(item: &Value) -> Option<ProxyResolution> {
    if is_clash(item) {
        return resolve_account_proxy(Some(&json!({
            "source": "clash",
            "listenerUid": text_of(item, "listenerUid"),
        })));
    }
    if is_subscription(item) {
        let Some(port) = valid_port(item.get("port")) else {
            // 无引用或内核重建中的节点没有端口，与所属订阅已移除分开报错。
            //
            // 「没有端口」是未引用节点的**正常状态**而不是待补建的缺口：
            // 测试走统一测试口（见模块头），不再需要端口；地址只在「真在用」
            // 时存在。
            let node_alive = crate::server::core::subscriptions::ids()
                .contains(&text_of(item, "providerId"));
            return Some(ProxyResolution::Failed(if node_alive {
                "该节点的监听端口尚未就绪（在账号或更新设置中选中并保存后，内核会自动分配端口；已保存的请稍等或检查内核状态）".to_string()
            } else {
                "订阅节点已不存在（订阅更新后节点被移除，等下一次同步或重新订阅）".to_string()
            }));
        };
        return Some(ProxyResolution::Resolved(crate::server::core::proxies::ResolvedProxy {
            source: "pool".to_string(),
            protocol: "http".to_string(),
            host: "127.0.0.1".to_string(),
            port: Some(port),
            username: String::new(),
            password: String::new(),
            label: String::new(),
            non_direct: false,
        }));
    }
    if !is_manual(item) {
        return Some(ProxyResolution::Failed(format!(
            "不支持的代理来源: {}",
            text_of(item, "source")
        )));
    }
    resolve_account_proxy(Some(&json!({
        "source": "custom",
        "protocol": text_of(item, "protocol"),
        "host": text_of(item, "host"),
        "port": item.get("port").cloned().unwrap_or(Value::Null),
        "username": text_of(item, "username"),
        "password": text_of(item, "password"),
        "nonDirect": item.get("nonDirect").cloned().unwrap_or(Value::Bool(false)),
    })))
}

pub fn resolve_reference(proxy_id: &str) -> Result<crate::server::core::proxies::ResolvedProxy, String> {
    let item = find_raw(proxy_id)?;
    if !is_supported(&item) {
        return Err(format!(
            "代理「{proxy_id}」的来源已不再支持（{}）",
            text_of(&item, "source")
        ));
    }
    if !is_enabled(&item) {
        return Err(format!(
            "代理「{}」已禁用（在「网络代理」页启用它）",
            display_name(&item, proxy_id)
        ));
    }
    match resolve_entry(&item, proxy_id) {
        Ok(proxy) => Ok(proxy),
        Err(error) if is_clash(&item) => {
            // EasyClash 同端口刚更换节点但尚未打开界面触发列表同步时，
            // 顺手做一次对账；若原地迁移成功（沿用原 proxy_id），直接重解析生效。
            if sync_clash(false).changes > 0 {
                if let Ok(refreshed) = find_raw(proxy_id) {
                    if !is_enabled(&refreshed) {
                        return Err(format!(
                            "代理「{}」已禁用（在「网络代理」页启用它）",
                            display_name(&refreshed, proxy_id)
                        ));
                    }
                    return resolve_entry(&refreshed, proxy_id);
                }
            }
            Err(error)
        }
        Err(error) => Err(error),
    }
}

pub fn resolve_for_test(proxy_id: &str) -> Result<crate::server::core::proxies::ResolvedProxy, String> {
    let item = find_raw(proxy_id)?;
    match resolve_entry(&item, proxy_id) {
        Ok(proxy) => Ok(proxy),
        Err(error) if is_clash(&item) => {
            if sync_clash(true).changes > 0 {
                if let Ok(refreshed) = find_raw(proxy_id) {
                    return resolve_entry(&refreshed, proxy_id);
                }
            }
            Err(error)
        }
        Err(error) => Err(error),
    }
}

fn display_name(item: &Value, fallback: &str) -> String {
    let name = text_of(item, "name");
    if name.is_empty() { fallback.to_string() } else { name }
}

fn resolve_entry(
    item: &Value,
    proxy_id: &str,
) -> Result<crate::server::core::proxies::ResolvedProxy, String> {
    let name = display_name(item, proxy_id);
    match resolve_item(item) {
        Some(ProxyResolution::Resolved(mut proxy)) => {
            proxy.label = name;
            Ok(proxy)
        }
        Some(ProxyResolution::Failed(reason)) => Err(format!("代理「{name}」不可用: {reason}")),
        None => Err(format!("代理「{name}」配置不完整")),
    }
}

/// 组装给前端的条目形状。
///
/// `_snapshot` 保留在签名里：以前用它判断「客户端里还在不在」来决定能否删除，
/// 2026-12-05 起三种来源都能从本机列表移除（manual 真删，Clash / 订阅写墓碑），
/// 判定不再需要快照 —— 留参数是为了不动所有调用处，也方便将来按来源加限制。
fn describe_item_with(
    item: &Value,
    _snapshot: &crate::server::core::clash::ClashSnapshot,
) -> Value {
    let (resolved, resolve_error) = match resolve_item(item) {
        Some(ProxyResolution::Resolved(proxy)) => (
            json!({ "protocol": proxy.protocol, "host": proxy.host, "port": proxy.port_json(), "label": proxy.label }),
            Value::Null,
        ),
        Some(ProxyResolution::Failed(reason)) => (Value::Null, Value::String(reason)),
        None => (Value::Null, Value::String("配置不完整".to_string())),
    };
    json!({
        "id": text_of(item, "id"),
        "name": text_of(item, "name"),
        // 原始来源，**不能折叠成 clash/manual 二选一**：订阅节点要能被界面
        // 认出来（只读镜像、显示所属订阅、按 providerId 过滤）。折叠之后
        // 订阅条目会显示成「手动」，删除按钮还会亮起来。
        "source": text_of(item, "source"),
        "enabled": is_enabled(item),
        // 来源侧启用位：订阅节点没有节点级来源开关（订阅停用会整条从池里摘掉），
        // 恒 true —— 旧逻辑把本页禁用写成 `enabled: false`，照实派生会让前端
        // 当成「来源侧关着」把开关锁死（2026-12-29）。Clash 仍按客户端镜像值。
        "sourceEnabled": source_enabled(item),
        "localDisabled": matches!(item.get("localDisabled"), Some(Value::Bool(true))),
        // 三种来源都能从本页移除：manual 真删；Clash / 订阅只删本地显示
        //（写墓碑，下次同步不再重建）。能不能删不再取决于来源。
        "deletable": true,
        "listenerUid": text_of(item, "listenerUid"),
        // subscription 的引用信息（前端标注节点属于哪条订阅 + 同步时定位条目）
        "providerId": text_of(item, "providerId"),
        "node": text_of(item, "node"),
        "protocol": text_of(item, "protocol"),
        "host": text_of(item, "host"),
        "port": item.get("port").cloned().unwrap_or(Value::Null),
        "username": text_of(item, "username"),
        "password": text_of(item, "password"),
        "nonDirect": item.get("nonDirect").and_then(Value::as_bool).unwrap_or(false),
        "createdAt": item.get("createdAt").cloned().unwrap_or(Value::from(0)),
        "updatedAt": item.get("updatedAt").cloned().unwrap_or(Value::from(0)),
        "lastTest": item.get("lastTest").cloned().unwrap_or(Value::Null),
        "resolved": resolved,
        "resolveError": resolve_error,
    })
}

pub fn list() -> Vec<Value> {
    let snapshot = crate::server::core::clash::clash_snapshot();
    raw_items()
        .iter()
        .map(|item| describe_item_with(item, &snapshot))
        .collect()
}

fn find_raw(id: &str) -> Result<Value, String> {
    read_items().into_iter()
        .find(|item| item.get("id").and_then(Value::as_str) == Some(id))
        .ok_or_else(|| format!("代理「{id}」不存在或已被删除"))
}

pub fn create_batch(input: &Value) -> Result<Value, String> {
    import::create(input)
}

pub fn create(input: &Value) -> Result<(), String> {
    let _guard = mutation_lock();
    let item = normalize_item(input, None)?;
    let mut items = read_items();
    items.insert(0, item.clone());
    write_items(&items)?;
    logging::log("[Proxies]", &format!("✅ 新增代理「{}」", text_of(&item, "name")));
    Ok(())
}

pub fn update(input: &Value) -> Result<(), String> {
    let _guard = mutation_lock();
    let id = clean_string(input.get("id"), MAX_LABEL_LENGTH);
    if id.is_empty() {
        return Err("缺少代理 id".to_string());
    }
    let mut items = read_items();
    let index = writable_index(&items, &id)?;
    let next = normalize_item(input, Some(&items[index]))?;
    items[index] = next.clone();
    write_items(&items)?;
    logging::log("[Proxies]", &format!("✅ 更新代理「{}」", text_of(&next, "name")));
    Ok(())
}

fn writable_index(items: &[Value], id: &str) -> Result<usize, String> {
    let index = items.iter()
        .position(|item| item.get("id").and_then(Value::as_str) == Some(id))
        .ok_or_else(|| format!("代理「{id}」不存在"))?;
    // 镜像条目（clash / subscription）的名称与端口属于来源侧，本地只能启停
    if is_clash(&items[index]) {
        return Err(CLASH_READONLY_HINT.to_string());
    }
    if is_subscription(&items[index]) {
        return Err(SUBSCRIPTION_READONLY_HINT.to_string());
    }
    if !is_supported(&items[index]) {
        return Err(format!(
            "代理「{id}」的来源已不再支持（{}）",
            text_of(&items[index], "source")
        ));
    }
    Ok(index)
}

fn supported_index(items: &[Value], id: &str) -> Result<usize, String> {
    let index = items.iter()
        .position(|item| item.get("id").and_then(Value::as_str) == Some(id))
        .ok_or_else(|| format!("代理「{id}」不存在"))?;
    if !is_supported(&items[index]) {
        return Err(format!(
            "代理「{id}」的来源已不再支持（{}）",
            text_of(&items[index], "source")
        ));
    }
    Ok(index)
}

pub struct EnabledChange {
    pub name: String,
    pub enabled: bool,
    /// manual | clash | subscription
    ///
    /// `api::proxies::listener_flow` 据此判断「开关之后要不要动内核」：
    /// manual 没有本机端口，clash 的端口在代理客户端手里，只有订阅节点的
    /// 地址是本机内核起的监听器。
    pub source: String,
}

/// 把一次启停写到条目上（纯函数，便于单测）。
///
/// · 镜像条目（clash / subscription）：写**本地开关** `localDisabled`，不改
///   `enabled`（来源侧镜像值，见文件头）。subscription 以前落到 else 直接改写
///   `enabled`，禁用后前端把 `enabled: false` 当成「来源侧关着」锁死开关
///   （2026-12-29 修），这里同时清掉旧逻辑留下的 `enabled: false` 脏值；
/// · manual：开关就是它自己的 `enabled`。
fn apply_enabled_switch(item: &mut Value, enabled: bool) -> Result<(), String> {
    let clash = is_clash(item);
    let subscription = is_subscription(item);
    let Some(object) = item.as_object_mut() else {
        return Err("代理条目形状异常".to_string());
    };
    if clash || subscription {
        if enabled {
            object.remove("localDisabled");
        } else {
            object.insert("localDisabled".to_string(), Value::Bool(true));
        }
        if subscription {
            // 订阅没有节点级来源开关：`enabled` 归一化为「来源侧启用」。
            // 不清掉旧脏值的话 `is_enabled` 仍判禁用（启用点了也打不开）。
            object.remove("enabled");
        }
    } else {
        object.insert("enabled".to_string(), Value::Bool(enabled));
    }
    Ok(())
}

pub fn set_enabled(id: &str, enabled: bool) -> Result<EnabledChange, String> {
    let _guard = mutation_lock();
    let mut items = read_items();
    let index = supported_index(&items, id)?;
    let name = display_name(&items[index], id);
    let source = text_of(&items[index], "source");
    let clash = is_clash(&items[index]);
    if clash && enabled && matches!(items[index].get("enabled"), Some(Value::Bool(false))) {
        let provider = crate::server::core::clash::clash_snapshot().provider_label();
        return Err(format!("这条在 {provider} 里是停用的，请到 {provider} 里打开它"));
    }
    apply_enabled_switch(&mut items[index], enabled)?;
    if let Some(object) = items[index].as_object_mut() {
        object.insert("updatedAt".to_string(), Value::from(logging::now_ms()));
    }
    write_items(&items)?;
    logging::log("[Proxies]", &format!("{}代理「{name}」", if enabled { "✅ 启用" } else { "⏸️ 禁用" }));
    Ok(EnabledChange { name, enabled, source })
}

pub fn remove(id: &str) -> Result<String, String> {
    let _guard = mutation_lock();
    let mut items = read_items();
    // 走到这里的只有 manual 条目与孤儿订阅节点：Clash 与正常订阅节点在
    // `api::proxies::pool_remove` 就分流到 `hide_clash` / `hide_subscription`
    //（只删本地显示 + 墓碑），不会落到物理删除。
    let index = supported_index(&items, id)?;
    let removed = items.remove(index);
    write_items(&items)?;
    let name = text_of(&removed, "name");
    logging::log("[Proxies]", &format!("🗑️ 删除代理「{name}」"));
    Ok(name)
}

pub struct ClashSyncReport {
    pub changes: usize,
    pub error: Option<String>,
}

struct ClashSyncTarget {
    uid: String,
    name: String,
    port: Option<u16>,
    enabled: bool,
    is_mixed: bool,
}

/// 将 EasyClash 快照对账到代理池条目列表（服务端代理池与桌面端本机代理池共用）：
/// 1. 优先按 `listenerUid`（节点名）精确匹配，并记录最新 `port` —— 节点改端口时账号自动跟随；
/// 2. 未命中的非混合端口条目，再按**同 `port`**匹配已消失的旧 EasyClash 条目并原地迁移，
///    保留原 `id` / `createdAt` / `localDisabled`，仅更新 `listenerUid` / `name` / `enabled`
///    并清空过期的 `lastTest` —— 在 EasyClash 里把端口背后换成更快的节点时，绑在该端口上的账号不会断绑；
/// 3. 删除确实不再存在（或重复）的 EasyClash 条目，其余新增项插入顶部。
pub fn reconcile_clash_items(
    items: &mut Vec<Value>,
    snapshot: &crate::server::core::clash::ClashSnapshot,
    now: i64,
    new_id: impl Fn() -> String,
) -> usize {
    let mut targets = Vec::new();
    if let Some(port) = snapshot.mixed_port {
        targets.push(ClashSyncTarget {
            uid: crate::server::core::clash::CLASH_MIXED_UID.to_string(),
            name: crate::server::core::clash::CLASH_MIXED_NAME.to_string(),
            port: Some(port),
            enabled: true,
            is_mixed: true,
        });
    }
    for listener in &snapshot.listeners {
        targets.push(ClashSyncTarget {
            uid: listener.uid.clone(),
            name: listener.name.clone(),
            port: Some(listener.port),
            enabled: listener.enabled,
            is_mixed: false,
        });
    }

    let mut matched_items = std::collections::HashSet::new();
    let mut matched_targets = std::collections::HashSet::new();
    let mut changes = 0usize;

    // 第一轮：按 listenerUid 精确匹配（保留节点换端口自动跟随的既有语义，同时补齐/更新 port 快照）
    for (target_idx, target) in targets.iter().enumerate() {
        let Some(item_idx) = items.iter().enumerate().position(|(idx, item)| {
            !matched_items.contains(&idx)
                && is_clash(item)
                && item.get("listenerUid").and_then(Value::as_str) == Some(target.uid.as_str())
        }) else {
            continue;
        };
        matched_items.insert(item_idx);
        matched_targets.insert(target_idx);
        let current_enabled = !matches!(items[item_idx].get("enabled"), Some(Value::Bool(false)));
        let current_port = valid_port(items[item_idx].get("port"));
        if text_of(&items[item_idx], "name") != target.name
            || current_enabled != target.enabled
            || current_port != target.port
        {
            if let Some(object) = items[item_idx].as_object_mut() {
                object.insert("name".to_string(), json!(target.name));
                object.insert("enabled".to_string(), json!(target.enabled));
                if let Some(port) = target.port {
                    object.insert("port".to_string(), json!(port));
                } else {
                    object.remove("port");
                }
                object.insert("updatedAt".to_string(), json!(now));
            }
            changes += 1;
        }
    }

    // 第二轮：同端口原地迁移（端口未变，仅在 EasyClash 中把该端口指向了新节点）
    for (target_idx, target) in targets.iter().enumerate() {
        if matched_targets.contains(&target_idx) || target.is_mixed {
            continue;
        }
        let Some(target_port) = target.port else {
            continue;
        };
        let Some(item_idx) = items.iter().enumerate().position(|(idx, item)| {
            !matched_items.contains(&idx)
                && is_clash(item)
                && item.get("listenerUid").and_then(Value::as_str)
                    != Some(crate::server::core::clash::CLASH_MIXED_UID)
                && valid_port(item.get("port")) == Some(target_port)
        }) else {
            continue;
        };
        matched_items.insert(item_idx);
        matched_targets.insert(target_idx);
        if let Some(object) = items[item_idx].as_object_mut() {
            object.insert("listenerUid".to_string(), json!(target.uid));
            object.insert("name".to_string(), json!(target.name));
            object.insert("port".to_string(), json!(target_port));
            object.insert("enabled".to_string(), json!(target.enabled));
            object.insert("updatedAt".to_string(), json!(now));
            // 出口节点已更换，旧测速里的出口 IP / 耗时不再有效
            object.insert("lastTest".to_string(), Value::Null);
        }
        changes += 1;
    }

    // 清理未命中的旧 Clash 条目与重复项，其它来源的条目原样保留
    let before = items.len();
    let mut kept = Vec::with_capacity(items.len());
    for (idx, item) in items.drain(..).enumerate() {
        if !is_clash(&item) || matched_items.contains(&idx) {
            kept.push(item);
        }
    }
    *items = kept;
    changes += before - items.len();

    // 第三轮：仍未命中的新出口插入列表顶部
    for (target_idx, target) in targets.iter().enumerate() {
        if matched_targets.contains(&target_idx) {
            continue;
        }
        let mut entry = json!({
            "id": new_id(),
            "name": target.name,
            "source": "clash",
            "listenerUid": target.uid,
            "enabled": target.enabled,
            "createdAt": now,
            "updatedAt": now,
            "lastTest": Value::Null,
        });
        if let Some(port) = target.port {
            entry["port"] = json!(port);
        }
        items.insert(0, entry);
        changes += 1;
    }

    changes
}

pub fn sync_clash(force: bool) -> ClashSyncReport {
    let snapshot = crate::server::core::clash::clash_snapshot_with(force);
    if !snapshot.available {
        return ClashSyncReport {
            changes: 0,
            error: Some(snapshot.error.unwrap_or_else(||
                crate::server::core::clash::CLASH_UNAVAILABLE.to_string())),
        };
    }
    // 在 `snapshot.listeners` 被消费之前取客户端名（`&'static str`，不延长借用）。
    let provider = snapshot.provider_label();
    let _guard = mutation_lock();
    // ── 本 fork 的「隐藏节点」语义（上游 v3.6.6 把对账抽成 `reconcile_clash_items`）──
    // 上游把 `targets` 的构造挪进了共用函数（`client_proxies.rs` 也调它），所以
    // 外面不能再拼 targets；改成**把隐藏项从 snapshot 副本里摘掉**：对账看到的
    // 就是「本次清单里没有它」——既不重建、也会把旧条目 retain 掉，与原先内联版
    // 「跳过重建 + 后续对账 retain」的语义一致。
    let mut snapshot = snapshot;
    // 客户端里已经不存在的条目，墓碑没有意义（恢复也回不来）：顺手清掉，
    // 免得「恢复隐藏节点（n）」的读数永远挂着一个点不出来的数字。
    let mut client_uids = std::collections::HashSet::new();
    if snapshot.mixed_port.is_some() {
        client_uids.insert(crate::server::core::clash::CLASH_MIXED_UID.to_string());
    }
    for listener in &snapshot.listeners {
        client_uids.insert(listener.uid.clone());
    }
    let mut hidden = read_hidden_clash();
    let hidden_before = hidden.len();
    hidden.retain(|uid| client_uids.contains(uid));
    if hidden.len() != hidden_before {
        if let Err(error) = write_hidden_clash(&hidden) {
            return ClashSyncReport { changes: 0, error: Some(error) };
        }
    }
    if !hidden.is_empty() {
        snapshot.listeners.retain(|listener| !hidden.contains(&listener.uid));
        if hidden.contains(crate::server::core::clash::CLASH_MIXED_UID) {
            snapshot.mixed_port = None;
        }
    }
    let mut items = read_items();
    let now = logging::now_ms();
    let changes = reconcile_clash_items(&mut items, &snapshot, now, new_id);
    if changes > 0 {
        if let Err(error) = write_items(&items) {
            return ClashSyncReport { changes: 0, error: Some(error) };
        }
        logging::log("[Proxies]", &format!("🔄 已同步 {provider} 出口（{changes} 项变更）"));
    }
    ClashSyncReport { changes, error: None }
}

pub struct TestOutcome {
    pub success: bool,
    pub ip: String,
    pub duration_ms: i64,
    pub error: Option<String>,
}

/// 写入一次测试结果，**返回刚落盘的 `lastTest`**。
///
/// 回传落盘值是为了并发测速：批量时前端逐条收到结果，只能把 `lastTest`
/// 合进本地条目（整份 `items` 覆盖会让后到的旧快照把新结果盖掉），而 `at`
/// 必须与后端存的一致，否则「最近检测」与「连接速度」会指向两次测试。
pub fn record_test(id: &str, result: &TestOutcome) -> Result<Value, String> {
    let _guard = mutation_lock();
    let mut items = read_items();
    let index = supported_index(&items, id)?;
    let Some(object) = items[index].as_object_mut() else {
        return Err("代理条目形状异常".to_string());
    };
    let stamp = json!({
        "success": result.success,
        "ip": result.ip,
        "durationMs": result.duration_ms,
        "at": logging::now_ms(),
        "error": result.error,
    });
    object.insert("lastTest".to_string(), stamp.clone());
    write_items(&items)?;
    Ok(stamp)
}

/// 一次写入**多条**测试结果（自动测速用）。
///
/// ── 为什么单独一个批量口 ────────────────────────────────────
/// `record_test` 每写一条就把整份池读一遍、序列化一遍、再落一次 kv。自动测速
/// 一次可能上百条（2026-12-10 实测 138 条新增），逐条写 = 上百次全量重写，
/// 而且都排在同一把 `mutation_lock` 上，测速线程会反过来卡住界面上的手动操作。
/// 这里一次读、一次写，把 N 次落盘压成 1 次。
///
/// 不存在的 / 来源已不支持的条目**跳过**（自动测速跑在后台，期间用户可能正好
/// 把这条删了 —— 那不是错误，不该让整批写失败）。返回实际写入条数。
pub fn record_tests(results: &[(String, TestOutcome)]) -> Result<usize, String> {
    if results.is_empty() {
        return Ok(0);
    }
    let _guard = mutation_lock();
    let mut items = read_items();
    let at = logging::now_ms();
    let mut written = 0usize;
    for (id, result) in results {
        let Some(index) = items
            .iter()
            .position(|item| item.get("id").and_then(Value::as_str) == Some(id.as_str()))
        else {
            continue;
        };
        if !is_supported(&items[index]) {
            continue;
        }
        let Some(object) = items[index].as_object_mut() else {
            continue;
        };
        object.insert(
            "lastTest".to_string(),
            json!({
                "success": result.success,
                "ip": result.ip,
                "durationMs": result.duration_ms,
                "at": at,
                "error": result.error,
            }),
        );
        written += 1;
    }
    if written > 0 {
        write_items(&items)?;
    }
    Ok(written)
}

// ─── 订阅节点镜像（内核拉到订阅后同步进来）────────────────────

/// 一个待镜像的订阅节点（`core::sub_kernel` 在 provider 同步后构造）。
///
/// 定义在**本模块**而不是 sub_kernel：依赖方向是 sub_kernel → proxy_pool
/// （内核把节点写进来），反向会让两个模块成环 —— 订阅条目的端口存在条目
/// 自身里，本模块的解析（`resolve_item`）不需要回查内核。
pub struct SubscriptionNodeTarget {
    /// 订阅 id（与 `core::subscriptions` 条目的 id 一致；同步定位条目用它）
    pub provider_id: String,
    /// 订阅名（条目名的前半段）
    pub sub_name: String,
    /// 节点名（条目名的后半段；同时是内核配置里监听器绑定的出口名）
    pub node: String,
    /// 内核监听端口；**None = 未分配**（lazy listeners：只为账号或服务线路引用的
    /// 节点开监听器，未引用的节点仍镜像进池供浏览选择，端口为空 —— 引用后
    /// 由对账链路触发内核重启补上）
    pub port: Option<u16>,
}

/// 按 `providerId + node` 找一条订阅镜像条目（`core::proxies` 解析直引用时用）。
///
/// 账号也能**直接**引用订阅节点（不经代理池 id），那种引用只存
/// `{providerId, node}`，端口要靠这里回查池条目。
pub fn find_subscription_node(provider_id: &str, node: &str) -> Option<Value> {
    read_items().into_iter().find(|item| {
        is_subscription(item)
            && item.get("providerId").and_then(Value::as_str) == Some(provider_id)
            && item.get("node").and_then(Value::as_str) == Some(node)
    })
}

/// 一次订阅镜像同步的结果。
///
/// ── 为什么要把「待测哪些」带出来 ────────────────────────────
/// 新条目的 `lastTest` 是 null（见下面 ① 的 `None` 分支），界面显示「未检测」。
/// 过去同步只镜像不测速，于是每次内核重启 / 订阅刷新都攒下一批「未检测」，只能
/// 手动点一键测速 —— 2026-12-10 实测一次重启攒了 152 条（14 + 138）。
///
/// 待测清单取的是**「本次新建」∪「存量里从没测过」**，不是只取新建：
/// 只补新增的话，已经攒下的那批永远等不到「新增」这个身份，用户仍要手动点
/// 一次一键测速才能看到读数 —— 而问题恰恰就是「不想再手动点」。
/// 也不能反过来事后按 `lastTest == null` 全表扫：那会把「测过但内核当时没起来、
/// 结果没写成功」的条目也扫进来（本函数不掌握这个区别，只有同步时点的快照
/// 能分清哪些是刚建出来的）。
#[derive(Default)]
pub struct SubscriptionSyncReport {
    /// 变更条数（新增 + 更新 + 摘除）—— 日志用，语义与改动前的返回值一致
    pub changes: usize,
    /// 本次**新建**的条目数（日志用；「新增 N 个」与「待测 M 个」是两个数）
    pub added: usize,
    /// 需要自动测速的条目：本次新建的 + 存量里 `lastTest` 为空的
    pub pending: Vec<PendingTestNode>,
}

/// 一条待自动测速的订阅镜像条目
pub struct PendingTestNode {
    /// 池条目 id（写 `lastTest` 用它）
    pub id: String,
    /// 订阅 id（问内核延迟要它：`node_alias(provider_id, node)`）
    pub provider_id: String,
    /// 节点名（同上，同时用于日志）
    pub node: String,
    /// 条目显示名（`订阅名 · 节点名`，日志与失败原因里用）
    pub name: String,
}

/// 把订阅节点集合整体镜像进池（与 `sync_clash` 同一套只读镜像语义）：
///
///   · 集合里的节点 upsert（按 `providerId + node` 定位：**已存在的沿用 id**
///     —— 账号按 id 引用池条目，重生成 id 会让引用全部悬空）；
///   · 订阅侧已消失的（或订阅被删 / 被禁用后不再出现在集合里的）镜像条目摘掉；
///   · 同一订阅内**本次清单里已不存在**的节点条目也摘掉；
///   · manual 与 clash 条目从不被碰。
///
/// 返回 [`SubscriptionSyncReport`]（变更条数 + 新增数 + 待测清单）。目标集合是
/// **全部启用订阅的全部节点**：只传一条订阅的节点时，其它订阅的条目会被当作
/// 「已消失」摘掉（调用方要传全量 —— sub_kernel 的同步总是构造全量）。
///
/// `referenced_ids` 是被账号 / 服务线路引用的池条目 id：清理会跳过它们
/// （节点在订阅里没了但账号还挂着 —— 保留条目让用户看见「这条引用失效了」，
/// 比静默删掉、账号侧变成「代理不存在」更容易排查）。
pub fn sync_subscription_nodes(
    targets: &[SubscriptionNodeTarget],
    referenced_ids: &std::collections::HashSet<String>,
) -> Result<SubscriptionSyncReport, String> {
    let now = logging::now_ms();
    let mut items = read_items();
    let mut changes = 0usize;
    let mut added = 0usize;

    // 本地隐藏（墓碑）的节点当「不在本次清单里」处理：不重建、并在下面③的
    // 清理里把残留条目摘掉。墓碑只影响本机代理池，订阅与内核配置一概不变。
    let hidden = read_hidden();
    let effective: Vec<&SubscriptionNodeTarget> = targets
        .iter()
        .filter(|target| !hidden.contains(&hidden_key(&target.provider_id, &target.node)))
        .collect();

    // ① 目标集合逐条 upsert（沿用已有条目的 id / createdAt / lastTest）
    for target in &effective {
        let name = if target.sub_name.is_empty() {
            target.node.clone()
        } else {
            format!("{} · {}", target.sub_name, target.node)
        };
        let existing = items.iter_mut().position(|item| {
            is_subscription(item)
                && item.get("providerId").and_then(Value::as_str) == Some(target.provider_id.as_str())
                && item.get("node").and_then(Value::as_str) == Some(target.node.as_str())
        });
        match existing {
            Some(index) => {
                let current_port = items[index].get("port").and_then(Value::as_u64).map(|v| v as u16);
                let port_changed = current_port != target.port;
                let name_changed = text_of(&items[index], "name") != name;
                if port_changed || name_changed {
                    if let Some(object) = items[index].as_object_mut() {
                        object.insert("name".to_string(), Value::String(name));
                        // None = 未分配端口（lazy listeners）：写 null 而不是删键，
                        // 前端按 null 显示「未分配」
                        object.insert(
                            "port".to_string(),
                            target.port.map(Value::from).unwrap_or(Value::Null),
                        );
                        object.insert("updatedAt".to_string(), Value::from(now));
                    }
                    changes += 1;
                }
            }
            None => {
                items.insert(0, json!({
                    "id": new_id(),
                    "name": name.clone(),
                    "source": "subscription",
                    "providerId": target.provider_id,
                    "node": target.node,
                    "enabled": true,
                    // None = 未分配（lazy listeners，见 SubscriptionNodeTarget.port）
                    "port": target.port.map(Value::from).unwrap_or(Value::Null),
                    "createdAt": now,
                    "updatedAt": now,
                    "lastTest": Value::Null,
                }));
                added += 1;
                changes += 1;
            }
        }
    }

    // ② 目标集合之外（且 providerId 不在集合里）的订阅镜像条目摘掉。
    //
    // 判据刻意按 **providerId** 而不是节点名：节点名随订阅内容变化（机场
    // 改名很常见），按名判定会把改名后的节点删了重加（id 变了，账号引用
    // 悬空）。providerId 不在本次集合 = 该订阅被删 / 被禁用 / 已无节点。
    //
    // ③ 同一订阅内、本次清单里已经没有的节点条目摘掉 —— 这一段正是「按名
    // 判定会误删改名节点」的代价兑现处：不改名就没事，一旦改名旧条目就永远
    // 等不到同名节点来更新它，从此挂在池里（实测「剩余流量：X GB」这类节点
    // 每更新一次沉淀一条）。判据取交集而非并集：只有「providerId 还活着」
    // 时才进 ③，providerId 整个消失的走 ②。
    let live_providers: std::collections::HashSet<&str> = effective
        .iter()
        .map(|target| target.provider_id.as_str())
        .collect();
    let live_nodes: std::collections::HashSet<(&str, &str)> = effective
        .iter()
        .map(|target| (target.provider_id.as_str(), target.node.as_str()))
        .collect();
    let before = items.len();
    items.retain(|item| {
        if !is_subscription(item) {
            return true;
        }
        let Some(provider_id) = item.get("providerId").and_then(Value::as_str) else {
            return false; // 没有引用信息的坏行（手工改库），清掉
        };
        if !live_providers.contains(provider_id) {
            return false; // ②：订阅整个没了
        }
        let Some(node) = item.get("node").and_then(Value::as_str) else {
            return false; // 缺节点名的坏行，与上面同理
        };
        if live_nodes.contains(&(provider_id, node)) {
            return true;
        }
        // 账号还挂着这条引用：留着，让用户看到「引用失效」而不是让它凭空消失
        item.get("id")
            .and_then(Value::as_str)
            .map(|id| referenced_ids.contains(id))
            .unwrap_or(false)
    });
    changes += before - items.len();

    // ④ 待自动测速清单：剩下的订阅镜像条目里 `lastTest` 为空的（含刚建的）。
    //
    // 放在 retain 之后取：被摘掉的条目不该再测（测了也写不进去，白跑一趟探测）。
    // 只看订阅镜像条目 —— manual / clash 的 `lastTest` 由它们自己的同步链路管，
    // 这里碰它们等于替别的模块做决定。
    let pending: Vec<PendingTestNode> = items
        .iter()
        .filter(|item| is_subscription(item))
        .filter(|item| item.get("lastTest").map(Value::is_null).unwrap_or(true))
        .filter_map(|item| {
            Some(PendingTestNode {
                id: text_of(item, "id"),
                provider_id: item.get("providerId").and_then(Value::as_str)?.to_string(),
                node: item.get("node").and_then(Value::as_str)?.to_string(),
                name: text_of(item, "name"),
            })
        })
        .collect();

    if changes > 0 {
        write_items(&items)?;
    }
    Ok(SubscriptionSyncReport { changes, added, pending })
}

/// 把**全部订阅镜像条目**的端口清空（删内核时调用，见 `sub_kernel` worker 的
/// Remove 分支）。
///
/// ── 为什么清端口而不是把条目摘掉 ────────────────────────────
/// `sync_subscription_nodes(&[], _)` 会把订阅镜像整批摘掉，但重装内核后重新镜像
/// 出来的是**新 id**（`new_id()`），账号里存的旧 id 就永久悬空了 —— 用户只是
/// 删了个内核，回头再装上却发现所有引用订阅节点的账号都解析不出来，得逐个重配。
/// 端口置空的语义反而更准：节点还在（订阅还在），只是**这一轮没有监听器**，
/// 与 lazy listeners 的「未分配端口」是同一个状态；重装内核后同步按
/// `providerId + node` 命中同一条，端口原位写回，账号引用自然复活。
///
/// 保留 `lastTest`（历史读数，重启换端口后同样会留存）。返回变更条数。
pub fn unprovision_subscription_nodes() -> Result<usize, String> {
    let now = logging::now_ms();
    let mut items = read_items();
    let mut changes = 0usize;
    for item in items.iter_mut() {
        if !is_subscription(item) || valid_port(item.get("port")).is_none() {
            continue;
        }
        let Some(object) = item.as_object_mut() else { continue };
        object.insert("port".to_string(), Value::Null);
        object.insert("updatedAt".to_string(), Value::from(now));
        changes += 1;
    }
    if changes > 0 {
        write_items(&items)?;
    }
    Ok(changes)
}

/// 调这里做一次兜底清理 —— 不依赖内核，读到什么就按什么清。
///
/// `live_provider_ids` 由调用方从订阅存储取（本模块不认识订阅存储，依赖方向
/// 是 subscriptions / sub_kernel → proxy_pool）。只动 subscription 条目：
/// manual / clash 从不被碰。
pub fn prune_orphan_subscription_items(
    live_provider_ids: &std::collections::HashSet<String>,
) -> Result<usize, String> {
    let mut items = read_items();
    let before = items.len();
    items.retain(|item| {
        if !is_subscription(item) {
            return true;
        }
        item.get("providerId")
            .and_then(Value::as_str)
            .map(|provider_id| live_provider_ids.contains(provider_id))
            .unwrap_or(false) // 没有归属信息的坏行（手工改库）：清掉
    });
    let changes = before - items.len();
    if changes > 0 {
        write_items(&items)?;
    }
    Ok(changes)
}

/// 删除一条订阅节点的**孤儿**条目（所属订阅已不存在）。
///
/// 只服务「手动清理」这一条出路：正常路径下订阅删除 / 禁用后条目会随
/// 同步自动摘掉（见 `sync_subscription_nodes`），孤儿只出现在数据被外部
/// 工具清掉的场景（例如旧版进程误删 `subscriptions` 存储键 —— 实测踩过）：
/// 那时条目归属的订阅已经不存在，任何同步都不会再碰它，界面上需要一条
/// 手动删掉它的路。
///
/// **是否孤儿由调用方（api 层）判定**：本模块不认识订阅存储，只认
/// 「source == subscription」这一个形状约束。
pub fn remove_subscription_orphan(id: &str) -> Result<String, String> {
    let _guard = mutation_lock();
    let mut items = read_items();
    let Some(index) = items
        .iter()
        .position(|item| item.get("id").and_then(Value::as_str) == Some(id))
    else {
        return Err(format!("代理「{id}」不存在"));
    };
    if !is_subscription(&items[index]) {
        return Err("只有订阅节点镜像能从这里清理".to_string());
    }
    let removed = items.remove(index);
    write_items(&items)?;
    let name = text_of(&removed, "name");
    logging::log(
        "[Proxies]",
        &format!("🗑️ 删除订阅节点「{name}」（所属订阅已不存在，手动清理）"),
    );
    Ok(name)
}

/// 被引用的订阅节点键集合（`<订阅id>::<节点名>`，与内核端口注册表的键同一形态）。
///
/// `pool_ids` 是账号与服务线路的池引用合集（`usage::referenced_pool_ids`）。id 不在池里
/// 的引用（条目已被删）查不出节点、自然跳过 —— 那类引用解析时本来就会报「不存在」。
/// 内核的 `allocate_listeners` 用它决定「哪些节点开监听器」（lazy listeners）。
///
/// **本页禁用中的条目不算**（`is_enabled`）：账号虽然还引用着它，但引用解析已经
/// 按「已禁用」失败并回退直连了 —— 再给它开着监听端口就是为一条没人用的节点
/// 白占端口，也与用户在启用列上按下的那一下自相矛盾。
pub fn subscription_node_keys(
    pool_ids: &std::collections::HashSet<&str>,
) -> std::collections::HashSet<String> {
    read_items()
        .iter()
        .filter(|item| is_subscription(item) && is_enabled(item))
        .filter(|item| {
            item.get("id")
                .and_then(Value::as_str)
                .map(|id| pool_ids.contains(id))
                .unwrap_or(false)
        })
        .filter_map(|item| {
            let provider_id = item.get("providerId").and_then(Value::as_str)?;
            let node = item.get("node").and_then(Value::as_str)?;
            Some(format!("{provider_id}::{node}"))
        })
        .collect()
}

/// 内核该给哪些节点开监听器：**账号或服务线路引用中的条目**（禁用中的不算）。
///
/// 内核侧（`runtime::listener_node_keys`）与对账判定
/// （`api::proxies::reconcile_listeners`）都从这一处取，必须同一口径
/// —— 口径不一致就会出现「判定说没有缺口、内核却不建」这类谁也解释不清的
/// 状态。测试不在此列（测试走统一测试口，不需要端口）。
pub fn listener_node_keys(
    pool_ids: &std::collections::HashSet<&str>,
) -> std::collections::HashSet<String> {
    subscription_node_keys(pool_ids)
}

/// 这条订阅条目现在**需要监听器却没有端口**吗（启用后要不要补建的判据）。
///
/// 判据与 `listener_node_keys` 完全同口径（账号或服务线路引用，禁用中的不算），
/// 只是限定到一条：订阅条目已启用、端口还空着，并且在 `referenced` 引用合集里。
pub fn needs_listener(id: &str, referenced: &std::collections::HashSet<&str>) -> bool {
    let Ok(item) = find_raw(id) else {
        return false;
    };
    if !is_subscription(&item) || !is_enabled(&item) {
        return false;
    }
    if valid_port(item.get("port")).is_some() {
        return false;
    }
    referenced.contains(id)
}

/// 列出池里订阅节点的**端口状态**（`{providerId, node, port}`，`port` 为
/// null 表示未分配）。
///
/// 对账链路（`api::proxies::reconcile_listeners`）的读入口：拿它和「该开
/// 监听器的节点集合」（`listener_node_keys`）比对 —— 该开却没端口的要补建，
/// 端口还挂着却不该开的要回收。`provider_nodes`（内核的 provider 缓存）里没有的
/// 节点跳过 —— 订阅还没拉到内容时谈不上补建。
pub fn subscription_entries_with_ports() -> Vec<(String, String, Option<u16>)> {
    read_items()
        .iter()
        .filter(|item| is_subscription(item))
        .filter_map(|item| {
            let provider_id = item.get("providerId").and_then(Value::as_str)?.to_string();
            let node = item.get("node").and_then(Value::as_str)?.to_string();
            let port = item.get("port").and_then(Value::as_u64).map(|v| v as u16);
            Some((provider_id, node, port))
        })
        .collect()
}

/// 测试目标（`api::proxies::pool_test` 读它）：条目的展示名与订阅节点的定位
/// 信息（manual / clash 条目的 `provider_id` / `node` 为空串 —— 它们不走内核）。
pub struct TestTarget {
    /// 条目展示名（测试结果与日志里标「测的是谁」）
    pub name: String,
    /// manual | clash | subscription
    pub source: String,
    /// 订阅 id（订阅节点定位内核里的节点用）
    pub provider_id: String,
    /// 节点名（同上）
    pub node: String,
}

/// 找一条池条目作为测试目标（不存在报错）。
///
/// 与 `resolve_for_test` 分开：订阅节点**不能**走地址解析那条链 —— 它的地址
/// 是本机内核的监听端口，而为「测一条」去开一个专用端口 + 等内核重建，正是
/// 统一测试口要退役的那套做法（见 `api::proxies::pool_test` 的注释）。
pub fn test_target(id: &str) -> Result<TestTarget, String> {
    let item = find_raw(id)?;
    Ok(TestTarget {
        name: display_name(&item, id),
        source: text_of(&item, "source"),
        provider_id: text_of(&item, "providerId"),
        node: text_of(&item, "node"),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::server::core::clash::{ClashListener, ClashSnapshot, CLASH_MIXED_UID, CLASH_UNAVAILABLE};

    fn clash_snapshot(available: bool, mixed_port: Option<u16>, listeners: Vec<ClashListener>) -> ClashSnapshot {
        ClashSnapshot {
            available,
            // 测试快照固定按 EasyClash 喂（这些用例验的是端口/uid 语义，
            // 与客户端是谁无关）；文案断言因此念「EasyClash」。
            provider: available.then_some(crate::server::core::clash::ClashProvider::EasyClash),
            dir: available.then(|| "/tmp/easyclash".to_string()),
            mixed_port,
            socks_port: None,
            http_port: None,
            listeners,
            current_profile_uid: None,
            error: (!available).then(|| CLASH_UNAVAILABLE.to_string()),
        }
    }

    fn manual_item(id: &str) -> Value {
        json!({
            "id": id,
            "name": "Manual",
            "source": "manual",
            "protocol": "http",
            "host": "127.0.0.1",
            "port": 7890,
            "enabled": true,
        })
    }

    fn clash_item(id: &str, uid: &str, enabled: bool) -> Value {
        json!({
            "id": id,
            "name": format!("Clash-{uid}"),
            "source": "clash",
            "listenerUid": uid,
            "enabled": enabled,
        })
    }

    /// 2026-12-05 起「能不能删」与来源无关：三种来源都能从本页移除
    ///（manual 真删；Clash / 订阅写墓碑，只删本地显示）。
    ///
    /// 这里锁住这个口径 —— 旧口径是「Clash 条目还在客户端同步中就不可删」，
    /// 而用户要的是「本机列表能清干净」，不该让来源挡住删除。
    #[test]
    fn deletable_covers_all_sources() {
        let items = vec![
            manual_item("px_manual"),
            clash_item("px_mixed", CLASH_MIXED_UID, true),
            clash_item("px_node_off", "node-off", false),
            clash_item("px_node_gone", "node-gone", true),
        ];

        // 客户端没开（快照不可用）时也一律可删：此时无法判断 listener 还在不在，
        // `hide_clash` 会保守地写墓碑，避免「删了下次同步又回来」。
        let unavailable = clash_snapshot(false, None, Vec::new());
        assert_eq!(supported_index(&items, "px_manual"), Ok(0));
        assert_eq!(supported_index(&items, "px_mixed"), Ok(1));
        for item in &items {
            assert_eq!(describe_item_with(item, &unavailable)["deletable"], json!(true));
        }
        assert_eq!(
            supported_index(&items, "px_missing"),
            Err("代理「px_missing」不存在".to_string())
        );

        // 客户端开着、listener 确实还在的条目，同样可删（只删本地显示）。
        let available_no_mixed = clash_snapshot(
            true,
            None,
            vec![ClashListener {
                uid: "node-off".to_string(),
                name: "node-off".to_string(),
                proxy: "node-off".to_string(),
                port: 18001,
                profile_uid: None,
                enabled: false,
            }],
        );
        assert_eq!(describe_item_with(&items[2], &available_no_mixed)["deletable"], json!(true));

        let available_with_mixed = clash_snapshot(true, Some(7890), Vec::new());
        assert_eq!(describe_item_with(&items[1], &available_with_mixed)["deletable"], json!(true));
    }

    fn listener(name: &str, port: u16, enabled: bool) -> ClashListener {
        ClashListener {
            uid: name.to_string(),
            name: name.to_string(),
            proxy: name.to_string(),
            port,
            profile_uid: None,
            enabled,
        }
    }

    #[test]
    fn reconcile_migrates_swapped_node_on_same_port_in_place() {
        let mut items = vec![
            manual_item("px_manual"),
            json!({
                "id": "px_tw13",
                "name": "🇹🇼 台湾13",
                "source": "clash",
                "listenerUid": "🇹🇼 台湾13",
                "port": 18001,
                "enabled": true,
                "localDisabled": true,
                "createdAt": 100,
                "updatedAt": 100,
                "lastTest": { "success": true, "ip": "143.246.48.28" },
            }),
            json!({
                "id": "px_tw05",
                "name": "🇹🇼 台湾05",
                "source": "clash",
                "listenerUid": "🇹🇼 台湾05",
                "port": 18002,
                "enabled": true,
                "createdAt": 100,
                "updatedAt": 100,
                "lastTest": { "success": true, "ip": "143.246.48.20" },
            }),
        ];
        let snap = clash_snapshot(
            true,
            None,
            vec![
                listener("🇹🇼 台湾12", 18001, true),
                listener("🇹🇼 台湾05", 18002, true),
            ],
        );
        let counter = std::cell::Cell::new(0);
        let changes = reconcile_clash_items(&mut items, &snap, 200, || {
            let n = counter.get() + 1;
            counter.set(n);
            format!("px_new_{n}")
        });

        assert_eq!(changes, 1);
        assert_eq!(counter.get(), 0, "must reuse existing id instead of creating a new one");
        assert_eq!(items.len(), 3);
        let migrated = items.iter().find(|it| it["id"] == "px_tw13").unwrap();
        assert_eq!(migrated["listenerUid"], "🇹🇼 台湾12");
        assert_eq!(migrated["name"], "🇹🇼 台湾12");
        assert_eq!(migrated["port"], 18001);
        assert_eq!(migrated["createdAt"], 100);
        assert_eq!(migrated["updatedAt"], 200);
        assert_eq!(migrated["localDisabled"], true);
        assert!(migrated["lastTest"].is_null(), "stale exit IP test should be cleared");

        let untouched = items.iter().find(|it| it["id"] == "px_tw05").unwrap();
        assert_eq!(untouched["lastTest"]["ip"], "143.246.48.20");
    }

    #[test]
    fn reconcile_keeps_uid_when_node_changes_port_and_does_not_hijack_old_port() {
        let mut items = vec![json!({
            "id": "px_tw13",
            "name": "🇹🇼 台湾13",
            "source": "clash",
            "listenerUid": "🇹🇼 台湾13",
            "port": 18001,
            "enabled": true,
            "createdAt": 100,
            "updatedAt": 100,
            "lastTest": { "success": true, "ip": "143.246.48.28" },
        })];
        // 台湾13 moved from 18001 -> 18009, and 台湾12 took over 18001
        let snap = clash_snapshot(
            true,
            None,
            vec![
                listener("🇹🇼 台湾13", 18009, true),
                listener("🇹🇼 台湾12", 18001, true),
            ],
        );
        let changes = reconcile_clash_items(&mut items, &snap, 300, || "px_new".to_string());
        assert_eq!(changes, 2);
        let moved = items.iter().find(|it| it["id"] == "px_tw13").unwrap();
        assert_eq!(moved["listenerUid"], "🇹🇼 台湾13");
        assert_eq!(moved["port"], 18009);
        assert_eq!(moved["lastTest"]["ip"], "143.246.48.28");

        let created = items.iter().find(|it| it["id"] == "px_new").unwrap();
        assert_eq!(created["listenerUid"], "🇹🇼 台湾12");
        assert_eq!(created["port"], 18001);
    }

    #[test]
    fn reconcile_does_not_migrate_across_different_ports_or_mixed_port() {
        let mut items = vec![
            json!({
                "id": "px_mixed",
                "name": "EasyClash 混合端口",
                "source": "clash",
                "listenerUid": CLASH_MIXED_UID,
                "port": 7897,
                "enabled": true,
                "createdAt": 100,
                "updatedAt": 100,
                "lastTest": Value::Null,
            }),
            json!({
                "id": "px_tw13",
                "name": "🇹🇼 台湾13",
                "source": "clash",
                "listenerUid": "🇹🇼 台湾13",
                "port": 18001,
                "enabled": true,
                "createdAt": 100,
                "updatedAt": 100,
                "lastTest": Value::Null,
            }),
        ];
        // Mixed port removed, 台湾13 (18001) removed, new node on 18009 and another on 7897
        let snap = clash_snapshot(
            true,
            None,
            vec![
                listener("🇹🇼 台湾12", 18009, true),
                listener("🇹🇼 台湾08", 7897, true),
            ],
        );
        let counter = std::cell::Cell::new(0);
        let changes = reconcile_clash_items(&mut items, &snap, 400, || {
            let n = counter.get() + 1;
            counter.set(n);
            format!("px_new_{n}")
        });
        assert_eq!(changes, 4);
        assert!(items.iter().all(|it| it["id"] != "px_tw13" && it["id"] != "px_mixed"));
        assert_eq!(items.len(), 2);
    }

    #[test]
    fn reconcile_backfills_port_on_legacy_item_and_then_supports_in_place_swap() {
        // Legacy item created before `port` was stored on clash pool entries
        let mut items = vec![clash_item("px_legacy", "🇹🇼 台湾14", true)];
        let snap1 = clash_snapshot(true, Some(7897), vec![listener("🇹🇼 台湾14", 18004, true)]);
        let c1 = reconcile_clash_items(&mut items, &snap1, 500, || "px_mixed".to_string());
        assert_eq!(c1, 2); // backfilled port on px_legacy + inserted __mixed__
        let legacy = items.iter().find(|it| it["id"] == "px_legacy").unwrap();
        assert_eq!(legacy["port"], 18004);

        // Second sync with same snapshot must be a no-op
        let c2 = reconcile_clash_items(&mut items, &snap1, 600, || "px_unused".to_string());
        assert_eq!(c2, 0);

        // Now swap 18004 from 台湾14 -> 台湾08: must preserve px_legacy!
        let snap2 = clash_snapshot(true, Some(7897), vec![listener("🇹🇼 台湾08", 18004, true)]);
        let c3 = reconcile_clash_items(&mut items, &snap2, 700, || "px_unused".to_string());
        assert_eq!(c3, 1);
        let migrated = items.iter().find(|it| it["id"] == "px_legacy").unwrap();
        assert_eq!(migrated["listenerUid"], "🇹🇼 台湾08");
        assert_eq!(migrated["name"], "🇹🇼 台湾08");
        assert_eq!(migrated["port"], 18004);
    }

    /// 2026-12-29：订阅节点的本页禁用以前落到 else 直接改写 `enabled`
    ///（来源侧镜像值），刷新后前端把 `enabled: false` 当成「来源侧关着」锁死
    /// 开关，再也点不回来。现在订阅与 Clash 同走 `localDisabled`，且
    /// `sourceEnabled` 对订阅恒 true。
    #[test]
    fn subscription_toggle_writes_local_disabled_and_clears_legacy_enabled_false() {
        let mut sub = json!({
            "id": "px_sub_h02",
            "name": "Sub · H02",
            "source": "subscription",
            "providerId": "sub_1",
            "node": "H02",
            "enabled": false, // 旧逻辑留下的脏值
            "port": null,
        });
        // 旧脏值仍让有效启用为关（is_enabled 看 enabled 与 localDisabled 两处），
        // 但来源侧位恒 true —— 前端据此不再锁死开关
        assert!(!is_enabled(&sub));
        assert!(source_enabled(&sub));

        // 禁用：写 localDisabled、清掉 enabled 脏值
        apply_enabled_switch(&mut sub, false).unwrap();
        assert_eq!(sub.get("localDisabled"), Some(&Value::Bool(true)));
        assert!(sub.get("enabled").is_none());
        assert!(!is_enabled(&sub));
        assert!(source_enabled(&sub));

        // 启用：清 localDisabled，有效启用恢复（旧数据点一下就能打开）
        apply_enabled_switch(&mut sub, true).unwrap();
        assert!(sub.get("localDisabled").is_none());
        assert!(sub.get("enabled").is_none());
        assert!(is_enabled(&sub));
        assert!(source_enabled(&sub));

        // 手工条目：开关就是它自己的 enabled，不写 localDisabled
        let mut manual = manual_item("px_manual");
        apply_enabled_switch(&mut manual, false).unwrap();
        assert_eq!(manual["enabled"], false);
        assert!(manual.get("localDisabled").is_none());
        assert!(!is_enabled(&manual));

        // Clash 条目：客户端停用（enabled:false）仍按来源侧镜像值
        let mut clash = clash_item("px_clash_off", "node-off", false);
        assert!(!source_enabled(&clash));
        apply_enabled_switch(&mut clash, true).unwrap();
        assert!(clash.get("localDisabled").is_none());
        assert_eq!(clash["enabled"], false);
        assert!(!is_enabled(&clash));
        assert!(!source_enabled(&clash));
    }
}
