//! 百度搭子的「本机桌面端登录态」登录流程。
//!
//! ── 为什么是「读一次 + 轮询取回」而不是一步到位 ──────────────
//! 网关的登录协议只有 `start` / `poll` 两个动作：账号要**异步**取回
//! （`login.poll` 返回 `Done { account }`）。所以 `start` 读本机、
//! 把账号暂存到 flow 表里，`poll` 取走 —— 与 QuWork 的做法一致。
//!
//! ── 暂存的边界 ──────────────────────────────────────────────
//! 账号只在这台机器的内存里待 120 秒；超时或取走后立刻清除。
//! 它含账号级凭据（Cookie），落盘不是必须的。

use std::collections::HashMap;
use std::sync::{Mutex, OnceLock};

use agent2api_provider_protocol as proto;

use super::accounts;
use super::desktop;

/// 暂存多久（毫秒）。够网关轮询几轮，又不至于让凭据在内存里久留。
const FLOW_TTL_MS: i64 = 120_000;

/// 同时最多几条待取回的流程。
const MAX_FLOWS: usize = 32;

fn flows() -> &'static Mutex<HashMap<String, (i64, proto::NormalizedAccount)>> {
    static TABLE: OnceLock<Mutex<HashMap<String, (i64, proto::NormalizedAccount)>>> = OnceLock::new();
    TABLE.get_or_init(|| Mutex::new(HashMap::new()))
}

/// 发起：读本机百度搭子的登录态并暂存。
pub async fn start() -> Result<proto::LoginStart, String> {
    let login = desktop::read().await.map_err(|error| error.message)?;
    let credentials = accounts::Credentials {
        cookie: login.cookie,
        uid: login.account_id,
        name: login.name,
        token: String::new(),
        token_expires: 0,
    };
    let account = accounts::normalized(credentials);

    let flow = format!("dumate-desktop-{}", crate::ids::uuid_v4());
    let now = crate::http::now_ms();
    let mut table = flows()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    table.retain(|_, (created, _)| now.saturating_sub(*created) < FLOW_TTL_MS);
    if table.len() >= MAX_FLOWS {
        return Err("百度搭子导入请求过多，请稍后重试".into());
    }
    table.insert(flow.clone(), (now, account));
    Ok(proto::LoginStart {
        flow,
        url: String::new(),
        instructions: "已读取本机百度搭子登录态，正在添加账号。".into(),
        poll_interval_ms: 1000,
        external_browser: false,
        allowed_hosts: Vec::new(),
    })
}

/// 取回暂存的账号（取走即清除）。
pub fn poll(flow: &str) -> proto::LoginPoll {
    let found = flows()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .remove(flow);
    match found {
        Some((at, account)) if crate::http::now_ms().saturating_sub(at) < FLOW_TTL_MS => {
            proto::LoginPoll::Done { account }
        }
        _ => proto::LoginPoll::Failed {
            message: "百度搭子导入已失效，请重新发起".into(),
        },
    }
}

/// 取消一条待取回的流程。
pub fn cancel(flow: &str) {
    flows()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .remove(flow);
}

/// 百度账号登录页（登录成功后会跳到 console.bce.baidu.com）。
pub const LOGIN_URL: &str =
    "https://login.bce.baidu.com/?from=oa_dumate&redirect=https%3A%2F%2Fconsole.bce.baidu.com%2F";

/// 浏览器登录：起一个流程，让用户去登录页登录后回填 Cookie。
///
/// 这一路是**手动回调**：网关打开授权页 → 用户在 DevTools 复制 Cookie →
/// 填回界面 → 网关调 [`callback`] 交给我们。关键 Cookie 是 httpOnly，
/// 插件开不了浏览器去自动抓，所以只能这样。
pub async fn start_browser() -> Result<proto::LoginStart, String> {
    let flow = format!("dumate-browser-{}", crate::ids::uuid_v4());
    Ok(proto::LoginStart {
        flow,
        url: LOGIN_URL.to_string(),
        instructions: "在打开的页面里登录百度账号，登录成功后会跳到 console.bce.baidu.com；然后按 F12 打开 DevTools → Network，复制请求头里的 Cookie 整行填回这里。".into(),
        // 手动回调型流程：没有轮询间隔，网关等用户回填。
        poll_interval_ms: 0,
        external_browser: false,
        allowed_hosts: Vec::new(),
    })
}

/// 收到 Cookie 回调：校验后落成账号。
///
/// ── 两种输入形态，都要认 ────────────────────────────────────
/// 1. **桌面壳内置窗口自动捕获**：`{"cookies":[{name,value,domain,path}...],
///    "webOrigin":"https://console.bce.baidu.com"}` —— 这是
///    `dumate_cookie_payload` 的产出，内置窗口登录成功后会自己 POST 过来。
///    它**只含 baidu.com / dumate.cn 域**的关键 Cookie，且已确认
///    `bce-long-term-sessionid` 与 `bce-user-info` 都在场。
/// 2. **用户手动粘贴**：`BDUSS=…; STOKEN=…; bce-sessionid=…`。
///
/// 只认第 2 种的话，内置窗口那条路会在「登录成功」之后反而报
/// 「Cookie 缺少关键字段 bce-sessionid」—— 因为 JSON 里根本没有 `=` 分隔。
pub async fn callback(code: &str) -> Result<proto::LoginPoll, String> {
    let raw = code.trim().trim_matches('"').trim_matches('\'');
    if raw.is_empty() {
        return Ok(proto::LoginPoll::Failed {
            message: "没有收到 Cookie".into(),
        });
    }
    let cookie = if raw.starts_with('{') {
        match cookie_from_json(raw) {
            Ok(cookie) => cookie,
            Err(message) => return Ok(proto::LoginPoll::Failed { message }),
        }
    } else {
        match accounts::parse_cookie(raw) {
            Ok(cookie) => cookie,
            Err(message) => return Ok(proto::LoginPoll::Failed { message }),
        }
    };
    match accounts::validate(&cookie).await {
        Ok(credentials) => Ok(proto::LoginPoll::Done {
            account: accounts::normalized(credentials),
        }),
        Err(error) => Ok(proto::LoginPoll::Failed { message: error.message }),
    }
}

/// 把桌面壳的 cookie JSON 摊成 `name=value; …`。
///
/// 不在这里做「有没有关键字段」的判定 —— 交给 `accounts::parse_cookie`
/// 统一报错，两路（自动捕获 / 手动粘贴）的失败文案才一致。
fn cookie_from_json(raw: &str) -> Result<String, String> {
    let parsed: serde_json::Value =
        serde_json::from_str(raw).map_err(|_| "登录回调不是合法 JSON".to_string())?;
    let list = parsed
        .get("cookies")
        .and_then(serde_json::Value::as_array)
        .ok_or_else(|| "登录回调里没有 cookies 数组".to_string())?;
    let mut parts: Vec<String> = Vec::new();
    for item in list {
        let name = item.get("name").and_then(serde_json::Value::as_str).unwrap_or("").trim();
        if name.is_empty() {
            continue;
        }
        let value = item
            .get("value")
            .map(|value| match value {
                serde_json::Value::String(text) => text.clone(),
                other => other.to_string(),
            })
            .unwrap_or_default();
        parts.push(format!("{name}={value}"));
    }
    if parts.is_empty() {
        return Err("登录回调里的 cookies 是空的".to_string());
    }
    Ok(parts.join("; "))
}
