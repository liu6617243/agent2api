//! 百度搭子（DuMate）的凭据、控制面请求与 gateway token 交换。
//!
//! ── 两套凭据，别混 ──────────────────────────────────────────
//! ```text
//!   Cookie（BDUSS / STOKEN / bce-sessionid …） → 控制面（console.bce.baidu.com）
//!   gateway token（Bearer，约 14h）           → 对话面（dumate-svc.baidu.com）
//! ```
//! Cookie 是账号级凭据（等同意志级，泄露等于交出百度账号）；gateway token
//! 是 Cookie 换来的短期票据，**只**用来打对话面。所以：
//!   · 对话请求绝不带 Cookie（避免把账号凭据发到业务域名）；
//!   · token 过期就重新用 Cookie 换，不写死。
//!
//! ── 信封 ────────────────────────────────────────────────────
//! 控制面统一回 `{code:0, success:true, result:{…}}`。`code != 0` 是业务失败；
//! 会话失效时百度通常回 **302 到登录页**（HTML），不是 401 —— 两种情况都
//! 归成“登录态失效”，否则用户会看到一个没有下一步的 502。
//!
//! ── 硬约束 ──────────────────────────────────────────────────
//! release 是 `panic=abort`：本文件零 unwrap/expect/panic。

use serde_json::{json, Value};

use agent2api_provider_protocol as proto;
use agent2api_provider_sdk::PluginCtx;

use crate::errors::GatewayError;
use crate::http::{get_json, now_ms, post_json, control_client};

/// 控制面（Cookie 的地盘）。
pub const CONSOLE_BASE: &str = "https://console.bce.baidu.com";
/// 对话面（gateway token 的地盘）。
pub const GATEWAY_BASE: &str = "https://dumate-svc.baidu.com/gateway/apis/v1";
/// 对话端点（拼在 `GATEWAY_BASE` 之后）。
pub const CHAT_PATH: &str = "/chat/completions";

pub const TOKEN_PATH: &str = "/api/dumate/app/token/get";
pub const USER_PATH: &str = "/api/dumate/user/info";
pub const QUOTA_PATH: &str =
    "/api/dumate/points/quota_overview?timezone=Asia%2FShanghai&clientType=desktop&ignoreLoginBonus=true";
pub const BONUS_INFO_PATH: &str = "/api/dumate/points/loginBonusInfo";
pub const BONUS_CLAIM_PATH: &str = "/api/dumate/points/loginBonus";

/// 客户端 UA。控制面按它判断“是不是桌面端”，对话面按它判断客户端类型；
/// 不是任意值都能过，所以原样抄客户端。
pub const UA: &str =
    "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) DuMate/1.0.82 Chrome/130.0.0.0 Electron/33.0.0 Safari/537.36";

/// 控制面「客户端版本」头 `dumate-version`。
///
/// 2026-12-20 起上游给 `POST /api/dumate/points/loginBonus` 加了版本闸门：
/// 不带这个头（或值不在白名单区间内）一律回业务码 410105
/// 「您当前版本无法参加此活动，请更新成最新版本」。
/// 实测白名单区间为 **[1.0.98, 1.0.103]**（1.0.95 / 1.0.104 均 410105）。
/// 同时 `X-Dumate-Client-Type` 不能是 `web`（desktop 或省略均可通过）。
/// 取区间内稳定值 1.0.103，避免贴边失效。
pub const CLIENT_VERSION: &str = "1.0.103";

/// gateway token 的本地缓存时长。
///
/// 服务端给约 14 小时，参考实现每小时主动换一次 —— 这里沿用 1 小时：
/// 换 token 只是一次便宜的 GET，而 token 失效表现为整轮对话 401，
/// 宁可多换几次。
const TOKEN_TTL_MS: i64 = 60 * 60 * 1000;

/// 账号凭据 + 缓存的 gateway token。
#[derive(Clone, Debug, Default)]
pub struct Credentials {
    /// 原始 Cookie 串（`a=b; c=d`）。
    pub cookie: String,
    /// 百度账号 id（`bceAccountId`），用于去重。
    pub uid: String,
    /// 显示名。
    pub name: String,
    /// 缓存的 gateway token（空 = 还没换过）。
    pub token: String,
    /// token 到期时刻（毫秒）。
    pub token_expires: i64,
}

