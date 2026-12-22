//! Trae 目录与聊天请求使用同一套客户端版本头。
//!
//! 上游按版本提供模型目录，不能只更新聊天版本而让目录沿用另一套头。
//! 这里沿用参考项目 magpie Trae 适配所记录的 0.1.69 / 20260917 组合；
//! 账号的 uid / machineId / deviceId 保持登录时的值。

use std::collections::BTreeMap;

pub const IDE_VERSION: &str = "0.1.69";
/// 与模型目录表绑定。
pub const IDE_VERSION_CODE: &str = "20260917";
pub const APP_ID: &str = "6eefa01c-1036-4c7e-9ca5-d891f63bfcd8";
pub const DEVICE_BRAND: &str = "83DG";
pub const OS_VERSION: &str = "Windows 11 Pro";
pub const CLIENT_USER_AGENT: &str = "Trae/0.1.69";

/// 一份凭据里与头有关的四个值（其余字段不参与组头）。
#[derive(Clone, Debug, Default)]
pub struct HeaderIdentity<'a> {
    pub access_token: &'a str,
    pub uid: &'a str,
    pub machine_id: &'a str,
    pub device_id: &'a str,
}

/// `create_agent_task` / `get_detail_param` 要的头集合。
///
/// 三条容易漏的：
/// * 同一个 accessToken 要出现在**三个头**里（`Authorization` 带
///   `Cloud-IDE-JWT ` 前缀、`X-Cloudide-Token` 与 `X-Ide-Token` 是裸串）；
/// * `X-Uid` / `X-Machine-Id` **为空就不发这个头**，
///   发一个空值头上游会当成"另一个身份"；
/// * `X-Device-Id` 不能用凭据里那串 16 位登录号，见 [`chat_device_id`]
///   （实测会被上游按设备限流 `code:4011`，空值同样 4011）；
/// * `Accept` 随流式与否变（`text/event-stream` / `application/json`）。
///
/// 返回 `BTreeMap` 只为测试好比对；出站时由调用方写进 `HeaderMap`。
pub fn solo_headers(identity: &HeaderIdentity<'_>, stream: bool) -> BTreeMap<String, String> {
    let mut headers = BTreeMap::new();
    headers.insert(
        "Accept".to_string(),
        if stream {
            "text/event-stream"
        } else {
            "application/json"
        }
        .to_string(),
    );
    headers.insert("Content-Type".to_string(), "application/json".to_string());
    headers.insert("User-Agent".to_string(), CLIENT_USER_AGENT.to_string());
    headers.insert(
        "Authorization".to_string(),
        format!("Cloud-IDE-JWT {}", identity.access_token),
    );
    headers.insert(
        "X-Cloudide-Token".to_string(),
        identity.access_token.to_string(),
    );
    headers.insert("X-Ide-Token".to_string(), identity.access_token.to_string());
    if !identity.uid.is_empty() {
        headers.insert("X-Uid".to_string(), identity.uid.to_string());
    }
    if !identity.machine_id.is_empty() {
        headers.insert("X-Machine-Id".to_string(), identity.machine_id.to_string());
    }
    headers.insert("X-Device-Id".to_string(), chat_device_id(identity));
    headers.insert("X-App-Id".to_string(), APP_ID.to_string());
    headers.insert("X-App-Version".to_string(), IDE_VERSION.to_string());
    headers.insert("X-Ide-Version".to_string(), IDE_VERSION.to_string());
    headers.insert(
        "X-Ide-Version-Code".to_string(),
        IDE_VERSION_CODE.to_string(),
    );
    headers.insert(
        "X-App-Version-Code".to_string(),
        IDE_VERSION_CODE.to_string(),
    );
    headers.insert("X-Ide-Version-Type".to_string(), "stable".to_string());
    headers.insert("X-Device-Type".to_string(), "windows".to_string());
    headers.insert("X-OS-Version".to_string(), OS_VERSION.to_string());
    headers.insert("X-Device-Brand".to_string(), DEVICE_BRAND.to_string());
    if let Ok(request_id) = super::oauth::uuid_v4() {
        headers.insert("X-Request-Id".to_string(), request_id.clone());
        headers.insert("X-Trae-Request-Id".to_string(), request_id);
    }
    headers.insert("X-Plugin-Channel".to_string(), "icube-ai".to_string());
    headers.insert("Request-Traffic-Type".to_string(), "prod".to_string());
    headers
}

/// 聊天与目录请求的 `X-Device-Id`：桌面客户端形态（14 位数字）。
///
/// ── 为什么不用凭据里的 `deviceId` ──────────────────────────
/// 凭据里那串是 OAuth 登录时随机生成的 **16 位**数字（`LoginContext::new`
/// 的 `random_digits(16)`）。实测把它原样放进 `X-Device-Id` 打
/// `llm_utils_chat` 会被上游按设备限流 —— HTTP 200 + 业务事件
/// `code:4011 "We're sorry, your requests have exceeded the rate limit."`，
/// 两个账号（`8625501252291991` / `7115872261017347`）从 2026-12-03 起持续
/// 4011，换 token、换 function、换模型名、换 host 都不变；而同一 token
/// 同一请求只把 `X-Device-Id` 换成桌面抓包里的 14 位号 `80726450558539`
/// 就稳定 200 出流（连发 5/5），随机新生成的 12~15 位号也 5/5 放行；
/// 16 位随机号 8 次里 5 次 4011，空值同样 4011。
/// 目录接口（`batch_get_detail_param`）对两种号都能用，所以是聊天接口
/// 单独按设备号判的。
///
/// ── 新通道也认这个号 ────────────────────────────────────────
/// 2026-12-22 换到 `create_agent_task` 时用的就是这个派生号（与旧通道
/// 桌面抓包的 14 位号同形），实测 200 出流、`token_usage` 正常，所以
/// 派生逻辑原样留着。
///
/// 所以这里只认桌面形态的号（纯数字、6~15 位）原样透传；其余（16 位登录号、
/// 空值、非数字）按 `uid` + `machineId` 派生一个**稳定**的 14 位号 —— 同一账号
/// 每次算出的值相同，不随请求漂移。
pub fn chat_device_id(identity: &HeaderIdentity<'_>) -> String {
    let raw = identity.device_id.trim();
    if (6..=15).contains(&raw.len()) && raw.bytes().all(|byte| byte.is_ascii_digit()) {
        return raw.to_string();
    }
    use sha2::{Digest as _, Sha256};
    let hex = format!(
        "{:x}",
        Sha256::digest(
            format!(
                "trae-device:{}:{}",
                identity.uid.trim(),
                identity.machine_id.trim()
            )
            .as_bytes()
        )
    );
    let value = u64::from_str_radix(&hex[..16], 16).unwrap_or(0) % 100_000_000_000_000;
    format!("{value:014}")
}
