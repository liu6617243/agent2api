//! 小浣熊：OpenAI 对话、图片生成/编辑、目录、积分与登录奖励。
//!
//! 官方 1.1.5 同时接受旧 JWT 与 IAM；后者没有 refresh grant。账号标识
//! 仍取 user_info 的平台 ID，不能把 IAM subject 当成旧数字账号 ID。
//! 对话消息原样保留，只按官方模型家族翻译思考字段；组织身份来自账号凭证。
//! 桌面登录态实时读盘，刷新只比较再写，不覆盖客户端刚换入的凭证。

mod account_view;
pub mod balance;
mod client_identity;
mod conversation;
pub mod credentials;
mod desktop;
mod fallback;
mod headers;
mod iam;
mod image_generation;
mod image_size;
pub mod jwt;
pub mod models;
pub mod oauth;
pub mod onboarding;
mod reasoning;
mod refresh_api;
mod upstream_errors;

use agent2api_provider_protocol as proto;
use agent2api_provider_sdk::{ChatPlan, PluginCtx, Provider, ProviderMeta, SendFuture};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};

use crate::errors::GatewayError;

/// provider id（落盘契约，不能改）。
pub const ID: &str = "raccoon";

/// 默认 LLM 网关地址（源实现 `DEFAULT_LLM_BASE_URL`）
///
/// ⚠️ 必须带 `www.`（上游 issue #84 / commit 83b8c28066）：裸域
/// `xiaohuanxiong.com` 在部分网络环境下会命中火山引擎 WAF 直接 403，
/// 余额、模型目录、签到与每日积分领取一起不可用。
const DEFAULT_LLM_BASE_URL: &str = "https://www.xiaohuanxiong.com/api/web/llm/v2";

/// 默认鉴权 API 前缀（源实现 `DEFAULT_AUTH_ORIGIN` + `DEFAULT_AUTH_API_PREFIX`）
///
/// 同上：与上游 `endpoints::ORIGIN` 一致用 `www.` 域名。
const DEFAULT_AUTH_ORIGIN: &str = "https://www.xiaohuanxiong.com";
const DEFAULT_AUTH_API_PREFIX: &str = "/api/web/auth/v1";

/// 小浣熊适配器。

// ── 本地补丁（非上游）：小浣熊并发准入档位 ────────────────────────
//
// 上游 LLM 网关按 **`X-RACCOON-Session-ID` 是否存在**给并发准入档位：
// 不带这个头 → 同时最多 **5** 个在飞请求；带上 → **10** 个。
// 实测：8 并发下，不带时稳定「5 过 / 3 拒」，带上时 8/8 全过；12 并发下带上
// 时正好 10 过 / 2 拒。值本身**不做校验**（任意串都生效），它是分档标记而不是凭据。
//
// 反例（都实测过，**不要加**）：`x-client-name` / `x-client-platform` /
// `x-client-version` / `x-client-os-version` / `x-client-channel` 以及
// `X-Stainless-*` 那一整套，对档位毫无作用；加进来只会让每个请求多背十几个头。
// 且这些头**换不来风控豁免**：账号进惩罚窗口后，带完整官方头单发同样 429。
//
// 与上游 `headers.rs` 的分工：那边补的是「桌面端身份 / 组织 / 请求 id」，
// 这边补的是「并发档位」。两者字段不重名，可同时存在。

/// 首条 user 消息的纯文本（标题与会话种子都用它）。
///
/// 多段内容只拼 text 段：标题用不到图，把 base64 塞进头里只会撑爆长度。
fn first_user_text(body: &Value) -> Option<String> {
    let messages = body.get("messages")?.as_array()?;
    messages.iter().find_map(|message| {
        if message.get("role").and_then(Value::as_str) != Some("user") {
            return None;
        }
        let text = match message.get("content")? {
            Value::String(text) => text.clone(),
            Value::Array(parts) => parts
                .iter()
                .filter(|part| part.get("type").and_then(Value::as_str) == Some("text"))
                .filter_map(|part| part.get("text").and_then(Value::as_str))
                .collect::<Vec<_>>()
                .join(" "),
            _ => return None,
        };
        let trimmed = text.trim();
        if trimmed.is_empty() { None } else { Some(trimmed.to_string()) }
    })
}

/// 会话 ID：同一会话内恒定、跨会话不同，形态按 UUID v4 写。
///
/// 种子取「账号 id + 首条 user 消息」：首条消息在整段会话里不变，多轮之间稳定；
/// 换个会话首条消息不同，不会撞成一个。只按账号派生也生效，但会把用户所有会话
/// 压成一个 —— 官方客户端是一个会话一个 id。
fn session_id_for(account: &str, body: &Value) -> String {
    let seed = first_user_text(body).unwrap_or_default();
    let mut hasher = Sha256::new();
    hasher.update(account.as_bytes());
    hasher.update(b"\x1f");
    hasher.update(seed.as_bytes());
    let digest = hasher.finalize();
    let mut hex = String::with_capacity(32);
    for byte in digest.iter().take(16) {
        hex.push_str(&format!("{byte:02x}"));
    }
    let part = |start: usize, end: usize| hex.get(start..end).unwrap_or("").to_string();
    format!(
        "{}-{}-4{}-a{}-{}",
        part(0, 8), part(8, 12), part(13, 16), part(17, 20), part(20, 32)
    )
}

