//! 百度搭子（DuMate，`qianfan-desktop-app` 的云端模型额度）：**全量接入**。
//!
//! ── 这家是什么 ──────────────────────────────────────────────
//! 百度出的桌面 Agent「搭子」，模型走 `dumate-svc.baidu.com` 的
//! **OpenAI 兼容**网关，按个人积分计费。它没有 API Key：
//!
//! ```text
//!   Cookie（BDUSS / STOKEN / bce-sessionid） → console.bce.baidu.com
//!        └─ GET /api/dumate/app/token/get → gateway token（Bearer，约 14h）
//!             └─ POST dumate-svc.baidu.com/gateway/apis/v1/chat/completions
//! ```
//!
//! ── 能力位 ──────────────────────────────────────────────────
//! ```text
//!   chat            true   上游就是 OpenAI chat/completions，网关直接发流
//!   stateful        false
//!   refresh         true   token 到期重换；Cookie 失效报 401 让用户重登
//!   model_refresh   false  gateway 没有 /models，清单固定 2 个路由入口
//!   usage           true   points/quota_overview（总/已用/赠送包到期）
//!   checkin         true   points/loginBonusInfo + loginBonus
//!   claims          false
//!   web_login       false  只有 Cookie（百度登录页风控，不在插件里做）
//!   env_credentials false
//! ```
//!
//! ── 账号形态 ────────────────────────────────────────────────
//! `secret` = `{cookie, uid, name, gatewayToken, gatewayExpiresAt}`
//!
//! `gatewayToken` 落盘是**故意的**：它是 Cookie 换来的短期票据，缓存一小时能
//! 省掉每次对话前的一次往返；过期了自动重换。真正的长期凭据只有 `cookie`，
//! 它只发往 `console.bce.baidu.com`，**绝不**随对话请求出去。
//!
//! ── 登录方式 ────────────────────────────────────────────────
//! 只有「粘贴 Cookie」一条：桌面端登录态复用要在网关进程里做 DPAPI/AES-GCM
//! 解密客户端 `auth.json`，属于宿主能力；浏览器自动登录要开调试端口。这两条
//! 都不该塞进 provider。用户从 DevTools 的 Network 面板复制 Cookie 整行即可
//! （关键字段 `bce-sessionid` 是 httpOnly，`document.cookie` 拿不到）。
//!
//! ── 硬约束 ──────────────────────────────────────────────────
//! release 是 `panic=abort`：本文件零 unwrap/expect/panic。

pub mod accounts;
pub mod chat;
pub mod checkin;
pub mod desktop;
pub mod desktop_login;
pub mod models;
pub mod usage;

use agent2api_provider_protocol as proto;
use agent2api_provider_sdk::{PluginCtx, Provider, ProviderMeta, SendFuture};
use serde_json::Value;

/// provider id（`pack.json` 里必须写同一个）。
pub const ID: &str = "dumate";

/// 界面上的名字。
pub const LABEL: &str = "百度搭子";

pub struct DumateProvider;

impl Provider for DumateProvider {
    fn meta(&self) -> ProviderMeta {
        ProviderMeta::new(ID, LABEL)
            .with_capabilities(proto::Capabilities {
                // 上游是标准 OpenAI chat/completions，网关自己发流与翻译
                chat: true,
                stateful: false,
                refresh: true,
                // 没有 /models 端点，清单固定（见 models.rs）
                model_refresh: false,
                usage: true,
                checkin: true,
                claims: false,
                web_login: false,
                sse_model_rewrite: false,
                sse_strip_newline_chunks: false,
                anonymous_default_session: false,
                system_proxy_when_unset: false,
                refresh_uses_account: true,
                supports_default_model: false,
                env_credentials: false,
            })
            .with_login(vec![proto::LoginMethod::Token {
                label: "Cookie".to_string(),
                placeholder:
                    "粘贴 console.bce.baidu.com 请求头里的 Cookie 整行（需含 bce-sessionid）"
                        .to_string(),
                extra_fields: Vec::new(),
            }])
            .with_models(models::list())
            .with_checkin(proto::CheckinInfo {
                description: Some(
                    "领取每日登录积分（loginBonusInfo → loginBonus，按前后积分差计额）".to_string(),
                ),
                modes: vec![proto::CheckinMode::Checkin],
                daily: true,
                ..Default::default()
            })
            .with_account_features(proto::AccountFeatures {
                usage: true,
                // `credit_detail` —— `query_usage` 出 `credits[]`（逐笔积分包：
                //   来源名 / 面额 / 已用 / 剩余 / 到期时刻），界面据此画明细列表。
                // `credit_expiry` —— 每笔的 `expireDate`（秒）乘 1000 写成
                //   `credits[].expireAt`（毫秒），「有效期」列才有值可读。
                //
                //   口径：**只放会真正到期的批次**。上游用 `4102415940`
                //   （2099-12-31 23:59）当「长期有效」的哨兵值，那笔不进
                //   `credits[]` —— 否则「有效期」列会显示「还有 26000 多天」，
                //   还会挤掉真正快到期的那笔（该列的取法是「最先到期的有效批次」）。
                //   余额照样计入顶层 `available` / `total`，只是不参与到期展示。
                credit_detail: true,
                credit_expiry: true,
                ..Default::default()
            })
    }

