use std::collections::HashMap;
use std::sync::{Mutex, OnceLock};

use agent2api_provider_protocol as proto;
use serde_json::{json, Value};

use super::{accounts, desktop};

fn flows() -> &'static Mutex<HashMap<String, (i64, proto::NormalizedAccount)>> {
    static FLOWS: OnceLock<Mutex<HashMap<String, (i64, proto::NormalizedAccount)>>> =
        OnceLock::new();
    FLOWS.get_or_init(|| Mutex::new(HashMap::new()))
}

/// 进行中的「浏览器自动抓取」流程。
///
/// ── 为什么单独一张表 ────────────────────────────────────────
/// `flows` 存的是**已完成**的账号（本机导入是一次读、立刻完成）。浏览器抓取
/// 要「等用户在浏览器里登录完」，所以得存**基准**：进入时先把当前凭据快照
/// 下来，轮询只接受「与基准不同」的结果。
///
/// ── 为什么必须比基准（最容易做错的一点）────────────────────
/// 用户点「打开浏览器登录」时，本机很可能**已经**有旧凭据。不比对的话第一次
/// 读就「成功」，用户拿到的其实是旧账号。参考实现同样是先快照完整凭据
/// （`browserCallback` 里的 `baseline`）。
struct BrowserFlow {
    /// 发起时刻（毫秒）。
    started_at: i64,
    /// 基准：进入时的 token 与文件 mtime。轮询时任一变化才算「新登录」。
    base_token: String,
    base_mtime: i64,
}

fn browser_flows() -> &'static Mutex<HashMap<String, BrowserFlow>> {
    static FLOWS: OnceLock<Mutex<HashMap<String, BrowserFlow>>> = OnceLock::new();
    FLOWS.get_or_init(|| Mutex::new(HashMap::new()))
}

/// 浏览器抓取的最长等待（毫秒）。参考实现是 3 分钟。
const BROWSER_FLOW_TTL_MS: i64 = 180_000;

/// QuWork 网页版登录页。
const WEB_LOGIN_URL: &str = "https://quwork.cn/";

/// 本家的动态登录方式清单（网关 `auth.methods` 的 camelCase 契约）。
///
/// ── 对齐参考实现 magpie-quwork 的入口（不是自己发明）────────
/// 参考实现的「添加方式」有 6 项：
///
/// | 参考实现 | 这里 | 说明 |
/// |---|---|---|
/// | 手机号 + 短信验证码 | 待做 | 需要 `login.sms` 契约 + 发码接口 |
/// | 打开浏览器登录（自动抓取） | 待做 | 读浏览器 profile，仅 Windows |
/// | 粘贴 llm_token | ✅ | 只调模型 |
/// | 粘贴 llm_token + 平台 token | ✅ | 还能看积分与续期 |
/// | 从文件导入（粘贴 JSON / NDJSON） | ✅ | 走 `FileText` |
/// | （本机登录态） | ✅ | 参考实现走「浏览器自动抓取」，这里保留原入口 |
///
/// ── 为什么把「粘贴」拆成两种而不是一种 ──────────────────────
/// 之前合成一条「QuWork 凭证」，用户得自己想「我要不要填 accessToken」。
/// 参考实现拆成两条，标题直接说明后果（「只调模型」/「还能看积分」）——
/// **让用户按目的选，而不是按字段名选**。
///
/// ── 为什么不再有 `localOnly` 的黄条 ─────────────────────────
/// `localOnly: true` 会让界面弹出「需要网关本机环境」警告。本机导入确实
/// 依赖网关那台机器，但**警告该由这一条方式自己说**（`instructions` 里
/// 写清），不该让整个面板顶部挂一条黄条 —— 参考实现也没有。
pub fn methods() -> Value {
    json!({ "methods": [
        {
            "methodIndex": 0, "type": "oauth", "label": "导入 QuWork 本机登录态",
            "instructions": "读取运行网关的电脑上已登录的 QuWork（只保存本机引用，不修改官方客户端文件）。切换账号后需重新导入。",
            "prompts": [], "localOnly": false, "manualCallback": false, "callbackInput": "url",
            "browserMode": "none",
        },
        {
            "methodIndex": 1, "type": "api", "label": "粘贴 llm_token",
            "instructions": "只填模型凭证（sk- 开头）。够用来对话；积分、续期、奖励这些面板功能不可用 —— 需要那些就改用下一条。",
            "prompts": [
                { "key": "llmToken", "type": "text", "label": "llm_token（sk- 开头，用于调模型）", "placeholder": "sk-...", "secret": true, "optional": false },
            ],
            "localOnly": false, "manualCallback": false, "callbackInput": "url",
        },
        {
            "methodIndex": 2, "type": "api", "label": "粘贴 llm_token + 平台 token",
            "instructions": "两条都填：llm_token 调模型，平台 token 用来显示积分与续期。平台 token 留空等同「只调模型」。",
            "prompts": [
                { "key": "llmToken", "type": "text", "label": "llm_token（sk- 开头，用于调模型）", "placeholder": "sk-...", "secret": true, "optional": false },
                { "key": "accessToken", "type": "text", "label": "平台 token（用于显示积分与续期）", "placeholder": "留空则只调模型", "secret": true, "optional": true },
            ],
            "localOnly": false, "manualCallback": false, "callbackInput": "url",
        },
        {
            "methodIndex": 3, "type": "api", "label": "从文件导入（粘贴 JSON / NDJSON）",
            "instructions": "把凭证 JSON（或每行一条的 NDJSON）整段粘进来。字段名与官方客户端导出一致：llmToken / accessToken / expiresAt。",
            "prompts": [
                { "key": "credentials", "type": "text", "label": "凭证 JSON / NDJSON", "placeholder": "{\"accessToken\":\"…\",\"llmToken\":\"…\"}", "secret": true, "optional": false },
            ],
            "localOnly": false, "manualCallback": false, "callbackInput": "url",
        },
        {
            "methodIndex": 4, "type": "oauth", "label": "打开浏览器登录（自动抓取）",
            "instructions": "打开 quwork.cn 登录页。你在浏览器里登录完成后，插件会自动从浏览器本地存储里读到登录态并继续 —— 不需要回来贴任何东西。\n（读的是 Chrome / Edge / Brave / Opera 的本地存储，只读，不改动浏览器数据。）",
            "prompts": [], "localOnly": false, "manualCallback": false, "callbackInput": "url",
        },
    ] })
}

