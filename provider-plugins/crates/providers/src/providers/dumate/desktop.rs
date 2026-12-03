//! 百度搭子桌面端（`qianfan-desktop-app`）的登录态读取。
//!
//! ── 数据在哪 ────────────────────────────────────────────────
//! ```text
//! <userData>/auth.json      里面 cookies 字段是 base64 密文
//! <userData>/.cookie-key    32 字节 AES-256 密钥
//! ```
//! 密文布局（对着真实 auth.json 验过）：`iv(12) + tag(16) + 密文`，
//! 即 **nonce 前置、tag 跟在本仓库 `crypto.rs` 一样的 Postfix 位置**。
//!
//! ── 只读，绝不写 ────────────────────────────────────────────
//! 本模块只 `read`。用户装了百度搭子不等于授权我们改它的目录 —— 官方
//! 客户端的登录态文件被我们碰一下，用户重装就可能登不进去。
//!
//! ── 硬约束 ──────────────────────────────────────────────────
//! release 是 `panic=abort`：本文件零 unwrap/expect/panic。

use std::path::{Path, PathBuf};

use serde_json::{json, Value};

use crate::errors::GatewayError;

/// 客户端数据目录（Windows：%APPDATA%）。
///
/// 三平台都要认：Windows 的 `%APPDATA%`、macOS 的
/// `~/Library/Application Support`、Linux 的 `$XDG_CONFIG_HOME`。
/// 只拼 Windows 路径会让 Mac/Linux 上的桌面登录态永远找不到 —— 这是
/// 参考实现（magpie-dumate）0.3.0 修过的同一个坑。
/// 客户端数据目录候选（供 `models` 定位 `qianfan_desk_xdg` 使用）。
pub(super) fn desktop_roots() -> Vec<PathBuf> {
    let mut roots: Vec<PathBuf> = Vec::new();
    // 环境变量优先（三个平台都用同一个名字，和参考实现一致）
    if let Ok(value) = std::env::var("DUMATE_USER_DATA_DIR") {
        let trimmed = value.trim();
        if !trimmed.is_empty() {
            roots.push(PathBuf::from(trimmed));
        }
    }
    if cfg!(target_os = "windows") {
        if let Ok(value) = std::env::var("APPDATA") {
            let trimmed = value.trim();
            if !trimmed.is_empty() {
                roots.push(PathBuf::from(trimmed).join("qianfan-desktop-app"));
            }
        }
    } else if cfg!(target_os = "macos") {
        if let Ok(home) = std::env::var("HOME") {
            let trimmed = home.trim();
            if !trimmed.is_empty() {
                roots.push(
                    PathBuf::from(trimmed)
                        .join("Library")
                        .join("Application Support")
                        .join("qianfan-desktop-app"),
                );
            }
        }
    } else if cfg!(target_os = "linux") {
        let base = std::env::var("XDG_CONFIG_HOME")
            .ok()
            .map(|value| value.trim().to_string())
            .filter(|value| !value.is_empty())
            .or_else(|| {
                std::env::var("HOME")
                    .ok()
                    .map(|value| value.trim().to_string())
                    .filter(|value| !value.is_empty())
                    .map(|home| format!("{home}/.config"))
            });
        if let Some(base) = base {
            roots.push(PathBuf::from(base).join("qianfan-desktop-app"));
        }
    }
    roots
}

/// 一条 cookie（与 DuMate 客户端的 `utils/cookie.js` 同形）。
struct Cookie {
    name: String,
    value: String,
}

/// 读到的桌面端登录态。
pub struct DesktopLogin {
    /// 拼好的 Cookie 串（`a=b; c=d`）。
    pub cookie: String,
    /// 百度账号 id。
    pub account_id: String,
    /// 显示名。
    pub name: String,
}

/// 读本机百度搭子的登录态；读不到就报错（不静默）。
pub async fn read() -> Result<DesktopLogin, GatewayError> {
    let mut problems: Vec<String> = Vec::new();
    for root in desktop_roots() {
        let auth_path = root.join("auth.json");
        let key_path = root.join(".cookie-key");
        match read_one(&auth_path, &key_path, &mut problems) {
            Ok(Some(login)) => return Ok(login),
            Ok(None) => continue,
            Err(error) => problems.push(error.message),
        }
    }
    let detail = if problems.is_empty() {
        String::new()
    } else {
        format!("（{}）", problems.join("；"))
    };
    Err(GatewayError::with_status(
        404,
        format!(
            "未检测到本机百度搭子登录态（qianfan-desktop-app/auth.json）{detail}。请先安装并登录百度搭子，或改用浏览器登录方式。"
        ),
    ))
}

