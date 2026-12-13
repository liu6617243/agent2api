//! 代理管理：手动地址 CRUD、代理客户端（Clash Verge / EasyClash）端点同步、启停与连通性测试。
//! 写操作返回最新代理列表，测试失败以 `success:false` 返回 200。

use axum::body::Bytes;
use axum::response::Response;
use serde_json::{json, Value};

use crate::server::core::egress;
use crate::server::core::proxies::{normalize_account_proxy, ResolvedProxy};
use crate::server::core::{proxy_pool, proxy_settings, sub_kernel};
use crate::server::errors::management_error;
use crate::server::http::{ok_json, parse_body};
use crate::server::logging;
use crate::server::ServerState;

use super::accounts::proxy_error;

pub async fn list_proxies(state: &ServerState) -> Response {
    let state = state.clone();
    match crate::server::core::blocking::run(move || {
        let snapshot = state.store().routing_snapshot();
        let accounts: Vec<Value> = snapshot
            .public_accounts
            .iter()
            .map(|account| json!({
                "id": account.get("id"),
                "name": account.get("displayName").filter(|value| value.as_str().is_some_and(|text| !text.is_empty()))
                    .or_else(|| account.get("name")),
                "priority": account.get("priority"),
                "enabled": account.get("enabled"),
                "proxy": account.get("proxy"),
            }))
            .collect();
        json!({
            "accounts": accounts,
            "clash": crate::server::core::proxies::clash_proxy_options(),
            "note": "支持手动 HTTP / SOCKS5 地址与 EasyClash 端点；未配置代理时默认跟随系统代理",
        })
    }).await {
        Ok(data) => ok_json(data),
        Err(error) => management_error(error.status_code, error.message),
    }
}

pub async fn system_proxy() -> Response {
    let mut response = match tokio::task::spawn_blocking(crate::server::core::proxies::system::snapshot).await {
        Ok(Ok(value)) => ok_json(value),
        Ok(Err(message)) => management_error(400, message),
        Err(_) => management_error(500, "读取系统代理失败"),
    };
    response.headers_mut().insert("cache-control", axum::http::HeaderValue::from_static("no-store"));
    response
}

pub async fn test_proxy(state: &ServerState, body: &Bytes) -> Response {
    let payload = match parse_body(body) {
        Ok(value) => value,
        Err(_) => return management_error(400, "请求内容不是有效 JSON"),
    };
    let mut proxy = None;
    let mut system_proxy = true;
    if let Some(id) = payload.get("id").and_then(Value::as_str).filter(|value| !value.is_empty()) {
        let Some(creds) = state.store().get_credentials_by_id(id) else {
            return management_error(404, "账号不存在");
        };
        if let Some(error) = creds.proxy_error {
            return management_error(400, error);
        }
        match crate::server::core::proxies::ResolvedProxy::from_json(&creds.proxy) {
            Ok(resolved) => {
                system_proxy = resolved.is_none() && !creds.proxy_direct;
                proxy = resolved;
            }
            Err(reason) => return management_error(400, reason),
        }
    } else if let Some(config_value) = payload.get("proxy") {
        let config = match normalize_account_proxy(config_value) {
            Ok(value) => value,
            Err(error) => return proxy_error(error),
        };
        match config {
            None => {
                system_proxy = true;
            }
            Some(config) if crate::server::core::proxies::is_direct_config(Some(&config)) => {
                system_proxy = false;
            }
            Some(config) => {
                system_proxy = false;
                if let Some(resolution) = crate::server::core::proxies::resolve_account_proxy(Some(&config)) {
                    if let Some(error) = resolution.error() {
                        return management_error(400, error);
                    }
                    proxy = resolution.resolved().cloned();
                }
            }
        }
    }
    let result = egress::test_proxy_with_policy(proxy.as_ref(), system_proxy).await;
    let label = proxy
        .as_ref()
        .map(|proxy| format!("（{}）", proxy.label))
        .unwrap_or_else(|| if system_proxy { "（系统代理）".to_string() } else { "（直连）".to_string() });
    logging::log_with_level("[Accounts]", &format!("代理测试{label}: {}",
        if result.success { format!("✅ 出口 IP {}", result.ip) } else { format!("❌ {}", result.error.clone().unwrap_or_default()) },
    ), if result.success { "info" } else { "error" });
    let mut data = result.to_json();
    data["proxy"] = if proxy.is_some() {
        egress::describe_public(proxy.as_ref())
    } else if system_proxy {
        json!({ "source": "system", "label": "系统代理" })
    } else {
        json!({ "source": "direct", "label": "直连" })
    };
    ok_json(data)
}

