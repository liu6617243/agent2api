//! 代理客户端配置读取与快照缓存（Clash Verge 优先，EasyClash 兜底）。
//!
//! 为什么单独一个模块：账号代理的解析（proxies.rs）只依赖「快照形状」，
//! 而快照自身的读取涉及多个平台默认数据目录、两种客户端的配置文件格式
//! 与一层 TTL 缓存，属于「外部环境探测」，与归一/解析这类纯逻辑混在一起
//! 会让两边都难改。
//!
//! ── 两个客户端，一个快照形状（2026-12-04）────────────────────
//! 上游 3.6.2 把这里从「Clash Verge 的 verge.yaml」整体换成了
//! 「EasyClash 的 store.json」，于是**装着 Clash Verge 的机器全部失效**
//! （报「未找到 EasyClash 配置」，而用户明明装着 Clash Verge）。
//! 现在两个都探，优先级：
//!
//!   ① **Clash Verge**（`io.github.clash-verge-rev.clash-verge-rev` 的 verge.yaml）
//!      —— 主流客户端，也是本项目历史上的默认
//!   ② **EasyClash**（`com.easyclash.desktop` 的 store.json）—— 次选
//!
//! 判定顺序写在 [`clash_snapshot_with`]：先试 Verge，拿到 `available=true`
//! 就用它；否则再试 EasyClash。两个都没有才报不可用，且错误文案把两家都提到
//! （否则 EasyClash 用户会以为程序不认识自己的客户端）。
//!
//! 关键设计：两个客户端侧的代理项都是**严格镜像** —— 端口只在客户端里改，
//! 这里每次实时读取，账号或代理池只记 listenerUid。客户端里删掉了某个节点
//! 端口映射，引用它的账号会解析失败并回退直连（提示由 describe/resolve 给出）。
//!
//! 缓存：解析账号代理要读配置文件，桌面端列表也频繁刷新，因此加一层 3 秒
//! TTL 缓存 —— 客户端改端口最多延迟 3 秒生效。

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use serde_json::{json, Value};
use serde_yaml::Value as Yaml;

use crate::server::logging;

/// 全局混合端口在账号配置里的保留 uid（与真实节点名不会冲突）
pub const CLASH_MIXED_UID: &str = "__mixed__";

/// 全局混合端口在代理列表与选项里的默认名称。
///
/// 不带客户端名：同一份快照可能来自 Clash Verge 也可能来自 EasyClash，
/// 而这条是「本机全局混合端口」这个**功能**的名字，不是某个客户端的名字。
/// 具体来自哪家由 [`ClashSnapshot::provider`] 给出（界面上单独标）。
pub const CLASH_MIXED_NAME: &str = "混合端口（按规则分流）";

/// 两个客户端都没找到时的原因文案（两家都提到，见模块头）
pub const CLASH_UNAVAILABLE: &str = "未找到 Clash Verge / EasyClash 配置";

/// Clash Verge 的应用目录名（Tauri identifier）
const VERGE_APP_ID: &str = "io.github.clash-verge-rev.clash-verge-rev";

/// EasyClash 的应用目录名（Tauri identifier，各平台 app_data_dir 下的目录名）
const EASYCLASH_APP_ID: &str = "com.easyclash.desktop";

/// 快照缓存 TTL：客户端改端口最多延迟 3 秒生效
const CLASH_CACHE_TTL_MS: i64 = 3000;

/// 代理配置里 listenerUid 的最大字符长度（与 proxies.rs 保持一致）
const MAX_LISTENER_UID_CHARS: usize = 100;

/// 快照来自哪个客户端 —— 界面要按它说「同步 X」与「到 X 里改」。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ClashProvider {
    /// `verge.yaml` 读出来的
    Verge,
    /// `store.json` 读出来的
    EasyClash,
}

impl ClashProvider {
    /// 界面与日志里用的显示名
    pub fn label(self) -> &'static str {
        match self {
            Self::Verge => "Clash Verge",
            Self::EasyClash => "EasyClash",
        }
    }

    /// 序列化给前端的稳定标识（前端按它决定按钮文案与提示）
    pub fn key(self) -> &'static str {
        match self {
            Self::Verge => "clash-verge",
            Self::EasyClash => "easyclash",
        }
    }
}