impl Credentials {
    pub fn from_secret(secret: &Value) -> Result<Self, GatewayError> {
        let cookie = secret
            .get("cookie")
            .and_then(Value::as_str)
            .map(str::trim)
            .unwrap_or("")
            .to_string();
        if cookie.is_empty() {
            return Err(GatewayError::with_status(
                401,
                "百度搭子账号缺少 Cookie，请重新粘贴",
            ));
        }
        Ok(Self {
            cookie,
            uid: text(secret, "uid"),
            name: text(secret, "name"),
            token: text(secret, "gatewayToken"),
            token_expires: secret
                .get("gatewayExpiresAt")
                .and_then(Value::as_i64)
                .unwrap_or(0),
        })
    }

    pub fn to_secret(&self) -> Value {
        json!({
            "cookie": self.cookie,
            "uid": self.uid,
            "name": self.name,
            "gatewayToken": self.token,
            "gatewayExpiresAt": self.token_expires,
        })
    }

    pub fn to_public(&self) -> Value {
        json!({
            "name": if self.name.is_empty() { "百度搭子" } else { self.name.as_str() },
            "detail": if self.uid.is_empty() { String::new() } else { format!("uid {}", self.uid) },
        })
    }

    pub fn identity(&self) -> String {
        if !self.uid.is_empty() {
            return format!("dumate-{}", self.uid);
        }
        format!("dumate-cookie-{}", crate::flight::fingerprint(&self.cookie))
    }

    /// token 还在有效期内（留 5 分钟余量）。
    pub fn token_fresh(&self) -> bool {
        !self.token.is_empty() && self.token_expires > now_ms() + 5 * 60 * 1000
    }
}

fn text(value: &Value, key: &str) -> String {
    value
        .get(key)
        .and_then(Value::as_str)
        .map(str::trim)
        .unwrap_or("")
        .to_string()
}

/// 宽松解析：JSON 形态与 Cookie 串形态都认，**不做字段名判定**。
///
/// ── 为什么不用 `parse_cookie` 的字段表 ─────────────────────────
/// 字段名会变。壳认 `bce-long-term-sessionid`，参考实现认 `bce-sessionid`，
/// 百度改版就可能再换一个。**拿一份必然过时的名单挡在接口前面** = 把
/// 「登录成功」变成「缺少某个字段」—— 之前就是这么错的。
///
/// 真正能定论的是接口：`validate()` 打 `/api/dumate/user/info`，
/// 百度认不认这张 Cookie 它说了算。所以这里只做最基础的形状检查：
/// 能解析出至少一个 `name=value` 就放行。
pub fn parse_cookie_loose(input: &str) -> Result<String, String> {
    let trimmed = input.trim();
    if trimmed.is_empty() {
        return Err("没有收到 Cookie".to_string());
    }
    // JSON 形态（桌面壳自动捕获）
    if trimmed.starts_with('{') {
        return cookie_from_json(trimmed);
    }
    // 回调地址形态：**这一家没有 URL 回调**，收到 URL 说明走错了路
    // （历史上壳把百度 postlogin 的跳转当回调提交过，见 §113）。
    // 直接说清楚，别让它掉进「Cookie 已失效」的误导性报错里。
    if trimmed.starts_with("http://") || trimmed.starts_with("https://") {
        return Err(
            "收到的是回调地址而不是 Cookie：百度搭子不用回调地址换取登录态，请用「内置窗口」登录（会自动读取），或手动粘贴 Cookie 整行"
                .to_string(),
        );
    }
    // Cookie 串形态（用户手动粘贴）
    let body = trimmed
        .strip_prefix("Cookie:")
        .or_else(|| trimmed.strip_prefix("cookie:"))
        .unwrap_or(trimmed)
        .trim();
    let normalized = body
        .split(';')
        .map(str::trim)
        .filter(|part| part.contains('='))
        .collect::<Vec<_>>()
        .join("; ");
    if normalized.is_empty() {
        return Err(
            "没解析出 Cookie：请粘贴 `name=value; name2=value2` 形式，或用内置窗口登录（会自动读取）"
                .to_string(),
        );
    }
    Ok(normalized)
}

