//! 小浣熊**网页登录**（`office-raccoon://` 授权码换凭证）。
//!
//! 移植来源：源项目的 `raccoon-oauth.mjs`（`buildRaccoonAuthorizeUrl` /
//! `isRaccoonAuthCallbackUrl` / `parseRaccoonAuthCallback` /
//! `exchangeRaccoonAuthorizationCode`）。协议本身很短：
//!
//! ```text
//! ① 打开 {mainOrigin}/authorize?login_source=desktop&appname=<客户端名>&state=<state>
//! ② 用户登录成功 → 官方页面跳转 office-raccoon://auth/callback?code=…&state=…
//! ③ POST {authApiBase}/login_with_authorization_code  body {"authorization_code": code}
//!      → data.access_token / data.refresh_token / data.office_* （code 200035 = 授权码已失效）
//! ```
//!
//! ── 两条回调路径，必须分清（2026-12-15 卡死的成因）────────────
//! 上面那条自定义协议**只在内嵌窗口里成立**：壳侧在导航拦截里认出
//! `office-raccoon://…`、拦下这次导航、把 URL POST 给网关。一旦改成
//! **系统浏览器**打开，那条深链就交给操作系统了 —— 装了小浣熊官方客户端时会被
//! 交给它（不是我们），没装时浏览器只显示一个打不开的页面，回调永远到不了网关。
//!
//! 系统浏览器模式因此必须走**回环 HTTP 回调**：授权 URL 额外带
//! `redirect=http://127.0.0.1:<port>/auth/callback` + `desktop_callback=loopback`，
//! 官方页面完成后 302 到该地址，浏览器直接落到网关的 `/auth/callback` 路由。
//! 官方对这对参数有硬校验（64 位 hex state、路径精确匹配、只能回环），
//! 逐条写在 [`build_authorize_url_with`] 上。两条路径共用
//! [`parse_callback_code`]（它同时接受两种合法形态）。
//!
//! ── 为什么 state 必须在这里生成、且回调时逐字比对 ────────────
//! `state` 是**一次性随机串**，它回答的是「这次带着 code 跳回来的页面，是不是
//! 由本进程刚刚发起的那次登录」。回调落在自定义协议上，任何本机程序都能构造
//! 一个 `office-raccoon://auth/callback?code=…&state=…` 丢进登录窗口，因此
//! 不校验 state 就等于把「用别人的 code 换来的凭证写进你的账号库」这条口子
//! 敞开着（换来的凭证指向谁，取决于别人手里的 code）。源实现同样逐字比对。
//!
//! ── 为什么 state 是 64 位 hex 而不是 uuid ────────────────────
//! 见 [`new_login_state`]：官方授权页对 loopback 模式的 state 有正则
//! `/^[a-f0-9]{64}$/`。随机源仍是 `crate::ids` 那一份，不新引依赖
//! （Cargo.toml 里没有 `rand`／`uuid`）。
//!
//! ── 落账号为什么不自己写一份 ────────────────────────────────
//! 走 `AccountStore::add_raccoon_account` —— 与「填写凭证」那条路径**同一个
//! 入口**：JWT 校验、`user-<userId>` 的 id 生成、撞 id 保护、
//! 优先级分配、字段合并都在那里。另写一份落盘逻辑的唯一后果是两条路逐渐分叉
//! （例如网页登录进来的账号缺 officeIdentity，或者优先级算法不一样）。
//! `source` 因此沿用该函数的既有取值 `manual`（导入路径才写 `imported`），
//! 不新造 `web`：前端账号卡片（`accounts-model.js`）只区分 `imported` 与其余，
//! 新取值不会有任何展示差异，却会让「来源」这一列的语义凭空多出一档。
//!
//! ── panic=abort ────────────────────────────────────────────
//! 本文件在登录链路上，绝不 unwrap/expect/panic：取值走 Option 链与 `unwrap_or`，
//! 所有失败都转成 `GatewayError`。

use serde_json::{json, Value};

use crate::errors::GatewayError;
use crate::http::send_raw;

use super::credentials::AUTH_REQUEST_TIMEOUT_MS;
use super::{auth_api_base, DEFAULT_AUTH_ORIGIN};

