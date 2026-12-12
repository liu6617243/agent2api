//! CodeArts 网页登录时**顺手收下 SSO 票根**（`SSOTGC`），登录成功后自动写进账号。
//!
//! ── 为什么这条能自动、而「读系统浏览器 Cookie 库」不能 ──────────
//! 两样东西分在两个域：门户会话 cookie（`devclouddevuibjJ_SESSION_ID` +
//! `devclouddevuibjtcftk`）在 `codearts.huaweicloud.com`，SSO 票根（`SSOTGC`）
//! 在 `auth.huaweicloud.com`。登录窗口（`login.rs` 的 `run_embedded_with_proxy`）
//! 每次都用**全新临时数据目录**（`LoginProfile`），所以两样都只存在于**这个窗口
//! 自己的** Cookie 存储里 —— 壳侧读得到（含 HttpOnly），别处拿不到。
//!
//! ── 2026-12-12 实测更正：别指望「必然走一遍 SSO」──────────────
//! 这里原先写着「每次网页登录都必然完整走一遍华为云 SSO，于是必然留下票根」。
//! **那是错的**，代价是两次出包都没修好「有效期列空着」：
//!   - `portal/authorize` 收到请求就先 `Set-Cookie` 一条 `SESSION_ID`，然后返回
//!     一段 804 字节脚本 `location.replace('…/authui/login?service=…')` ——
//!     跳转是**页面 JS** 干的，服务端不保证它跑完；
//!   - 实测整轮网页登录可以在 **2 秒**内结束（`logs` 表 12:52:16 发起 → 12:52:18
//!     完成），窗口未必真的留下 `SSOTGC`，`hasSsoTgc` 于是恒为 false；
//!   - 而插件读逐批明细**只需要会话 cookie**（2026-12-12 用一条浏览器会话直接打
//!     `package/overview` 与 `credit/campaign/34`，都 200 且带回 `expireAt`）。
//! 所以抓取目标改成**会话优先、票根其次**，且读取一律走 `cookies_for_url`
//! （按域读）而不是 `cookies()`（按窗口当前页面域过滤 —— 登录成功那一刻窗口已经
//! 在 `127.0.0.1`，用它两个域都读不到，这是第一版修复无效的真正原因）。
//!
//! 与之相对，「去读系统浏览器的 Cookie 库」这条路在本仓走不通，两条硬理由：
//!   1. `LoginProfile` 是临时目录，系统浏览器的库根本不在它管辖内 —— 要去读
//!      别的进程的库，得自己定位 `%LOCALAPPDATA%\…\User Data\…\Network\Cookies`，
//!      再把 DPAPI 包裹的 os_crypt 主密钥解出来（壳 crate 连 `crypto` 模块都
//!      没有，那套代码只在插件里）；
//!   2. 更关键的是 Chromium M127+ 已切到 **App-Bound Encryption**（密文前缀
//!      `v20`），而仓库现有的 `decrypt_os_crypt_blob` 只认 `v10`（旧 AES-256-GCM）。
//!      2026-11-09 在本机实测：Chrome 的 `Cookies` 库里 `huaweicloud` 行数为 0，
//!      且所有密文都是 `v20` 前缀 —— 即便定位到库也解不开。
//!
//! ── 为什么不改成「用登录态换票根」的接口调用 ──────────────────
//! 华为云没有「给我一张 TGC」的端点：TGC 是 SSO 认证过程**当场下发**的
//! Set-Cookie，不是可换取的令牌。能换的只有 ST（一次性，几秒寿命）与
//! AK/SK/security token（那是另一条 OAuth 链的产物，与票根无关）。所以
//! 「从登录态拿票根」唯一可能的实现就是**从登录窗口的 Cookie 存储里读**。
//!
//! ── 谁调用它 ────────────────────────────────────────────────
//! `login.rs` 的 **`run_dynamic_login`** 等待循环（CodeArts 走 `start_with_options`
//! → `run_dynamic_login` 这条通用路径）边等边抓，并在 `/wait` 首次回 `done`
//! 那一拍、**窗口销毁之前**再补一次，拿到值调 [`save_session`] / [`save`] 打到
//! `PATCH /api/accounts/{id}` 的 `sessionCookie` / `ssoTgc` 键（与手工粘贴走
//! **同一条**写入实现）。
//!
//! ⚠️ **不要把它接回 `run_embedded_with_proxy`**：那个函数只服务 raccoon /
//! kuku / orcaterm / catpaw 等专用入口，CodeArts 永远不走它。2026-12-12 的
//! 两次修复都误写在那里，成了死代码，于是「有效期列空着」一直没修好。
//!
//! ── 硬约束 ──────────────────────────────────────────────────
//! 失败一律**静默降级为 `None` / `Err`**，绝不阻断登录：票根是可选增强，
//! 抓不到时账号照样落库（用户还能手工贴，见账号设置弹窗的说明）。

