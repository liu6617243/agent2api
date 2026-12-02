use serde_json::{Map, Value};

use super::state::StoredAccount;

const EXPIRY_KEYS: &[&str] = &[
    "accessTokenExpiresAt", "expiresAt", "tokenExpiresAt", "expiresAtMs", "tokenExpireAt", "expires_at", "expiration",
];
const REFRESH_EXPIRY_KEYS: &[&str] = &[
    "refreshTokenExpiresAt", "refreshExpiresAt", "refresh_expires_at", "refresh_token_expires_at",
];

pub(super) fn credential_fields(record: &StoredAccount, public: &mut Map<String, Value>) {
    if record.is_desktop() && matches!(record.provider().as_str(),
        "raccoon" | "kiro" | "autoclaw" | "autoclaw-intl" | "cline-free")
        && crate::server::core::plugin_host::wasm::has_capability(&record.provider(), "desktop.credentials.v1") {
        public.insert("canSyncCredentials".to_string(), Value::Bool(true));
    }
    if record.get("pluginIdentityContract").and_then(Value::as_u64) == Some(1) {
        return;
    }
    let secret = record.get("pluginSecret").and_then(Value::as_object);
    // Copilot 的 auth.refresh 保存 GitHub Token，不是 OAuth Refresh Token。
    let refresh_keys: &[&str] = if record.provider() == "copilot-subscription" {
        &["refreshToken", "refresh_token"]
    } else {
        &["refreshToken", "refresh_token", "refresh"]
    };
    let is_raccoon = record.provider() == super::RACCOON_PROVIDER_ID && !record.is_desktop();
    let has_refresh = if is_raccoon {
        let fields = secret.unwrap_or(record.fields());
        let access = super::raccoon_accounts::first_non_empty(
            fields,
            &["accessToken", "access_token", "token", "auth_token"],
        );
        let refresh = super::raccoon_accounts::first_non_empty(fields, refresh_keys);
        super::raccoon_accounts::has_valid_refresh_token(&access, &refresh)
    } else {
        token_present(record, public, refresh_keys, "hasRefreshToken")
    };
    let read_only = record.is_desktop()
        && secret.and_then(|fields| fields.get("desktopReadOnly")).and_then(Value::as_bool) == Some(true);
    // 有刷新材料不代表可消费：实际本机只读引用由官方客户端维护，不能合成续期许可。
    let refreshable = if record.provider() == "lobsterai" {
        // 龙虾的续期还需要首次登录载荷件，不能把仅有refreshToken的旧账号显示成可续期。
        let fields = secret.unwrap_or(record.fields());
        has_refresh && ["firstKeyfrom", "latestKeyfrom"].iter().all(|key| {
            let alias = if *key == "firstKeyfrom" { "first_keyfrom" } else { "latest_keyfrom" };
            [fields.get(*key), fields.get(alias)].into_iter().flatten().any(|value|
                value.as_str().is_some_and(|value| !value.trim().is_empty()))
        })
    } else if is_raccoon {
        has_refresh
    } else {
        public.get("canRefresh").and_then(Value::as_bool).unwrap_or(false) || has_refresh
    };
    let can_refresh = !read_only && refreshable;
    public.insert("hasRefreshToken".to_string(), Value::Bool(has_refresh));
    public.insert("canRefresh".to_string(), Value::Bool(can_refresh));
    let has_access = token_present(record, public, &["accessToken", "access_token", "access", "token"], "hasAccessToken")
        || record.provider() == "codearts" && token_present(record, public, &["access_key_id"], "hasAccessToken");
    public.insert("hasAccessToken".to_string(), Value::Bool(has_access));
    if record.provider() == "codearts" {
        for key in ["needsRelogin", "needsReloginReason"] {
            if let Some(value) = secret.and_then(|fields| fields.get(key)) {
                public.insert(key.to_string(), value.clone());
            }
        }
    }
    if record.provider() == super::CATPAW_PROVIDER_ID {
        let token = match secret {
            Some(fields) => fields.get("balanceToken"),
            None => record.get("balanceToken"),
        };
        public.insert("hasBalanceToken".to_string(), Value::Bool(token.and_then(Value::as_str)
            .is_some_and(|token| !token.trim().is_empty())));
    }
    // **网页会话 cookie**（`sessionCookie`）：设置弹窗据此显示「已配置 / 未配置」
    // 与有无「清除」按钮。值本身绝不下发（它是能读 BFF 的完整会话），只给这个布尔。
    //
    // 判据走 `supports_session_cookie`：Qoder 系（两个地区）的 cookie 是
    // `qoder_session_cookie`（读 `big_model_credits` 的逐批到期），CodeArts 的
    // 是华为云门户那串（读 `portal/snap-manager/v1/package/credit/page` 与
    // `ops/credit/campaign/{id}` 的逐份作废时刻）。两者**落盘键相同**（插件侧
    // 各自声明 `sessionCookie` 这个字面量），所以这一段不必按 provider 分支。
    // 值可能落在插件记录的 `pluginSecret` 里（新记录）或记录顶层（存量内置记录），
    // 两处都要认 —— 与上面 CatPaw 那段同一款形状。
    if super::supports_session_cookie(&record.provider()) {
        let cookie = match secret {
            Some(fields) => fields.get(super::qoder_accounts::SESSION_COOKIE_FIELD),
            None => record.get(super::qoder_accounts::SESSION_COOKIE_FIELD),
        };
        public.insert(
            "hasSessionCookie".to_string(),
            Value::Bool(cookie.and_then(Value::as_str)
                .is_some_and(|cookie| !cookie.trim().is_empty())),
        );
    }
    // **SSO 票根**（`ssoTgc`）：CodeArts 独有 —— 会话 cookie 的「种子」。
    //
    // 会话 cookie 是会话级的（门户的 Set-Cookie 没有 Max-Age/Expires），浏览器一
    // 重启就丢，且它与 cftk 严格配对、不能分开复用。票根能现场把它铸出来，插件拿它
    // 重铸会话（见插件侧 `codearts/portal_session.rs`）。
    //
    // ⚠️ 票根**不是长期票据**（2026-11-11 实测纠正，见修改清单 §10.21）：上游给它的
    // Set-Cookie 同样没有 Max-Age/Expires，跨重启只靠「每次使用即续期」。插件的
    // `credits::touch` 在 cookie 有效期间滚动推它；网关整段停超过账号会话超时窗口时
    // 票根照样会死，届时界面上以 `warnings` 明说「需重新登录一次」。
    //
    // 值同样绝不下发，只给这个布尔 —— 界面据此显示「已配置 / 未配置」与清除按钮。
    if record.provider() == super::codearts_accounts::CODEARTS_PROVIDER_ID {
        let tgc = match secret {
            Some(fields) => fields.get(super::codearts_accounts::SSO_TGC_FIELD),
            None => record.get(super::codearts_accounts::SSO_TGC_FIELD),
        };
        public.insert(
            "hasSsoTgc".to_string(),
            Value::Bool(tgc.and_then(Value::as_str)
                .is_some_and(|tgc| !tgc.trim().is_empty())),
        );
    }

    // 只派生白名单标量，凭据对象不进入公开视图；陈旧快照不能压住新的到期时刻。
    let expiry = EXPIRY_KEYS.iter().flat_map(|key| {
        [public.get(*key), secret.and_then(|fields| fields.get(*key)), record.get(key)]
    }).flatten().filter_map(expiry_millis).max();
    if let Some(expiry) = expiry {
        for key in ["accessTokenExpiresAt", "expiresAt", "tokenExpiresAt", "expiresAtMs", "tokenExpireAt"] {
            public.insert(key.to_string(), Value::from(expiry));
        }
    }
    let refresh_expiry = REFRESH_EXPIRY_KEYS.iter().flat_map(|key| {
        [secret.and_then(|fields| fields.get(*key)), record.get(key)]
    }).flatten().find_map(expiry_millis).or_else(|| {
        REFRESH_EXPIRY_KEYS.iter().filter_map(|key| public.get(*key)).find_map(expiry_millis)
    });
    if let Some(expiry) = refresh_expiry {
        public.insert("refreshTokenExpiresAt".to_string(), Value::from(expiry));
    }
}

