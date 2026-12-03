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

pub fn poll(flow: &str) -> proto::LoginPoll {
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
}