/// 标题头：官方客户端取首条 user 消息的前 20 个字符。
///
/// HTTP 头值是 latin-1 字节串，中文直接塞进去会让 reqwest 造 `HeaderValue`
/// 失败、整个请求发不出去 —— 非 ASCII 一律百分号编码。
fn header_title(body: &Value) -> String {
    let Some(text) = first_user_text(body) else {
        return "codex".to_string();
    };
    let collapsed = text.split_whitespace().collect::<Vec<_>>().join(" ");
    let mut out = String::new();
    for ch in collapsed.chars().take(20) {
        if ch.is_ascii() && !ch.is_ascii_control() {
            out.push(ch);
        } else {
            let mut buf = [0u8; 4];
            for byte in ch.encode_utf8(&mut buf).as_bytes() {
                out.push_str(&format!("%{byte:02X}"));
            }
        }
    }
    out
}


pub struct RaccoonProvider;

impl Provider for RaccoonProvider {
    fn meta(&self) -> ProviderMeta {
        ProviderMeta::new(ID, "小浣熊")
            .with_capabilities(proto::Capabilities {
                chat: true,
                stateful: false,
                // POST {authBase}/refresh
                refresh: true,
                // GET {llmBase}/model_catalog
                model_refresh: true,
                usage: true,
                checkin: true,
                claims: true,
                // 回调型网页登录（office-raccoon://）
                web_login: true,
                // 上游会把 chunk 里的 model 换成内部名，客户端认自己请求的那个
                sse_model_rewrite: true,
                sse_strip_newline_chunks: false,
                // RACCOON_TOKEN 是脚本/CI 的常规入口
                anonymous_default_session: true,
                system_proxy_when_unset: false,
                refresh_uses_account: true,
                // 小浣熊不认「默认模型」概念（与内置实现同一条结论）
                supports_default_model: false,
                // `RACCOON_TOKEN` 旁路实现存在
                env_credentials: true,
            })
            .with_login(vec![
                proto::LoginMethod::Browser {
                    button: "网页登录".into(),
                    hint: Some("打开小浣熊官方登录页，登录后自动回填账号".into()),
                },
                proto::LoginMethod::Token {
                    label: "登录态 JSON".into(),
                    placeholder: "粘贴 auth.json 的内容，或直接粘贴 accessToken".into(),
                    extra_fields: vec![],
                },
                proto::LoginMethod::Desktop {
                    button: "导入本机登录态".into(),
                    hint: Some("自动识别新版客户端独立目录或 ~/.box-agent/config/auth.json".into()),
                },
            ])
            .with_models(models::raw_list())
            // 账号行：`credit_detail` —— 四个钱包桶（每日积分 / 每月会员积分 /
            // 奖励积分 / 充值积分）各一行：上游只给余额一个数，没有面额 / 已用 /
            // 到期（缺的键不出），明细比读数多的只是「钱在哪个桶里」。
            //   `credit_expiry` —— 调度器按到期日 FIFO 发出去的批次行都带毫秒
            //     `expireAt`（见 balance.rs 的 `grant_packs`），所以「有效期」列
            //     与「积分到期」排序都对它可用。
            //     ⚠️ 这一位**必须申报**：插件申报的特征表会整张覆盖前端静态表
            //     （`providerFeatures` 先读申报），漏了它这一列就退回凭证到期口径，
            //     把小浣熊的 access token 到期（约 7 天）当成「积分有效期」显示 ——
            //     2026-11-06 就是这么报上来的：今天有积分过期，界面却写「8 天后」。
            // 有效期键按两种记录形态都认：插件新落的账号写 `expiresAt`，
            // 升级上来的存量账号由网关旧投影写 `tokenExpiresAt`。
            .with_account_features(proto::AccountFeatures {
                usage: true,
                credit_detail: true,
                credit_expiry: true,
                identifier: vec!["userId".to_string(), "uid".to_string()],
                expiry: vec!["expiresAt".to_string(), "tokenExpiresAt".to_string()],
                ..Default::default()
            })
            .with_checkin(proto::CheckinInfo {
                description: Some("桌面端每日积分链路".to_string()),
                modes: vec![proto::CheckinMode::Checkin],
                onboarding: true,
                ..Default::default()
            })
    }

    fn provider_id(&self) -> String {
        ID.to_string()
    }

    // ── 数据面 ────────────────────────────────────────────────