    // ── 转发 ──────────────────────────────────────────────────

    fn build_chat<'a>(
        &'a self,
        ctx: &'a PluginCtx,
        req: proto::ChatRequest,
    ) -> SendFuture<'a, agent2api_provider_sdk::ChatPlan> {
        Box::pin(async move {
            if req.account.trim().is_empty() {
                return Err("百度搭子转发需要指定账号（请求没有携带 account）".to_string());
            }
            let credentials = accounts::ensure_gateway_token(ctx, &req.account)
                .await
                .map_err(|error| error.message)?;
            chat::build(&credentials.token, &req.body).map_err(|error| error.message)
        })
    }

    /// 401 = token / Cookie 失效 → `TokenExpired`（刷新后同号重试一次）；
    /// 429 = 积分/频率受限，冷却换号；400 命中审核不罚账号；
    /// **403 不能一律当登录失效**——实测 `model_access_denied`（「无权访问」）
    /// 是「这个账号没权限用这个模型」，令牌本身有效。若落进 `TokenExpired`，
    /// 网关会把它当「登录失效」刷新凭证并在原账号重试一次（刷新完仍是 403）。
    /// 这类 403 应归 `Fatal` 原样透传 —— 与 officeace 的 `81004`（这个模型
    /// 没权限）同一条处置。
    fn classify(&self, status: u16, body: &Value) -> proto::ErrorClass {
        let raw = body
            .pointer("/error/message")
            .and_then(Value::as_str)
            .or_else(|| body.get("message").and_then(Value::as_str))
            .map(str::trim)
            .filter(|text| !text.is_empty())
            .unwrap_or("上游错误")
            .to_string();
        let message = format!("上游返回 {status}: {raw}");
        match status {
            401 => proto::ErrorClass::TokenExpired { message },
            403 => proto::ErrorClass::Fatal {
                status,
                message,
                upstream_code: None,
            },
            429 => proto::ErrorClass::QuotaLimited {
                reset_at: None,
                message,
                upstream_code: None,
                status,
            },
            400 if raw.contains("审核") || raw.contains("敏感") || raw.contains("违规") => {
                proto::ErrorClass::ContentBlocked {
                    status,
                    message,
                    upstream_code: None,
                }
            }
            _ => proto::ErrorClass::Fatal {
                status,
                message,
                upstream_code: None,
            },
        }
    }

    // ── 余额 ──────────────────────────────────────────────────

    fn usage<'a>(
        &'a self,
        ctx: &'a PluginCtx,
        account: &'a str,
    ) -> SendFuture<'a, proto::UsageReport> {
        Box::pin(async move {
            usage::query_usage(ctx, account)
                .await
                .map_err(|error| error.message)
        })
    }

    // ── 签到 ──────────────────────────────────────────────────

    fn checkin<'a>(
        &'a self,
        ctx: &'a PluginCtx,
        account: &'a str,
    ) -> SendFuture<'a, proto::CheckinReport> {
        Box::pin(async move {
            checkin::run(ctx, account)
                .await
                .map_err(|error| error.message)
        })
    }

    // ── 凭证 ──────────────────────────────────────────────────

    fn ensure_token<'a>(&'a self, ctx: &'a PluginCtx, account: &'a str) -> SendFuture<'a, String> {
        Box::pin(async move {
            let credentials = accounts::ensure_gateway_token(ctx, account)
                .await
                .map_err(|error| error.message)?;
            Ok(credentials.token)
        })
    }

    /// 强刷：丢掉本地缓存，无条件重换一次。
    fn refresh_token<'a>(
        &'a self,
        ctx: &'a PluginCtx,
        account: &'a str,
    ) -> SendFuture<'a, String> {
        Box::pin(async move {
            let fresh = accounts::force_refresh(ctx, account)
                .await
                .map_err(|error| error.message)?;
            Ok(fresh.token)
        })
    }

    /// gateway token 自带到期时刻，能算出来就不该返回 false。
    fn token_expiring<'a>(
        &'a self,
        ctx: &'a PluginCtx,
        account: &'a str,
    ) -> SendFuture<'a, bool> {
        Box::pin(async move {
            let Ok((_, secret)) = crate::store::secret(ctx, ID, account).await else {
                return Ok(false);
            };
            let Ok(credentials) = accounts::Credentials::from_secret(&secret) else {
                return Ok(false);
            };
            if credentials.token.is_empty() {
                return Ok(true);
            }
            Ok(!credentials.token_fresh())
        })
    }

    // ── 账号 ──────────────────────────────────────────────────

    fn normalize_account<'a>(
        &'a self,
        _ctx: &'a PluginCtx,
        input: proto::NormalizeInput,
    ) -> SendFuture<'a, proto::NormalizedAccount> {
        Box::pin(async move {
            let text = match &input.source {
                proto::NormalizeSource::Manual { payload } => {
                    // 动态登录方式（methodIndex + inputs）把 prompt 值包在
                    // `inputs` 里；旧入口直接把字段放在顶层。**两种都要认** ——
                    // 只认顶层的话，界面上填了表单却说「没找到 Cookie」。
                    let fields = payload
                        .get("inputs")
                        .filter(|value| value.is_object())
                        .unwrap_or(&payload);
                    ["cookie", "Cookie", "token"]
                        .iter()
                        .find_map(|key| fields.get(*key).and_then(Value::as_str))
                        .unwrap_or("")
                        .to_string()
                }
                proto::NormalizeSource::FileText { content, .. } => content.clone(),
                proto::NormalizeSource::FileBase64 { .. } => {
                    return Err("百度搭子只接受文本 Cookie，不支持二进制文件导入".to_string())
                }
                proto::NormalizeSource::Desktop => {
                    // 本机百度搭子客户端的登录态（只读复用）
                    let login = desktop::read().await.map_err(|error| error.message)?;
                    return Ok(accounts::normalized(accounts::Credentials {
                        cookie: login.cookie,
                        uid: login.account_id,
                        name: login.name,
                        token: String::new(),
                        token_expires: 0,
                    }));
                }
            };
            // 宽松解析 + 接口判定：字段名会变，接口说了算（见 `parse_cookie_loose`）。
            let cookie = accounts::parse_cookie_loose(&text)?;
            let credentials = accounts::validate(&cookie)
                .await
                .map_err(|error| error.message)?;
            Ok(accounts::normalized(credentials))
        })
    }

    // ── 登录 ──────────────────────────────────────────────────

    /// 本机桌面端登录态（`methodIndex 0`）：读一次 auth.json，账号走 poll 取回。
    fn login_start<'a>(
        &'a self,
        _ctx: &'a PluginCtx,
        method: &'a str,
        payload: &'a Value,
    ) -> SendFuture<'a, proto::LoginStart> {
        Box::pin(async move {
            let index = payload
                .get("methodIndex")
                .and_then(Value::as_u64)
                .unwrap_or(0);
            if method == "desktop" || index == 0 {
                return desktop_login::start().await;
            }
            if method == "browser" || index == 1 {
                return desktop_login::start_browser().await;
            }
            Err("百度搭子的登录方式：0 = 本机桌面端登录态，1 = 百度账号浏览器登录；粘贴 Cookie 请用「添加账号」表单".to_string())
        })
    }

    /// 用户把 Cookie 回填回来（`callbackInput: "code"` 的手动回调）。
    fn login_callback<'a>(
        &'a self,
        _ctx: &'a PluginCtx,
        callback: proto::LoginCallback,
    ) -> SendFuture<'a, proto::LoginPoll> {
        Box::pin(async move { desktop_login::callback(&callback.code).await })
    }

    fn login_poll<'a>(&'a self, _ctx: &'a PluginCtx, flow: &'a str) -> SendFuture<'a, proto::LoginPoll> {
        Box::pin(async move { Ok(desktop_login::poll(flow)) })
    }

    fn login_cancel<'a>(&'a self, _ctx: &'a PluginCtx, flow: &'a str) -> SendFuture<'a, ()> {
        Box::pin(async move { desktop_login::cancel(flow); Ok(()) })
    }

    // ── 管理动作 ──────────────────────────────────────────────

    /// 网关添加账号时先问 `auth.methods`。
    ///
    /// ── 不实现会怎样 ────────────────────────────────────────────
    /// 这家申报了 `dynamic_login`，网关就走动态登录那条路；`auth.methods`
    /// 没实现时返回 501，界面上就是「无法读取登录方式」。声明了
    /// `LoginMethod::Token` 不等于能登录 —— **两条路各走各的**：
    /// `meta().login` 只用于展示，真正驱动表单的是这个动作。
    fn admin_action<'a>(
        &'a self,
        _ctx: &'a PluginCtx,
        _account: &'a str,
        action: &'a str,
        _payload: &'a Value,
    ) -> SendFuture<'a, Value> {
        Box::pin(async move {
            match action {
                "auth.methods" => Ok(login_methods()),
                _ => Err(agent2api_provider_sdk::unsupported(
                    "百度搭子不支持该管理动作",
                )),
            }
        })
    }

    fn account_identity(&self, secret: &Value) -> Result<String, String> {
        accounts::Credentials::from_secret(secret)
            .map(|credentials| credentials.identity())
            .map_err(|error| error.message)
    }
}