fn pool_references(state: &ServerState) -> std::collections::HashMap<String, Vec<Value>> {
    let mut references: std::collections::HashMap<String, Vec<Value>> = std::collections::HashMap::new();
    let snapshot = state.store().list_accounts();
    let Some(accounts) = snapshot.get("accounts").and_then(Value::as_array) else {
        return references;
    };
    for account in accounts {
        let Some(config) = account.get("proxy").and_then(|proxy| proxy.get("config")) else { continue };
        let ids: Vec<String> = if crate::server::core::proxies::is_rotate_config(config) {
            crate::server::core::proxy_rotate::candidate_ids(config)
        } else {
            proxy_pool::usage::pool_reference_id(config).map(|id| vec![id.to_string()]).unwrap_or_default()
        };
        let provider = account.get("provider").and_then(Value::as_str).unwrap_or("");
        let provider_label = if provider.is_empty() {
            String::new()
        } else {
            crate::server::core::providers::label_of(provider)
        };
        let entry = json!({
            "id": account.get("id"),
            "name": account.get("displayName").filter(|value| value.as_str().is_some_and(|text| !text.is_empty()))
                .or_else(|| account.get("name")),
            "provider": if provider.is_empty() { Value::Null } else { Value::String(provider.to_string()) },
            "providerLabel": if provider_label.is_empty() { Value::Null } else { Value::String(provider_label) },
            "enabled": account.get("enabled").cloned().unwrap_or(Value::Bool(true)),
        });
        for id in ids {
            references.entry(id).or_default().push(entry.clone());
        }
    }
    references
}

fn pool_payload(state: &ServerState) -> Value {
    let references = pool_references(state);
    let service_references = proxy_pool::usage::service_references();
    // 订阅清单只取一次：孤儿判定要对每条订阅节点做「所属订阅还在不在」，
    // 逐条重读会把整份订阅 JSON 解析 N 次（条目上百时是可见的卡顿）。
    let live_subscriptions = crate::server::core::subscriptions::ids();
    let items: Vec<Value> = proxy_pool::list().into_iter().map(|mut item| {
        let id = item.get("id").and_then(Value::as_str).unwrap_or("");
        let used = references.get(id).cloned().unwrap_or_default();
        let services: Vec<Value> = service_references.iter().filter(|(_, proxy_id)| id == proxy_id)
            .map(|(service, _)| Value::String((*service).to_string())).collect();
        // 孤儿订阅节点：所属订阅已不存在（数据被外部工具清掉、或旧版进程误删
        // 存储键的场景）。界面据此允许**手动删除**清理 —— 非孤儿订阅条目仍是
        // 只读镜像（见 `core::proxy_pool::remove_subscription_orphan`）。
        let orphan = item.get("source").and_then(Value::as_str) == Some("subscription")
            && item
                .get("providerId")
                .and_then(Value::as_str)
                .map(|provider_id| !live_subscriptions.contains(provider_id))
                .unwrap_or(true); // 没有归属信息的坏行：按孤儿处理，才删得掉
        item["usedBy"] = json!(used);
        item["usedByServices"] = json!(services);
        item["orphan"] = json!(orphan);
        // 订阅节点可以「本地隐藏」：删的是本机池条目 + 墓碑，订阅与内核配置
        // 一概不动（见 core::proxy_pool::hide_subscription）。Clash 镜像的
        // 名称与端口都在客户端侧，仍然只能关启用、不能删。
        if item.get("source").and_then(Value::as_str) == Some("subscription") {
            item["deletable"] = json!(true);
        }
        item
    }).collect();
    json!({
        "items": items,
        "clash": crate::server::core::proxies::clash_proxy_options(),
        "hiddenCount": json!(proxy_pool::hidden_count()),
        // 内核装没装：订阅节点没有端口时，界面要能区分「内核没装」与
        // 「端口还没分配 / 没被引用」，否则只能说一句含糊的「解析失败」。
        "kernelInstalled": crate::server::core::sub_kernel::installed(),
    })
}