/// 代理配置快照（两个客户端的共同形状）。
#[derive(Clone, Debug)]
pub struct ClashSnapshot {
    pub available: bool,
    /// 快照来自哪个客户端（`available=false` 时为 None）
    pub provider: Option<ClashProvider>,
    pub dir: Option<String>,
    pub mixed_port: Option<u16>,
    #[allow(dead_code)]
    pub socks_port: Option<u16>,
    #[allow(dead_code)]
    pub http_port: Option<u16>,
    pub listeners: Vec<ClashListener>,
    pub current_profile_uid: Option<String>,
    pub error: Option<String>,
}

impl ClashSnapshot {
    /// 「找不到配置」或「配置不可读」快照
    fn unavailable(error: &str, dir: Option<PathBuf>) -> Self {
        Self {
            available: false,
            provider: None,
            dir: dir.map(|path| path.to_string_lossy().to_string()),
            mixed_port: None,
            socks_port: None,
            http_port: None,
            listeners: Vec::new(),
            current_profile_uid: None,
            error: Some(error.to_string()),
        }
    }

    /// 判断某个 `listenerUid` 当前是否仍存在于客户端实时配置中。
    /// - 两个客户端都不可用（未安装 / 配置不可读）→ `false`
    /// - `__mixed__` → `self.mixed_port.is_some()`
    /// - 其它 uid → `self.listeners` 中存在同 uid 项（不论该项在客户端里启停）
    pub fn contains_listener(&self, listener_uid: &str) -> bool {
        if !self.available {
            return false;
        }
        if listener_uid == CLASH_MIXED_UID {
            return self.mixed_port.is_some();
        }
        self.listeners.iter().any(|listener| listener.uid == listener_uid)
    }

    /// 当前生效的客户端显示名（不可用时给「客户端」，让文案仍读得通）
    pub fn provider_label(&self) -> &'static str {
        self.provider.map(ClashProvider::label).unwrap_or("客户端")
    }

    /// 当前生效的客户端稳定标识（不可用时给空串）
    pub fn provider_key(&self) -> &'static str {
        self.provider.map(ClashProvider::key).unwrap_or("")
    }
}

/// 客户端的一个节点独立混合端口映射
#[derive(Clone, Debug)]
pub struct ClashListener {
    pub uid: String,
    pub name: String,
    #[allow(dead_code)]
    pub proxy: String,
    pub port: u16,
    pub profile_uid: Option<String>,
    pub enabled: bool,
}

// ─── 配置目录与文件读取 ─────────────────────────────────────

/// 用户主目录。
///
/// Windows 上优先 USERPROFILE；这里按同一顺序取，不额外引入 dirs crate。
fn home_dir() -> Option<PathBuf> {
    std::env::var("USERPROFILE")
        .or_else(|_| std::env::var("HOME"))
        .ok()
        .map(|value| value.trim().to_string())
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
}

/// 某个 Tauri 应用在各个平台的候选数据目录（不判存在性）。
///
///   ① `%APPDATA%\<appId>`（Windows 常规位置）
///   ② `$XDG_DATA_HOME/<appId>`（Linux 自定义 XDG 数据目录）
///   ③ `~/AppData/Roaming/<appId>`（APPDATA 缺失时的回落）
///   ④ `~/Library/Application Support/<appId>`（macOS）
///   ⑤ `~/.local/share/<appId>`（Linux 默认位置）
///   ⑥ `~/.config/<appId>`（兜底位置）
///
/// 两个客户端（Clash Verge / EasyClash）的目录名不同，但候选位置是同一套 ——
/// 抽出来是为了让两边的探测逻辑只差一个「判定存在性用的文件名」。
fn app_data_candidates(app_id: &str) -> Vec<PathBuf> {
    let mut candidates: Vec<PathBuf> = Vec::new();
    if let Ok(appdata) = std::env::var("APPDATA") {
        let trimmed = appdata.trim();
        if !trimmed.is_empty() {
            candidates.push(Path::new(trimmed).join(app_id));
        }
    }
    if let Ok(xdg_data) = std::env::var("XDG_DATA_HOME") {
        let trimmed = xdg_data.trim();
        if !trimmed.is_empty() {
            candidates.push(Path::new(trimmed).join(app_id));
        }
    }
    if let Some(home) = home_dir() {
        candidates.push(home.join("AppData").join("Roaming").join(app_id));
        candidates.push(
            home.join("Library")
                .join("Application Support")
                .join(app_id),
        );
        candidates.push(home.join(".local").join("share").join(app_id));
        candidates.push(home.join(".config").join(app_id));
    }
    candidates
}