/// 把桌面壳的 cookie JSON 摊成 `name=value; …`。
fn cookie_from_json(raw: &str) -> Result<String, String> {
    let parsed: Value =
        serde_json::from_str(raw).map_err(|_| "登录回调不是合法 JSON".to_string())?;
    let list = parsed
        .get("cookies")
        .and_then(Value::as_array)
        .ok_or_else(|| "登录回调里没有 cookies 数组".to_string())?;
    let mut parts: Vec<String> = Vec::new();
    for item in list {
        let name = item.get("name").and_then(Value::as_str).unwrap_or("").trim();
        if name.is_empty() {
            continue;
        }
        let value = item
            .get("value")
            .map(|value| match value {
                Value::String(text) => text.clone(),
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

/// csrftoken 取自 `bce-user-info` Cookie（去引号）。签到 POST 要它。
fn csrf_of(cookie: &str) -> String {
    for part in cookie.split(';') {
        let item = part.trim();
        if let Some((key, value)) = item.split_once('=') {
            if key.trim() == "bce-user-info" {
                return value
                    .trim()
                    .trim_matches('"')
                    .trim_matches('\'')
                    .to_string();
            }
        }
    }
    String::new()
}

fn headers(cookie: &str) -> Vec<(String, String)> {
    vec![
        ("Cookie".to_string(), cookie.to_string()),
        ("User-Agent".to_string(), UA.to_string()),
        ("Accept".to_string(), "application/json".to_string()),
        ("Referer".to_string(), format!("{CONSOLE_BASE}/")),
        // 签到接口的版本闸门（见 `CLIENT_VERSION` 注释）：不带即 410105。
        // `desktop` 而非 `web`：web 恒 410105，desktop/省略均可通过。
        ("dumate-version".to_string(), CLIENT_VERSION.to_string()),
        ("X-Dumate-Client-Type".to_string(), "desktop".to_string()),
    ]
}

/// 控制面 GET → `result`。
pub async fn console_get(cookie: &str, path: &str) -> Result<Value, GatewayError> {
    let client = control_client(None, "direct");
    let url = format!("{CONSOLE_BASE}{path}");
    let (status, payload) = get_json(&client, &url, &headers(cookie))
        .await
        .map_err(|message| GatewayError::with_status(502, message))?;
    unwrap_envelope(status, &payload)
}

/// 控制面 POST（带 csrftoken 与 XHR 头）→ `result`。
pub async fn console_post(cookie: &str, path: &str) -> Result<Value, GatewayError> {
    let client = control_client(None, "direct");
    let url = format!("{CONSOLE_BASE}{path}");
    let mut list = headers(cookie);
    list.push((
        "Content-Type".to_string(),
        "application/json".to_string(),
    ));
    list.push(("X-Requested-With".to_string(), "XMLHttpRequest".to_string()));
    list.push(("Origin".to_string(), CONSOLE_BASE.to_string()));
    let csrf = csrf_of(cookie);
    if !csrf.is_empty() {
        list.push(("csrftoken".to_string(), csrf));
    }
    let (status, payload) = post_json(&client, &url, &list, &json!({}))
        .await
        .map_err(|message| GatewayError::with_status(502, message))?;
    unwrap_envelope(status, &payload)
}

/// 解开 `{code, success, result}`；会话失效统一报 401。
fn unwrap_envelope(status: u16, payload: &Value) -> Result<Value, GatewayError> {
    // 302 到登录页时拿到的是 HTML，`get_json` 会解析成 Null
    if payload.is_null() || !payload.is_object() {
        return Err(GatewayError::with_status(
            401,
            "百度搭子返回了登录页而不是数据：Cookie 已失效，请重新复制",
        ));
    }
    if status == 401 || status == 403 || (300..400).contains(&status) {
        return Err(GatewayError::with_status(
            401,
            format!("百度搭子返回 {status}：登录态已失效，请重新复制 Cookie"),
        ));
    }
    if !(200..300).contains(&status) {
        let detail = payload
            .get("message")
            .and_then(Value::as_str)
            .unwrap_or("上游没有给出原因");
        return Err(GatewayError::with_status(
            status as i32,
            format!("百度搭子返回 {status}：{detail}"),
        ));
    }
    let code = payload.get("code").and_then(Value::as_i64).unwrap_or(0);
    let success = payload
        .get("success")
        .and_then(Value::as_bool)
        .unwrap_or(true);
    if code != 0 || !success {
        let detail = payload
            .get("message")
            .or_else(|| payload.get("msg"))
            .and_then(Value::as_str)
            .unwrap_or("业务码非 0");
        return Err(GatewayError::with_status(
            502,
            format!("百度搭子返回错误（code={code}）：{detail}"),
        ));
    }
    Ok(payload.get("result").cloned().unwrap_or(Value::Null))
}

/// 用 Cookie 换 gateway token。
async fn exchange_token(cookie: &str) -> Result<(String, i64), GatewayError> {
    let result = console_get(cookie, TOKEN_PATH).await?;
    let token = result
        .get("token")
        .and_then(Value::as_str)
        .map(str::trim)
        .unwrap_or("")
        .to_string();
    if token.is_empty() {
        return Err(GatewayError::with_status(
            502,
            "百度搭子没有返回 gateway token",
        ));
    }
    Ok((token, now_ms() + TOKEN_TTL_MS))
}

/// 取一个现在能用的 gateway token（必要时交换并回写账号）。
pub async fn ensure_gateway_token(
    ctx: &PluginCtx,
    account: &str,
) -> Result<Credentials, GatewayError> {
    let (_, secret) = crate::store::secret(ctx, super::ID, account).await?;
    let mut credentials = Credentials::from_secret(&secret)?;
    if credentials.token_fresh() {
        return Ok(credentials);
    }
    let (token, expires) = exchange_token(&credentials.cookie).await?;
    credentials.token = token;
    credentials.token_expires = expires;
    let next = credentials.to_secret();
    // 比较再写：另一个刷新可能已经落盘，失败不算错（下次重读即可）
    let _ = crate::store::save(ctx, account, &secret, &next).await;
    Ok(credentials)
}

/// 强刷：无视本地缓存，无条件重换一次并回写。
pub async fn force_refresh(ctx: &PluginCtx, account: &str) -> Result<Credentials, GatewayError> {
    let (_, secret) = crate::store::secret(ctx, super::ID, account).await?;
    let mut credentials = Credentials::from_secret(&secret)?;
    let (token, expires) = exchange_token(&credentials.cookie).await?;
    credentials.token = token;
    credentials.token_expires = expires;
    let next = credentials.to_secret();
    let _ = crate::store::save(ctx, account, &secret, &next).await;
    Ok(credentials)
}

/// 用 `user/info` 校验 Cookie 并取回账号信息。
pub async fn validate(cookie: &str) -> Result<Credentials, GatewayError> {
    let info = console_get(cookie, USER_PATH).await?;
    let uid = info
        .get("bceAccountId")
        .map(|value| match value {
            Value::String(text) => text.trim().to_string(),
            Value::Number(number) => number.to_string(),
            _ => String::new(),
        })
        .unwrap_or_default();
    let name = info
        .get("displayName")
        .and_then(Value::as_str)
        .map(str::trim)
        .unwrap_or("")
        .to_string();
    if uid.is_empty() {
        return Err(GatewayError::with_status(
            401,
            "百度搭子没有返回账号 id（bceAccountId）：请确认粘贴的是登录后的 Cookie",
        ));
    }
    Ok(Credentials {
        cookie: cookie.to_string(),
        uid,
        name,
        token: String::new(),
        token_expires: 0,
    })
}

/// 对话请求头（只带 token，绝不带 Cookie）。
pub fn chat_headers(token: &str) -> Vec<(String, String)> {
    vec![
        ("Content-Type".to_string(), "application/json".to_string()),
        ("Authorization".to_string(), format!("Bearer {token}")),
        ("User-Agent".to_string(), UA.to_string()),
        ("Accept".to_string(), "text/event-stream".to_string()),
    ]
}

/// 一份用于 `normalize_account` 的公开视图。
pub fn normalized(credentials: Credentials) -> proto::NormalizedAccount {
    proto::NormalizedAccount {
        secret: credentials.to_secret(),
        public: credentials.to_public(),
        identity: credentials.identity(),
        desktop: false,
    }
}
