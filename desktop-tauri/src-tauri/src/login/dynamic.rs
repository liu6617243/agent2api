//! 动态提供商（插件 / 脚本）登录窗口、导航策略与 Cookie / 回调捕获。

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

use serde_json::{json, Value};
use tauri::{AppHandle, Manager, WebviewUrl, WebviewWindowBuilder};

use super::{
    clear_active_login, emit_login_progress, emit_login_progress_detail, is_social_identity_host,
    kuku_cookie_snapshot, kuku_log_bduss_candidates, kuku_login_url, login_is_current,
    login_is_current_for, login_window_label, open_in_browser, poll_once, read_window_cookies,
    result, social_restore_script, task_gone, LoginTarget, PollOutcome,
};
use crate::login_profile::LoginProfile;

#[derive(Clone)]
pub(super) struct DynamicNavigation {
    hosts: Vec<String>,
    pub(super) callbacks: Vec<url::Url>,
    /// 插件申报的**本机登录页**（`127.0.0.1:<port>` 这类）。
    ///
    /// ── 为什么需要单独一列 ──────────────────────────────────
    /// 网关原先只允许「HTTPS 授权页」与「授权地址里登记的回环回调」两种
    /// 地址。有些插件（AStudio）的登录页本身就是回环 HTTP 页面（要跑极验
    /// 滑块），既不是 HTTPS 也不是回调；不单独放行的话点「登录」直接报
    /// 「登录链接不是允许的 HTTPS 站点或合法本机回调地址」。
    /// 只接受**带显式端口的回环主机**，且必须由插件在 `allowedHosts` 里
    /// 明确申报，不放宽任何非回环地址。
    loopback_pages: Vec<(String, u16)>,
    allow_https_popups: bool,
    direct_loopback_callback: bool,
    social_restore: bool,
}

/// 读取插件在 `started.login_ui.<key>` 或顶层 `started.<key>` 声明的可选布尔值。
fn login_ui_bool(started: &Value, key: &str) -> Option<bool> {
    started
        .get("login_ui")
        .and_then(|ui| ui.get(key))
        .and_then(Value::as_bool)
        .or_else(|| started.get(key).and_then(Value::as_bool))
}

/// 专用 Cookie 捕获窗口受宿主机安全策略硬锁定，禁止被插件声明放宽导航或弹窗规则。
fn is_restricted_cookie_provider(provider: &str) -> bool {
    matches!(provider, "kuku" | "dumate" | "doubaowork" | "deepseek-web")
        || crate::server::core::providers::monkeycode::Region::from_provider_id(provider).is_some()
}

/// 解析插件在 `started.callbackUrls` / `started.callbacks` 显式申报的回调地址列表。
/// 返回 `Ok(None)` 表示插件未显式申报，可按兼容逻辑回退；`Ok(Some(vec![]))` 表示显式申报为空。
fn parse_declared_callbacks(started: &Value) -> Result<Option<Vec<url::Url>>, String> {
    let raw = match started.get("callbackUrls").filter(|value| !value.is_null()) {
        Some(value) => Some(value),
        None => started.get("callbacks").filter(|value| !value.is_null()),
    };
    let Some(raw) = raw else {
        return Ok(None);
    };
    let items = raw
        .as_array()
        .filter(|items| items.len() <= 16)
        .ok_or_else(|| "登录回调地址列表格式无效".to_string())?;
    let mut parsed = Vec::with_capacity(items.len());
    for item in items {
        let text = item
            .as_str()
            .map(str::trim)
            .filter(|text| !text.is_empty())
            .ok_or_else(|| "登录回调地址格式无效".to_string())?;
        if text.chars().any(|ch| ch <= '\u{20}' || ch == '\u{7f}') {
            return Err("登录回调地址包含无效字符".to_string());
        }
        let url = url::Url::parse(text).map_err(|_| "登录回调地址无效".to_string())?;
        if matches!(url.scheme(), "file" | "javascript" | "data" | "about" | "blob") {
            return Err("登录回调地址使用了不允许的协议".to_string());
        }
        if url.host_str().is_none() || !url.username().is_empty() || url.password().is_some() {
            return Err("登录回调地址无效或包含用户信息".to_string());
        }
        if url.scheme() == "http" && !url.host_str().is_some_and(is_loopback_host) {
            return Err("HTTP 登录回调地址仅允许本机回环主机".to_string());
        }
        parsed.push(url);
    }
    Ok(Some(parsed))
}

/// `127.0.0.1:1234` / `localhost:1234` / `[::1]:1234` → (host, port)。
pub(super) fn loopback_page(value: &str) -> Option<(String, u16)> {
    let text = value.trim().to_ascii_lowercase();
    for host in ["127.0.0.1", "localhost", "[::1]"] {
        if let Some(rest) = text.strip_prefix(host) {
            if let Some(port) = rest.strip_prefix(':') {
                if let Ok(port) = port.parse::<u16>() {
                    if port > 0 {
                        return Some((host.to_string(), port));
                    }
                }
            }
            return None;
        }
    }
    None
}

