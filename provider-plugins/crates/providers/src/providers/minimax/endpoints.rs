//! MiniMax（MiniMax Code / agent.minimax.cn）的上游地址与 OAuth 常量。
//!
//! ── 本插件接「账号 + 签到 + 余额」，不接推理转发 ─────────────
//! 转发常量（`MESSAGES_PATH`）留在表里是**刻意**的：它是这位上游的既有事实，
//! 将来补转发时照抄即可；但 `Capabilities::chat` 申报为 false，网关不会把
//! 模型请求派过来。余额（`CREDIT_PATH`）已由 `balance.rs` 接上。
//!
//! ── 上游长什么样（网关内核版实测定案，随代码迁入插件）──────
//! ```text
//!   账号（OAuth）  https://account.minimax.cn/oauth2/token   （form，refresh_token 换 access_token）
//!   推理 + 管理    https://agent.minimax.cn                  （Bearer access_token）
//!     签到状态     GET  /minimax-cloud/api/v1/signin/status?timezone_id=Asia/Shanghai
//!     签到领取     POST /minimax-cloud/api/v1/signin/claim?timezone_id=Asia/Shanghai
//! ```
//!
//! OAuth 参数（客户端内置的公开客户端，不是用户凭证）：
//!   - `client_id = mcode-public`
//!   - `scope = agent.default`
//!   - `audience = agent-backend`
//!   - `grant_type = refresh_token`（刷新）/ `urn:ietf:params:oauth:grant-type:device_code`（登录轮询）
//!
//! ── 一次性轮换的 refresh_token（本家最关键的一条事实）────────
//! `access_token` 约 3600 秒过期，`refresh_token` **每刷新一次就轮换**
//! （旧值当场吊销，响应里下发新值）。刷新成功**必须**把新 refresh_token
//! 回写落盘，否则下一次刷新拿旧的去打必然 invalid_grant。
//!
//! ── 基址为什么可覆盖 ────────────────────────────────────────
//! 域名以常量内置，环境变量可覆盖（`MINIMAX_ACCOUNT_BASE_URL` /
//! `MINIMAX_API_BASE_URL`），换端点不需要重新编译。
//!
//! ── 硬约束 ──────────────────────────────────────────────────
//! release 是 `panic=abort`：本文件零 unwrap/expect/panic。

/// 账号（OAuth token 端点）默认基址
pub const DEFAULT_ACCOUNT_BASE_URL: &str = "https://account.minimax.cn";

/// 推理 + 管理（agent 网关）默认基址
pub const DEFAULT_API_BASE_URL: &str = "https://agent.minimax.cn";

/// OAuth token 端点路径（相对账号基址）
pub const TOKEN_PATH: &str = "/oauth2/token";

/// 设备码授权·第一步端点路径（相对账号基址）
pub const DEVICE_CODE_PATH: &str = "/oauth2/device/code";

/// 浏览器授权页路径（缺尾斜杠，与上游 `oauth-authorize?user_code=` 形态一致）
pub const AUTHORIZE_PATH: &str = "/oauth-authorize";

/// 推理路径（Anthropic Messages，相对 API 基址）—— 本插件不实现转发，留作将来
pub const MESSAGES_PATH: &str = "/mavis/api/v1/llm/v1/messages";

/// 模型目录路径（相对 API 基址）—— `models.rs` 的刷新端点。
///
/// ── 它比推理路径**少两级**（2026-12-15 实测）──────────────────
/// 推理在 `/mavis/api/v1/llm/v1/...`，而目录在 `/mavis/api/v1/models`。
/// 「顺着推理前缀往前找」这条路是错的：`/mavis/api/v1/llm/v1/models` 回
/// 503（`direct_route_not_configured`），`/mavis/api/v1/llm/models` 同样 503，
/// 只有**上一层的** `/mavis/api/v1/models` 回 200。这正是本仓长期认为
/// 「这家没有列模型接口」的原因 —— 找的地方差了两级。
///
/// ── 鉴权形态反直觉 ──────────────────────────────────────────
/// 匿名（不带 Authorization）回 **200**；带一枚**无效** Bearer 反而回 **401**。
/// 因此这条请求绝不能带账号令牌：令牌一过期，一块本来公开可读的目录就拉不到了。
pub const MODELS_PATH: &str = "/mavis/api/v1/models";

/// 余额明细路径（相对 API 基址）—— `balance.rs` 的查询端点
pub const CREDIT_PATH: &str = "/minimax-cloud/api/v1/credit/details";