/// 授权页路径（源实现 `new URL('/code/authorize', mainOrigin)`）
const AUTHORIZE_PATH: &str = "/authorize";

/// 登录来源标记：官方页面据此走「桌面端登录」分支（源实现固定 `desktop`）
const LOGIN_SOURCE: &str = "desktop";

/// 申请授权时上报的客户端名（源实现 `DEFAULT_APP_NAME`）
const APP_NAME: &str = "办公小浣熊客户端";

/// 回调的协议 / host / 路径（源实现 `isRaccoonAuthCallbackUrl` 的三个判据）。
///
/// 官方登录成功后**固定**跳这个形态，不能改：它就是小浣熊发起登录时登记的
/// 回调地址，改了官方页面就不会带 code 回来。
const CALLBACK_SCHEME: &str = "office-raccoon";
const CALLBACK_HOST: &str = "auth";
const CALLBACK_PATH: &str = "/callback";

/// 系统浏览器模式下官方回跳的**路径**（官方正则硬约束，见
/// [`build_authorize_url_with`]）。壳侧给的只是 origin，路径在这里拼。
const LOOPBACK_CALLBACK_PATH: &str = "/auth/callback";

/// `desktop_callback` 的取值：声明「请回跳我给的 loopback 地址」。
/// 官方只有在收到这个值时才保留 `redirect` 参数。
const DESKTOP_CALLBACK_LOOPBACK: &str = "loopback";

/// loopback 模式的 state 长度：官方正则 `/^[a-f0-9]{64}$/` 写死 64 位。
const LOOPBACK_STATE_LEN: usize = 64;

/// state 长度上限（源实现 `MAX_STATE_LENGTH`）：超长一律拒绝，不截断 ——
/// 被截断的 state 已经不可能与发起时一致，报错比默默比对失败更清楚。
const MAX_STATE_LENGTH: usize = 512;

/// 授权码长度上限（源实现 `MAX_CODE_LENGTH`）
const MAX_CODE_LENGTH: usize = 8192;

/// 授权码已失效的上游业务码（源实现 `payload.code === 200035`）。
/// 它值得单独识别：这不是「登录服务坏了」，而是「用户把回调链接放太久、
/// 或者重复点了两次」，文案必须告诉用户重新发起，而不是让他等我们重试。
const CODE_EXPIRED: i64 = 200_035;

/// 主站 Origin（源实现 `mainOrigin`：`RACCOON_MAIN_SITE_URL` 可覆盖）。
///
/// 默认与鉴权 API 同一个站点（`DEFAULT_AUTH_ORIGIN`）—— 两者在生产上就是
/// 同一个域，这里不重复写一遍字面量，避免将来换域名时漏改一处。
fn main_origin() -> String {
    std::env::var("RACCOON_MAIN_SITE_URL")
        .ok()
        .map(|value| value.trim().trim_end_matches('/').to_string())
        .filter(|value| !value.is_empty())
        .unwrap_or_else(|| DEFAULT_AUTH_ORIGIN.to_string())
}

/// 把壳侧给的 `callbackOrigin` 收敛成官方正则**恰好认识**的 `redirect` 形态。
///
/// ── 为什么不能原样拼接（这里有一个真实的坑）─────────────────
/// 网关 `api::session::callback_origin` 允许 `127.0.0.1` / `localhost` /
/// `[::1]` 三种回环写法，而小浣熊授权页的正则只认 `127.0.0.1`：
/// `^http://127\.0\.0\.1:[1-9][0-9]{3,4}/auth/callback$`。
/// 原样把 `http://localhost:38520` 拼上去，官方会判整条授权上下文非法，
/// 页面只说「授权链接无效」，用户在客户端完全看不出根因。
///
/// 因此这里把 host 统一成 `127.0.0.1`（**端口原样保留** —— 端口决定回调打到
/// 网关的哪个监听地址，不能改），然后对拼好的字符串做一次官方等价校验：
/// 不合规就返回 `None`，退回自定义协议形态，而不是发出一个必然被拒的地址。
fn normalize_loopback_origin(origin: &str) -> Option<String> {
    let origin = origin.trim().trim_end_matches('/');
    if origin.is_empty() {
        return None;
    }
    let Ok(parsed) = url::Url::parse(origin) else {
        return None;
    };
    if parsed.scheme() != "http"
        || !matches!(parsed.host_str(), Some("127.0.0.1" | "localhost" | "[::1]"))
        || !parsed.username().is_empty()
        || parsed.password().is_some()
        || parsed.path() != "/"
        || parsed.query().is_some()
        || parsed.fragment().is_some()
    {
        return None;
    }
    let port = parsed.port()?;
    // 官方正则的端口段是 `[1-9][0-9]{3,4}`，等价于 1024..=65535 且不以 0 开头；
    // 端口 0 与 <1024 已被这一步排除。
    if !(1024..=65535).contains(&port) {
        return None;
    }
    Some(format!("http://127.0.0.1:{port}{LOOPBACK_CALLBACK_PATH}"))
}