pub async fn pool_list(state: &ServerState) -> Response {
    let _ = proxy_pool::sync_clash(false);
    ok_json(pool_payload(state))
}

pub async fn pool_sync_clash(state: &ServerState) -> Response {
    let report = proxy_pool::sync_clash(true);
    let mut data = pool_payload(state);
    data["changes"] = json!(report.changes);
    data["syncError"] = json!(report.error);
    ok_json(data)
}

pub async fn pool_create(state: &ServerState, body: &Bytes) -> Response {
    let payload = match parse_body(body) {
        Ok(value) => value,
        Err(_) => return management_error(400, "请求内容不是有效 JSON"),
    };
    if payload.get("items").is_some() {
        return match proxy_pool::create_batch(&payload) {
            Ok(report) => {
                let mut data = pool_payload(state);
                data["imported"] = report;
                ok_json(data)
            }
            Err(message) => management_error(400, message),
        };
    }
    match proxy_pool::create(&payload) {
        Ok(_) => ok_json(pool_payload(state)),
        Err(message) => management_error(400, message),
    }
}

pub async fn pool_update(state: &ServerState, body: &Bytes) -> Response {
    let payload = match parse_body(body) {
        Ok(value) => value,
        Err(_) => return management_error(400, "请求内容不是有效 JSON"),
    };
    match proxy_pool::update(&payload) {
        Ok(_) => ok_json(pool_payload(state)),
        Err(message) => management_error(400, message),
    }
}

pub async fn pool_remove(state: &ServerState, body: &Bytes) -> Response {
    let payload = match parse_body(body) {
        Ok(value) => value,
        Err(_) => return management_error(400, "请求内容不是有效 JSON"),
    };
    let id = payload.get("id").and_then(Value::as_str).unwrap_or("");
    if id.trim().is_empty() {
        return management_error(400, "缺少代理 id");
    }
    let reset_update_proxy = payload.get("resetUpdateProxy").and_then(Value::as_bool) == Some(true);
    let items = proxy_pool::list();
    let target = items
        .iter()
        .find(|item| item.get("id").and_then(Value::as_str) == Some(id));
    let exists = target.is_some();
    // 孤儿订阅节点允许手动删除：归属订阅已不存在（providerId 不在订阅清单里）
    // 的条目不会再被任何同步碰，删除是唯一出路。orphan 判定在这里做 ——
    // core 层不认识订阅存储（见 `core::proxy_pool::remove_subscription_orphan`）。
    let orphan = target
        .filter(|item| item.get("source").and_then(Value::as_str) == Some("subscription"))
        .and_then(|item| item.get("providerId").and_then(Value::as_str))
        .map(|provider_id| !crate::server::core::subscriptions::ids().contains(provider_id))
        .unwrap_or(false);
    // 订阅节点 = 本地隐藏：删本机池条目并留下墓碑（下次同步不再重建），
    // 订阅内容与内核配置一概不动。孤儿节点走原来那条清理路径（它不会
    // 再被同步，留墓碑也没意义）。
    //
    // Clash 镜像同样走「本地隐藏」（2026-12-05）：删的只是本机列表里的显示，
    // 客户端里的监听器、名称、端口都不动，墓碑按 listenerUid 落盘防重建。
    let subscription = target
        .is_some_and(|item| item.get("source").and_then(Value::as_str) == Some("subscription"));
    let clash = target
        .is_some_and(|item| item.get("source").and_then(Value::as_str) == Some("clash"));
    let result = if subscription && !orphan {
        proxy_pool::hide_subscription(id)
    } else if clash {
        proxy_pool::hide_clash(id)
    } else if orphan {
        proxy_pool::remove_subscription_orphan(id)
    } else {
        proxy_pool::remove(id)
    };
    match result {
        Ok(name) => {
            let mut update_proxy_reset = false;
            let mut update_proxy_reset_saved = true;
            if reset_update_proxy {
                if let Some(current) = crate::server::config::update_proxy() {
                    if proxy_pool::usage::pool_reference_id(&current) == Some(id) {
                        update_proxy_reset_saved = crate::server::config::set_update_proxy(None);
                        update_proxy_reset = true;
                        state.update().clear_check_cooldown();
                        state.update().reset_policy_cache();
                        crate::server::core::plugin_host::update::clear_cooldown();
                        logging::log("[Update]", &format!("🔄 已随删除代理「{name}」将更新出网线路恢复为默认线路"));
                    }
                }
            }
            let mut data = pool_payload(state);
            data["removed"] = json!(name);
            if update_proxy_reset {
                data["updateProxyReset"] = json!(true);
                data["updateProxyResetSaved"] = json!(update_proxy_reset_saved);
            }
            ok_json(data)
        }
        Err(message) => management_error(if exists { 400 } else { 404 }, message),
    }
}