/// 签到状态路径（相对 API 基址，含固定 query；与网关内核版逐字一致）
pub const SIGNIN_STATUS_PATH: &str =
    "/minimax-cloud/api/v1/signin/status?timezone_id=Asia%2FShanghai";

/// 签到领取路径（相对 API 基址，含固定 query；POST，幂等）
pub const SIGNIN_CLAIM_PATH: &str =
    "/minimax-cloud/api/v1/signin/claim?timezone_id=Asia%2FShanghai";

/// 客户端内置的公开 OAuth client_id（随客户端分发，不是用户凭证）
pub const CLIENT_ID: &str = "mcode-public";

/// OAuth scope（固定 `agent.default`）
pub const SCOPE: &str = "agent.default";

/// OAuth audience（固定 `agent-backend`）
pub const AUDIENCE: &str = "agent-backend";

/// 刷新用的 grant_type（下划线形态，别写成 refreshToken）
pub const GRANT_TYPE_REFRESH: &str = "refresh_token";

/// 设备码轮询用的 grant_type（RFC 8628）
pub const GRANT_TYPE_DEVICE_CODE: &str = "urn:ietf:params:oauth:grant-type:device_code";

/// 读环境变量覆盖（空值视为未设置），去掉尾部斜杠
fn env_override(name: &str) -> Option<String> {
    std::env::var(name)
        .ok()
        .map(|value| value.trim().trim_end_matches('/').to_string())
        .filter(|value| !value.is_empty())
}

/// 账号（OAuth）基址：`MINIMAX_ACCOUNT_BASE_URL` 可覆盖
pub fn account_base_url() -> String {
    env_override("MINIMAX_ACCOUNT_BASE_URL")
        .unwrap_or_else(|| DEFAULT_ACCOUNT_BASE_URL.to_string())
}

/// 推理 + 管理（API）基址：`MINIMAX_API_BASE_URL` 可覆盖
pub fn api_base_url() -> String {
    env_override("MINIMAX_API_BASE_URL").unwrap_or_else(|| DEFAULT_API_BASE_URL.to_string())
}

/// OAuth token 端点完整地址
pub fn token_url() -> String {
    format!("{}{TOKEN_PATH}", account_base_url())
}

/// 设备码授权·第一步端点完整地址
pub fn device_code_url() -> String {
    format!("{}{DEVICE_CODE_PATH}", account_base_url())
}

/// 浏览器授权页兜底地址（缺尾斜杠，与上游 `oauth-authorize?user_code=` 形态一致）
pub fn authorize_url() -> String {
    format!("{}{AUTHORIZE_PATH}", account_base_url())
}

/// 签到状态端点完整地址
pub fn signin_status_url() -> String {
    format!("{}{SIGNIN_STATUS_PATH}", api_base_url())
}

/// 签到领取端点完整地址
pub fn signin_claim_url() -> String {
    format!("{}{SIGNIN_CLAIM_PATH}", api_base_url())
}

/// 余额明细端点完整地址（`balance.rs` 查询用）
///
/// ── `page_size=100` 不是可选项，是**必需的**（2026-11-05 实测）─────────
/// 不带参数时上游只回**前 20 条**，而 `total_count` 给的是**全量**批次数
/// （本账号 26 批）→ Σ `remaining_amount` 漏掉最老那几批，余额比官网少
/// （实测 12,624 vs 官网 14,299，**差 1,675**）。
///
/// 上游**没有翻页能力**：`page` / `page_index` / `pageNo` / `offset` / `start`
/// / `from` / `skip` / `cursor` / `index` 一整批试下来，返回的都是同一页；
/// **只认 `page_size`**。而 `page_size` **上限 100**（≥200 直接 HTTP 400）。
/// 批次超过上限时取不全 —— `balance.rs` 会比对 `total_count` 并如实提示。
///
/// 顺带记一笔：详情按**到期降序**排（`page_size=100` 时首条是最晚到期那条），
/// 所以漏掉的恰好是**最先过期**的几批 —— 既让余额偏小，也让「最先过期」的
/// 提示落在错的批次上。
pub fn credit_url() -> String {
    format!("{}{}?page=1&page_size=100", api_base_url(), CREDIT_PATH)
}

/// 模型目录端点完整地址（`models.rs` 刷新用；匿名可读，不带鉴权头）
pub fn models_url() -> String {
    format!("{}{MODELS_PATH}", api_base_url())
}