/// Clash Verge 配置目录。
///
/// 判定标准是「目录里存在 `verge.yaml`」—— 只判目录存在会把刚装好、还没写
/// 配置的情况误判成可用。Verge 存着这个文件就一定能读到全局混合端口。
pub fn verge_config_dir() -> Option<PathBuf> {
    app_data_candidates(VERGE_APP_ID)
        .into_iter()
        .find(|dir| dir.join("verge.yaml").exists())
}

/// EasyClash 默认配置目录（对应 Tauri `app.path().app_data_dir()`）。
///
/// 判定标准是「目录里存在 `store.json`」—— EasyClash 启动时会把端口与设置写入 store.json。
pub fn easyclash_config_dir() -> Option<PathBuf> {
    app_data_candidates(EASYCLASH_APP_ID)
        .into_iter()
        .find(|dir| dir.join("store.json").exists())
}

/// 当前生效的客户端配置目录（Clash Verge 优先）。
///
/// 保留这个名字是因为它在多处被当作「客户端目录」使用（日志、界面展示）；
/// 语义已从「EasyClash 的目录」扩成「当前生效客户端的目录」——
/// 具体是哪家看 [`clash_snapshot_with`] 返回的 `provider`。
pub fn clash_config_dir() -> Option<PathBuf> {
    verge_config_dir().or_else(easyclash_config_dir)
}

/// 读一个 YAML 文件；缺失 / 解析失败 / 顶层不是映射都返回 None。
fn read_yaml(path: &Path) -> Option<Yaml> {
    if !path.exists() {
        return None;
    }
    let text = std::fs::read_to_string(path).ok()?;
    let parsed: Yaml = serde_yaml::from_str(text.trim_start_matches('\u{feff}')).ok()?;
    parsed.is_mapping().then_some(parsed)
}

/// YAML 里的端口值 → 端口号（1..=65535 整数）。
fn yaml_port(value: Option<&Yaml>) -> Option<u16> {
    let number = match value? {
        Yaml::Number(number) => number.as_f64()?,
        Yaml::String(text) => text.trim().parse::<f64>().ok()?,
        _ => return None,
    };
    if !number.is_finite() || number.fract() != 0.0 || !(1.0..=65535.0).contains(&number) {
        return None;
    }
    Some(number as u16)
}

/// 取 YAML 字符串并去空白（非字符串一律当空串）
fn yaml_text(value: Option<&Yaml>) -> String {
    match value {
        Some(Yaml::String(text)) => text.trim().to_string(),
        Some(Yaml::Number(number)) => number.to_string(),
        _ => String::new(),
    }
}

/// 读一个 JSON 文件；缺失/解析失败/顶层不是对象都返回 None。
///
/// 刻意吞掉错误：store.json 可能正被 EasyClash 写入（读到半截），
/// 这时应当视为「本轮读不到」，而不是把异常抛给调用方。
fn read_json(path: &Path) -> Option<Value> {
    if !path.exists() {
        return None;
    }
    let text = std::fs::read_to_string(path).ok()?;
    let parsed: Value = serde_json::from_str(text.trim_start_matches('\u{feff}')).ok()?;
    parsed.is_object().then_some(parsed)
}

/// JSON 里的端口值 → 端口号（1..=65535 整数）。
fn json_port(value: Option<&Value>) -> Option<u16> {
    let number = match value? {
        Value::Number(number) => number.as_f64()?,
        Value::String(text) => text.trim().parse::<f64>().ok()?,
        _ => return None,
    };
    if !number.is_finite() || number.fract() != 0.0 || !(1.0..=65535.0).contains(&number) {
        return None;
    }
    Some(number as u16)
}

/// 取 JSON 字符串并去空白（非字符串一律当空串）
fn json_text(value: Option<&Value>) -> String {
    match value {
        Some(Value::String(text)) => text.trim().to_string(),
        _ => String::new(),
    }
}

