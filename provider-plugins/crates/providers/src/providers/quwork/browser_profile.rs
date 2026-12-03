//! 从本机浏览器的 Local Storage 里读 QuWork 网页版登录态。
//!
//! ── 为什么要读浏览器 ────────────────────────────────────────
//! 用户可能**不装** QuWork 客户端、只在浏览器里用网页版（quwork.cn）。
//! 网页版登录后 token 落在浏览器的 Local Storage 里，`desktop.rs` 那两条
//! 来源（客户端 sqlite / `.credentials.yaml`）都读不到 —— 这是参考实现
//! magpie-quwork 里「打开浏览器登录（自动抓取）」那一项做的事。
//!
//! ── 读法：按字节扫，不解析 leveldb ──────────────────────────
//! Chrome 系的 Local Storage 是 leveldb（`.log` / `.ldb`）。正经解析要拉
//! 一个 leveldb 依赖，而这里只需要**一段明文 JSON** —— 参考实现也是按字节
//! 扫文本再抠 JSON（`parseSessionFromSqlite`）。
//!
//! 所以：读文件字节 → 找 `"llmToken"` / `"accessToken"` → 往前找最近的 `{`
//! → 花括号配平 → `serde_json::from_str`。配平失败就跳过这个文件，**绝不猜**。
//!
//! ── 只读，且不锁文件 ────────────────────────────────────────
//! 浏览器开着时 leveldb 文件被占用：读失败就跳过（`std::fs::read` 失败 →
//! `None`），不做任何写入，也不申请独占锁。
//!
//! ── 平台 ────────────────────────────────────────────────────
//! Windows：`%LOCALAPPDATA%`（Chrome / Edge / Brave）+ `%APPDATA%`（Opera）
//! macOS：`~/Library/Application Support/…`
//! Linux：`~/.config/…`
//!
//! ── 硬约束 ──────────────────────────────────────────────────
//! release 是 `panic=abort`：本文件零 unwrap/expect/panic。

use std::path::{Path, PathBuf};

use serde_json::Value;

use crate::errors::GatewayError;

/// 认的 token 键名（与参考实现的 `TOKEN_KEYS` 一致）。
const TOKEN_KEYS: [&str; 4] = ["llmToken", "llm_token", "accessToken", "access_token"];

/// host 线索：leveldb 里出现这些字样，说明这个 profile 登过 QuWork。
///
/// 用来在多个 profile（Default / Profile 1 …）之间挑对的那个：
/// 命中线索的优先，其次按文件 mtime 取最新。
const HOST_HINTS: [&str; 2] = ["quwork", "rrzu"];

/// 单个 leveldb 文件最多读多少字节（防止误读超大文件把内存打满）。
const MAX_FILE_BYTES: u64 = 64 * 1024 * 1024;

/// 从浏览器 profile 里读到的登录态。
pub struct BrowserCredential {
    /// 模型凭证（`llmToken`）。
    pub llm_token: String,
    /// 平台凭证（`accessToken`），可能为空。
    pub access_token: String,
    /// 到期时刻（毫秒），0 表示未知。
    pub expires_at: i64,
    /// 来源描述（`chrome/Default` 这类），排障用。
    pub source: String,
    /// 来源文件的 mtime（毫秒），用于「登录后是否有新写入」的判据。
    pub file_mtime: i64,
}