impl DynamicNavigation {
    pub(super) fn new(provider: &str, auth: &url::Url, started: &Value) -> Result<Self, String> {
        let raw = match started.get("allowedHosts") {
            None | Some(Value::Null) => Vec::new(),
            Some(Value::Array(items)) => items.iter().map(|value| {
                value.as_str().ok_or("登录域名白名单格式无效".to_string())
                    .map(|text| text.trim().to_string())
            }).collect::<Result<Vec<_>, String>>()?,
            Some(_) => return Err("登录域名白名单格式无效".into()),
        };
        let mut hosts = Vec::new();
        let mut loopback_pages = Vec::new();
        for item in raw {
            if let Some(page) = loopback_page(&item) {
                loopback_pages.push(page);
                continue;
            }
            let host = item
                .trim_start_matches("*.")
                .trim_end_matches('.')
                .to_ascii_lowercase();
            if host.is_empty() { return Err("登录域名白名单含有空主机".to_string()); }
            hosts.push(host);
        }
        let mut callbacks = crate::script_login::loopback_targets(started)?;
        let declared_callbacks = parse_declared_callbacks(started)?;
        let has_declared_callbacks = declared_callbacks.is_some();
        if let Some(declared) = declared_callbacks {
            callbacks.extend(declared);
        }
        let mut capture = |key: &str, value: &str| {
            if matches!(key, "redirect_uri" | "redirect" | "redirect_url" | "callback_url"
                | "auth_callback_url" | "navigate_uri" | "return_url") {
                if let Ok(callback) = url::Url::parse(value) {
                    // ── 只有「本进程能接收」的地址才算回调 ──────────────
                    // 同一个键名在不同家里含义完全不同：
                    //   - catpaw 的 `redirect` 是回环接收端（`127.0.0.1:<port>`）
                    //   - zcode 的 `redirect` 是自定义协议（`zcode://oauth/callback`）
                    //   - dumate 的 `redirect` 是**登录后落地页**
                    //     （`https://console.bce.baidu.com/`）—— 不是接收端
                    //
                    // 不区分的话，dumate 登录成功后跳落地页会被判成「回调」，
                    // 于是**整条 URL** 被当成凭据提交（实测长度 46、首字符 'h'，
                    // 正是 `https://console.bce.baidu.com/?_=<时间戳>`）→
                    // 插件按 Cookie 解析必失败，报「返回了登录页而不是数据」。
                    //
                    // 判据：`http`/`https` 必须是**回环主机**；其它 scheme
                    // （自定义协议）本来就只能由本机注册的 handler 接收。
                    let receivable = match callback.scheme() {
                        "http" | "https" => callback
                            .host_str()
                            .is_some_and(|host| matches!(host, "localhost" | "127.0.0.1" | "[::1]")),
                        _ => true,
                    };
                    if receivable
                        && callback.host_str().is_some()
                        && callback.username().is_empty()
                        && callback.password().is_none()
                    {
                        callbacks.push(callback);
                    }
                }
            }
        };
        for (key, value) in auth.query_pairs() { capture(&key, &value); }
        // SPA 授权页也会把 redirect_uri 放在 hash 路由的查询串里。
        if let Some((_, query)) = auth.fragment().and_then(|fragment| fragment.split_once('?')) {
            for (key, value) in url::form_urlencoded::parse(query.as_bytes()) { capture(&key, &value); }
        }
        if started.get("captureCallback").and_then(Value::as_bool) == Some(false) {
            callbacks.clear();
        } else if !has_declared_callbacks && provider == "raccoon" {
            callbacks.push(url::Url::parse("office-raccoon://auth/callback")
                .map_err(|_| "小浣熊固定回调地址无效")?);
        }
        let restricted = is_restricted_cookie_provider(provider);
        let allow_https_popups = !restricted
            && login_ui_bool(started, "allowHttpsPopups").unwrap_or(false);
        let direct_loopback_callback = !restricted
            && login_ui_bool(started, "directLoopbackCallback").unwrap_or(provider == "codearts");
        let social_restore = provider == "workbuddy-intl"
            && login_ui_bool(started, "socialRestore").unwrap_or(false);
        Ok(Self {
            hosts,
            callbacks,
            loopback_pages,
            allow_https_popups,
            direct_loopback_callback,
            social_restore,
        })
    }

    /// 仅对 WorkBuddy 国际版内嵌窗口生效；优先采用插件声明，未声明时回退前端请求值。
    pub(super) fn resolve_social_restore(
        &mut self,
        provider: &str,
        mode: &str,
        started: &Value,
        requested: bool,
    ) -> bool {
        let enabled = mode == "embedded"
            && provider == "workbuddy-intl"
            && login_ui_bool(started, "socialRestore").unwrap_or(requested);
        self.social_restore = enabled;
        enabled
    }

    pub(super) fn allow_https_popups(&self) -> bool {
        self.allow_https_popups
    }

    pub(super) fn direct_loopback_callback(&self) -> bool {
        self.direct_loopback_callback
    }

    pub(super) fn redirect_popups_to_main(&self) -> bool {
        self.direct_loopback_callback && !self.allow_https_popups
    }

    pub(super) fn is_callback(&self, url: &url::Url) -> bool {
        if matches!(url.scheme(), "file" | "javascript" | "data" | "about" | "blob") { return false; }
        if matches!(url.scheme(), "https" | "http") && !self.allows(url) { return false; }
        self.matches_callback(url)
    }

    pub(super) fn matches_loopback_page(&self, url: &url::Url) -> bool {
        let Some(host) = url.host_str() else { return false; };
        let Some(port) = url.port_or_known_default() else { return false; };
        self.loopback_pages.iter().any(|(page_host, page_port)| {
            host.eq_ignore_ascii_case(page_host) && port == *page_port
        })
    }

    fn matches_callback(&self, url: &url::Url) -> bool {
        url.username().is_empty() && url.password().is_none() && self.callbacks.iter().any(|target| {
            url.scheme() == target.scheme() && url.host_str().zip(target.host_str())
                .is_some_and(|(host, target_host)| {
                    host.eq_ignore_ascii_case(target_host)
                        || (url.scheme() == "http" && target.port().is_some()
                            && is_loopback_host(host) && is_loopback_host(target_host))
                })
                && url.port_or_known_default() == target.port_or_known_default()
                && (url.path() == target.path()
                    || (url.scheme() == "http" && target.port().is_some()
                        && target.host_str().is_some_and(is_loopback_host)
                        && target.path() == "/"))
                && url.fragment().is_none()
        })
    }

    pub(super) fn has_local_callback(&self) -> bool {
        self.callbacks.iter().any(|target| {
            !matches!(target.scheme(), "http" | "https")
                || (target.scheme() == "http" && target.host_str().is_some_and(is_loopback_host))
        })
    }

    pub(super) fn allows(&self, url: &url::Url) -> bool {
        if !url.username().is_empty() || url.password().is_some() { return false; }
        if url.as_str() == "about:blank" { return true; }
        let Some(host) = url.host_str() else { return false; };
        match url.scheme() {
            "https" => self.hosts.is_empty() || self.hosts.iter().any(|item| {
                host.eq_ignore_ascii_case(item) || host.to_ascii_lowercase().ends_with(&format!(".{item}"))
            }) || (self.social_restore && is_social_identity_host(host)),
            // HTTP 只用于授权地址实际登记的回环 callback，或插件明确申报的
            // 本机登录页；仅白名单写 localhost 不够。
            "http" => is_loopback_host(host)
                && (self.matches_callback(url) || self.matches_loopback_page(url)),
            _ => false,
        }
    }
}