fn token_present(record: &StoredAccount, public: &Map<String, Value>, keys: &[&str], flag: &str) -> bool {
    let secret = record.get("pluginSecret").and_then(Value::as_object);
    let fields = secret.unwrap_or(record.fields());
    let mut values = keys.iter().filter_map(|key| {
        fields.get("auth").and_then(|auth| auth.get(*key)).or_else(|| fields.get(*key))
    }).peekable();
    if values.peek().is_some() {
        return values.any(|value| value.as_str().is_some_and(|token| !token.trim().is_empty()));
    }
    // 持有本机引用或不透明凭证时，公开视图仍可声明存在标记；直接凭证缺字段则不能沿用旧快照。
    let indirect = record.is_desktop() || secret.is_some_and(|fields| {
        fields.get("auth").is_none_or(|auth| !auth.is_object())
            && !fields.keys().any(|key| matches!(key.as_str(), "accessToken" | "access_token" | "refreshToken"
                | "refresh_token" | "access" | "refresh" | "token" | "access_key_id" | "accessKeyId"
                | "secretAccessKey" | "securityToken" | "modelAppKey" | "model_app_key" | "appKey"
                | "apiKey" | "api_key" | "key" | "cookie" | "cookies" | "session" | "sessionToken"))
    });
    indirect && public.get(flag).and_then(Value::as_bool) == Some(true)
}

pub(super) fn is_private_field(key: &str) -> bool {
    super::credential_version::private_field(key) || matches!(key,
        "pluginSecret" | "pluginPublic" | "pluginIdentity" | "pluginIdentityContract" | "pluginState" | "accessToken" | "refreshToken"
        | "access_token" | "refresh_token" | "apiKey" | "api_key" | "password"
        | "balanceToken" | "workbuddyWebSession" | "access_key_id" | "secret_access_key" | "security_token" | "oauth_context"
        // 网页会话 cookie（Qoder 系 / CodeArts）：能读网页 BFF 的完整会话，与令牌
        // 同级，绝不下发（界面只要 `hasSessionCookie` 这个布尔，见 `credential_fields`）
        | "sessionCookie" | "session_cookie" | "webCookie"
        // SSO 票根（CodeArts）：能换出新会话的「种子」—— 拿到它就能反复铸出会话，
        // 所以与令牌同级，绝不下发（界面只要 `hasSsoTgc`）。**但别以为它更长寿**：
        // 它与会话 cookie 同一等级（会话级 + 滑动过期，见 §10.21），只是可反复使用。
        | "ssoTgc" | "sso_tgc" | "SSOTGC"
    )
}

fn expiry_millis(value: &Value) -> Option<i64> {
    let raw = match value {
        Value::Number(number) => number.as_f64(),
        Value::String(text) => {
            let text = text.trim();
            if let Ok(time) = chrono::DateTime::parse_from_rfc3339(text) {
                return (time.timestamp_millis() > 0).then(|| time.timestamp_millis());
            }
            text.parse::<f64>().ok()
        }
        _ => None,
    }?;
    if !raw.is_finite() || raw <= 0.0 {
        return None;
    }
    let millis = if raw < 1e11 { raw * 1000.0 } else { raw };
    if millis >= i64::MAX as f64 {
        return None;
    }
    (millis >= 1.0).then_some(millis as i64)
}