/// 恢复本地隐藏的订阅节点：清墓碑 + 请求一次内核重建（重建完成时会把
/// 节点重新镜像进池）。内核没装时也不报错——墓碑已清，下次同步自然回来。
pub async fn pool_restore_hidden(state: &ServerState) -> Response {
    match proxy_pool::restore_hidden_items() {
        Ok(restored) => {
            if restored > 0 {
                // 订阅节点靠内核重启重新镜像
                crate::server::core::sub_kernel::request_restart(
                    crate::server::core::subscriptions::enabled_provider_inputs(),
                );
                // Clash 条目靠再同步一次回来（墓碑刚清，用 force 取最新快照）
                let _ = proxy_pool::sync_clash(true);
            }
            let mut data = pool_payload(state);
            data["restored"] = json!(restored);
            ok_json(data)
        }
        Err(message) => management_error(400, message),
    }
}

pub async fn pool_enable(state: &ServerState, body: &Bytes) -> Response {
    let payload = match parse_body(body) {
        Ok(value) => value,
        Err(_) => return management_error(400, "请求内容不是有效 JSON"),
    };
    let id = payload.get("id").and_then(Value::as_str).unwrap_or("");
    if id.trim().is_empty() {
        return management_error(400, "缺少代理 id");
    }
    let Some(enabled) = payload.get("enabled").and_then(Value::as_bool) else {
        return management_error(400, "缺少 enabled（true / false）");
    };
    match proxy_pool::set_enabled(id, enabled) {
        Ok(change) => {
            let listener = listener_flow(state, id, &change);
            let mut data = pool_payload(state);
            data["name"] = json!(change.name);
            data["enabled"] = json!(change.enabled);
            data["listener"] = json!(listener);
            ok_json(data)
        }
        Err(message) => management_error(400, message),
    }
}

/// 开关之后的内核联动，返回响应里的 `listener`（`none` / `closing` / `opening`）。
///
/// 只对订阅节点有事可做：manual 没有本机端口，clash 的端口在代理客户端手里
/// （那是别人家的进程，本服务能做的只是「本端别用它」）。
///
/// ── 为什么两个方向都要让内核跟上 ────────────────────────────
/// 订阅节点的地址是本机内核起的监听端口，`enabled` 若只写一个标记，端口会继续
/// 开着 —— 而用户禁用一条节点往往正是为了**不要那个端口**。所以判据都是
/// 「真实的缺口」而不是「用户点了什么」：
///   · 禁用 → 缺口是「端口还开着但已不该开」（禁用 / 失去引用）；
///   · 启用 → 缺口是「启用 ∧ 被账号或服务线路引用 ∧ 没有端口」。
/// 两个方向都走同一个对账入口，没缺口就不投重启命令 —— 重复点击 / 反复开关
/// 都不会排出一串多余的重建。
///
/// 响应里的 `listener` 说明这次要不要盯一会儿端口（manual / clash 恒 `none`）：
///   `none`    没有本机端口要动；
///   `closing` 已请求关闭（前端轮询列表，等端口变成「未分配」）；
///   `opening` 已请求补建（前端轮询列表，等端口落地）。
/// **不在请求里等**：内核重建要几秒到几十秒，等在这里会让开关十几秒不动，
/// 用户只会以为没点上。
fn listener_flow(state: &ServerState, id: &str, change: &proxy_pool::EnabledChange) -> &'static str {
    if change.source != "subscription" {
        return "none";
    }
    // 内核没装：两个方向都无事可做（地址列会提示「去订阅管理下载内核」），
    // 报 opening / closing 只会让前端白轮询十几秒
    if !sub_kernel::installed() {
        return "none";
    }
    if change.enabled {
        let pool_ids = proxy_pool::usage::referenced_pool_ids(Some(state.store()));
        let borrowed: std::collections::HashSet<&str> =
            pool_ids.iter().map(String::as_str).collect();
        if !proxy_pool::needs_listener(id, &borrowed) {
            return "none";
        }
        // 对账（补建方向）。返回 false 只有两种情况：这条其实没缺口（上面
        // 已挡）/ 手动关闭闩置位（对账记了日志，「启动内核」时按 wanted
        // 一并补上）—— 都不该报 opening 让前端白轮询
        if reconcile_listeners(state) {
            "opening"
        } else {
            "none"
        }
    } else if reconcile_listeners(state) {
        // 禁用：对账（回收方向）—— 缺口判据是 reconcile 的 stale 检测
        // （不在 wanted 里却还挂着端口：刚禁用的这条、先前遗留的、
        // 失去引用的都算）
        "closing"
    } else {
        "none"
    }
}