pub(super) fn is_loopback_host(host: &str) -> bool {
    host.eq_ignore_ascii_case("localhost") || matches!(host, "127.0.0.1" | "[::1]")
}

pub(super) fn dumate_login_url(url: &url::Url) -> bool {
    url.scheme() == "https" && url.username().is_empty() && url.password().is_none()
        && url.port_or_known_default() == Some(443)
        && url.host_str().is_some_and(|host| matches!(host,
            "console.bce.baidu.com" | "login.bce.baidu.com" | "passport.baidu.com" | "wappass.baidu.com" | "www.dumate.cn"))
}

/// 本次 DuMate 官方窗口的最小 Cookie 投影，不查看用户系统浏览器。
pub(super) fn dumate_cookie_payload(cookies: &[tauri::webview::Cookie<'static>]) -> Option<String> {
    if cookies.len() > 2048 { return None; }
    let mut rows = Vec::new();
    let mut session = false;
    let mut csrf = false;
    let mut bytes = 0usize;
    for cookie in cookies {
        let Some(domain) = cookie.domain() else { continue; };
        let domain = domain.trim_start_matches('.').to_ascii_lowercase();
        let name = cookie.name();
        let bce = matches!(domain.as_str(), "bce.baidu.com" | "console.bce.baidu.com");
        let baidu = domain == "baidu.com" || domain.ends_with(".baidu.com");
        let product = domain == "dumate.cn" || domain.ends_with(".dumate.cn");
        if !(baidu || product) || !matches!(name,
            "BDUSS" | "BDUSS_BFESS" | "STOKEN" | "STOKEN_BFESS" | "PTOKEN" | "BAIDUID" | "BAIDUID_BFESS"
            | "bce-long-term-sessionid" | "bce-sessionid" | "bce-user-info" | "sec-token") { continue; }
        let value = cookie.value();
        if value.is_empty() || value.len() > 16 * 1024 || value.chars().any(char::is_control)
            || cookie.expires_datetime().is_some_and(|at| at.unix_timestamp() <= chrono::Utc::now().timestamp()) { continue; }
        bytes = bytes.checked_add(name.len() + value.len())?;
        if bytes > 48 * 1024 || rows.len() >= 256 { return None; }
        session |= bce && name == "bce-long-term-sessionid";
        csrf |= bce && name == "bce-user-info";
        let mut row = json!({"name":name,"value":value,"domain":domain,"path":cookie.path().unwrap_or("/")});
        if let Some(at) = cookie.expires_datetime() { row["expirationDate"] = json!(at.unix_timestamp()); }
        rows.push(row);
    }
    if !session || !csrf { return None; }
    serde_json::to_string(&json!({"cookies":rows,"webOrigin":"https://console.bce.baidu.com"})).ok()
}

/// 提交动态登录窗口拦截到的回调 URL；支持多跳授权（如 CodeArts 返回 `nextUrl`）和可重试提示。
pub(super) async fn submit_dynamic_callback(
    target: &LoginTarget,
    app: &AppHandle,
    window_label: &str,
    policy: &DynamicNavigation,
    seen: &Arc<AtomicBool>,
    login_state: &str,
    callback_url: &str,
) {
    let payload = json!({ "state": login_state, "callbackUrl": callback_url });
    match target
        .call("POST", "/api/session/login/callback", Some(&payload))
        .await
    {
        Ok(reply) => {
            if reply.get("retryable").and_then(Value::as_bool) == Some(true) {
                seen.store(false, Ordering::SeqCst);
                eprintln!("[login] 登录回调未被接受，等待重新授权");
                return;
            }
            if let Some(next_raw) = reply
                .get("nextUrl")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|value| !value.is_empty())
            {
                if let Ok(next_url) = url::Url::parse(next_raw) {
                    if next_url.scheme() == "https" && policy.allows(&next_url) {
                        seen.store(false, Ordering::SeqCst);
                        if let Some(window) = app.get_webview_window(window_label) {
                            let _ = window.navigate(next_url);
                        }
                        eprintln!("[login] 登录回调要求继续授权，已跳转下一步页面");
                        return;
                    }
                }
            }
            eprintln!("[login] 已捕获登录回调并提交给网关");
        }
        Err(_) => eprintln!("[login] 提交登录回调失败，请查看登录进度提示"),
    }
}

/// 区分真正的凭据/安全校验拒绝与 WebView2 初始化/跳转期间的瞬时读取失败。
pub(super) fn is_fatal_cookie_read_error(message: &str) -> bool {
    message.contains("数量异常")
        || message.contains("数量超过读取上限")
        || message.contains("格式无效")
        || message.contains("出现不同 Session")
}