/// 构造授权地址（源实现 `buildRaccoonAuthorizeUrl`）。
///
/// 用 `url::Url` 拼而不是字符串相加：`appname` 是中文、`state` 是 uuid，
/// 两者都必须正确百分号编码，手拼一个 `&` 或空格就会让官方页面拿到半个参数。
pub fn build_authorize_url(state: &str) -> String {
    build_authorize_url_with(state, None)
}

/// 带 loopback 回调的授权地址（**系统浏览器**模式专用）。
///
/// ── 为什么系统浏览器必须换一套参数 ──────────────────────────
/// 默认形态（`office-raccoon://auth/callback`）是一条**自定义协议深链**：浏览器
/// 跳过去之后由操作系统交给「注册了该协议的程序」。本机装了小浣熊官方客户端时
/// 它会被交给官方客户端（**不是我们**），没装时浏览器只会显示一个打不开的页面。
/// 两种情况回调都到不了网关，界面就一直停在「正在等待浏览器完成登录…」。
/// 这正是 2026-12-15 那次卡死的成因。
///
/// ── 官方准入条件（逐条实测，见授权页 chunk `43082`）──────────
/// `redirect` 只有和 `desktop_callback=loopback` **一起**给才会被保留，
/// 而且官方对这对参数做了三条硬校验：
///   1. `redirect` 必须精确匹配 `^http://127\.0\.0\.1:[1-9][0-9]{3,4}/auth/callback$`
///      （端口 1024–65535，路径只能是 `/auth/callback`，不能有 query/fragment）；
///   2. `state` 必须匹配 `^[a-f0-9]{64}$`（64 位小写 hex）。**这就是
///      [`new_login_state`] 不能给 uuid v4 的原因** —— 带横线的 uuid 会让
///      整条授权上下文被判非法，官方页面直接回一句「授权链接无效」；
///   3. `ide` / `org` 必须为空（系统浏览器场景天然满足）。
///
/// 另外 `redirect` 只接受**回环地址**，所以这条路径只在「浏览器和网关在同一台
/// 机器上」成立 —— 远程部署时由壳侧先做端口转发再打开面板。
fn build_authorize_url_with(state: &str, callback_origin: Option<&str>) -> String {
    let origin = main_origin();
    // `callback_origin` 是壳侧给的**纯 origin**（`http://127.0.0.1:<port>`，
    // 无路径，见网关 `api::session::callback_origin` 的校验）。官方要求的路径
    // 固定是 `/auth/callback`，在这里拼上，不让调用方操心。
    // `and_then` 而不是 `map`：`normalize_loopback_origin` 自己就返回 `Option`，
    // 用 `map` 会得到 `Option<Option<String>>`，`if let Some` 取出来的还是 Option。
    let redirect = callback_origin.and_then(normalize_loopback_origin);
    let Ok(mut url) = url::Url::parse(&origin) else {
        // origin 不可解析（用户把 RACCOON_MAIN_SITE_URL 配成了非法值）：
        // 退回到「把路径拼在后面」的形态，让请求去打上游、由传输层报出可读错误。
        // 这里**不返回错误**是因为本函数在 trait 上返回 Option<String> 形态的
        // (url, state)，没有错误通道；配置错误在 HTTP 层会比在这里更早暴露。
        return format!(
            "{origin}{AUTHORIZE_PATH}?login_source={LOGIN_SOURCE}&appname={APP_NAME}&state={state}"
        );
    };
    url.set_path(AUTHORIZE_PATH);
    {
        let mut pairs = url.query_pairs_mut();
        pairs
            .append_pair("login_source", LOGIN_SOURCE)
            .append_pair("appname", APP_NAME)
            .append_pair("state", state);
        if let Some(redirect) = redirect {
            pairs
                .append_pair("redirect", &redirect)
                .append_pair("desktop_callback", DESKTOP_CALLBACK_LOOPBACK);
        }
    }
    url.to_string()
}