    /// 对话消息保持原样，仅翻译已确认的模型思考字段。
    fn build_chat<'a>(
        &'a self,
        ctx: &'a PluginCtx,
        req: proto::ChatRequest,
    ) -> SendFuture<'a, ChatPlan> {
        Box::pin(async move {
            let (token, org_code) = request_identity(ctx, &req.account).await?;
            if token.is_empty() {
                return Err(
                    GatewayError::with_status(401, "小浣熊账号缺少 accessToken，无法转发")
                        .into_message(),
                );
            }
            let mut headers: Vec<(String, String)> = vec![
                ("Content-Type".to_string(), "application/json".to_string()),
                ("Accept".to_string(), "application/json".to_string()),
                ("Authorization".to_string(), format!("Bearer {token}")),
            ];
            headers::append_org(&mut headers, &org_code)?;
            headers.extend(client_identity::headers());
            headers.extend(conversation::headers(&req, &token, &org_code));
            headers::append_external(&mut headers);
// 本地补丁：并发准入档位（见上方 first_user_text 段落注释）
            headers.push((
                "X-RACCOON-Session-ID".to_string(),
                session_id_for(&req.account, &req.body),
            ));
            headers.push(("X-RACCOON-Turn-ID".to_string(), crate::ids::uuid_v4()));
            headers.push(("X-RACCOON-Title".to_string(), header_title(&req.body)));
            headers.push(("X-RACCOON-Call-Kind".to_string(), "main".to_string()));
            let mut body = reasoning::normalize(&req.body, &req.wire_model)?;
            if req.stream {
                body["stream"] = json!(true);
                if !body.get("stream_options").is_some_and(Value::is_object) {
                    body["stream_options"] = json!({});
                }
                body["stream_options"]["include_usage"] = json!(true);
            }
            Ok(ChatPlan::chat(
                format!("{}/chat/completions", llm_base_url()),
                headers,
                body,
            ))
        })
    }

    fn chat_policy(&self, _body: &Value) -> Value {
        json!({ "respectModelCooldown": true })
    }

    fn supports_image_generation(&self) -> bool {
        true
    }

    fn supports_image_editing(&self) -> bool {
        true
    }

    fn build_image_edit<'a>(
        &'a self,
        ctx: &'a PluginCtx,
        req: agent2api_provider_sdk::images::ImageRequest,
    ) -> SendFuture<'a, agent2api_provider_sdk::images::ImagePlan> {
        Box::pin(image_generation::build_edit(ctx, req))
    }

    fn build_image<'a>(
        &'a self,
        ctx: &'a PluginCtx,
        req: agent2api_provider_sdk::images::ImageRequest,
    ) -> SendFuture<'a, agent2api_provider_sdk::images::ImagePlan> {
        Box::pin(image_generation::build(ctx, req))
    }

    /// HTTP 与业务错误码共用分类；积分不足轮换账号，认证失败进入凭证恢复。
    fn classify(&self, status: u16, error_body: &Value) -> proto::ErrorClass {
        upstream_errors::classify(status, error_body)
    }

    fn reasoning_patch(&self, level: &str, model: &str, body: &Value) -> proto::ReasoningPatch {
        reasoning::patch(level, model, body)
    }

    fn outbound_reasoning(&self, body: &Value) -> Option<Option<String>> {
        Some(reasoning::outbound(body))
    }

    // ── 凭证 ──────────────────────────────────────────────────

    /// 取可用 access token（临期主动刷新；刷新结果按来源回写）。
    ///
    /// - `account` 非空 → 该账号的凭证（桌面端账号实时读 auth.json）
    /// - `account` 为空 → 环境变量凭证（若配置）→ 桌面端实时登录态
    fn ensure_token<'a>(&'a self, ctx: &'a PluginCtx, account: &'a str) -> SendFuture<'a, String> {
        Box::pin(async move {
            // 环境变量凭证优先于账号列表 —— 仅在**没有指定账号**时才看它
            // （源实现 `resolveCredentials` 的真实优先级是「账号列表 > 环境变量」，
            // 但那条链里的「账号列表」指的是**用户显式选中的账号**）。
            if account.is_empty() {
                if let Some(token) = env_access_token() {
                    if jwt::is_iam_token(&token) {
                        jwt::validate_iam_token(&token).map_err(GatewayError::into_message)?;
                    }
                    return Ok(token);
                }
            }
            let credentials = credentials::snapshot(ctx, account)
                .await
                .map_err(GatewayError::into_message)?;
            let refreshed = credentials::refresh(ctx, &credentials, false)
                .await
                .map_err(GatewayError::into_message)?;
            Ok(refreshed.token)
        })
    }

    /// 401（token 被上游拒绝）后的**强制**刷新：不看临期窗口，直接续期。
    ///
    /// 为什么必须覆盖默认实现：`ensure_token` 只在「临期」时刷新，而 401
    /// 完全可能发生在一个时间上还很新的 token 上（服务端侧失效、账号被顶下线、
    /// refreshToken 轮换）。此时只调 ensure 会拿回同一个被拒的 token。
    fn refresh_token<'a>(&'a self, ctx: &'a PluginCtx, account: &'a str) -> SendFuture<'a, String> {
        Box::pin(async move {
            if account.is_empty() && env_access_token().is_some() {
                // 环境变量凭证是静态的，没有可续期的来源
                return Err(GatewayError::with_status(
                    401,
                    "环境变量凭证（RACCOON_TOKEN）无法续期，请改用账号列表添加账号",
                )
                .into_message());
            }
            let credentials = credentials::snapshot(ctx, account)
                .await
                .map_err(GatewayError::into_message)?;
            let refreshed = credentials::refresh(ctx, &credentials, true)
                .await
                .map_err(GatewayError::into_message)?;
            Ok(refreshed.token)
        })
    }

    /// 临期判定：取该账号的凭证快照，用凭证自己的 `is_expiring()`（5 分钟窗口）
    /// 与 `can_refresh()` 判一次。
    ///
    /// 先确认记录存在：`snapshot` 在记录缺失时会回落到桌面端登录态，而
    /// 「账号已被删除」不该被回答成「需要刷新」（维护任务随后会拿这个不存在的
    /// id 去刷新）。
    fn token_expiring<'a>(&'a self, ctx: &'a PluginCtx, account: &'a str) -> SendFuture<'a, bool> {
        Box::pin(async move {
            if account.is_empty() {
                return Ok(false);
            }
            if crate::store::record(ctx, ID, account).await.is_err() {
                return Ok(false);
            }
            match credentials::snapshot(ctx, account).await {
                Ok(credentials) => Ok(credentials.can_refresh() && credentials.is_expiring()),
                Err(_) => Ok(false),
            }
        })
    }

    // ── 目录 / 余额 / 签到 / 领取 ──────────────────────────────

    fn models<'a>(
        &'a self,
        _ctx: &'a PluginCtx,
        _account: &'a str,
    ) -> SendFuture<'a, proto::ModelList> {
        Box::pin(async { Ok(models::list()) })
    }

    /// 目录需要认证；续期后仍沿用该账号的组织身份，失败保留旧清单。
    fn refresh_models<'a>(
        &'a self,
        ctx: &'a PluginCtx,
        account: &'a str,
        force: bool,
    ) -> SendFuture<'a, proto::RefreshOutcome> {
        Box::pin(async move {
            let (token, org_code) = match request_identity(ctx, account).await {
                Ok(identity) => identity,
                Err(error) => return Ok(proto::RefreshOutcome::failed(error)),
            };
            Ok(models::refresh(&token, &org_code, None, force).await)
        })
    }

    fn quota_sources(&self, report: &Value) -> Vec<Value> {
        crate::quota::sources(&self.meta().id, report)
    }

    fn usage<'a>(&'a self, ctx: &'a PluginCtx, account: &'a str) -> SendFuture<'a, Value> {
        Box::pin(async move {
            balance::query_usage(ctx, account)
                .await
                .map_err(GatewayError::into_message)
        })
    }

    /// 每日签到：`setting_info` 触发发放 + 账单核对今日入账。
    fn checkin<'a>(
        &'a self,
        ctx: &'a PluginCtx,
        account: &'a str,
    ) -> SendFuture<'a, proto::CheckinReport> {
        Box::pin(async move {
            let claim = balance::claim_daily_grant(ctx, account)
                .await
                .map_err(GatewayError::into_control_message)?;
            Ok(checkin_report_of(&claim))
        })
    }

    /// 新手任务：两条一次性首次登录奖励（电脑端 / 手机端）。
    fn claim_status<'a>(
        &'a self,
        ctx: &'a PluginCtx,
        account: &'a str,
        refresh: bool,
    ) -> SendFuture<'a, Value> {
        Box::pin(async move {
            onboarding::get_tasks(ctx, account, refresh)
                .await
                .map_err(GatewayError::into_message)
        })
    }

    fn claim<'a>(
        &'a self,
        ctx: &'a PluginCtx,
        account: &'a str,
        _claim: &'a str,
    ) -> SendFuture<'a, Value> {
        Box::pin(async move {
            onboarding::claim_all(ctx, account)
                .await
                .map_err(GatewayError::into_message)
        })
    }

    // ── 账号 ──────────────────────────────────────────────────

    /// 添加账号：手填 / 文件 / 桌面端导入。
    ///
    /// ── 三种来源的语义差别（与内置版 `api::accounts` 的分支逐条对齐）──
    ///   - `Manual`：payload 里可能是嵌套的 auth.json（`access_token` 那套），
    ///     也可能是用户直接粘的 JWT。两种都认；
    ///   - `FileText`：同上，只是多一个文件名（错误文案里带上）；
    ///   - `Desktop`：**不落凭证** —— 只建一条「指向本机文件」的记录，转发时
    ///     实时读 `~/.box-agent/config/auth.json`（客户端重新登录后下次请求即生效）。
    fn normalize_account<'a>(
        &'a self,
        _ctx: &'a PluginCtx,
        input: proto::NormalizeInput,
    ) -> SendFuture<'a, proto::NormalizedAccount> {
        Box::pin(async move {
            let mut account = normalize(input).map_err(GatewayError::into_message)?;
            let token = if account.desktop {
                credentials::desktop_credentials()
                    .map_err(GatewayError::into_message)?
                    .token
            } else {
                crate::store::pick(&account.secret, &["accessToken"])
            };
            if jwt::is_iam_token(&token) {
                let profile = iam::user_info(&token)
                    .await
                    .map_err(GatewayError::into_message)?;
                let user_id = crate::store::pick(&profile, &["id"]);
                let previous_id = crate::store::pick(&account.secret, &["userId"]);
                let previous_name = crate::store::pick(&account.secret, &["name"]);
                if previous_name == format!("账号 {previous_id}")
                    || account.desktop
                        && previous_name == format!("桌面端登录账号（{previous_id}）")
                {
                    let name = crate::store::pick(&profile, &["name"]);
                    account.secret["name"] = json!(if name.is_empty() {
                        format!("账号 {user_id}")
                    } else {
                        name
                    });
                }
                account.secret["userId"] = json!(user_id);
                if crate::store::pick(&account.secret, &["officeIdentity", "office_identity"])
                    .is_empty()
                {
                    let identity =
                        crate::store::pick(&profile, &["officeIdentity", "office_identity"]);
                    account.secret["officeIdentity"] = json!(if identity.is_empty() {
                        "personal".to_string()
                    } else {
                        identity
                    });
                }
                if !account.desktop {
                    account.identity = format!("user-{user_id}");
                }
                account.public = account_view(&account.secret, "");
            }
            Ok(account)
        })
    }

    fn account_view(&self, secret: &Value) -> Result<Value, String> {
        Ok(account_view(secret, ""))
    }

    // ── 管理动作 ──────────────────────────────────────────────

    /// 网关添加账号时先问 `auth.methods`。
    ///
    /// 插件 provider 的 `dynamic_login()` 恒为真，网关**只**认这个动作；
    /// 不实现就返回 501，界面显示「无法读取登录方式」。`meta().login`
    /// 只用于展示，驱动表单的是这里。
    fn admin_action<'a>(
        &'a self,
        ctx: &'a PluginCtx,
        account: &'a str,
        action: &'a str,
        payload: &'a Value,
    ) -> SendFuture<'a, Value> {
        Box::pin(async move {
            match action {
                // ── 领取验证桥（主包 `claim_verification_action` 的插件端） ──
                //
                // 主包的 `wasm/verification/native.rs` 用 `admin.action` 把三个
                // 动作透下来，判据是这里对 `claim.verification.capabilities`
                // 回 `{accountScoped:true, schema:1}`。回别的形状 = 被当作
                // 「这家不支持」，界面那条「需人工处理」就永远不会变成可操作。
                //
                // `accountScoped:true` 是**声明**：下面的 poll/complete 只认
                // `account` 参数指定的那一个账号，绝不跨账号找任务。
                "claim.verification.capabilities" => Ok(json!({
                    "accountScoped": true,
                    "schema": 1,
                    // 界面据此决定渲染哪种验证控件（目前只有阿里云滑块）
                    "kinds": ["aliyun_slide"],
                })),
                // poll：界面点「去验证」时调这里。语义是「告诉我这次要验证
                // 什么」，而不是「有没有后台任务在跑」—— 小浣熊没有后台任务，
                // 全部动作都由用户手动驱动（用户明确要求不搞无人值守）。
                //
                // 顺带在这里做 prepare：官方顺序就是先登记再弹滑块，放到这一刻
                // 正好对上，且不会像签到阶段那样每天白打一次上游。
                "claim.verification.poll" => balance::prepare_verification(ctx, account)
                    .await
                    .map_err(GatewayError::into_message),
                // complete：用户已经滑完滑块，带着上游给的凭证回来兑积分。
                // payload 形状（界面按 signing 前的 `verification` 字段原样回传）：
                //   { claimToken: "...", captchaParam: "<JSON 字符串>", points?: N }
                "claim.verification.complete" => {
                    let claim_token = payload
                        .get("claimToken")
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .filter(|value| !value.is_empty())
                        .ok_or_else(|| "领取验证缺少 claimToken".to_string())?
                        .to_string();
                    // 前端送来的是「拼好的 JSON 字符串」。也接受直接给对象或
                    // 给 AliyunCaptcha 的原始结果（老界面），在这里统一序列化
                    // 成字符串 —— 上游只认字符串（见 balance::submit_claim）。
                    let captcha_param = match payload.get("captchaParam") {
                        Some(Value::String(text)) if !text.trim().is_empty() => text.clone(),
                        Some(Value::String(_)) | None => {
                            return Err("领取验证缺少 captchaParam".to_string())
                        }
                        Some(value) => value.to_string(),
                    };
                    let claim = balance::complete_daily_claim(
                        ctx,
                        account,
                        &claim_token,
                        &captcha_param,
                    )
                    .await
                    .map_err(GatewayError::into_message)?;
                    Ok(json!({
                        "supported": true,
                        "active": false,
                        "task": Value::Null,
                        // 兑奖结果原样带出，界面据此显示「已领取 +N」或错误文案
                        "result": claim,
                    }))
                }
                "auth.methods" => Ok(serde_json::json!({ "methods": [
        {
            "methodIndex": 0, "type": "oauth", "label": "网页登录",
            "instructions": "打开小浣熊官方登录页，登录后自动回填账号",
            "prompts": [], "localOnly": false, "manualCallback": false, "callbackInput": "url",
        },
        {
            "methodIndex": 1, "type": "api", "label": "登录态 JSON",
            "instructions": "粘贴 auth.json 的内容，或直接粘贴 accessToken",
            "prompts": [
                { "key": "credentials", "type": "text", "label": "登录态 JSON", "placeholder": "登录态 JSON", "secret": true, "optional": false },
            ],
            "localOnly": false, "manualCallback": false, "callbackInput": "url",
        },
                ] })),
                other => Err(agent2api_provider_sdk::unsupported(format!(
                    "raccoon 不支持管理动作「{other}」"
                ))),
            }
        })
    }

    fn account_identity(&self, secret: &Value) -> Result<String, String> {
        Ok(identity_of(secret))
    }

    // ── 登录 ──────────────────────────────────────────────────

    /// 授权地址（两条回调路径：内嵌窗口走 `office-raccoon://`，系统浏览器走回环 HTTP）。
    ///
    /// ── `payload.callbackOrigin` 从哪来 ────────────────────────
    /// 系统浏览器模式下，回调必须落到**网关自己的**回环端口上（理由见
    /// `oauth` 模块头的「两条回调路径」）。这个 origin 由壳侧补：
    /// `src-tauri/src/login.rs` 在 external 模式塞进去，网关
    /// `api::session` 校验成纯 `http://127.0.0.1:<port>` 后透传进 payload，
    /// 插件 host 在缺失时还会用 `loopback_port()` 兜底补一次。
    ///
    /// 拿到它就构造带 `redirect` + `desktop_callback=loopback` 的授权 URL；
    /// 拿不到（内嵌窗口 / 旧壳）就退回纯自定义协议形态 —— 那条路径壳侧靠
    /// 导航拦截接回调，不需要本机端口。
    ///
    /// `external_browser: true` 保持不变：小浣熊授权页在 WebView 里可用，但
    /// 用户本机浏览器里往往**已经登录着**（省一次登录），两条路都留着。
    fn login_start<'a>(
        &'a self,
        _ctx: &'a PluginCtx,
        method: &'a str,
        payload: &'a Value,
    ) -> SendFuture<'a, proto::LoginStart> {
        Box::pin(async move {
            if method != "browser" && !method.is_empty() {
                return Err(format!("小浣熊不支持这种登录方式：{method}"));
            }
            let state = oauth::new_login_state();
            let callback_origin = payload
                .get("callbackOrigin")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|value| !value.is_empty());
            let url = match callback_origin {
                Some(origin) => oauth::build_authorize_url_loopback(&state, origin),
                None => oauth::build_authorize_url(&state),
            };
            Ok(proto::LoginStart {
                flow: state.clone(),
                url,
                instructions: "在打开的页面里完成登录，成功后会自动回到应用".to_string(),
                poll_interval_ms: 0,
                external_browser: true,
                allowed_hosts: vec!["xiaohuanxiong.com".to_string()],
            })
        })
    }

    /// 用回调里的一次性 code 换凭证。
    ///
    /// ── state 校验为什么在这里再做一次 ─────────────────────────
    /// 网关的登录任务已经比对过 state（它记着发起时那一个），但插件这一侧是
    /// **真正拿 code 去换凭证**的地方 —— 多一道校验零成本，而漏掉它的后果是
    /// 「用别人的 code 换来的凭证写进你的账号库」。
    fn login_callback<'a>(
        &'a self,
        _ctx: &'a PluginCtx,
        callback: proto::LoginCallback,
    ) -> SendFuture<'a, proto::LoginPoll> {
        Box::pin(async move {
            // `code` 与 `url` 两种入口给的形态不同：前者是纯 code，后者可能是
            // 整条 `office-raccoon://auth/callback?code=…&state=…`。
            let raw = if callback.url.trim().is_empty() {
                callback.code.clone()
            } else {
                callback.url.clone()
            };
            let code = if raw.contains("code=") {
                match oauth::parse_callback_code(&raw, &callback.flow) {
                    Ok(code) => code,
                    Err(error) => {
                        return Ok(proto::LoginPoll::Failed {
                            message: error.message,
                        });
                    }
                }
            } else {
                callback.code.trim().to_string()
            };
            if code.is_empty() {
                return Ok(proto::LoginPoll::Failed {
                    message: "回调里没有授权码，请重新发起登录".to_string(),
                });
            }
            match oauth::exchange_code(&code, &callback.flow).await {
                Ok(account) => Ok(proto::LoginPoll::Done { account }),
                Err(error) => Ok(proto::LoginPoll::Failed {
                    message: error.message,
                }),
            }
        })
    }
}

