//! IAM 首次迁移通过 user_info 校验；仅业务码 200901 触发一次 iam/confirm。
//! RaccoonWork 附加服务条款通过 `/api/iam/v1/products/work/access` 检测并在需要时自动确认
//! （上游 commit e12e35dd9d / 71765f0864）：未签条款会让登录、账号信息与签到请求受阻。

use serde_json::{json, Value};

use crate::errors::GatewayError;
use crate::http::{send_raw, ApiResponse};

use super::credentials::AUTH_REQUEST_TIMEOUT_MS;

/// IAM 接口基址：`{主站 origin}/api/iam/v1`。
///
/// 与 `auth_api_base()`（`/api/web/auth/v1`）是两条不同的前缀。允许用
/// `RACCOON_IAM_API_BASE` 显式覆盖；否则从 `auth_api_base()` 取 origin
/// 再拼 `/api/iam/v1`，这样只改鉴权域（内网镜像）时 IAM 也一起跟过去。
fn iam_api_base() -> String {
    if let Ok(value) = std::env::var("RACCOON_IAM_API_BASE") {
        let trimmed = value.trim().trim_end_matches('/');
        if !trimmed.is_empty() {
            return trimmed.to_string();
        }
    }
    if let Ok(url) = url::Url::parse(&super::auth_api_base()) {
        if let Some(host) = url.host_str() {
            let origin = match url.port() {
                Some(port) => format!("{}://{host}:{port}", url.scheme()),
                None => format!("{}://{host}", url.scheme()),
            };
            return format!("{origin}/api/iam/v1");
        }
    }
    format!("{}/api/iam/v1", super::DEFAULT_AUTH_ORIGIN)
}