/// 订阅节点的测试串行锁。
///
/// 内核里有一个固定的「测试口」监听器，背后是 select 策略组（成员 = 全部
/// 节点）：先通过控制器把组切到目标节点，再从测试口发测试（见
/// `sub_kernel::runtime::select_test_node`）。这是 Clash Verge 的形态 ——
/// 「测试」不再需要为被测节点开专用端口 + 等内核重建。
///
/// 全程持这把锁的原因：策略组的「当前指向」是内核的**全局状态**，两条测试
/// 并发时后切的会把先切的覆盖掉，先测的那条就走了别人的出口。前端本来同时
/// 只放行一条测试（其余按钮禁用），这把锁兜的是多入口（桌面 + headless 面板）
/// 与将来并发化的可能性。锁只在订阅分支内拿，manual / clash 不碰内核、不排队。
static SUB_TEST_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

/// 批量测速（`fast`）的单条超时：与 `egress::test_proxy_fast`、
/// `runtime::delay_test_node` 的口径保持一致（Clash Verge 默认也是 5 秒）。
const FAST_TEST_TIMEOUT_MS: u64 = 5_000;

/// 测速「压根没测成」的统一出口：**先落日志，再返回 400**。
///
/// 2026-12-09 修。这些分支此前一律写成 `return management_error(400, message)`
/// 直接短路，而成功/失败的两条 `log_with_level` 在函数**后面** —— 于是
/// 「内核没装 / 内核停着 / 控制器没监听 / 控制器请求失败」这类失败在日志里
/// 一个字都没有。用户点完一键测速看到「0 个可用、266 个失败」，去日志里查
/// 原因却是空白，只能靠猜；本次排查「一百多个未检测」时也正因为这条盲区，
/// 差点把「从没测过」误判成「测了没写进去」。
///
/// 测速失败必须留痕，哪怕是环境问题 —— 这类失败恰恰是最需要被看见的。
fn test_failed(subject: &str, message: String) -> Response {
    logging::log_with_level(
        "[Proxies]",
        &format!("代理测速失败（{subject}）: {message}"),
        "error",
    );
    management_error(400, message)
}