// ─── 公共辅助 ──────────────────────────────────────────────────

/// 账号公开视图（界面账号页读的那几个键）。
///
/// 与内置版 `raccoon_accounts` 的公开形态同一批键名：`name` / `uid` /
/// `tokenTail` / `expiresAt` / `officeIdentity`…。`tokenTail` 让用户能认出
/// 「这是哪把 token」，而完整 token 绝不下发。
pub fn account_view(secret: &Value, fallback_name: &str) -> Value {
    account_view::account_view(secret, fallback_name)
}

pub fn identity_of(secret: &Value) -> String {
    account_view::identity_of(secret)
}

/// 一次请求的凭证与组织身份必须来自同一份快照。
async fn request_identity(ctx: &PluginCtx, account: &str) -> Result<(String, String), String> {
    if account.is_empty() {
        if let Some(token) = env_access_token() {
            if jwt::is_iam_token(&token) {
                jwt::validate_iam_token(&token).map_err(GatewayError::into_message)?;
            }
            return Ok((token, String::new()));
        }
    }
    let credentials = credentials::snapshot(ctx, account)
        .await
        .map_err(GatewayError::into_message)?;
    let credentials = credentials::refresh(ctx, &credentials, false)
        .await
        .map_err(GatewayError::into_message)?;
    Ok((credentials.token, credentials.org_code))
}