use std::time::Duration;

use serde_json::json;
use tauri::WebviewWindow;

/// 门户会话所在的域（`devclouddevuibjJ_SESSION_ID` / `devclouddevuibjtcftk` 在这里）。
///
/// ── 为什么这一条比票根更重要（2026-12-12 实测更正）────────────
/// 本模块原先只抓票根，前提是「票根 → 插件 `portal_session::mint` 铸出会话」。
/// 实测推翻了这个前提的一半：**网页登录的 OAuth 授权链不产生票根**
/// （`portal/authorize` 收到请求就 `Set-Cookie` 一条 `SESSION_ID` 并 302 到
/// `authui/login`，但整个授权可以在 2 秒内完成、窗口未必真的留下 `SSOTGC`）。
/// 而插件 `credits.rs` 读逐批明细**只需要会话 cookie 本身** —— 2026-12-12 用
/// 一条浏览器会话 cookie 直接打 `package/overview` 与 `credit/campaign/34`，
/// 两条都 200 且带回 `expireAt`。所以登录成功那一拍**直接收会话 cookie**
/// 比「先收票根再铸会话」少一跳、也少一个必然失败的假设。
const PORTAL_HOST: &str = "codearts.huaweicloud.com";
/// 会话 cookie 的主键（与插件 `codearts/credentials.rs::SESSION_COOKIE_KEY` 同值）。
pub const SESSION_COOKIE_KEY: &str = "devclouddevuibjJ_SESSION_ID";
/// 会话 cookie 的 CSRF 伴生键（与门户下发的同名 cookie 一致）。
///
/// ⚠️ **插件侧不使用这个键**（全仓 `cftk` 只出现在本文件）：它不会把它当
/// 请求头，只是随 `Cookie:` 一起发出去。所以「两键齐全」不是硬性前提 ——
/// 只有主键时同样要收下（见 [`session_of`] 的分支说明）。
pub const CFTK_COOKIE: &str = "devclouddevuibjtcftk";
/// 票根所在的域（**不是**门户域 `codearts.huaweicloud.com`）。
const TGC_HOST: &str = "auth.huaweicloud.com";
/// 带点的后缀形态：Cookie 的 Domain 属性常写成 `.auth.huaweicloud.com`。
const TGC_HOST_SUFFIX: &str = ".auth.huaweicloud.com";
/// Cookie 名。
const TGC_COOKIE: &str = "SSOTGC";
/// 票根的路径前缀（`auth.huaweicloud.com` 上就这一条是门户认的那张）。
const TGC_PATH_PREFIX: &str = "/authui";
/// 形状判据的长度下限（与网关 / 插件两侧 `looks_like_tgc` 同口径）。
const MIN_TGC_LEN: usize = 16;
/// 形状判据的长度上限（与网关 `MAX_SSO_TGC_LENGTH` 同值）。
const MAX_TGC_LEN: usize = 4096;
/// PATCH 冲突（插件刚落库、正在刷新凭证）后的重试间隔。
const SAVE_RETRY_DELAY: Duration = Duration::from_millis(300);

