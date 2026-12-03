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