/// 环境变量里的 access token（`RACCOON_TOKEN`，空白串视为未设置）。
fn env_access_token() -> Option<String> {
    std::env::var("RACCOON_TOKEN")
        .ok()
        .map(|value| jwt::strip_bearer(&value))
        .filter(|value| !value.is_empty())
}

/// LLM 网关地址（`RACCOON_LLM_BASE_URL` 可覆盖，末尾斜杠去掉）。
pub fn llm_base_url() -> String {
    base_url_from_env("RACCOON_LLM_BASE_URL", DEFAULT_LLM_BASE_URL)
}

/// 鉴权 API 基址（env 可覆盖；默认 `{origin}{prefix}`）。
pub fn auth_api_base() -> String {
    let fallback = format!("{DEFAULT_AUTH_ORIGIN}{DEFAULT_AUTH_API_PREFIX}");
    base_url_from_env("RACCOON_AUTH_API_BASE", &fallback)
}

/// 主站 origin（`RACCOON_MAIN_SITE_URL` 可覆盖）。
///
/// ⚠️ 本家有两个消费点各自读同一个环境变量：网页登录的授权页（`oauth.rs` 的
/// `main_origin()`）与余额 / 签到（`balance.rs` 的 `main_site_url()`）。两处都
/// 是在原文件里就地实现的（搬来时逐字保留），这里**不再**提供第三份 ——
/// 三个同样的读法只会让「换域名」时漏改一处。