/// IAM 响应里的业务码（字符串形态：`OK` / `AUTH_ACCOUNT_DISABLED` / `AGREEMENT_REQUIRED`）。
///
/// 与 Web 域的整数业务码不同，IAM 的 `code` 是字符串，且错误也可能放在
/// `/error/code`。
fn iam_code(value: &Value) -> Option<String> {
    value
        .get("code")
        .or_else(|| value.pointer("/error/code"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|code| !code.is_empty())
        .map(str::to_string)
}

fn iam_headers(token: &str) -> Vec<(String, String)> {
    let mut headers = super::headers::desktop_client_headers();
    headers.push(("Accept".to_string(), "application/json".to_string()));
    headers.push(("Accept-Language".to_string(), "zh".to_string()));
    headers.push(("X-Raccoon-Language".to_string(), "zh".to_string()));
    headers.push(("Authorization".to_string(), format!("Bearer {token}")));
    headers
}

fn iam_auth_error(response: &ApiResponse, payload: &Value) -> bool {
    response.status == 401
        || matches!(
            iam_code(payload).as_deref(),
            Some("AUTH_UNAUTHORIZED" | "AUTH_TOKEN_EXPIRED" | "TOKEN_EXPIRED" | "UNAUTHORIZED")
        )
        || super::upstream_errors::token_expired(payload)
}

fn auth_error(message: &str) -> GatewayError {
    GatewayError::with_status(401, message)
}

async fn confirm_work_agreement(token: &str) -> Result<(), GatewayError> {
    let url = format!("{}/products/work/agreements/confirm", iam_api_base());
    let response = send_raw(
        "POST",
        &url,
        None,
        &iam_headers(token),
        None,
        Some(AUTH_REQUEST_TIMEOUT_MS),
    )
    .await
    .map_err(|error| {
        GatewayError::with_status(502, format!("自动确认小浣熊 RaccoonWork 附加服务条款失败: {error}"))
    })?;
    let payload = response.payload.clone().unwrap_or(Value::Null);
    if (200..300).contains(&response.status) && iam_code(&payload).as_deref() == Some("OK") {
        return Ok(());
    }
    if iam_auth_error(&response, &payload) {
        return Err(auth_error("小浣熊 IAM 登录态无效，请重新登录"));
    }
    Err(GatewayError::with_status(
        if (400..600).contains(&response.status) {
            response.status as i32
        } else {
            502
        },
        format!(
            "自动确认小浣熊 RaccoonWork 附加服务条款失败：{}",
            super::upstream_errors::message(&payload)
        ),
    ))
}

/// 检查并在需要时自动确认《商汤小浣熊 RaccoonWork 附加服务条款》。
///
/// 仅对 IAM 令牌生效；已同意时直接跳过，未同意时自动提交确认。
/// 网络失败**不阻断**主流程（与上游一致：`Err(_) => Ok(())`）—— 条款检测是
/// 尽力而为的补丁，不能让它成为登录/签到的单点故障。
pub(super) async fn ensure_work_agreement(token: &str) -> Result<(), GatewayError> {
    if token.is_empty() || !super::jwt::is_iam_token(token) {
        return Ok(());
    }
    let url = format!("{}/products/work/access", iam_api_base());
    let response = match send_raw(
        "GET",
        &url,
        None,
        &iam_headers(token),
        None,
        Some(AUTH_REQUEST_TIMEOUT_MS),
    )
    .await
    {
        Ok(response) => response,
        Err(_) => return Ok(()),
    };
    let payload = response.payload.clone().unwrap_or(Value::Null);
    if iam_auth_error(&response, &payload) {
        return Err(auth_error("小浣熊 IAM 登录态无效，请重新登录"));
    }
    let code = iam_code(&payload);
    if code.as_deref() == Some("AUTH_ACCOUNT_DISABLED") {
        // 账号被上游停用 —— 明确 403，别让界面误报成「登录过期，请重新登录」
        return Err(GatewayError::with_status(
            403,
            "小浣熊账号已被停用（AUTH_ACCOUNT_DISABLED）",
        ));
    }
    let ok = (200..300).contains(&response.status) && code.as_deref() == Some("OK");
    let allowed = payload
        .pointer("/data/allowed")
        .or_else(|| payload.get("allowed"))
        .and_then(Value::as_bool);
    if ok && allowed == Some(true) {
        return Ok(());
    }
    let needs_agreement = (ok && allowed == Some(false))
        || code.as_deref() == Some("AGREEMENT_REQUIRED")
        || response.status == 403;
    if needs_agreement {
        confirm_work_agreement(token).await?;
    }
    Ok(())
}

fn result(response: ApiResponse) -> Result<Value, GatewayError> {
    let payload = response.payload.unwrap_or(Value::Null);
    let code = super::upstream_errors::business_code(&payload);
    if response.status == 401 || super::upstream_errors::token_expired(&payload) {
        return Err(
            GatewayError::with_status(401, "小浣熊 IAM 登录态无效，请重新登录")
                .with_optional_code(code),
        );
    }
    if !response.ok || code != Some(0) {
        return Err(
            GatewayError::with_status(502, super::upstream_errors::message(&payload))
                .with_optional_code(code),
        );
    }
    payload
        .get("data")
        .filter(|data| data.is_object())
        .cloned()
        .ok_or_else(|| GatewayError::with_status(502, "小浣熊账号资料响应结构异常"))
}

pub(super) async fn user_info(token: &str) -> Result<Value, GatewayError> {
    super::jwt::validate_iam_token(token)?;
    // 登录 / 导入 / 刷新校验账号信息前先过一遍附加服务条款：未签条款时
    // user_info 本身可能被上游拒绝，先确认再取资料。
    ensure_work_agreement(token).await?;
    let mut headers = super::headers::desktop_client_headers();
    headers.push(("Content-Type".to_string(), "application/json".to_string()));
    headers.push(("Authorization".to_string(), format!("Bearer {token}")));
    let base = super::auth_api_base();
    let user_url = format!("{base}/user_info");
    let request = || {
        send_raw(
            "GET",
            &user_url,
            None,
            &headers,
            None,
            Some(AUTH_REQUEST_TIMEOUT_MS),
        )
    };
    let response = request().await.map_err(|error| {
        GatewayError::with_status(502, format!("小浣熊账号资料查询失败: {error}"))
    })?;
    let needs_confirmation = response
        .payload
        .as_ref()
        .and_then(super::upstream_errors::business_code)
        == Some(200_901);
    let data = if needs_confirmation {
        let confirmation = send_raw(
            "POST",
            &format!("{base}/iam/confirm"),
            Some(&json!({})),
            &headers,
            None,
            Some(AUTH_REQUEST_TIMEOUT_MS),
        )
        .await
        .map_err(|error| GatewayError::with_status(502, format!("小浣熊 IAM 确认失败: {error}")))?;
        let payload = confirmation.payload.unwrap_or(Value::Null);
        if !confirmation.ok || super::upstream_errors::business_code(&payload) != Some(0) {
            return Err(GatewayError::with_status(
                if confirmation.status == 401 || super::upstream_errors::token_expired(&payload) {
                    401
                } else {
                    502
                },
                super::upstream_errors::message(&payload),
            )
            .with_optional_code(super::upstream_errors::business_code(&payload)));
        }
        result(request().await.map_err(|error| {
            GatewayError::with_status(502, format!("小浣熊账号资料查询失败: {error}"))
        })?)?
    } else {
        result(response)?
    };
    if !data
        .get("id")
        .and_then(Value::as_str)
        .is_some_and(|id| !id.trim().is_empty() && id.len() <= 256)
    {
        return Err(GatewayError::with_status(
            502,
            "小浣熊账号资料缺少平台用户 ID",
        ));
    }
    Ok(data)
}