/// 动态流程独立于旧 Cookie/自定义协议支路；空 URL 也有流程，只跳过开页。
pub(super) async fn run_dynamic_login(
    app: &AppHandle, target: &LoginTarget, provider: &str, flow: &str, auth_url: &str, mode: &str,
    auto_open_browser: bool, social_restore: bool, started: &Value, instructions: &str,
) -> Result<Value, String> {
    let mut profile = None;
    let mut window = None;
    let webview_capture = if started.get("webviewCapture").is_some_and(|v| !v.is_null()) {
        Some(agent2api_server::server::core::plugin_host::parse_webview_capture_rule(
            &started["webviewCapture"],
        )?)
    } else {
        None
    };
    let use_declarative_capture = webview_capture.is_some();
    if use_declarative_capture && mode == "external" {
        return Err("此网页登录方式需要桌面应用内嵌窗口，请改用内嵌窗口或粘贴凭据".into());
    }
    // 库库只读取本次独立的官方主站窗口，不接受插件自报 Cookie 捕获配置。
    let capture_kuku = !use_declarative_capture && provider == "kuku";
    let capture_dumate = !use_declarative_capture && provider == "dumate";
    let capture_doubao = !use_declarative_capture && provider == "doubaowork";
    let monkeycode_region = if use_declarative_capture {
        None
    } else {
        crate::server::core::providers::monkeycode::Region::from_provider_id(provider)
    };
    if let Some(region) = monkeycode_region {
        let expected = match region {
            crate::server::core::providers::monkeycode::Region::Cn => "https://monkeycode-ai.com/login",
            crate::server::core::providers::monkeycode::Region::Intl => "https://monkeycode-ai.net/login",
        };
        if mode != "embedded" || auth_url != expected {
            return Err("MonkeyCode 网页登录需要桌面应用内的对应地区官方窗口，请改用粘贴 Session".into());
        }
    }
    // ── 百度搭子：只走内置窗口自动捕获 ──────────────────────────────
    // 登录态在百度域 Cookie 里（BDUSS / bce-long-term-sessionid / bce-user-info），
    // 只有内置窗口的 cookie store 读得到；系统浏览器在进程外，壳读不到，也没有
    // 回环回调可等。所以 external 模式在这条路上**不会自动完成**，与「手动粘贴
    // Cookie 字符串」完全重复，还让用户以为登录完就自动添加 —— 桌面壳直接拒绝，
    // 与 kuku / orcaterm 同一条口径。
    // （网页端 / 手机端没有内置窗口，仍走网关的 external + 手工回填，不经本函数。）
    if capture_dumate && mode == "external" {
        return Err(
            "百度搭子的登录态只能由内置窗口读取，请用「内置窗口」发起，或改用「手动粘贴 Cookie 字符串」添加账号"
                .to_string(),
        );
    }
    if capture_dumate && auth_url != "https://login.bce.baidu.com/?from=oa_dumate&redirect=https%3A%2F%2Fconsole.bce.baidu.com%2F" {
        return Err("百度搭子网页登录请使用官方登录页".into());
    }
    if capture_kuku && (mode == "external" || auth_url != "https://kuku.baidu.com/") {
        return Err("库库网页登录需要桌面应用内的官方主站窗口，请改用粘贴 Cookie".into());
    }
    let managed = started["managedLogin"] == true;
    if !auth_url.trim().is_empty() {
        if auth_url.chars().any(|ch| ch <= '\u{20}' || ch == '\u{7f}') {
            return Err("登录链接包含无效字符".into());
        }
        let auth = url::Url::parse(auth_url).map_err(|_| "登录链接无效")?;
        let mut policy = DynamicNavigation::new(provider, &auth, started)?;
        let enable_social_restore = !use_declarative_capture
            && policy.resolve_social_restore(provider, mode, started, social_restore);
        if target.is_remote() && policy.matches_loopback_page(&auth) {
            return Err("此登录方式依赖网关本机回环页面，连接远程服务器时无法直接打开；请改用凭证粘贴或其他登录方式。".into());
        }
        if let Some(rule) = &webview_capture {
            if !rule.allows_start_url(auth_url) {
                return Err("网页登录起始地址不在声明的目标来源或允许域名内".into());
            }
        } else if !policy.allows(&auth) {
            return Err("登录链接不是允许的 HTTPS 站点或合法本机回调地址".into());
        }
        if mode == "external" {
            let mut browser_opened = false;
            if auto_open_browser && std::env::var("WORKBUDDY_SKIP_OPEN_BROWSER").as_deref() != Ok("1") {
                open_in_browser(auth_url)?;
                browser_opened = true;
            }
            let mut progress_started = started.clone();
            if target.is_remote() && !managed && policy.has_local_callback() {
                progress_started["manualCallback"] = json!(true);
            }
            emit_login_progress_detail(
                app,
                flow,
                &progress_started,
                instructions,
                None,
                Some(auth_url),
                Some(browser_opened),
            );
        } else {
            let login_profile = LoginProfile::new()?;
            let nav_policy = policy.clone();
            let nav_state = flow.to_string();
            let popup_state = nav_state.clone();
            let seen = Arc::new(AtomicBool::new(false));
            let nav_seen = seen.clone();
            let nav_target = target.clone();
            let popup_target = target.clone();
            let direct_callback = !target.is_remote() && policy.direct_loopback_callback();
            // 华为云登录页（auth.huaweicloud.com）把 IAM 用户、华为账号、企业联邦等入口
            // 用 window.open(…, "_blank") 打开；通用行为由插件经 `login_ui` / 顶层字段声明：
            // - directLoopbackCallback：依赖主窗口直连本机回环回调，改道在当前窗口打开；
            // - allowHttpsPopups：依赖原窗口保留 service= 回调链，放行独立 HTTPS 弹窗。
            // 未声明的旧版 codearts 在 DynamicNavigation::new 中保持兼容回退。
            let redirect_popups_to_main = policy.redirect_popups_to_main();
            let allow_https_popups = policy.allow_https_popups();
            let restricted_cookie_window = use_declarative_capture || is_restricted_cookie_provider(provider);
            let nav_capture = webview_capture.clone();
            let popup_capture = webview_capture.clone();
            let app_for_nav = app.clone();
            let app_for_popup = app.clone();
            let window_label = login_window_label(flow);
            let nav_window_label = window_label.clone();
            let popup_window_label = window_label.clone();
            let built = login_profile
                .apply(WebviewWindowBuilder::new(app, window_label.clone(), WebviewUrl::External(auth)))
                .general_autofill_enabled(false)
                .title(format!("登录 {} 账号", crate::server::core::providers::label_of(provider)))
                .inner_size(1100.0, 820.0).min_inner_size(760.0, 560.0).center()
                .on_navigation(move |url| {
                    if let Some(rule) = &nav_capture {
                        return rule.allows_navigation(url);
                    }
                    if nav_policy.is_callback(url) {
                        if direct_callback { return true; }
                        // ── 百度搭子不走 URL 回调 ──────────────────────────
                        // 它的凭据是窗口里的 cookie store（下面的 `capture_dumate`
                        // 分支负责读），不是「回调地址里的一次性 code」。
                        //
                        // 不排除的话，百度登录成功后跳的 `postlogin?...` 会被
                        // `is_callback` 判成回调，于是**整条 URL** 被当成凭据提交
                        // （实测长度 46、首字符 'h'）→ 插件按 Cookie 解析必失败，
                        // 报「返回了登录页而不是数据」。窗口也会被 `return false` 拦下。
                        if capture_dumate {
                            return true;
                        }
                        if !nav_seen.swap(true, Ordering::SeqCst) {
                            let target = nav_target.clone();
                            let app = app_for_nav.clone();
                            let label = nav_window_label.clone();
                            let policy = nav_policy.clone();
                            let seen_flag = nav_seen.clone();
                            let state = nav_state.clone();
                            let callback = url.as_str().to_string();
                            tauri::async_runtime::spawn(async move {
                                submit_dynamic_callback(&target, &app, &label, &policy, &seen_flag, &state, &callback).await;
                            });
                        }
                        return false;
                    }
                    nav_policy.allows(url)
                })
                .on_new_window(move |url, _| {
                    if let Some(rule) = &popup_capture {
                        if rule.allow_https_popups
                            && url.scheme() == "https"
                            && rule.allows_navigation(&url)
                        {
                            return tauri::webview::NewWindowResponse::Allow;
                        }
                        return tauri::webview::NewWindowResponse::Deny;
                    }
                    if !restricted_cookie_window
                        && ((direct_callback && policy.is_callback(&url))
                            || (redirect_popups_to_main && url.as_str() != "about:blank" && !policy.is_callback(&url) && policy.allows(&url)))
                    {
                        let handle = app_for_popup.clone();
                        let label = popup_window_label.clone();
                        tauri::async_runtime::spawn(async move {
                            if let Some(window) = handle.get_webview_window(&label) { let _ = window.navigate(url); }
                        });
                        return tauri::webview::NewWindowResponse::Deny;
                    }
                    if !restricted_cookie_window
                        && allow_https_popups
                        && url.scheme() == "https"
                        && !policy.is_callback(&url)
                        && policy.allows(&url)
                    {
                        return tauri::webview::NewWindowResponse::Allow;
                    }
                    if capture_doubao && crate::doubaowork_login::allowed(&url) && policy.allows(&url) {
                        return tauri::webview::NewWindowResponse::Allow;
                    }
                    if capture_kuku && kuku_login_url(&url) && policy.allows(&url) {
                        return tauri::webview::NewWindowResponse::Allow;
                    }
                    if monkeycode_region.is_some_and(|region| crate::monkeycode_login::allowed(&url, region)) && policy.allows(&url) {
                        return tauri::webview::NewWindowResponse::Allow;
                    }
                    if capture_dumate && dumate_login_url(&url) && policy.allows(&url) {
                        return tauri::webview::NewWindowResponse::Allow;
                    }
                    if policy.is_callback(&url) && !seen.swap(true, Ordering::SeqCst) {
                        let target = popup_target.clone();
                        let app = app_for_popup.clone();
                        let label = popup_window_label.clone();
                        let policy = policy.clone();
                        let seen_flag = seen.clone();
                        let state = popup_state.clone();
                        let callback = url.as_str().to_string();
                        tauri::async_runtime::spawn(async move {
                            submit_dynamic_callback(&target, &app, &label, &policy, &seen_flag, &state, &callback).await;
                        });
                    }
                    tauri::webview::NewWindowResponse::Deny
                });
            // 豆包工作没有协议回跳；只在本家的独立窗口记录原官方请求设备上下文。
            // WorkBuddy 国际版按声明或用户勾选注入第三方登录入口恢复脚本。
            let built = if capture_doubao {
                built.initialization_script(crate::doubaowork_login::capture_script())
            } else if enable_social_restore {
                built.initialization_script_for_all_frames(social_restore_script())
            } else { built };
            let built = built.build().map_err(|_| "打开登录窗口失败")?;
            let handle = app.clone();
            let state = flow.to_string();
            let close_target = target.clone();
            built.on_window_event(move |event| {
                if matches!(event, tauri::WindowEvent::CloseRequested { .. })
                    && login_is_current(&handle, &state)
                {
                    clear_active_login(&handle, &state);
                    let payload = json!({ "state": state });
                    let target = close_target.clone();
                    tauri::async_runtime::spawn(async move {
                        let _ = target.call("POST", "/api/session/login/cancel", Some(&payload)).await;
                    });
                }
            });
            window = Some(built);
            profile = Some(login_profile);
        }
    }
    // pollIntervalMs=0 只说明插件如何完成流程，不能关闭网关 /wait 轮询。
    let interval = Duration::from_millis(started.get("pollIntervalMs").and_then(Value::as_u64)
        .filter(|value| *value > 0).unwrap_or(2_000).clamp(1_000, 30_000));
    let timeout = Duration::from_millis(if managed {
        started["remainingMs"].as_u64().unwrap_or(0).min(15 * 60 * 1000)
    } else {
        started.get("timeoutMs").and_then(Value::as_u64)
            .filter(|value| *value > 0)
            .map(|value| value.clamp(60_000, 15 * 60 * 1000))
            .unwrap_or_else(|| crate::server::core::providers::subscriptions::login_timeout_ms(provider))
    });
    let deadline = tokio::time::Instant::now() + timeout;
    let mut last_hint = None;
    let capture_cookie = !use_declarative_capture
        && crate::script_login::captures_wps(provider, mode, started);
    let mut declarative_state = super::webview_capture::CaptureState::default();
    let mut cookie_submitted = false;
    let mut doubao_submitted = false;
    let mut kuku_submitted = false;
    let mut kuku_bduss_seen: Option<((String, String), tokio::time::Instant)> = None;
    let mut kuku_last_log: Option<(usize, bool)> = None;
    let mut dumate_submitted = false;
    let mut dumate_cookie_seen: Option<(String, tokio::time::Instant)> = None;
    let mut monkeycode_submitted = false;
    // ── CodeArts：会话与票根只能在登录窗口还活着时抓 ──────────────
    //
    // ⚠️ **位置就是这条链的全部**（2026-12-12 三次修复的教训）：
    // CodeArts 走的是**本函数**（`start_with_options` → `run_dynamic_login`），
    // 而 `run_embedded_with_proxy` 只服务 raccoon / kuku / orcaterm / catpaw
    // 这些专用入口。前两次修复（`a393b1b2` 的「等待循环里攒票根」、
    // `a89e8c4d` 的「`cookies_for_url` 按域读」）都写在那边 —— 对 CodeArts
    // 是**死代码**，一次都没执行过，所以「有效期列空着」始终没修好。
    // 抓取实现本身（`capture_codearts_web`）是共用的，不要再复制一份。
    let mut codearts_capture = crate::codearts_login::Captured::default();
    let mut cookie_read_failures: u32 = 0;
    const MAX_COOKIE_READ_FAILURES: u32 = 15;
    let window_label_for_loop = login_window_label(flow);
    // 窗口刚创建完成时 WebView2 CookieManager/页面尚未就绪，留出短暂缓冲，避免首拍读窗失败直接关窗。
    if window.is_some()
        && (use_declarative_capture
            || capture_cookie
            || capture_doubao
            || monkeycode_region.is_some()
            || capture_kuku
            || capture_dumate)
    {
        tokio::time::sleep(Duration::from_millis(600)).await;
    }
    let result = loop {
        if !login_is_current_for(app, flow, target) { break Ok(json!({ "ok": false, "canceled": true })); }
        if tokio::time::Instant::now() >= deadline { break Err(format!("登录等待超时（{} 分钟），请重试", timeout.as_secs() / 60)); }
        if window.is_some()
            && app.get_webview_window(&window_label_for_loop).is_none()
        {
            break Ok(json!({ "ok": false, "canceled": true }));
        }
        if let Some(rule) = webview_capture.as_ref().filter(|_| !declarative_state.submitted) {
            if let Some(window) = &window {
                match super::webview_capture::poll(window, rule, &mut declarative_state).await {
                    Ok(Some(payload)) if login_is_current_for(app, flow, target) => {
                        cookie_read_failures = 0;
                        // 凭据仅提交一次，未知请求结果继续由原 /wait 确认。
                        declarative_state.submitted = true;
                        let _ = target
                            .call(
                                "POST",
                                "/api/session/login/callback",
                                Some(&json!({ "state": flow, "callbackUrl": payload })),
                            )
                            .await;
                    }
                    Ok(_) => { cookie_read_failures = 0; }
                    Err(error) => {
                        if app.get_webview_window(&window_label_for_loop).is_none()
                            || !login_is_current_for(app, flow, target)
                        {
                            break Ok(json!({ "ok": false, "canceled": true }));
                        }
                        cookie_read_failures += 1;
                        eprintln!("[login] 读取声明式网页登录窗口暂未就绪（第 {cookie_read_failures} 次）: {error}");
                        if is_fatal_cookie_read_error(&error) || cookie_read_failures >= MAX_COOKIE_READ_FAILURES {
                            break Err("读取网页登录窗口失败，请重新发起或改用粘贴凭据".into());
                        }
                    }
                }
            }
        }
        if capture_cookie && !cookie_submitted {
            if let Some(window) = &window {
                match crate::script_login::wps_cookie(window).await {
                    Ok(Some(cookie)) if login_is_current_for(app, flow, target) => {
                        cookie_read_failures = 0;
                        let payload = json!({ "state": flow, "callbackUrl": cookie });
                        if target.call("POST", "/api/session/login/callback", Some(&payload)).await.is_err() {
                            break Err("WPS 登录凭据提交失败，请重新发起登录".into());
                        }
                        cookie_submitted = true;
                    }
                    Ok(_) => { cookie_read_failures = 0; }
                    Err(error) => {
                        if app.get_webview_window(&window_label_for_loop).is_none() || !login_is_current_for(app, flow, target) {
                            break Ok(json!({ "ok": false, "canceled": true }));
                        }
                        cookie_read_failures += 1;
                        eprintln!("[login] 读取 WPS 登录窗口 Cookie 暂未就绪（第 {cookie_read_failures} 次）: {error}");
                        if is_fatal_cookie_read_error(&error) || cookie_read_failures >= MAX_COOKIE_READ_FAILURES {
                            break Err("读取 WPS 登录窗口失败，请重试或改用粘贴 Cookie".into());
                        }
                    }
                }
            }
        }
        if capture_doubao && !doubao_submitted {
            if let Some(window) = &window {
                match crate::doubaowork_login::cookie(window).await {
                    Ok(Some(cookie)) if login_is_current_for(app, flow, target) => {
                        cookie_read_failures = 0;
                        // 先锁本次提交；请求未知时也不重复发送凭据，结果由原/wait回执确认。
                        doubao_submitted = true;
                        let _ = target.call("POST", "/api/session/login/callback",
                            Some(&json!({"state":flow,"callbackUrl":cookie}))).await;
                    }
                    Ok(_) => { cookie_read_failures = 0; }
                    Err(error) => {
                        if app.get_webview_window(&window_label_for_loop).is_none() || !login_is_current_for(app, flow, target) {
                            break Ok(json!({ "ok": false, "canceled": true }));
                        }
                        cookie_read_failures += 1;
                        eprintln!("[login] 读取豆包工作登录窗口 Cookie 暂未就绪（第 {cookie_read_failures} 次）: {error}");
                        if is_fatal_cookie_read_error(&error) || cookie_read_failures >= MAX_COOKIE_READ_FAILURES {
                            break Err("读取豆包工作登录窗口失败，请重新发起或改用凭据导入".into());
                        }
                    }
                }
            }
        }
        if let Some(region) = monkeycode_region.filter(|_| !monkeycode_submitted) {
            if let Some(window) = &window {
                match crate::monkeycode_login::credentials(window, region).await {
                    Ok(Some(credentials)) if login_is_current_for(app, flow, target) => {
                        cookie_read_failures = 0;
                        // 凭据只交给原 flow 一次；网络结果未知时由原 /wait 确认，不重放。
                        monkeycode_submitted = true;
                        let _ = target.call("POST", "/api/session/login/callback",
                            Some(&json!({"state":flow,"callbackUrl":credentials}))).await;
                    }
                    Ok(_) => { cookie_read_failures = 0; }
                    Err(error) => {
                        if app.get_webview_window(&window_label_for_loop).is_none() || !login_is_current_for(app, flow, target) {
                            break Ok(json!({ "ok": false, "canceled": true }));
                        }
                        cookie_read_failures += 1;
                        eprintln!("[login] 读取 MonkeyCode 登录窗口 Cookie 暂未就绪（第 {cookie_read_failures} 次）: {error}");
                        if is_fatal_cookie_read_error(&error) || cookie_read_failures >= MAX_COOKIE_READ_FAILURES {
                            break Err("读取 MonkeyCode 登录窗口失败，请重新发起或改用粘贴 Session".into());
                        }
                    }
                }
            }
        }
        if capture_kuku && !kuku_submitted {
            if let Some(window) = &window {
                if window.url().is_ok_and(|url| kuku_login_url(&url)) {
                    let cookies = match read_window_cookies(window).await {
                        Ok(cookies) => {
                            cookie_read_failures = 0;
                            Some(cookies)
                        }
                        Err(error) => {
                            if app.get_webview_window(&window_label_for_loop).is_none() || !login_is_current_for(app, flow, target) {
                                break Ok(json!({ "ok": false, "canceled": true }));
                            }
                            cookie_read_failures += 1;
                            eprintln!("[login] 读取库库登录窗口 Cookie 暂未就绪（第 {cookie_read_failures} 次）: {error}");
                            if cookie_read_failures >= MAX_COOKIE_READ_FAILURES {
                                break Err("读取库库登录窗口失败，请重新发起或改用粘贴 Cookie".into());
                            }
                            None
                        }
                    };
                    if let Some(cookies) = cookies {
                        let (cookie, bduss_key) = kuku_cookie_snapshot(&cookies);
                        let has_bduss = bduss_key.is_some();
                        if kuku_last_log != Some((cookies.len(), has_bduss)) {
                            eprintln!(
                                "[login] KukuAI Cookie 检测：共 {} 条，BDUSS {}（头长 {}）",
                                cookies.len(),
                                if has_bduss { "已出现" } else { "未出现" },
                                cookie.len()
                            );
                            kuku_last_log = Some((cookies.len(), has_bduss));
                        }
                        if !login_is_current_for(app, flow, target) {
                            break Ok(json!({ "ok": false, "canceled": true }));
                        }
                        if let Some(key) = bduss_key {
                            match &kuku_bduss_seen {
                                Some((previous, since)) if previous == &key && since.elapsed() >= Duration::from_secs(4) => {
                                    // 请求结果未知时不重放 Cookie，成功/失败仅由原任务 /wait 确认。
                                    kuku_submitted = true;
                                    kuku_bduss_seen = None;
                                    eprintln!("[login] KukuAI 会话已稳定，正在交回登录态…");
                                    if let Err(error) = target.call(
                                        "POST",
                                        "/api/session/login/callback",
                                        Some(&json!({"state":flow,"callbackUrl":cookie})),
                                    ).await {
                                        if target.is_remote() {
                                            eprintln!("[login] KukuAI 交回登录态请求未直接成功，将由轮询确认状态");
                                        } else {
                                            eprintln!("[login] KukuAI 交回登录态请求未直接成功: {error}");
                                        }
                                    }
                                }
                                Some((previous, _)) if previous == &key => {}
                                _ => {
                                    kuku_log_bduss_candidates(&cookies);
                                    eprintln!("[login] KukuAI 已发现 BDUSS，等 4 秒让会话稳定后再交回…");
                                    kuku_bduss_seen = Some((key, tokio::time::Instant::now()));
                                }
                            }
                        } else { kuku_bduss_seen = None; }
                    }
                }
            }
        }
        if capture_dumate && !dumate_submitted {
            if let Some(window) = &window {
                if window.url().is_ok_and(|url| dumate_login_url(&url)) {
                    let cookies = match read_window_cookies(window).await {
                        Ok(cookies) => {
                            cookie_read_failures = 0;
                            Some(cookies)
                        }
                        Err(error) => {
                            if app.get_webview_window(&window_label_for_loop).is_none() || !login_is_current_for(app, flow, target) {
                                break Ok(json!({ "ok": false, "canceled": true }));
                            }
                            cookie_read_failures += 1;
                            eprintln!("[login] 读取百度搭子登录窗口 Cookie 暂未就绪（第 {cookie_read_failures} 次）: {error}");
                            if cookie_read_failures >= MAX_COOKIE_READ_FAILURES {
                                break Err("读取百度搭子登录窗口失败，请重新发起或改用粘贴 Cookie".into());
                            }
                            None
                        }
                    };
                    if let Some(cookies) = cookies {
                        if !login_is_current_for(app, flow, target) { break Ok(json!({"ok":false,"canceled":true})); }
                        if let Some(cookie) = dumate_cookie_payload(&cookies) {
                            match &dumate_cookie_seen {
                                Some((previous, since)) if previous == &cookie && since.elapsed() >= Duration::from_secs(4) => {
                                    // 原 flow 的凭据只提交一次；未知提交结果继续由原 /wait 确认。
                                    dumate_submitted = true;
                                    let _ = target.call("POST", "/api/session/login/callback",
                                        Some(&json!({"state":flow,"callbackUrl":cookie}))).await;
                                    dumate_cookie_seen = None;
                                }
                                Some((previous, _)) if previous == &cookie => {}
                                _ => dumate_cookie_seen = Some((cookie, tokio::time::Instant::now())),
                            }
                        } else { dumate_cookie_seen = None; }
                    }
                }
            }
        }
        // ── CodeArts：边等边抓（详见上面 `codearts_capture` 的说明）──
        // 每 2 秒一拍，缺哪个补哪个；两样都齐了就不再读。一次
        // `cookies_for_url` 是毫秒级本地调用，代价可以忽略。
        // 这一拍不是唯一机会 —— 成功那一拍还会再补一次（见下面 Done 分支）。
        if provider == "codearts" && !codearts_capture.complete() {
            if let Some(window) = &window {
                if codearts_capture.session.is_none() {
                    codearts_capture.session = crate::codearts_login::capture_session(window).await;
                }
                if codearts_capture.tgc.is_none() {
                    codearts_capture.tgc = crate::codearts_login::capture(window).await;
                }
            }
        }
        match poll_once(target, flow).await {
            _ if !login_is_current_for(app, flow, target) => break Ok(json!({ "ok": false, "canceled": true })),
            _ if managed && tokio::time::Instant::now() >= deadline => break Err("托管登录已过期，请重新发起".into()),
            PollOutcome::Pending(hint) => {
                if hint != last_hint {
                    let mut progress = started.clone();
                    if managed { progress["remainingMs"] = json!(deadline.saturating_duration_since(tokio::time::Instant::now()).as_millis() as u64); }
                    emit_login_progress(app, flow, &progress, instructions, hint.as_deref());
                    last_hint = hint;
                }
            }
            PollOutcome::Done(payload) if managed => {
                match result::managed(&payload, provider, flow) {
                    Ok(()) => break Ok(json!({ "ok": true, "payload": payload, "external": mode == "external" })),
                    Err(error) => break Err(error),
                }
            }
            PollOutcome::Done(payload) => {
                // CodeArts：**窗口销毁之前**把门户会话与票根收下来。
                // 这段必须留在本函数 —— 见上面 `codearts_capture` 的注释。
                let mut payload = payload;
                if provider == "codearts" && !payload_has_warning(&payload) {
                    if let Some(window) = window.as_ref() {
                        if let Some(warning) =
                            capture_codearts_web(window, &payload, &codearts_capture).await
                        {
                            // 走 `as_object_mut` 而不是 `payload["warning"] = …`：
                            // 对非对象值 IndexMut 会 panic，而 release 是 panic=abort。
                            if let Some(object) = payload.as_object_mut() {
                                object.insert("warning".to_string(), json!(warning));
                            }
                        }
                    }
                }
                break Ok(json!({ "ok": true, "payload": payload, "external": mode == "external" }))
            }
            PollOutcome::Failed(error, Some(diagnostic)) => break Ok(json!({
                "ok": false, "canceled": false, "done": true, "error": error, "diagnostic": diagnostic,
            })),
            PollOutcome::Failed(error, None) => break Err(error),
            PollOutcome::Unreachable(error) if task_gone(&error) => break Ok(json!({ "ok": false, "canceled": true })),
            // 不记录 transport error 原文：它可能含带令牌的 URL。
            PollOutcome::Unreachable(_) => {}
        }
        tokio::time::sleep(interval).await;
    };
    if let Some(window) = window { let _ = window.destroy(); }
    drop(profile);
    result
}