/// 读一个候选目录；目录不存在返回 `Ok(None)`，文件坏了记一条原因。
fn read_one(
    auth_path: &Path,
    key_path: &Path,
    problems: &mut Vec<String>,
) -> Result<Option<DesktopLogin>, GatewayError> {
    let Ok(meta) = std::fs::metadata(auth_path) else {
        return Ok(None);
    };
    if !meta.is_file() || meta.len() == 0 || meta.len() > 1024 * 1024 {
        problems.push(format!("{} 不是有效文件", auth_path.display()));
        return Ok(None);
    }
    let text = std::fs::read_to_string(auth_path)
        .map_err(|error| GatewayError::with_status(500, format!("读 {} 失败：{error}", auth_path.display())))?;
    let auth: Value = serde_json::from_str(&text)
        .map_err(|_| GatewayError::with_status(500, format!("{} 不是合法 JSON", auth_path.display())))?;

    let encrypted = auth
        .get("cookies")
        .and_then(Value::as_str)
        .map(str::trim)
        .unwrap_or("");
    if encrypted.is_empty() {
        problems.push(format!("{} 里没有 cookies 字段", auth_path.display()));
        return Ok(None);
    }

    let key = std::fs::read(key_path)
        .map_err(|error| GatewayError::with_status(500, format!("读 {} 失败：{error}", key_path.display())))?;
    if key.len() != 32 {
        problems.push(format!("{} 长度不是 32 字节", key_path.display()));
        return Ok(None);
    }

    let blob = {
        use base64::Engine as _;
        base64::engine::general_purpose::STANDARD
            .decode(encrypted)
            .map_err(|_| GatewayError::with_status(500, "auth.json 的 cookies 不是合法 base64".to_string()))?
    };
    // 布局：iv(12) + tag(16) + 密文
    if blob.len() <= 28 {
        problems.push("auth.json 的 cookies 长度异常".to_string());
        return Ok(None);
    }
    let nonce = &blob[..12];
    let body = &blob[12..];
    let plain = crate::crypto::aes_gcm_decrypt(&key, nonce, body)
        .map_err(|error| GatewayError::with_status(500, format!("解密百度搭子登录态失败：{error}")))?;
    let text = String::from_utf8(plain)
        .map_err(|_| GatewayError::with_status(500, "解密结果不是合法 UTF-8".to_string()))?;
    let list: Vec<Value> = serde_json::from_str(&text)
        .map_err(|_| GatewayError::with_status(500, "解密结果不是 cookie 数组".to_string()))?;

    let mut cookies: Vec<Cookie> = Vec::new();
    for item in list {
        let name = item.get("name").and_then(Value::as_str).unwrap_or("").trim().to_string();
        if name.is_empty() {
            continue;
        }
        let value = item
            .get("value")
            .map(|value| match value {
                Value::String(text) => text.clone(),
                other => other.to_string(),
            })
            .unwrap_or_default();
        cookies.push(Cookie { name, value });
    }
    if cookies.is_empty() {
        problems.push("解密出来的 cookie 列表是空的".to_string());
        return Ok(None);
    }

    // 账号信息：优先「当前激活账号」，没有激活信息时只用唯一那个账号
    let profiles = auth.get("accountProfiles").and_then(Value::as_array);
    let active = auth.get("activeProfileId").and_then(Value::as_str);
    let picked = profiles.and_then(|list| {
        active
            .and_then(|id| list.iter().find(|item| item.get("profileId").and_then(Value::as_str) == Some(id)))
            .or_else(|| {
                if list.len() == 1 {
                    list.first()
                } else {
                    None
                }
            })
    });
    let account_id = picked
        .and_then(|item| item.get("bceAccountId"))
        .map(|value| match value {
            Value::String(text) => text.trim().to_string(),
            Value::Number(number) => number.to_string(),
            _ => String::new(),
        })
        .unwrap_or_default();
    let name = picked
        .and_then(|item| item.get("displayName"))
        .and_then(Value::as_str)
        .map(str::trim)
        .unwrap_or("")
        .to_string();

    let cookie = cookies
        .iter()
        .map(|item| format!("{}={}", item.name, item.value))
        .collect::<Vec<_>>()
        .join("; ");
    Ok(Some(DesktopLogin { cookie, account_id, name }))
}

/// 桌面端凭据转成 secret（复用控制面那套字段）。
pub fn secret(login: &DesktopLogin) -> Value {
    json!({
        "cookie": login.cookie,
        "uid": login.account_id,
        "name": login.name,
    })
}