pub async fn pool_test(state: &ServerState, body: &Bytes) -> Response {
    let payload = match parse_body(body) {
        Ok(value) => value,
        Err(_) => return management_error(400, "请求内容不是有效 JSON"),
    };
    let id = payload.get("id").and_then(Value::as_str).unwrap_or("");
    let target = match proxy_pool::test_target(id) {
        Ok(target) => target,
        // 条目不存在 / 内核没装 / 节点已不在订阅 —— 「压根没测成」里最常见的
        // 一类，必须留痕（见 `test_failed` 的说明）。
        Err(message) => return test_failed(&format!("id={id}"), message),
    };
    // 批量测速走快路：订阅节点直问内核 delay 接口（不切策略组 → 可并发、
    // 拿不到出口 IP），manual / clash 走 5 秒不查 IP 的探测。响应只回这一条
    // 的 lastTest，前端自己合并（并发时整份 items 会互相覆盖）。
    if payload.get("fast").and_then(Value::as_bool).unwrap_or(false) {
        return fast_test(id, &target).await;
    }
    // 出口解析 + 测试按来源分两条路：
    //   · subscription → 统一测试口（切组到目标节点，从测试口发测试）；
    //   · manual / clash → 原有解析（manual 用它自己的地址；clash 实时读
    //     代理客户端配置），与内核无关。
    // Err 都是一句可读的中文 → 400（条目不存在 / 内核没装 / 节点已不在订阅里）。
    let (result, public) = if target.source == "subscription" {
        let _guard = SUB_TEST_LOCK.lock().await;
        let proxy = match sub_kernel::runtime::select_test_node(&target.provider_id, &target.node)
            .await
        {
            Ok(port) => ResolvedProxy {
                source: "pool".to_string(),
                protocol: "http".to_string(),
                host: "127.0.0.1".to_string(),
                port: Some(port),
                username: String::new(),
                password: String::new(),
                label: target.name.clone(),
                non_direct: false,
            },
            Err(message) => return test_failed(&target.name, message),
        };
        let result = egress::test_proxy(Some(&proxy)).await;
        (result, egress::describe_public(Some(&proxy)))
    } else {
        let proxy = match proxy_pool::resolve_for_test(id) {
            Ok(proxy) => proxy,
            Err(message) => return test_failed(&target.name, message),
        };
        let result = egress::test_proxy(Some(&proxy)).await;
        (result, egress::describe_public(Some(&proxy)))
    };
    let write_error = proxy_pool::record_test(id, &proxy_pool::TestOutcome {
        success: result.success,
        ip: result.ip.clone(),
        duration_ms: result.duration_ms,
        error: result.error.clone(),
    }).err();
    logging::log_with_level("[Proxies]", &format!("代理测试（{}）: {}", target.name,
        if result.success { format!("✅ 出口 IP {}", result.ip) } else { format!("❌ {}", result.error.clone().unwrap_or_default()) },
    ), if result.success { "info" } else { "error" });
    let mut data = result.to_json();
    data["proxy"] = public;
    if let Some(error) = write_error { data["saveError"] = json!(error); }
    data["items"] = pool_payload(state)["items"].clone();
    ok_json(data)
}

/// 批量测速的单条执行（body 里 `fast: true`）。
///
/// 与单条「测试」的差别，逐条对着用户能感知的点：
///   · 订阅节点**不切策略组**（改问内核 `/proxies/{alias}/delay`）→ 可并发，
///     这是 Clash Verge 一键测速快的原因；
///   · 超时 5 秒（不是 15 秒）→ 一条死节点不拖住整批；
///   · 不查出口 IP（内核 delay 接口本来就不回，manual / clash 也跳过查询）
///     → 用这点信息换「几十条一起跑」。
///
/// 响应只带这一条的 `lastTest`：批量时前端并发逐条合并，若像单条那样回整份
/// `items`，后返回的旧快照会把先返回的新结果盖掉。
async fn fast_test(id: &str, target: &proxy_pool::TestTarget) -> Response {
    let started = logging::now_ms();
    let outcome = if target.source == "subscription" {
        let configured = proxy_settings::test_url();
        let target_url = configured
            .as_deref()
            .unwrap_or(proxy_settings::DEFAULT_TEST_URL);
        match sub_kernel::runtime::delay_test_node(
            &target.provider_id,
            &target.node,
            FAST_TEST_TIMEOUT_MS,
            target_url,
        )
        .await
        {
            Ok(probe) => proxy_pool::TestOutcome {
                success: probe.delay_ms.is_some(),
                ip: String::new(),
                duration_ms: probe.delay_ms.unwrap_or_else(|| logging::now_ms() - started),
                error: probe.error,
            },
            // 「节点不在订阅里 / 内核里没有这个节点」是**该节点本身**的问题
            // （机场把广告/失效节点从订阅移除了，但池里还留着镜像条目）：写一条
            // 失败记录，界面显示「失败 · 原因」，而不是留空成「未检测」——否则
            // 用户一键测速后看到一批「没测过」，会以为测速没生效。
            // 其余错误（内核没装 / 手动停着 / 控制器没监听）是**全局**问题，
            // 整批都测不了，仍按 400 返回、由前端统一报错，不逐条写失败污染历史。
            Err(message) => {
                let node_level = message.contains("不在订阅") || message.contains("没有这个节点");
                if !node_level {
                    return test_failed(&format!("{} · 批量", target.name), message);
                }
                proxy_pool::TestOutcome {
                    success: false,
                    ip: String::new(),
                    duration_ms: logging::now_ms().saturating_sub(started),
                    error: Some(message),
                }
            }
        }
    } else {
        let proxy = match proxy_pool::resolve_for_test(id) {
            Ok(proxy) => proxy,
            Err(message) => return test_failed(&format!("{} · 批量", target.name), message),
        };
        let result = egress::test_proxy_fast(Some(&proxy)).await;
        proxy_pool::TestOutcome {
            success: result.success,
            ip: result.ip,
            duration_ms: result.duration_ms,
            error: result.error,
        }
    };
    let (last_test, write_error) = match proxy_pool::record_test(id, &outcome) {
        Ok(value) => (value, None),
        Err(message) => (Value::Null, Some(message)),
    };
    logging::log_with_level(
        "[Proxies]",
        &format!(
            "代理测速（{}·批量）: {}",
            target.name,
            if outcome.success {
                format!("✅ {}ms", outcome.duration_ms)
            } else {
                format!("❌ {}", outcome.error.clone().unwrap_or_default())
            },
        ),
        if outcome.success { "info" } else { "error" },
    );
    let mut data = json!({
        "id": id,
        "success": outcome.success,
        "durationMs": outcome.duration_ms,
        "error": outcome.error,
        "lastTest": last_test,
    });
    if let Some(error) = write_error {
        data["saveError"] = json!(error);
    }
    ok_json(data)
}