/// 系统浏览器模式的授权地址（见 [`build_authorize_url_with`] 的准入条件）。
pub fn build_authorize_url_loopback(state: &str, callback_origin: &str) -> String {
    build_authorize_url_with(state, Some(callback_origin))
}

/// 生成一次登录的 `state`（不可预测的 64 位小写 hex）。
///
/// ── 为什么不是 `new_request_id()` 那个 uuid 形态 ─────────────
/// 官方授权页对 `state` 的形态校验是 `/^[a-f0-9]{64}$/`（见
/// [`build_authorize_url_with`] 的第 2 条）。带横线的 uuid v4 会让**整条授权
/// 上下文被判非法**，页面提示「授权链接无效，请从客户端重新发起登录」。
/// 原本（只有自定义协议回调时）uuid 能用，是因为那条路径根本不校验形态；
/// 走 HTTP 回调就必须按官方的规矩来。
///
/// 随机源沿用 `crate::ids` 的那个（32 位 hex 拼两次）：那里先用
/// `getrandom`、失败时退回纳秒时间戳 + 单调计数，本文件不自己引随机数依赖。
pub fn new_login_state() -> String {
    let state = format!("{}{}", crate::ids::hex_32(), crate::ids::hex_32());
    // 长度是官方的硬约束，不是「大概 64」：写死断言比事后排查「授权链接无效」便宜。
    debug_assert_eq!(state.len(), LOOPBACK_STATE_LEN);
    state
}