/// 「添加账号」页的三种登录方式。
///
/// 与参考实现（magpie-dumate）对齐：
///
/// | 方式 | kind | 走哪条通道 |
/// |---|---|---|
/// | 桌面端登录态（本机 auth.json，只读复用） | `desktop` | 前端发 `importDesktop:true` → `NormalizeSource::Desktop` |
/// | 浏览器登录（无需安装百度搭子） | `oauth` | 打开登录页 → 用户贴 Cookie |
/// | 手动粘贴 Cookie 字符串 | `api` | 表单提交 → `NormalizeSource::Manual` |
///
/// ── 为什么「浏览器登录」也是贴 Cookie ────────────────────────
/// 关键 Cookie（`bce-sessionid`）是 httpOnly，`document.cookie` 拿不到；
/// 插件进程又开不了带调试端口的浏览器去自动抓。所以这一路的实际动作是
/// 「打开登录页 → 用户在 DevTools 里复制 Cookie 整行」。提示里把步骤写全，
/// 别让用户以为插件会自动读。
///
/// ── 两种打开方式都要能用（**别申报 `embeddedOnly`**）─────────
/// 桌面壳里有一条按 provider id 硬编码的限制：
///
/// ```text
/// let capture_dumate = provider == "dumate";   // 只认 "dumate" 这一个 id
/// if capture_dumate && mode == "external" { return Err(…); }
/// ```
///
/// 它只对 id 恰好是 `"dumate"` 的**原生 provider** 生效（脚本插件的 id 是
/// `dumate-magpie`，走不到这条）。这条限制的存在理由是：内置窗口里壳会自己
/// 读 cookie store 并自动回填，系统浏览器在进程外读不到。
///
/// 但**系统浏览器这条路本来就有意义**：用户在自己常用的浏览器里登录，
/// 再从 DevTools 复制 Cookie 贴回来 —— 这正是 `manualCallback` 支持的形态。
/// 申报 `embeddedOnly` 会把这条路堵死（前端强制 `mode = "embedded"`），
/// 等于比参考实现少一种用法。所以**不申报**：
///   - 内置窗口 → 壳自动捕获（提交的是 `{"cookies":[…]}` JSON）
///   - 系统浏览器 → 用户贴 `name=value; …` 串
/// 两条都由 `callback()` 认，见 `desktop_login.rs`。
///
/// 注意：`json!` 宏里**不能写注释** —— 宏内的 `//` 会被当成 JSON 内容，
/// 编译期直接报错。说明一律写在这个函数文档里。
fn login_methods() -> Value {
    serde_json::json!({ "methods": [
        {
            "methodIndex": 0,
            "type": "oauth",
            "label": "百度搭子桌面端登录态（本机 auth.json，只读复用）",
            "instructions": "直接复用本机百度搭子客户端的登录态（读取 auth.json + .cookie-key，只读，不写任何文件）。请先安装并登录百度搭子。",
            "prompts": [],
            "localOnly": true,
            "manualCallback": false,
            "callbackInput": "url",
            "browserMode": "none",
        },
        {
            "methodIndex": 1,
            "type": "oauth",
            "label": "百度账号浏览器登录（无需安装百度搭子）",
            "instructions": "1. 点上方按钮打开百度登录页，登录百度账号（登录成功后会跳到 console.bce.baidu.com）。\n2. 在 console.bce.baidu.com 页面按 F12 打开 DevTools → Network（网络）面板，刷新页面，点第一个请求。\n3. 在 Request Headers（请求标头）里找到 Cookie 一行，右键 → Copy value（复制值），把整段粘贴到下方。\n（不要用 document.cookie：关键登录 Cookie 是 httpOnly，控制台拿不到）",
            "prompts": [],
            "localOnly": false,
            "manualCallback": true,
            "callbackInput": "code",
        },
        {
            "methodIndex": 2,
            "type": "api",
            "label": "手动粘贴 Cookie 字符串",
            "instructions": "粘贴完整的 Cookie 字符串（name=value; name2=value2 格式，需包含 bce-sessionid，来自 console.bce.baidu.com 的请求头）。",
            "prompts": [
                {
                    "key": "cookie",
                    "type": "text",
                    "label": "Cookie 字符串",
                    "placeholder": "BDUSS=…; STOKEN=…; bce-sessionid=…",
                    "secret": true,
                    "optional": false,
                },
            ],
            "localOnly": false,
            "manualCallback": false,
            "callbackInput": "url",
        },
    ] })
}