/// 为节点端口映射生成稳定的 uid：
/// 直接按节点名生成（而不是按端口号），这样用户在客户端里修改节点端口时，
/// 代理池和账号引用会自动跟随新端口而不会失效。
fn listener_uid(node_name: &str) -> String {
    if node_name != CLASH_MIXED_UID && node_name.chars().count() <= MAX_LISTENER_UID_CHARS {
        return node_name.to_string();
    }
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for byte in node_name.as_bytes() {
        hash ^= u64::from(*byte);
        hash = hash.wrapping_mul(0x0100_0000_01b3);
    }
    format!("node:{hash:016x}")
}

/// 读取 **Clash Verge** 的端口快照（全局混合端口 + 手动监听器）。
///
/// 字段对应 `verge.yaml`：
///   · `verge_mixed_port` / `verge_socks_port` / `verge_port` → 三个全局端口
///   · `verge_mixed_listeners[]` → `{ uid, name, port, proxy, enabled, profile_uid }`
///   · `profiles.yaml` 的 `current` → 当前激活订阅（前端据此标注「其他订阅」）
///
/// 本机实测（2026-12-04）：`verge_mixed_port: 7897`，`verge_mixed_listeners` 常常
/// **一条都没有** —— 那是正常的，Verge 默认只开一个全局混合端口。所以快照的
/// 主力是 `mixed_port`，监听器列表可以为空（`__mixed__` 那条由代理池按它生成）。
///
/// 脏项（缺 proxy / 端口非法 / 非映射）一律跳过而不是让整个快照失败 ——
/// 一个坏项不该让其它可用出口从下拉里消失。
pub fn read_verge_config() -> ClashSnapshot {
    let Some(dir) = verge_config_dir() else {
        return ClashSnapshot::unavailable("未找到 Clash Verge 配置", None);
    };
    let Some(verge) = read_yaml(&dir.join("verge.yaml")) else {
        return ClashSnapshot::unavailable("verge.yaml 解析失败", Some(dir));
    };

    let mut listeners: Vec<ClashListener> = Vec::new();
    let mut seen_uids = HashSet::new();
    if let Some(items) = verge.get("verge_mixed_listeners").and_then(Yaml::as_sequence) {
        for item in items {
            let Some(mapping) = item.as_mapping() else {
                continue;
            };
            let proxy = yaml_text(mapping.get("proxy"));
            if proxy.is_empty() {
                continue;
            }
            let Some(port) = yaml_port(mapping.get("port")) else {
                continue;
            };
            // uid 缺失时用「端口:proxy」兜底（与上游 Node 版一致），保证下拉项仍有稳定标识
            let uid = {
                let text = yaml_text(mapping.get("uid"));
                if text.is_empty() {
                    format!("{port}:{proxy}")
                } else {
                    listener_uid(&text)
                }
            };
            if !seen_uids.insert(uid.clone()) {
                continue;
            }
            let name = {
                let text = yaml_text(mapping.get("name"));
                if text.is_empty() {
                    proxy.clone()
                } else {
                    text
                }
            };
            let profile_uid = {
                let text = yaml_text(mapping.get("profile_uid"));
                if text.is_empty() { None } else { Some(text) }
            };
            listeners.push(ClashListener {
                uid,
                name,
                proxy,
                port,
                profile_uid,
                // Node 版是 `item.enabled !== false`：只有显式 false 才算禁用
                enabled: !matches!(mapping.get("enabled"), Some(Yaml::Bool(false))),
            });
        }
    }

    // profiles.yaml 只为拿「当前激活订阅」：监听器属于其它订阅时端口可能未生效，
    // 前端据此在下拉项上标注「（其他订阅，可能未生效）」
    let current_profile_uid = read_yaml(&dir.join("profiles.yaml")).and_then(|profiles| {
        let current = yaml_text(profiles.get("current"));
        if current.is_empty() { None } else { Some(current) }
    });

    ClashSnapshot {
        available: true,
        provider: Some(ClashProvider::Verge),
        dir: Some(dir.to_string_lossy().to_string()),
        mixed_port: yaml_port(verge.get("verge_mixed_port")),
        socks_port: yaml_port(verge.get("verge_socks_port")),
        http_port: yaml_port(verge.get("verge_port")),
        listeners,
        current_profile_uid,
        error: None,
    }
}