/// 列出候选 profile 目录。
///
/// 只列**存在**的目录；浏览器没装或没登录过就不会出现。
fn profile_dirs() -> Vec<(PathBuf, &'static str)> {
    let mut roots: Vec<(PathBuf, &'static str)> = Vec::new();
    if cfg!(target_os = "windows") {
        if let Ok(local) = std::env::var("LOCALAPPDATA") {
            let base = PathBuf::from(local.trim());
            if !base.as_os_str().is_empty() {
                roots.push((base.join("Google").join("Chrome").join("User Data"), "chrome"));
                roots.push((base.join("Microsoft").join("Edge").join("User Data"), "edge"));
                roots.push((
                    base.join("BraveSoftware").join("Brave-Browser").join("User Data"),
                    "brave",
                ));
            }
        }
        if let Ok(roaming) = std::env::var("APPDATA") {
            let base = PathBuf::from(roaming.trim());
            if !base.as_os_str().is_empty() {
                roots.push((base.join("Opera Software").join("Opera Stable"), "opera"));
            }
        }
    } else if cfg!(target_os = "macos") {
        if let Ok(home) = std::env::var("HOME") {
            let support = PathBuf::from(home.trim()).join("Library").join("Application Support");
            roots.push((support.join("Google").join("Chrome"), "chrome"));
            roots.push((support.join("Microsoft Edge"), "edge"));
            roots.push((support.join("BraveSoftware").join("Brave-Browser"), "brave"));
        }
    } else {
        if let Ok(home) = std::env::var("HOME") {
            let config = PathBuf::from(home.trim()).join(".config");
            roots.push((config.join("google-chrome"), "chrome"));
            roots.push((config.join("microsoft-edge"), "edge"));
            roots.push((config.join("chromium"), "chromium"));
        }
    }

    let mut out: Vec<(PathBuf, &'static str)> = Vec::new();
    for (root, family) in roots {
        if !root.is_dir() {
            continue;
        }
        // Opera 的 "Opera Stable" 本身就是 profile 目录。
        if family == "opera" {
            out.push((root, family));
            continue;
        }
        // Chrome 系：Default / Profile 1 / Profile 2 …
        let Ok(entries) = std::fs::read_dir(&root) else {
            continue;
        };
        for entry in entries.flatten() {
            if !entry.path().is_dir() {
                continue;
            }
            let name = entry.file_name().to_string_lossy().to_string();
            if name == "Default" || is_profile_numbered(&name) {
                out.push((entry.path(), family));
            }
        }
    }
    out
}

/// `Profile 1` / `Profile 12` 这种编号目录。
fn is_profile_numbered(name: &str) -> bool {
    let Some(rest) = name.strip_prefix("Profile ") else {
        return false;
    };
    !rest.is_empty() && rest.bytes().all(|byte| byte.is_ascii_digit())
}

/// 读一个 profile 的 leveldb，返回其中的凭据（没有就 `None`）。
fn read_profile(profile: &Path) -> Option<BrowserCredential> {
    let ldb = profile.join("Local Storage").join("leveldb");
    let entries = std::fs::read_dir(&ldb).ok()?;
    // 只认 .log / .ldb；按名字排序让结果稳定（同一 profile 内取第一个命中）。
    let mut files: Vec<PathBuf> = entries
        .flatten()
        .map(|entry| entry.path())
        .filter(|path| {
            matches!(
                path.extension().and_then(|ext| ext.to_str()),
                Some("log") | Some("ldb")
            )
        })
        .collect();
    files.sort();

    let mut best: Option<BrowserCredential> = None;
    let mut best_hinted = false;
    for file in files {
        let Some((text, mtime)) = read_text(&file) else {
            continue;
        };
        let hinted = HOST_HINTS
            .iter()
            .any(|hint| text.to_ascii_lowercase().contains(hint));
        let Some(found) = extract(&text, profile, mtime) else {
            continue;
        };
        // 命中 host 线索的优先；同等情况取 mtime 更新的。
        let better = match &best {
            None => true,
            Some(current) => {
                if hinted != best_hinted {
                    hinted
                } else {
                    found.file_mtime > current.file_mtime
                }
            }
        };
        if better {
            best = Some(found);
            best_hinted = hinted;
        }
    }
    best
}

/// 读一个 leveldb 文件为文本（失败/过大都给 `None`，不报错）。
fn read_text(path: &Path) -> Option<(String, i64)> {
    let meta = std::fs::metadata(path).ok()?;
    if meta.len() > MAX_FILE_BYTES {
        return None;
    }
    // 浏览器开着时文件可能被占用 —— 读失败就跳过，不锁、不重试。
    let bytes = std::fs::read(path).ok()?;
    let mtime = meta
        .modified()
        .ok()
        .and_then(|time| time.duration_since(std::time::UNIX_EPOCH).ok())
        .map(|elapsed| elapsed.as_millis() as i64)
        .unwrap_or(0);
    // leveldb 是二进制：非法 UTF-8 用替换字符顶掉，只要 JSON 段还能解析。
    Some((String::from_utf8_lossy(&bytes).into_owned(), mtime))
}

/// 从文本里抠出第一个含 token 的 JSON 对象。
fn extract(text: &str, profile: &Path, mtime: i64) -> Option<BrowserCredential> {
    for key in TOKEN_KEYS {
        let needle = format!("\"{key}\"");
        let mut search = 0usize;
        while let Some(found) = text[search..].find(&needle) {
            let at = search + found;
            search = at + needle.len();
            // 往前找最近的 `{`，再花括号配平取出一段完整 JSON。
            let Some(start) = text[..at].rfind('{') else {
                continue;
            };
            let Some(end) = balanced_end(text, start) else {
                continue;
            };
            let Ok(parsed) = serde_json::from_str::<Value>(&text[start..end]) else {
                continue;
            };
            let llm_token = text_of(&parsed, &["llmToken", "llm_token"]);
            let access_token = text_of(&parsed, &["accessToken", "access_token"]);
            if llm_token.is_empty() && access_token.is_empty() {
                continue;
            }
            // 只调模型的 token 也能用；但两者都空就没意义（上面已挡）。
            return Some(BrowserCredential {
                llm_token,
                access_token,
                expires_at: expires_of(&parsed),
                source: describe(profile),
                file_mtime: mtime,
            });
        }
    }
    None
}

/// 从 `start` 处的 `{` 开始配平，返回 `}` 之后的下标。
///
/// 只按花括号计数 —— leveldb 里的 JSON 段通常不含嵌套引号里的括号，
/// 配不平就返回 `None`（宁可跳过，也不截出一段坏 JSON）。
fn balanced_end(text: &str, start: usize) -> Option<usize> {
    let bytes = text.as_bytes();
    let mut depth = 0i32;
    let mut index = start;
    while index < bytes.len() {
        match bytes[index] {
            b'{' => depth += 1,
            b'}' => {
                depth -= 1;
                if depth == 0 {
                    return Some(index + 1);
                }
                if depth < 0 {
                    return None;
                }
            }
            _ => {}
        }
        index += 1;
    }
    None
}

/// 取第一个非空字符串字段。
fn text_of(value: &Value, keys: &[&str]) -> String {
    for key in keys {
        if let Some(text) = value.get(*key).and_then(Value::as_str) {
            let trimmed = text.trim();
            if !trimmed.is_empty() {
                return trimmed.to_string();
            }
        }
    }
    String::new()
}

/// 到期时刻（毫秒）：秒级自动乘 1000，拿不到给 0。
fn expires_of(value: &Value) -> i64 {
    for key in ["expiresAt", "expires_at", "expire"] {
        let Some(raw) = value.get(key) else {
            continue;
        };
        let number = raw
            .as_i64()
            .or_else(|| raw.as_f64().map(|float| float as i64))
            .or_else(|| raw.as_str().and_then(|text| text.trim().parse::<i64>().ok()));
        if let Some(number) = number.filter(|number| *number > 0) {
            // < 1e11 当秒（1e11 毫秒 ≈ 1973 年，秒级时间戳远小于它）。
            return if number < 100_000_000_000 {
                number.saturating_mul(1000)
            } else {
                number
            };
        }
    }
    0
}

/// `chrome/Default` 这种来源描述。
fn describe(profile: &Path) -> String {
    let leaf = profile
        .file_name()
        .map(|name| name.to_string_lossy().to_string())
        .unwrap_or_default();
    let family = profile
        .parent()
        .and_then(|parent| parent.file_name())
        .map(|name| name.to_string_lossy().to_string())
        .unwrap_or_default();
    if family.is_empty() {
        leaf
    } else {
        format!("{family}/{leaf}")
    }
}

/// 扫描所有浏览器 profile，返回找到的凭据。
///
/// 多个 profile 都命中时：**host 线索命中的优先，其次 mtime 最新的**。
/// 参考实现的排序口径相同（`found.sort` 里先比 `hinted` 再比 `mtime`）。
pub fn read() -> Result<BrowserCredential, GatewayError> {
    let profiles = profile_dirs();
    if profiles.is_empty() {
        return Err(GatewayError::with_status(
            400,
            "没找到可读的浏览器（Chrome / Edge / Brave / Opera）。请先在浏览器打开 quwork.cn 登录，或改用「粘贴 llm_token」",
        ));
    }
    let mut best: Option<BrowserCredential> = None;
    for (profile, _family) in &profiles {
        if let Some(found) = read_profile(profile) {
            let better = match &best {
                None => true,
                Some(current) => found.file_mtime > current.file_mtime,
            };
            if better {
                best = Some(found);
            }
        }
    }
    best.ok_or_else(|| {
        GatewayError::with_status(
            400,
            "没在浏览器里找到 QuWork 登录态：请在浏览器打开 quwork.cn 完成登录后重试，或改用「粘贴 llm_token」",
        )
    })
}