/// 读一个「基址」环境变量：去空白、去末尾斜杠；为空则用默认值。
///
/// 源实现还做协议校验（只允许 https 或本机 http）并在非法时**抛错**；
/// 这里不抛错（插件零 panic，且这是一个纯配置项）：非法值原样使用，
/// 请求失败时由传输层报出可读错误。
fn base_url_from_env(name: &str, fallback: &str) -> String {
    std::env::var(name)
        .ok()
        .map(|value| value.trim().to_string())
        .filter(|value| !value.is_empty())
        .map(|value| value.trim_end_matches('/').to_string())
        .unwrap_or_else(|| fallback.to_string())
}

/// 签到结果 → 协议化的 `CheckinReport`。
fn checkin_report_of(claim: &Value) -> proto::CheckinReport {
    let success = claim
        .get("success")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let message = claim
        .get("msg")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|text| !text.is_empty())
        .map(str::to_string);
    let credit = claim
        .get("grantsToday")
        .and_then(Value::as_array)
        .map(|items| {
            items
                .iter()
                .filter_map(|item| item.get("points").and_then(Value::as_i64))
                .sum::<i64>()
        })
        .filter(|points| *points > 0)
        .map(|points| format!("{points} 积分"));
    // 状态一律读结构化字段 —— 文案是给人看的，改一个字就断的判据不算判据
    // （旧版靠 `contains("未见")` 认态，本次调整文案就会让 outcome 整体漂移）。
    let unsettled = claim.get("unsettled").and_then(Value::as_bool) == Some(true);
    let unverified = claim.get("grantsError").is_some_and(|value| !value.is_null());
    // ── `captcha` 必须先于 success/unsettled 判 ────────────────
    // 上游 2026-12-10 把每日积分改成「主动领取 + 阿里云滑块」之后，
    // `claim_daily_grant` 在遇到 `daily_point_claim.status == "claimable"`
    // 时会返回 `outcome:"captcha"`：那不是失败，是「等用户滑一下」。
    // 不认这个字段的话它会落到下面的 `Failed`，界面报红字「签到失败」，
    // 用户以后每次都看到失败，而真实情况只是差一次人为操作。
    //
    // 协议里有专门的 `Captcha` 档位（`account.rs:281`，注释写的就是
    // 「请到官方 App 签到」这类场景），落在那里界面会显示「需要人工验证」。
    let stated_captcha = claim.get("outcome").and_then(Value::as_str) == Some("captcha");
    let outcome = if stated_captcha {
        proto::CheckinOutcome::Captcha
    } else if claim.get("alreadyCompleted").and_then(Value::as_bool) == Some(true) {
        // 今天早先已经领过（收入视图里已有今天的发放记录）
        proto::CheckinOutcome::Done
    } else if success {
        proto::CheckinOutcome::Claimed
    } else if unsettled || unverified {
        // unsettled = 查过、今天确实没入账；unverified = 没查到。
        // 两者都不是「签到动作本身失败」，归 Inactive 交给调度侧决定要不要再来。
        proto::CheckinOutcome::Inactive
    } else {
        proto::CheckinOutcome::Failed
    };
    proto::CheckinReport {
        outcome,
        credit,
        streak: None,
        message,
    }
}