/// 把 `state` 收敛成官方要的形态（内部用；目前只给测试断言长度）。
#[cfg(test)]
fn is_valid_loopback_state(state: &str) -> bool {
    state.len() == LOOPBACK_STATE_LEN
        && state
            .chars()
            .all(|ch| ch.is_ascii_hexdigit() && !ch.is_ascii_uppercase())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// state 必须严格符合官方 `/^[a-f0-9]{64}$/`。
    ///
    /// 这条不是形式主义：不合规的 state 会让**整条授权上下文被判非法**，
    /// 官方页面直接回「授权链接无效」，用户在客户端完全看不到原因。
    #[test]
    fn login_state_matches_upstream_regex() {
        for _ in 0..32 {
            let state = new_login_state();
            assert!(is_valid_loopback_state(&state), "state 不合规: {state}");
        }
    }

    /// loopback 授权地址必须带齐官方要求的四个参数，且 redirect 路径精确。
    #[test]
    fn loopback_authorize_url_carries_required_params() {
        let state = new_login_state();
        let url = build_authorize_url_loopback(&state, "http://127.0.0.1:38520");
        let parsed = url::Url::parse(&url).expect("授权地址应可解析");
        let pairs = parsed
            .query_pairs()
            .map(|(key, value)| (key.into_owned(), value.into_owned()))
            .collect::<std::collections::HashMap<_, _>>();
        assert_eq!(pairs.get("login_source").map(String::as_str), Some("desktop"));
        assert_eq!(pairs.get("state").map(String::as_str), Some(state.as_str()));
        assert_eq!(
            pairs.get("desktop_callback").map(String::as_str),
            Some("loopback")
        );
        // 官方正则要求路径精确是 /auth/callback，且端口在 1024..=65535。
        assert_eq!(
            pairs.get("redirect").map(String::as_str),
            Some("http://127.0.0.1:38520/auth/callback")
        );
    }

    /// 三种回环写法都必须归一成官方正则唯一认识的那个 host。
    ///
    /// 这条盯的是「网关允许 localhost / [::1]，官方只认 127.0.0.1」这个错位：
    /// 不归一的话授权页会整条判非法，而客户端只看到「授权链接无效」。
    #[test]
    fn loopback_origin_normalizes_all_hosts() {
        let state = new_login_state();
        for origin in [
            "http://127.0.0.1:38520",
            "http://localhost:38520",
            "http://[::1]:38520",
            "http://127.0.0.1:38520/",
        ] {
            let url = build_authorize_url_loopback(&state, origin);
            let parsed = url::Url::parse(&url).expect("授权地址应可解析");
            let redirect = parsed
                .query_pairs()
                .find(|(key, _)| key == "redirect")
                .map(|(_, value)| value.into_owned());
            assert_eq!(
                redirect.as_deref(),
                Some("http://127.0.0.1:38520/auth/callback"),
                "origin {origin} 未归一"
            );
        }
        // 非回环 / 缺端口 / 带路径：不产出 redirect，退回自定义协议形态。
        for origin in [
            "http://example.com:38520",
            "http://127.0.0.1",
            "http://127.0.0.1:38520/other",
            "https://127.0.0.1:38520",
        ] {
            let url = build_authorize_url_loopback(&state, origin);
            assert!(!url.contains("redirect="), "origin {origin} 不该产出 redirect");
        }
    }

    /// 不带 origin 时不出现 redirect / desktop_callback（内嵌窗口那条老路径）。
    #[test]
    fn deep_link_url_has_no_loopback_params() {
        let state = new_login_state();
        let url = build_authorize_url(&state);
        assert!(!url.contains("redirect="), "不该带 redirect: {url}");
        assert!(!url.contains("desktop_callback="), "不该带 desktop_callback: {url}");
    }

    /// 两种合法回调形态都要能解析出 code；非回环的 http 地址必须拒绝。
    #[test]
    fn parse_callback_accepts_both_shapes() {
        let state = new_login_state();
        let deep = format!("office-raccoon://auth/callback?code=abc123&state={state}");
        assert_eq!(parse_callback_code(&deep, &state).ok().as_deref(), Some("abc123"));
        let loopback =
            format!("http://127.0.0.1:38520/auth/callback?code=xyz789&state={state}");
        assert_eq!(
            parse_callback_code(&loopback, &state).ok().as_deref(),
            Some("xyz789")
        );
        let foreign =
            format!("http://evil.example.com/auth/callback?code=stolen&state={state}");
        assert!(
            parse_callback_code(&foreign, &state).is_err(),
            "非回环地址必须拒绝"
        );
        // state 不一致（换了别人的 code）同样拒绝。
        let mismatch = "http://127.0.0.1:38520/auth/callback?code=xyz789&state=deadbeef";
        assert!(parse_callback_code(mismatch, &state).is_err());
    }
}