pub async fn start(method: &str, payload: &Value) -> Result<proto::LoginStart, String> {
    // ── 只认 methodIndex 0（本机登录态导入）──────────────────────
    // 网关固定传 `method: "browser"`（旧 SDK 契约），**区分方式是
    // `payload.methodIndex`**，不是 `method` 字符串 —— 见
    // `plugin_host/rpc.rs` 的 `run_login_flow_start`：
    //
    //     "method": "browser",   // 固定值
    //     "payload": options,    // methodIndex 在里面
    //
    // 所以这里不能再判 `method == "browser"` 之外的东西；反过来，
    // 也不该因为 `method` 是别的值就拒绝 —— 那会让本机导入直接失败。
    let _ = method;
    let index = payload
        .get("methodIndex")
        .and_then(Value::as_u64)
        .unwrap_or(0);
    if index == 4 {
        return start_browser().await;
    }
    if index != 0 {
        return Err("QuWork 的这一种方式不走登录流程；请用「粘贴」类方式直接提交".into());
    }
    let secret = desktop::reference()
        .await
        .map_err(|error| error.into_control_message())?;
    let account = accounts::normalized(secret, None, true);
    let mut bytes = [0_u8; 24];
    getrandom::getrandom(&mut bytes).map_err(|_| "无法生成 QuWork 导入标识".to_string())?;
    let flow = format!(
        "quwork-{}",
        bytes
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect::<String>()
    );
    let now = crate::http::now_ms();
    let mut table = flows()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    table.retain(|_, (created, _)| now.saturating_sub(*created) < 120_000);
    if table.len() >= 32 {
        return Err("QuWork 导入请求过多，请稍后重试".into());
    }
    table.insert(flow.clone(), (now, account));
    Ok(proto::LoginStart {
        flow,
        url: String::new(),
        instructions: "已读取 QuWork 本机登录态，正在添加账号。".into(),
        poll_interval_ms: 1000,
        external_browser: false,
        allowed_hosts: Vec::new(),
    })
}