// ─── 账号规范化 ────────────────────────────────────────────────

/// 把三种来源统一成一条可落库的账号。
///
/// ── 为什么 Desktop 不落凭证 ────────────────────────────────
/// 桌面端账号的凭证在客户端自己的文件里，落一份快照会让「客户端重新登录」后
/// 网关还拿着旧 token。所以只建一条带 `desktop: true` 标记的记录，转发时实时读。
fn normalize(input: proto::NormalizeInput) -> Result<proto::NormalizedAccount, GatewayError> {
    match input.source {
        proto::NormalizeSource::Desktop => {
            let summary = credentials::desktop_summary()
                .map_err(|reason| GatewayError::with_status(400, reason))?;
            let user_id = summary
                .get("userId")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string();
            let name = if user_id.is_empty() {
                "桌面端登录账号".to_string()
            } else {
                format!("桌面端登录账号（{user_id}）")
            };
            // 不落 token：只留身份与展示字段（`desktop: true` 让转发路径实时读文件）
            let secret = json!({
                "desktop": true,
                "userId": user_id,
                "tokenTail": summary.get("tokenTail").cloned().unwrap_or(Value::Null),
                "expiresAt": summary.get("tokenExpiresAt").cloned().unwrap_or(Value::Null),
                "name": name,
                "officeIdentity": summary.get("officeIdentity"),
                "officeOrgName": summary.get("officeOrgName"),
                "officeOrgRole": summary.get("officeOrgRole"),
            });
            Ok(proto::NormalizedAccount {
                public: account_view(&secret, &name),
                secret,
                identity: credentials::DESKTOP_ACCOUNT_ID.to_string(),
                desktop: true,
            })
        }
        proto::NormalizeSource::Manual { payload } => from_payload(&payload, input.name.as_deref()),
        proto::NormalizeSource::FileText { content, file_name } => {
            let parsed: Value = serde_json::from_str(&content).map_err(|_| {
                let label = file_name.unwrap_or_else(|| "凭证文件".to_string());
                GatewayError::with_status(
                    400,
                    format!("{label} 不是合法 JSON（请选择小浣熊客户端登录后生成的 auth.json）"),
                )
            })?;
            from_payload(&parsed, input.name.as_deref())
        }
        proto::NormalizeSource::FileBase64 { .. } => Err(GatewayError::with_status(
            400,
            "小浣熊不支持二进制凭证文件（请选择 auth.json 这类 JSON 文件）",
        )),
    }
}