/// 回调地址 → 授权码（源实现 `isRaccoonAuthCallbackUrl` + `parseRaccoonAuthCallback`）。
///
/// ── 逐项比对而不是前缀匹配（安全）────────────────────────────
/// `office-raccoon://auth/callback@evil.com?…`、`office-raccoon://auth/callback.evil`
/// 这类字符串用 `starts_with` 判会全部放行。这里用 `url` crate 解析后逐项比对
/// scheme / host / path —— 与源实现 `new URL()` + 三个等值判断同一口径。
/// 注意自定义协议下 `//auth/callback` 的 `auth` 是 host（源实现读的是 `hostname`，
/// 同一个意思），path 则是 `/callback`。
///
/// ── 两种合法形态（内嵌窗口 / 系统浏览器）────────────────────
/// ① `office-raccoon://auth/callback?code=…&state=…`（内嵌窗口拦导航得来）；
/// ② `http://127.0.0.1:<port>/auth/callback?code=…&state=…`（系统浏览器经
///    网关 `/auth/callback` 转发进来的完整 URL，见 [`build_authorize_url_with`]）。
/// 第 ② 种只认回环地址：那是我们交给官方页面的 `redirect`，任何非回环地址都
/// 不是我们发起的，一律拒绝。
pub fn parse_callback_code(raw_url: &str, expected_state: &str) -> Result<String, GatewayError> {
    let url = url::Url::parse(raw_url.trim())
        .map_err(|_| GatewayError::with_status(400, "登录回调地址无效"))?;
    // host 用**不区分大小写**比对：自定义协议在 url crate 里走的是 opaque host 那条
    // 解析路径，不像 http(s) 那样被规范化成小写，`office-raccoon://AUTH/callback`
    // 会原样保留大小写。scheme 由解析器保证小写，path 保持精确（官方给的固定形态）。
    let deep_link = url.scheme() == CALLBACK_SCHEME
        && url
            .host_str()
            .map(str::to_ascii_lowercase)
            .is_some_and(|host| host == CALLBACK_HOST)
        && url.path() == CALLBACK_PATH;
    let loopback = url.scheme() == "http"
        && matches!(url.host_str(), Some("127.0.0.1" | "localhost" | "[::1]"))
        && url.port().is_some_and(|port| port >= 1024)
        && url.path() == LOOPBACK_CALLBACK_PATH
        && url.username().is_empty()
        && url.password().is_none();
    if !deep_link && !loopback {
        return Err(GatewayError::with_status(400, "登录回调地址无效"));
    }
    let param = |name: &str| -> String {
        url.query_pairs()
            .find(|(key, _)| key == name)
            .map(|(_, value)| value.trim().to_string())
            .unwrap_or_default()
    };
    let code = param("code");
    if code.is_empty() {
        return Err(GatewayError::with_status(400, "登录回调里没有授权码"));
    }
    if code.chars().count() > MAX_CODE_LENGTH {
        return Err(GatewayError::with_status(400, "授权码过长"));
    }
    let state = param("state");
    if state.is_empty() {
        return Err(GatewayError::with_status(
            400,
            "登录回调里没有 state，无法确认这次登录由本机发起，请重新发起网页登录",
        ));
    }
    if state.chars().count() > MAX_STATE_LENGTH {
        return Err(GatewayError::with_status(400, "登录回调 state 过长"));
    }
    if state != expected_state {
        return Err(GatewayError::with_status(
            400,
            "登录回调 state 校验失败，请重新发起登录",
        ));
    }
    Ok(code)
}