/// 这一段文本**像不像**一条 `SSOTGC` 票根。
///
/// 判据取上游的实际形状：`TGTX` 前缀 + `-sso` 后缀 + 长度 ≥ 16（实测
/// `TGTX--F1840439038-8498999-<64 hex>-sso`，约 100 字符）。与
/// `account_store::codearts_accounts::looks_like_tgc`、插件
/// `codearts::credentials::looks_like_tgc` **三处同口径** —— 任一处放宽都会让
/// 「存进去了但换不到会话」重新变成无法排查的故障。
pub fn looks_like_tgc(value: &str) -> bool {
    let value = value.trim();
    value.len() >= MIN_TGC_LEN
        && value.len() <= MAX_TGC_LEN
        && value.starts_with("TGTX")
        && value.ends_with("-sso")
}

/// 从一批窗口 Cookie 里挑出票根（纯函数，便于离线对账）。
///
/// `auth.huaweicloud.com` 上同名 Cookie 可能不止一条（不同 Path / 历史遗留），
/// **优先返回 `Path=/authui/` 那一条** —— 那是门户 `/authui/login?service=…`
/// 真正会认的那张；其余路径的只当备选（实测更常见的是它压根不存在）。
pub fn tgc_of(cookies: &[tauri::webview::Cookie<'static>]) -> Option<String> {
    let mut fallback: Option<String> = None;
    for cookie in cookies {
        if cookie.name() != TGC_COOKIE {
            continue;
        }
        // Domain 属性可能带前导点（`.auth.huaweicloud.com`），也可能不带
        // （host-only cookie）—— 两种都要认。
        let host = cookie.domain().unwrap_or("").trim_start_matches('.');
        if host != TGC_HOST && !host.ends_with(TGC_HOST_SUFFIX) {
            continue;
        }
        let value = cookie.value().trim();
        if !looks_like_tgc(value) {
            // 形状不对的多半是某个同名的实验性 cookie：跳过，不要把登录搞失败
            continue;
        }
        if cookie
            .path()
            .unwrap_or("")
            .starts_with(TGC_PATH_PREFIX)
        {
            return Some(value.to_string());
        }
        fallback.get_or_insert_with(|| value.to_string());
    }
    fallback
}

/// 登录过程中已经收下的东西（等待循环里抓到就攒着，成功那一拍统一写库）。
///
/// 两样各自独立、都可能缺席：
/// - `session`：门户会话行，**能直接读逐批明细**（界面上的到期时间靠它）；
/// - `tgc`：SSO 票根，用来在会话过期后由插件重铸一条新会话（长期保活）。
///
/// 只收到其中一个也是有用的（会话能立刻显示到期时间；票根能自动续），所以
/// 这里不用「要么全有」的结构 —— 缺哪个就补哪个，两个都缺才提示用户。
#[derive(Default, Clone)]
pub struct Captured {
    pub session: Option<String>,
    pub tgc: Option<String>,
}

impl Captured {
    /// 两样都拿到了：等待循环不必再读 Cookie。
    pub fn complete(&self) -> bool {
        self.session.is_some() && self.tgc.is_some()
    }
}

/// 从一批窗口 Cookie 里挑出**门户会话 cookie**，拼成插件认的那一行。
///
/// 插件 `codearts/credentials.rs` 里的 `session_cookie` 是一整行
/// `devclouddevuibjJ_SESSION_ID=<值>; devclouddevuibjtcftk=<值>`：主键定位会话，
/// `cftk` 供 POST 的 `cftk` 头。**两条必须同时存在**才返回 —— 只给主键会让
/// 逐批明细那条 POST 撞 `csrf validate fail`，那比「没配 cookie」更难解释。
///
/// 域判据与 `tgc_of` 同形：`Domain` 可能带前导点（`.codearts.huaweicloud.com`），
/// 也可能不带（host-only），两种都认。
pub fn session_of(cookies: &[tauri::webview::Cookie<'static>]) -> Option<String> {
    let mut session: Option<String> = None;
    let mut cftk: Option<String> = None;
    for cookie in cookies {
        let host = cookie.domain().unwrap_or("").trim_start_matches('.');
        if host != PORTAL_HOST && !host.ends_with(&format!(".{PORTAL_HOST}")) {
            continue;
        }
        let value = cookie.value().trim();
        if value.is_empty() {
            continue;
        }
        let name = cookie.name();
        if name == SESSION_COOKIE_KEY {
            session = Some(value.to_string());
        } else if name == CFTK_COOKIE {
            cftk = Some(value.to_string());
        }
    }
    match (session, cftk) {
        (Some(session), Some(cftk)) => Some(format!("{SESSION_COOKIE_KEY}={session}; {CFTK_COOKIE}={cftk}")),
        // 只拿到主键也存：插件侧**从不把 `cftk` 当请求头**（全仓 `cftk` 只出现在
        // 本文件），它只是随 `Cookie:` 一起发出去。有主键至少能走门户的 GET 类
        // 接口（`package/overview` 的聚合值）；缺 `cftk` 时那条 POST
        // `package/credit/page` 可能被回 `csrf validate fail`，那时插件会如实报错
        // —— 比「什么都没配、界面一片安静」更容易定位。2026-12-12 之前这里要求
        // 两键齐全，结果窗口里只有主键时整条会话被丢弃，看起来像「没抓到」。
        (Some(session), None) => Some(format!("{SESSION_COOKIE_KEY}={session}")),
        _ => None,
    }
}

/// 把这次读到的 cookie **形状**记一行到临时目录（只记名字/域/路径，绝不记值）。
///
/// 为什么要落文件：壳侧的 `eprintln!` 在 NSIS 安装版里没有控制台可看，
/// 「抓到了吗、抓到几条、缺哪个键」这类判断此前只能靠猜（2026-12-12 因此
/// 连续误判三次）。文件放在 `%TEMP%/agent2api-codearts-capture.log`，
/// 随系统临时目录清理，不含任何凭据。
fn note_shape(label: &str, cookies: &[tauri::webview::Cookie<'static>]) {
    use std::io::Write;
    let mut items: Vec<String> = cookies
        .iter()
        .map(|cookie| {
            let path = cookie.path().map(|path| format!(" {path}")).unwrap_or_default();
            format!("{}({}{})", cookie.name(), cookie.domain().unwrap_or("-"), path)
        })
        .collect();
    items.sort();
    let stamp = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|value| value.as_secs())
        .unwrap_or(0);
    let line = format!("[{stamp}] {label}: {} 条 -> {}\n", cookies.len(), items.join(", "));
    let path = std::env::temp_dir().join("agent2api-codearts-capture.log");
    if let Ok(mut file) = std::fs::OpenOptions::new().create(true).append(true).open(path) {
        let _ = file.write_all(line.as_bytes());
    }
}

/// 读登录窗口在**门户域**上的 cookie 并拼出会话行（`None` = 没读到 / 不完整）。
///
/// 用 `cookies_for_url` 而不是 `cookies()`：后者按窗口当前 URL 过滤，而登录成功
/// 那一刻窗口已跳到 `127.0.0.1`，用它读门户域恒为空（详见
/// `login::read_window_cookies_for_url` 的注释）。
pub async fn capture_session(window: &WebviewWindow) -> Option<String> {
    let Ok(url) = tauri::Url::parse(&format!("https://{PORTAL_HOST}/portal/settings/personal-usage")) else {
        return None;
    };
    match crate::login::read_window_cookies_for_url(window, url).await {
        Ok(cookies) => {
            note_shape("portal", &cookies);
            session_of(&cookies)
        }
        Err(error) => {
            eprintln!("[login] CodeArts 读取登录窗口门户 Cookie 失败（本次不抓会话）：{error}");
            None
        }
    }
}

/// 读登录窗口的 Cookie 存储并挑出票根（`None` = 没读到 / 没有 / 形状不对）。
///
/// 读取本身复用 `crate::login::read_window_cookies_for_url` —— **不要在这里另写
/// 一份** `spawn_blocking + timeout`：Windows 上直接同步调 `cookies()` 会与
/// WebView2 的消息循环互相等待而**死锁**，那道防线只该有一处实现（漂移一次
/// 就是一次「点登录后窗口卡死，日志什么都没有」的故障）。这里只负责挑值。
///
/// 用**票根所在域**的 URL 去读（而不是 `cookies()` 的当前域）：登录成功后窗口
/// 已经跳到 loopback，当前域读不到 `auth.huaweicloud.com` 上的票根。
pub async fn capture(window: &WebviewWindow) -> Option<String> {
    let Ok(url) = tauri::Url::parse(&format!("https://{TGC_HOST}/authui/")) else {
        return None;
    };
    match crate::login::read_window_cookies_for_url(window, url).await {
        Ok(cookies) => {
            note_shape("auth", &cookies);
            tgc_of(&cookies)
        }
        Err(error) => {
            eprintln!("[login] CodeArts 读取登录窗口 Cookie 失败（本次不抓票根）：{error}");
            None
        }
    }
}

/// 把票根写进刚落库的账号（`PATCH /api/accounts/{id}` 的 `ssoTgc` 键）。
///
/// ── 为什么走 PATCH 而不是「登录时就带上」 ──────────────────────
/// 票根是**可选**字段（`Credential` 从登录链路的产出里恒为空，见
/// `codearts::oauth::parse_ticket_credential` 的注释），而账号是在插件侧落库的。
/// 手工粘贴走的也正是这条 PATCH（账号设置弹窗 → `updateAccount`），让自动抓取
/// 与手工粘贴**落到同一个写入实现**，两边就不可能在归一口径上分叉。
///
/// ── 409 为什么要重试一次 ──────────────────────────────────
/// CodeArts 账号刚落库的那一瞬间，插件可能正在刷新凭证并写回 ——
/// `plugin_update_secret` 因此会以「账号凭证已变化，请刷新后重试」（409）拒绝。
/// 这不是真的冲突，隔 300ms 再试一次就过（实测）。只重试一次：第三次仍失败
/// 说明是真问题（账号被删 / 记录形态不认识），继续重试只是刷日志。
pub async fn save(account_id: &str, tgc: &str) -> Result<(), String> {
    patch_account(account_id, "ssoTgc", tgc).await
}

/// 把**门户会话 cookie** 写进账号（`PATCH /api/accounts/{id}` 的 `sessionCookie` 键）。
///
/// 后端对 CodeArts 认这个键（`accounts.rs` 的 `supports_session_cookie` 分支，
/// 与 Qoder 走同一个 `update_qoder_session_cookie`），所以自动写入不需要新开接口。
/// 前端设置弹窗里**没有** CodeArts 的会话输入框（注释写的是「插件拿票根铸出来的
/// 产物」），因此这条自动链路是它唯一的来源 —— 抓不到就只能靠下次登录再试。
pub async fn save_session(account_id: &str, cookie: &str) -> Result<(), String> {
    patch_account(account_id, "sessionCookie", cookie).await
}

/// 打一条账号 PATCH。`save` / `save_session` 共用同一套 409 重试语义。
async fn patch_account(account_id: &str, field: &str, value: &str) -> Result<(), String> {
    if !safe_segment(account_id) {
        return Err(format!("账号 id 含需要转义的字符（{account_id}），已跳过自动保存"));
    }
    let path = format!("/api/accounts/{account_id}");
    let body = json!({ field: value.trim() });
    let mut last = String::new();
    for attempt in 0..2 {
        match crate::gateway::call("PATCH", &path, Some(&body)).await {
            Ok(_) => return Ok(()),
            Err(error) => {
                last = error;
                if attempt == 0 && last.contains("已变化") {
                    tokio::time::sleep(SAVE_RETRY_DELAY).await;
                    continue;
                }
                break;
            }
        }
    }
    Err(last)
}

/// 账号 id 能不能直接拼进路径段。
///
/// 票根这条链只在登录成功那一拍跑，为它引入一个百分号编码依赖不划算；
/// 而账号 id 是网关自己生成的（字母数字 + `-`/`_`/`.`），实测不会撞上需要
/// 转义的字符。真撞上了就**跳过自动保存**并让上层给一条提示 —— 那比把
/// 一个编码错误的路径打到网关（换回 404「账号不存在」）要好解释得多。
fn safe_segment(id: &str) -> bool {
    !id.is_empty()
        && id
            .chars()
            .all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '-' | '_' | '.'))
}