/// `/wait` 的成功载荷里是否已经带了警告（有就不覆盖 —— 后端写的警告更权威）。
///
/// 三处都看：根层（KukuAI 那条链就是从根层的 `warning` 透到前端的
/// —— 见 `add-provider-blocks.tsx` 里读 `result.payload.warning` 那一段）、
/// `session` 里（各家 `mark_adapter_login_done` 写摘要的位置）、以及
/// `payload` 里（嵌套透传形态）。目前 CodeArts 这条链不会产出警告，这一层
/// 纯粹是防御：将来任一条链加上 warning 时，自动抓票根不该把它盖掉。
fn payload_has_warning(payload: &Value) -> bool {
    let non_empty = |value: Option<&Value>| {
        value
            .and_then(Value::as_str)
            .is_some_and(|warning| !warning.trim().is_empty())
    };
    non_empty(payload.get("warning"))
        || non_empty(payload.pointer("/session/warning"))
        || non_empty(payload.pointer("/payload/warning"))
}

/// **CodeArts 专有**：登录刚刚落定成功时，趁登录窗口还在，把**门户会话 cookie**
/// 与 `SSOTGC` 票根读出来写进账号。
///
/// ── 为什么会话 cookie 才是主角（2026-12-12 更正）──────────────
/// 界面上「最先到期 X 天后 Y 积分」的唯一来源是插件读 `portal/.../credit/*`
/// 的逐批明细，而那条链**只需要门户会话 cookie**（`devclouddevuibjJ_SESSION_ID`
/// + `devclouddevuibjtcftk`）。原先只抓票根、指望插件拿票根铸会话，但实测
/// 网页登录的 OAuth 授权链并不保证留下票根 —— 会话于是永远铸不出来，界面
/// 一直空着。所以这里先收会话（立刻见效），再收票根（长期保活）。
///
/// ── 返回值语义（务必读）──────────────────────────────────────
/// `Some(文案)` = **要告诉用户一件事**（抓到了但没存进去、或压根没抓到）。
/// `None` = 没什么可说的（存进去了，或这次不需要提示）。
///
/// ── 失败为什么都不阻断登录 ───────────────────────────────────
/// 会话与票根都是**可选增强**（没有它们，转发与余额照常，只是看不到到期时间、
/// 会话过期后不能自动续）。自动抓取任何一步失败都只降级成一条 warning，
/// 账号本身已经落库了 —— 把一次成功的登录变回失败是更坏的交换。
///
/// ── `cached` 为什么是必需参数（不是可选优化）────────────────────
/// 登录成功那一刻，窗口**已经**导航到 `http://127.0.0.1:<port>/oauth/callback`
/// 了（CodeArts 的回调由 portal 直接打到网关 loopback，见 `direct_callback`）。
/// 用 `window.cookies()` 读会按当前页面域过滤，两个域都是空。这里的读取走
/// `cookies_for_url`（按域读，与当前页面无关），所以现场补读本身是有效的；
/// `cached` 只是把等待循环里更早抓到的值优先用上，少一次读。
async fn capture_codearts_web(
    window: &tauri::WebviewWindow,
    payload: &Value,
    cached: &crate::codearts_login::Captured,
) -> Option<String> {
    let account_id = payload
        .pointer("/session/accountUid")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|id| !id.is_empty());
    let Some(account_id) = account_id else {
        eprintln!("[login] CodeArts 登录已完成，但载荷里没有账号 id：跳过自动抓取积分凭证");
        return None;
    };
    let mut captured = cached.clone();
    if captured.session.is_none() {
        captured.session = crate::codearts_login::capture_session(window).await;
    }
    if captured.tgc.is_none() {
        captured.tgc = crate::codearts_login::capture(window).await;
    }
    let mut problems: Vec<String> = Vec::new();
    if let Some(session) = captured.session.as_deref() {
        match crate::codearts_login::save_session(account_id, session).await {
            Ok(()) => {
                eprintln!("[login] CodeArts 登录态已顺手写入门户会话 cookie（账号 {account_id}）")
            }
            Err(error) => {
                eprintln!("[login] CodeArts 门户会话已抓到但未能写入账号：{error}");
                problems.push(format!("门户会话没能写进账号（{error}）"));
            }
        }
    }
    if let Some(tgc) = captured.tgc.as_deref() {
        match crate::codearts_login::save(account_id, tgc).await {
            Ok(()) => eprintln!("[login] CodeArts 登录态已顺手写入 SSO 票根（账号 {account_id}）"),
            Err(error) => {
                eprintln!("[login] CodeArts SSO 票根已抓到但未能写入账号：{error}");
                problems.push(format!("SSO 票根没能写进账号（{error}）"));
            }
        }
    }
    if !problems.is_empty() {
        return Some(format!(
            "这次登录抓到了积分凭证，但{}。不影响转发与余额查询；有效期会在下次刷新时补上。",
            problems.join("；")
        ));
    }
    if captured.session.is_none() && captured.tgc.is_none() {
        eprintln!(
            "[login] CodeArts 登录窗口里既没有门户会话也没有 SSOTGC（本次未自动配好积分凭证）"
        );
        return Some(
            "这次网页登录没有抓到积分凭证（门户会话与 SSO 票根都为空），\
             所以「最先到期」那一行暂时显示不出来。\
             不影响转发与余额查询；重新登录一次通常就能拿到。"
                .to_string(),
        );
    }
    None
}