/// 起一个「打开浏览器登录」流程：先快照基准，再让用户去浏览器登录。
///
/// `poll_interval_ms > 0` → 轮询型：网关会周期性调 `login.poll`，我们每拍
/// 读一次浏览器 profile，出现**新**凭据就 Done。
async fn start_browser() -> Result<proto::LoginStart, String> {
    // 基准：当前浏览器里已有的凭据（可能为空 = 之前没登录过）。
    let (base_token, base_mtime) = match super::browser_profile::read() {
        Ok(found) => (found.llm_token, found.file_mtime),
        Err(_) => (String::new(), 0),
    };
    let mut bytes = [0_u8; 24];
    getrandom::getrandom(&mut bytes).map_err(|_| "无法生成 QuWork 登录标识".to_string())?;
    let flow = format!(
        "quwork-web-{}",
        bytes
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect::<String>()
    );
    let now = crate::http::now_ms();
    {
        let mut table = browser_flows()
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        table.retain(|_, item| now.saturating_sub(item.started_at) < BROWSER_FLOW_TTL_MS);
        if table.len() >= 32 {
            return Err("QuWork 登录请求过多，请稍后重试".into());
        }
        table.insert(
            flow.clone(),
            BrowserFlow {
                started_at: now,
                base_token,
                base_mtime,
            },
        );
    }
    Ok(proto::LoginStart {
        flow,
        // 交给网关打开：内置窗口 / 系统浏览器由界面上的「打开方式」决定。
        url: WEB_LOGIN_URL.to_string(),
        instructions: "在打开的页面里登录 QuWork。登录完成后这里会自动继续 —— 不用回来贴任何东西。".into(),
        poll_interval_ms: 2000,
        external_browser: false,
        allowed_hosts: Vec::new(),
    })
}

pub fn poll(flow: &str) -> proto::LoginPoll {
    // 先看是不是「浏览器抓取」流程。
    let browser_state = {
        let mut table = browser_flows()
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        match table.get(flow) {
            Some(item) if crate::http::now_ms().saturating_sub(item.started_at) < BROWSER_FLOW_TTL_MS => {
                Some((item.base_token.clone(), item.base_mtime))
            }
            Some(_) => {
                table.remove(flow);
                return proto::LoginPoll::Failed {
                    message: "3 分钟内没检测到新的 QuWork 登录状态，请确认已在浏览器完成登录后重试".into(),
                };
            }
            None => None,
        }
    };
    if let Some((base_token, base_mtime)) = browser_state {
        return match super::browser_profile::read() {
            Ok(found) => {
                // 判据与参考实现一致：token 变了，或文件 mtime 变新。
                // 只比 token 不够 —— 服务端可能复用同一个 sk- token。
                let changed = found.llm_token != base_token || found.file_mtime > base_mtime;
                if !changed {
                    return proto::LoginPoll::Pending {
                        hint: Some("等待你在浏览器里完成登录…".into()),
                    };
                }
                let mut payload = serde_json::Map::new();
                if !found.llm_token.is_empty() {
                    payload.insert("llmToken".to_string(), json!(found.llm_token));
                }
                if !found.access_token.is_empty() {
                    payload.insert("accessToken".to_string(), json!(found.access_token));
                }
                if found.expires_at > 0 {
                    payload.insert("expiresAt".to_string(), json!(found.expires_at));
                }
                match accounts::parse(&Value::Object(payload)) {
                    Ok(secret) => {
                        let mut table = browser_flows()
                            .lock()
                            .unwrap_or_else(|poisoned| poisoned.into_inner());
                        table.remove(flow);
                        proto::LoginPoll::Done {
                            account: accounts::normalized(secret, None, false),
                        }
                    }
                    Err(error) => proto::LoginPoll::Failed {
                        message: error.message,
                    },
                }
            }
            // 还没读到（浏览器没登录完 / 文件被占用）→ 继续等。
            Err(_) => proto::LoginPoll::Pending {
                hint: Some("等待你在浏览器里完成登录…".into()),
            },
        };
    }
    let found = flows()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .remove(flow);
    match found {
        Some((at, account)) if crate::http::now_ms().saturating_sub(at) < 120_000 => {
            proto::LoginPoll::Done { account }
        }
        _ => proto::LoginPoll::Failed {
            message: "QuWork 导入已失效，请重新发起".into(),
        },
    }
}

pub fn cancel(flow: &str) {
    flows()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .remove(flow);
    browser_flows()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .remove(flow);
}