/// 读取 **EasyClash** 的端口快照（主混合端口 + 节点独立端口映射）。
///
/// EasyClash 未安装或配置不可读时 `available=false`，不抛异常：
///   ① 候选目录里都没有 store.json → dir=null + error=未找到 EasyClash 配置
///   ② store.json 解析失败 → dir 有值 + error=store.json 解析失败
///   ③ 正常读取 → error=null + 主端口与端口映射列表
pub fn read_easyclash_config() -> ClashSnapshot {
    let Some(dir) = easyclash_config_dir() else {
        return ClashSnapshot::unavailable("未找到 EasyClash 配置", None);
    };
    let Some(store) = read_json(&dir.join("store.json")) else {
        return ClashSnapshot::unavailable("store.json 解析失败", Some(dir));
    };

    let settings = store.get("settings").and_then(Value::as_object);
    let mixed_port = json_port(settings.and_then(|map| map.get("mainPort")));
    let controller_port = json_port(settings.and_then(|map| map.get("controllerPort")));

    // 节点独立端口映射：store.json 里的 ports[] 每项形如 { "nodeName": "...", "port": 18001 }。
    // 与 EasyClash 生成 runtime.yaml 保持一致：忽略无效项以及与主端口/控制端口冲突的项。
    let mut listeners: Vec<ClashListener> = Vec::new();
    let mut seen_uids = HashSet::new();
    if let Some(items) = store.get("ports").and_then(Value::as_array) {
        for item in items {
            let Some(mapping) = item.as_object() else {
                continue;
            };
            let node_name = json_text(mapping.get("nodeName"));
            if node_name.is_empty() {
                continue;
            }
            let Some(port) = json_port(mapping.get("port")) else {
                continue;
            };
            if Some(port) == mixed_port || Some(port) == controller_port {
                continue;
            }
            let uid = listener_uid(&node_name);
            if !seen_uids.insert(uid.clone()) {
                continue;
            }
            let enabled = !matches!(mapping.get("enabled"), Some(Value::Bool(false)));
            listeners.push(ClashListener {
                uid,
                name: node_name.clone(),
                proxy: node_name,
                port,
                profile_uid: None,
                enabled,
            });
        }
    }

    let current_profile_uid = {
        let current = json_text(store.get("activeSubscriptionId"));
        if current.is_empty() { None } else { Some(current) }
    };

    ClashSnapshot {
        available: true,
        provider: Some(ClashProvider::EasyClash),
        dir: Some(dir.to_string_lossy().to_string()),
        mixed_port,
        socks_port: None,
        http_port: None,
        listeners,
        current_profile_uid,
        error: None,
    }
}

// ─── 快照缓存 ───────────────────────────────────────────────

/// 进程内快照缓存：`(取快照的时刻, 快照)`。
static CLASH_CACHE: Mutex<Option<(i64, ClashSnapshot)>> = Mutex::new(None);

/// 取快照（默认走 3 秒 TTL 缓存）
pub fn clash_snapshot() -> ClashSnapshot {
    clash_snapshot_with(false)
}

/// 取快照：**Clash Verge 优先，EasyClash 兜底**，两者都没有才报不可用。
///
/// 优先级不是随意的：本仓历史上认的就是 Clash Verge（直到 3.6.2 才被换成
/// EasyClash），而且 Verge 是主流客户端。两个都装着的机器上以 Verge 为准，
/// 与用户平时的使用习惯一致；只装 EasyClash 的机器照旧能读。
///
/// `force=true` 时跳过缓存（前端「重新读取」/「同步」按钮用得上）。
pub fn clash_snapshot_with(force: bool) -> ClashSnapshot {
    let now = logging::now_ms();
    let mut guard = match CLASH_CACHE.lock() {
        Ok(guard) => guard,
        Err(poisoned) => poisoned.into_inner(),
    };
    if !force {
        if let Some((at, snapshot)) = guard.as_ref() {
            if now - *at < CLASH_CACHE_TTL_MS {
                return snapshot.clone();
            }
        }
    }
    let snapshot = read_active_config();
    *guard = Some((now, snapshot.clone()));
    snapshot
}