pub async fn settings_get() -> Response {
    ok_json(proxy_settings::get())
}

pub async fn settings_save(body: &Bytes) -> Response {
    let payload = match parse_body(body) {
        Ok(value) => value,
        Err(_) => return management_error(400, "请求内容不是有效 JSON"),
    };
    match proxy_settings::save(&payload) {
        Ok(value) => ok_json(value),
        Err(message) => management_error(400, message),
    }
}

// ─── 监听器对账 ─────────────────────────────────────────────

/// 把「该开监听器的节点」与「实际挂着端口的节点」对一次账，有缺口就请内核
/// 重建配置。返回是否投了重启命令。
///
/// 调用方：
///   · 账号写操作收尾（`api::accounts` 的 add / update / 批量 / 删除）——
///     引用变化后补缺与回收；
///   · `pool_enable`（启用 / 禁用一条订阅节点后的联动）；
///   · 更新出网线路保存后（新增引用补建，旧线路失去全部引用则回收）。
///
/// 手动关闭闩置位时只记日志不投命令：用户刚按过「关闭内核」，保存引用不能
/// 把它悄悄带起来 —— 「启动内核」重建时同样按 wanted 全量分配，缺口自然收敛。
///
/// 同步版（投命令是 mpsc send，无需 await）—— 账号写操作收尾在持锁路径的
/// 边缘调用它，不想为它包一层 spawn。
pub fn reconcile_listeners(state: &ServerState) -> bool {
    let pool_ids = proxy_pool::usage::referenced_pool_ids(Some(state.store()));
    let borrowed: std::collections::HashSet<&str> =
        pool_ids.iter().map(String::as_str).collect();
    let wanted = proxy_pool::listener_node_keys(&borrowed);
    let mut missing = 0usize;
    let mut stale = 0usize;
    for (provider_id, node, port) in proxy_pool::subscription_entries_with_ports() {
        // key 形态与 `listener_node_keys` 的构造处一致（`{providerId}::{node}`）
        match (wanted.contains(&format!("{provider_id}::{node}")), port) {
            (true, None) => missing += 1,
            (false, Some(_)) => stale += 1,
            _ => {}
        }
    }
    if missing == 0 && stale == 0 {
        return false;
    }
    // 手动关闭闩：用户刚点过「关闭内核」，这里不悄悄把它带起来 —— 缺口
    // 记在这条日志里，「启动内核」重建配置时按最新引用一并收敛
    if sub_kernel::is_manually_halted() {
        logging::log(
            "[Proxies]",
            &format!(
                "内核已手动关闭 —— 监听器对账暂缓（{missing} 个待补建 / {stale} 个待回收），「启动内核」时按最新引用重算"
            ),
        );
        return false;
    }
    // 有缺口才重启内核（重建配置把缺的建出来、多的收掉）。内核未安装时投
    // 命令也无害（restart 早退在「未安装」上，见 `sub_kernel` worker 的说明）。
    sub_kernel::request_restart(crate::server::core::subscriptions::enabled_provider_inputs());
    logging::log(
        "[Proxies]",
        &format!("🔄 监听器对账：{missing} 个待补建 / {stale} 个待回收，已请求内核重建"),
    );
    true
}