/// 用一次性授权码换凭证并落账号，返回账号 id
/// （源实现 `exchangeRaccoonAuthorizationCode` + 路由里的 `store.addAccount`）。
///
/// 此时尚未建立账号，沿用登录流程的出口，不借用其他账号的代理。
///
/// ── 错误语义 ────────────────────────────────────────────────
/// 传输失败 → 502（超时 504）；授权码失效（200035）→ **400** 且文案要求重新发起；
/// 上游 4xx → 原样透出该状态码（多半是 code 不合法）；其余 → 502。
pub async fn exchange_code(
    code: &str,
    state: &str,
) -> Result<agent2api_provider_protocol::NormalizedAccount, GatewayError> {
    let code = code.trim();
    if code.is_empty() {
        return Err(GatewayError::with_status(400, "缺少授权码"));
    }
    if code.chars().count() > MAX_CODE_LENGTH {
        return Err(GatewayError::with_status(400, "授权码过长"));
    }
    // state 在这里再校验一次（深度防御）：调用链上游（登录接口）已比对过，
    // 但「这个 state 该长什么样」只有实现知道，多一道不会有代价。
    if state.trim().is_empty() {
        return Err(GatewayError::with_status(400, "缺少登录 state"));
    }

    let url = format!("{}/login_with_authorization_code", auth_api_base());
    let body = json!({ "authorization_code": code });
    let headers: Vec<(String, String)> =
        vec![("Content-Type".to_string(), "application/json".to_string())];
    let response = send_raw(
        "POST",
        &url,
        Some(&body),
        &headers,
        None,
        Some(AUTH_REQUEST_TIMEOUT_MS),
    )
    .await
    .map_err(|error| {
        if error.is_timeout() {
            GatewayError::with_status(504, "网页登录换取凭证超时，请重试")
        } else {
            GatewayError::with_status(502, format!("网页登录换取凭证失败: {error}"))
        }
    })?;

    let payload = response.payload.unwrap_or(Value::Null);
    let data = payload.get("data").cloned().unwrap_or(Value::Null);
    let text_of = |key: &str| -> String {
        data.get(key)
            .map(super::jwt::js_text)
            .map(|text| super::jwt::strip_bearer(&text))
            .unwrap_or_default()
    };
    let access_token = text_of("access_token");
    let refresh_token = text_of("refresh_token");
    let upstream_code = payload.get("code").and_then(Value::as_i64);
    if upstream_code == Some(CODE_EXPIRED) {
        return Err(
            GatewayError::with_status(400, "授权码已失效，请重新发起网页登录")
                .with_optional_code(upstream_code),
        );
    }
    let iam = super::jwt::is_iam_token(&access_token);
    if !response.ok
        || upstream_code != Some(0)
        || access_token.is_empty()
        || (!iam && refresh_token.is_empty())
    {
        let message = payload
            .get("message")
            .or_else(|| payload.get("msg"))
            .map(super::jwt::js_text)
            .filter(|text| !text.is_empty());
        let message = match message.as_deref() {
            // 上游把「内部异常」原样回下来，这句话对用户没有信息量
            Some("internal_server_error") => "登录服务异常，请稍后重试".to_string(),
            Some(text) => text.to_string(),
            None => format!("网页登录换取凭证失败（HTTP {}）", response.status),
        };
        let status = if (400..500).contains(&response.status) {
            response.status
        } else {
            502
        };
        return Err(
            GatewayError::with_status(status as i32, message).with_optional_code(upstream_code)
        );
    }

    // 退回「一条可落库的账号」：id 由 userId 推导（`user-<userId>`，与内置版
    // `add_raccoon_account` 的 id 形态逐字相同 —— 同一账号重新登录会被识别成
    // 更新而不是新增）。office_* 用上游返回的下划线键名。
    let profile = if iam {
        Some(super::iam::user_info(&access_token).await?)
    } else {
        None
    };
    let claims = super::jwt::decode_jwt_claims(&access_token);
    let user_id = profile
        .as_ref()
        .and_then(|profile| profile.get("id"))
        .and_then(Value::as_str)
        .map(str::to_string)
        .or_else(|| {
            claims
                .as_ref()
                .map(super::jwt::extract_user_id)
                .filter(|value| !value.is_empty())
        })
        .unwrap_or_else(|| "unknown".to_string());
    let mut secret = serde_json::Map::new();
    secret.insert(
        "accessToken".to_string(),
        Value::String(access_token.clone()),
    );
    if !iam {
        secret.insert("refreshToken".to_string(), Value::String(refresh_token));
    }
    secret.insert("userId".to_string(), Value::String(user_id.clone()));
    if let Some(expires_at) = super::jwt::jwt_expiry_ms(&access_token) {
        secret.insert("expiresAt".to_string(), Value::from(expires_at));
    }
    for key in ["office_identity", "office_org_name", "office_org_role"] {
        let value = data
            .get(key)
            .filter(|value| value.as_str().is_some_and(|text| !text.trim().is_empty()))
            .or_else(|| profile.as_ref().and_then(|profile| profile.get(key)))
            .map(super::jwt::js_text)
            .map(|text| text.trim().to_string())
            .unwrap_or_default();
        if !value.is_empty() {
            secret.insert(key.to_string(), Value::String(value));
        }
    }
    if !secret.contains_key("office_identity") && iam {
        secret.insert(
            "office_identity".to_string(),
            Value::String("personal".to_string()),
        );
    }
    let display = profile
        .as_ref()
        .and_then(|profile| profile.get("name"))
        .and_then(Value::as_str)
        .map(str::to_string)
        .unwrap_or_else(|| {
            claims
                .as_ref()
                .map(super::jwt::display_name)
                .unwrap_or_default()
        });
    let name = if display.trim().is_empty() {
        format!("账号 {user_id}")
    } else {
        display
    };
    let secret = Value::Object(secret);
    Ok(agent2api_provider_protocol::NormalizedAccount {
        public: crate::providers::raccoon::account_view(&secret, &name),
        secret,
        identity: format!("user-{user_id}"),
        desktop: false,
    })
}