/// 从一份 JSON 载荷里解析账号（手填与文件导入共用）。
///
/// 兼容两种形态：嵌套的 auth.json（`access_token` / `refresh_token` 那套）与
/// 用户直接粘的一串 JWT。
fn from_payload(
    payload: &Value,
    explicit_name: Option<&str>,
) -> Result<proto::NormalizedAccount, GatewayError> {
    // 直接粘 JWT：整串当一个 token 处理
    let raw_token = payload.as_str().map(str::trim).unwrap_or("");
    if !raw_token.is_empty() {
        return from_token(raw_token, "", explicit_name);
    }
    let pick = |keys: &[&str]| -> String {
        for key in keys {
            let value = payload
                .get(*key)
                .and_then(Value::as_str)
                .map(str::trim)
                .unwrap_or("");
            if !value.is_empty() {
                return value.to_string();
            }
        }
        String::new()
    };
    let token = pick(&["token", "accessToken", "access_token", "auth_token"]);
    if token.is_empty() {
        return Err(GatewayError::with_status(
            400,
            "缺少 token（accessToken / access_token）",
        ));
    }
    let refresh_token = pick(&["refreshToken", "refresh_token"]);
    from_token(&token, &refresh_token, explicit_name).map(|mut account| {
        // office_* 三件套原样保留（续期与展示都要它们）
        if let Some(object) = account.secret.as_object_mut() {
            for (target, keys) in [
                ("officeIdentity", &["officeIdentity", "office_identity"][..]),
                ("officeOrgName", &["officeOrgName", "office_org_name"][..]),
                ("officeOrgRole", &["officeOrgRole", "office_org_role"][..]),
            ] {
                for key in keys {
                    let value = payload
                        .get(*key)
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .unwrap_or("");
                    if !value.is_empty() {
                        object.insert(target.to_string(), Value::String(value.to_string()));
                        break;
                    }
                }
            }
        }
        account.public = account_view(&account.secret, &pick(&["name", "nickname"]));
        account
    })
}

/// 从一枚 JWT 造账号（**必须**是有效 JWT：userId 与过期时刻都从它读）。
fn from_token(
    token: &str,
    refresh_token: &str,
    explicit_name: Option<&str>,
) -> Result<proto::NormalizedAccount, GatewayError> {
    let token = jwt::strip_bearer(token);
    let Some(claims) = jwt::decode_jwt_claims(&token) else {
        return Err(GatewayError::with_status(400, "token 不是有效的 JWT"));
    };
    if jwt::is_iam_token(&token) {
        jwt::validate_iam_token(&token)?;
    }
    let user_id = {
        let extracted = jwt::extract_user_id(&claims);
        if extracted.is_empty() {
            "unknown".to_string()
        } else {
            extracted
        }
    };
    let mut secret = json!({
        "accessToken": token.clone(),
        "userId": user_id,
    });
    if !refresh_token.trim().is_empty() && !jwt::is_iam_token(&token) {
        secret["refreshToken"] = Value::String(jwt::strip_bearer(refresh_token));
    }
    if let Some(expires_at) = jwt::jwt_expiry_ms(&token) {
        secret["expiresAt"] = Value::from(expires_at);
    }
    let display = jwt::display_name(&claims);
    let name = explicit_name
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_string)
        .or_else(|| {
            if display.trim().is_empty() {
                None
            } else {
                Some(display)
            }
        })
        .unwrap_or_else(|| format!("账号 {user_id}"));
    secret["name"] = Value::String(name.clone());
    Ok(proto::NormalizedAccount {
        public: account_view(&secret, &name),
        secret,
        identity: format!("user-{user_id}"),
        desktop: false,
    })
}