/// 按优先级挑一个能用的客户端读取；都不行时合成一条「两家都没找到」的快照。
///
/// 错误文案为什么要把两家都写上：只写一家时，另一家的用户会以为程序
/// 不认识自己的客户端（3.6.2 只写 EasyClash，装了 Verge 的人看到的就是
/// 「未找到 EasyClash 配置」——正是本次要修的形态）。
fn read_active_config() -> ClashSnapshot {
    let verge = read_verge_config();
    if verge.available {
        return verge;
    }
    let easyclash = read_easyclash_config();
    if easyclash.available {
        return easyclash;
    }
    // 两家都不行：优先透出「配置存在但解析失败」那种更具体的错误
    // （说明客户端装着，问题在文件），否则给一句「都没找到」。
    let detail = [verge.error.as_deref(), easyclash.error.as_deref()]
        .into_iter()
        .flatten()
        .find(|message| !message.starts_with("未找到"))
        .unwrap_or(CLASH_UNAVAILABLE)
        .to_string();
    ClashSnapshot::unavailable(&detail, verge.dir.or(easyclash.dir).map(PathBuf::from))
}

/// 客户端代理可选项（GET /api/proxies 与 /api/session 用）。
///
/// 除了 `options`，还带上 `provider` / `providerLabel` —— 界面用它决定
/// 「同步 Clash Verge」还是「同步 EasyClash」、以及只读提示里写哪家的名字。
pub fn clash_proxy_options() -> Value {
    let snapshot = clash_snapshot();
    if !snapshot.available {
        return json!({
            "available": false,
            "provider": Value::Null,
            "providerLabel": Value::Null,
            "error": snapshot.error,
            "dir": snapshot.dir,
            "options": [],
        });
    }
    let mut options = Vec::new();
    if let Some(port) = snapshot.mixed_port {
        options.push(json!({
            "uid": CLASH_MIXED_UID,
            "name": CLASH_MIXED_NAME,
            "port": port,
            "kind": "mixed",
            "enabled": true,
            "profileActive": true,
        }));
    }
    for listener in &snapshot.listeners {
        let active = listener
            .profile_uid
            .as_ref()
            .map(|uid| Some(uid) == snapshot.current_profile_uid.as_ref())
            .unwrap_or(true);
        options.push(json!({
            "uid": listener.uid,
            "name": listener.name,
            "port": listener.port,
            "kind": "listener",
            "enabled": listener.enabled,
            "profileActive": active,
        }));
    }
    json!({
        "available": true,
        "provider": snapshot.provider_key(),
        "providerLabel": snapshot.provider_label(),
        "error": Value::Null,
        "dir": snapshot.dir,
        "options": options,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_listener(uid: &str, enabled: bool) -> ClashListener {
        ClashListener {
            uid: uid.to_string(),
            name: uid.to_string(),
            proxy: uid.to_string(),
            port: 18001,
            profile_uid: None,
            enabled,
        }
    }

    #[test]
    fn contains_listener_handles_unavailable_and_present_endpoints() {
        let unavailable = ClashSnapshot::unavailable(CLASH_UNAVAILABLE, None);
        assert!(!unavailable.contains_listener(CLASH_MIXED_UID));
        assert!(!unavailable.contains_listener("node-a"));

        let available_no_mixed = ClashSnapshot {
            available: true,
            provider: Some(ClashProvider::EasyClash),
            dir: Some("/tmp/easyclash".to_string()),
            mixed_port: None,
            socks_port: None,
            http_port: None,
            listeners: vec![sample_listener("node-a", true), sample_listener("node-off", false)],
            current_profile_uid: None,
            error: None,
        };
        assert!(!available_no_mixed.contains_listener(CLASH_MIXED_UID));
        assert!(available_no_mixed.contains_listener("node-a"));
        assert!(available_no_mixed.contains_listener("node-off"));
        assert!(!available_no_mixed.contains_listener("missing"));

        let available_with_mixed = ClashSnapshot {
            mixed_port: Some(7890),
            ..available_no_mixed
        };
        assert!(available_with_mixed.contains_listener(CLASH_MIXED_UID));
    }
}
